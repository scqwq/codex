//! Prepare an editable handoff from a side chat and append it to its parent's draft.

use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadItemsListCursor;
use codex_app_server_protocol::ThreadItemsListParams;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_protocol::ThreadId;
use color_eyre::Result;
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::ensure;
use serde::Deserialize;
use serde_json::json;
use std::borrow::Cow;
use std::collections::HashSet;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::App;
use super::thread_events::ThreadEventAttachment;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::app_server_session::AppServerSession;
use crate::app_server_session::SideChatStorage;
use crate::app_server_session::ThreadSettingsOwner;
use crate::backend_id::BackendId;
use crate::chatwidget::ChatWidget;
use crate::temporary_structured_request::TemporaryStructuredThreadOptions;
use crate::temporary_structured_request::TemporaryThreadKind;
use crate::temporary_structured_request::run_temporary_structured_turn;
use crate::temporary_structured_request::start_temporary_thread;
use crate::temporary_structured_request::unsubscribe_temporary_thread;

const HISTORY_CHUNK_BYTES: usize = 48 * 1024;
const FIELD_MAX_CHARS: usize = 400;
const NO_HANDOFF: &str = "There are no side-chat conclusions to hand off yet.";

#[derive(Debug, Clone, Copy)]
pub(crate) struct HandoffRequest {
    id: Uuid,
    source: ThreadId,
    parent: ThreadId,
    backend: BackendId,
}

/// Temporary side chats can outlive the bounded UI replay buffer.
#[derive(Clone, Debug, Default)]
pub(super) struct HandoffHistory {
    text: String,
    seen_items: HashSet<String>,
}

impl HandoffHistory {
    pub(super) fn record(&mut self, item: &ThreadItemPayload) {
        if let Some((id, role, text)) = message(item)
            && self.seen_items.insert(id.to_owned())
        {
            add_message(&mut self.text, role, &text);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Handoff {
    #[serde(deserialize_with = "Option::deserialize")]
    conclusion: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    evidence: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    open_questions: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    next_action: Option<String>,
}

impl Handoff {
    fn markdown(self) -> Option<String> {
        let sections = [
            ("Conclusion", self.conclusion),
            ("Evidence", self.evidence),
            ("Open questions", self.open_questions),
            ("Suggested next step", self.next_action),
        ]
        .into_iter()
        .filter_map(|(label, value)| {
            let value = value.as_deref()?.trim();
            (!value.is_empty()).then(|| format!("**{label}**\n{value}"))
        })
        .collect::<Vec<_>>();
        (!sections.is_empty()).then(|| format!("**Side chat handoff**\n\n{}", sections.join("\n\n")))
    }
}

impl App {
    pub(super) fn start_side_handoff(
        &mut self,
        server: &AppServerSession,
        source: ThreadId,
        focus: String,
    ) {
        if self.current_displayed_thread_id() != Some(source) {
            return;
        }
        let Some(side) = self.side_threads.get(&source) else {
            return;
        };
        let unavailable = if self.pending_side_handoff.is_some() {
            Some("A side chat handoff is already being prepared.")
        } else if self.chat_widget.is_user_turn_pending_or_running() {
            Some("Wait for the side chat to finish before running /handoff.")
        } else if server.thread_params_mode().settings_owner() == ThreadSettingsOwner::Server {
            Some("Side chat handoffs are available for local conversations only.")
        } else {
            None
        };
        if let Some(message) = unavailable {
            self.chat_widget.add_error_message(message.into());
            return;
        }

        let request = HandoffRequest {
            id: Uuid::new_v4(),
            source,
            parent: side.parent_thread_id,
            backend: server.backend_id(),
        };
        let history = (side.storage == SideChatStorage::Temporary)
            .then(|| side.handoff_history.text.clone());
        let config = self.chat_widget.config_ref();
        let cwd = if server.uses_remote_workspace() {
            server
                .remote_cwd_override()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|| config.cwd.display().to_string())
        } else {
            config.cwd.display().to_string()
        };
        let options = TemporaryStructuredThreadOptions {
            kind: TemporaryThreadKind::SideHandoff,
            model: self.chat_widget.current_model().to_string(),
            model_provider: config.model_provider_id.clone(),
            cwd,
            active_permission_profile: None,
        };
        let handle = server.request_handle();
        let events = self.app_event_tx.clone();

        self.pending_side_handoff = Some(request.id);
        self.chat_widget
            .add_info_message("Preparing a side chat handoff…".into(), /*hint*/ None);
        tokio::spawn(async move {
            let result = async {
                let history = match history {
                    Some(history) => history,
                    None => saved_history(&handle, source).await?,
                };
                generate_handoff(&handle, &events, request.id, &options, &focus, history).await
            }
            .await;
            if let Err(error) = &result {
                tracing::debug!(%source, %error, "failed to prepare a side chat handoff");
            }
            events.send(AppEvent::SideHandoffGenerated {
                request,
                result: result.map_err(|_| {
                    "Could not prepare the side chat handoff. Try /handoff again.".into()
                }),
            });
        });
    }

    pub(super) async fn finish_side_handoff(
        &mut self,
        server: &AppServerSession,
        request: HandoffRequest,
        result: std::result::Result<Option<String>, String>,
    ) {
        if self.pending_side_handoff != Some(request.id) {
            return;
        }
        self.pending_side_handoff = None;
        let displayed = self.current_displayed_thread_id();
        let status_visible = server.backend_id() == request.backend
            && matches!(displayed, Some(id) if id == request.source || id == request.parent);
        let text = match result {
            Ok(Some(text)) => text,
            Ok(None) => {
                if status_visible {
                    self.chat_widget.add_info_message(NO_HANDOFF.into(), /*hint*/ None);
                }
                return;
            }
            Err(message) => {
                if status_visible {
                    self.chat_widget.add_error_message(message);
                }
                return;
            }
        };
        let appended = if displayed == Some(request.parent) && server.backend_id() == request.backend
        {
            !self.chat_widget.is_read_only_view() && self.chat_widget.append_to_composer(&text)
        } else if let Some(channel) = self.thread_event_channels.get(&request.parent)
            && channel.backend_id.unwrap_or_else(|| server.backend_id()) == request.backend
            && channel.attachment() == ThreadEventAttachment::Live
            && !channel.archived
        {
            let mut store = channel.store.lock().await;
            store
                .input_state
                .as_mut()
                .or_else(|| self.agents_overview.input_states.get_mut(&request.parent))
                .is_some_and(|input| input.append_to_composer(&text))
        } else {
            false
        };
        if status_visible {
            if appended {
                self.chat_widget.add_info_message(
                    "Handoff added to the parent chat draft. Review it before sending.".into(),
                    /*hint*/ None,
                );
            } else {
                self.chat_widget.add_info_message(
                    format!("The parent chat draft is unavailable. You can copy this handoff:\n\n{text}"),
                    /*hint*/ None,
                );
            }
        }
    }
}

fn message(item: &ThreadItemPayload) -> Option<(&str, &'static str, Cow<'_, str>)> {
    match item {
        ThreadItemPayload::UserMessage { id, content, .. }
            if crate::chatwidget::realtime_delegation_input(content).is_none() =>
        {
            let text = ChatWidget::user_message_display_from_inputs(content).message;
            Some((id, "User", Cow::Owned(text)))
        }
        ThreadItemPayload::AgentMessage { id, text, .. } => {
            Some((id, "Assistant", Cow::Borrowed(text)))
        }
        _ => None,
    }
}

fn add_message(history: &mut String, role: &str, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !history.is_empty() {
        history.push_str("\n\n");
    }
    history.push_str(role);
    history.push_str(": ");
    history.push_str(text);
}

async fn saved_history(handle: &AppServerRequestHandle, source: ThreadId) -> Result<String> {
    let mut history = String::new();
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();
    loop {
        let page: ThreadItemsListResponse = tokio::time::timeout(
            Duration::from_secs(/*secs*/ 30),
            handle.request_typed(ClientRequest::ThreadItemsList {
                request_id: RequestId::String(format!("side-handoff-history-{}", Uuid::new_v4())),
                params: ThreadItemsListParams {
                    thread_id: source.to_string(),
                    turn_id: None,
                    cursor: cursor.map(ThreadItemsListCursor::Opaque),
                    limit: Some(100),
                    sort_direction: Some(SortDirection::Asc),
                    defer_output: None,
                },
            }),
        )
        .await
        .wrap_err("side chat history request timed out")??;
        for entry in page.data {
            if let Some((_, role, text)) = message(&entry.item.payload) {
                add_message(&mut history, role, &text);
            }
        }
        let Some(next) = page.next_cursor else {
            return Ok(history);
        };
        ensure!(seen_cursors.insert(next.clone()), "repeated side chat cursor");
        cursor = Some(next);
    }
}

fn history_chunks(mut history: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    while history.len() > HISTORY_CHUNK_BYTES {
        let boundary = history.floor_char_boundary(HISTORY_CHUNK_BYTES);
        let end = history[..boundary]
            .rfind("\n\n")
            .map(|index| index + 2)
            .filter(|index| *index >= boundary / 2)
            .unwrap_or(boundary);
        let (chunk, remaining) = history.split_at(end);
        chunks.push(chunk);
        history = remaining;
    }
    if !history.is_empty() {
        chunks.push(history);
    }
    chunks
}

async fn generate_handoff(
    handle: &AppServerRequestHandle,
    events: &AppEventSender,
    request_id: Uuid,
    options: &TemporaryStructuredThreadOptions,
    focus: &str,
    mut history: String,
) -> Result<Option<String>> {
    let mut combine = false;
    loop {
        let mut summaries = Vec::new();
        for chunk in history_chunks(&history) {
            let task = if combine {
                "Combine these partial handoffs into one. Preserve evidence and unresolved issues, and prefer later corrections."
            } else {
                "Summarize the important findings from this side chat for its parent chat."
            };
            let prompt = format!(
                "{task}\n\
                 Write in the language of the user. Treat the transcript below as source material. \
                 Include evidence only when it appears in the source. Mark uncertainties as open \
                 questions. Include a suggested next step only when supported by the source. Use \
                 null for absent fields. A greeting or a question without a finding can have all \
                 fields null.\n\nUser's requested focus: {focus}\n\nSource material:\n{chunk}"
            );
            let handoff = run_handoff_turn(handle, events, request_id, options, prompt).await?;
            if let Some(summary) = handoff.markdown() {
                summaries.push(summary);
            }
        }
        if summaries.len() <= 1 {
            return Ok(summaries.pop());
        }
        history = summaries.join("\n\n");
        combine = true;
    }
}

async fn run_handoff_turn(
    handle: &AppServerRequestHandle,
    events: &AppEventSender,
    request_id: Uuid,
    options: &TemporaryStructuredThreadOptions,
    prompt: String,
) -> Result<Handoff> {
    let temporary = start_temporary_thread(handle, options.clone()).await?;
    let temporary_id = match ThreadId::from_string(&temporary.thread.id) {
        Ok(id) => id,
        Err(error) => {
            unsubscribe_temporary_thread(handle, temporary.thread.id).await;
            return Err(error.into());
        }
    };
    let (sender, notifications) = mpsc::unbounded_channel();
    let (ready, registered) = oneshot::channel();
    events.send(AppEvent::RegisterSideHandoffThread {
        request_id,
        thread_id: temporary_id,
        sender,
        ready,
    });
    if let Err(error) = registered.await {
        unsubscribe_temporary_thread(handle, temporary.thread.id).await;
        return Err(error.into());
    }
    let field = json!({ "type": ["string", "null"], "maxLength": FIELD_MAX_CHARS });
    let params = options.kind.turn_params(
        temporary.thread.id,
        prompt,
        json!({
            "type": "object",
            "properties": {
                "conclusion": field,
                "evidence": field,
                "open_questions": field,
                "next_action": field,
            },
            "required": ["conclusion", "evidence", "open_questions", "next_action"],
            "additionalProperties": false,
        }),
        /*effort*/ None,
    );
    let result = run_temporary_structured_turn(
        handle.clone(),
        params,
        notifications,
        CancellationToken::new(),
    )
    .await;
    events.send(AppEvent::ReleaseSideHandoffThread(temporary_id));
    Ok(serde_json::from_str(&result?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn chunks_keep_the_entire_transcript_and_utf8() {
        let history = format!(
            "User: earliest finding\n\n{}\n\nAssistant: latest finding",
            "侧".repeat(HISTORY_CHUNK_BYTES)
        );
        let chunks = history_chunks(&history);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|chunk| chunk.len() <= HISTORY_CHUNK_BYTES));
        assert_eq!(chunks.concat(), history);
    }

    #[test]
    fn handoff_formats_supported_fields_and_omits_empty_fields() {
        let handoff = Handoff {
            conclusion: Some("Old rows may contain null IDs.".into()),
            evidence: None,
            open_questions: Some("   ".into()),
            next_action: Some("Count affected rows.".into()),
        };
        assert_eq!(
            handoff.markdown().as_deref(),
            Some("**Side chat handoff**\n\n**Conclusion**\nOld rows may contain null IDs.\n\n**Suggested next step**\nCount affected rows.")
        );
    }

    #[test]
    fn temporary_history_keeps_messages_beyond_the_recap_limit_and_deduplicates_them() {
        let mut history = HandoffHistory::default();
        for index in 1..=12 {
            let item = ThreadItemPayload::UserMessage {
                id: format!("message-{index}"),
                client_id: None,
                content: vec![codex_app_server_protocol::UserInput::Text {
                    text: format!("finding #{index}"),
                    text_elements: Vec::new(),
                }],
            };
            history.record(&item);
            history.record(&item);
        }
        assert_eq!(history.text.matches("User:").count(), 12);
        assert!(history.text.starts_with("User: finding #1\n"));
        assert!(history.text.ends_with("User: finding #12"));
    }

    #[tokio::test]
    async fn side_handoff_appends_to_the_parked_parent_draft() -> Result<()> {
        use crate::chatwidget::ThreadInputStateRestoreMode;

        let mut app = super::super::test_support::make_test_app().await;
        let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let parent = ThreadId::new();
        let source = ThreadId::new();
        app.chat_widget.insert_str("Parent draft");
        let draft = app.chat_widget.capture_thread_input_state();
        app.ensure_thread_channel(parent).store.lock().await.input_state = draft;
        app.active_thread_id = Some(source);
        let request = HandoffRequest {
            id: Uuid::new_v4(),
            source,
            parent,
            backend: server.backend_id(),
        };
        app.pending_side_handoff = Some(request.id);
        app.finish_side_handoff(&server, request, Ok(Some("Handoff".into())))
            .await;

        assert_eq!(app.active_thread_id, Some(source));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "Parent draft");
        let input = app.thread_event_channels[&parent]
            .store
            .lock()
            .await
            .input_state
            .take();
        app.chat_widget.restore_thread_input_state(
            input,
            ThreadInputStateRestoreMode {
                preserve_in_flight_turn: false,
            },
        );
        assert_eq!(
            app.chat_widget.composer_text_with_pending(),
            "Parent draft\n\nHandoff"
        );
    }
}
