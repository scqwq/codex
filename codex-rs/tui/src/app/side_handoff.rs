//! Prepare an editable side-chat handoff and track its delivery to the parent.

use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallParams;
use codex_app_server_protocol::DynamicToolCallResponse;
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
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use serde::Deserialize;
use serde_json::json;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;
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
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionToggle;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::SideContentWidth;
use crate::chatwidget::ChatWidget;
use crate::render::renderable::Renderable;
use crate::temporary_structured_request::TemporaryStructuredThreadOptions;
use crate::temporary_structured_request::TemporaryThreadKind;
use crate::temporary_structured_request::run_temporary_structured_turn;
use crate::temporary_structured_request::start_temporary_thread;
use crate::temporary_structured_request::unsubscribe_temporary_thread;

const HISTORY_CHUNK_BYTES: usize = 48 * 1024;
const FIELD_MAX_CHARS: usize = 400;
const NO_HANDOFF: &str = "There are no side-chat conclusions to hand off yet.";
const HANDOFF_HEADING: &str = "**Side chat handoff**";
const HANDOFF_INTRO: &str = "以下是从侧栏聊天中总结的结论。";
const HANDOFF_FOOTER: &str =
    "结论完毕。请将以上内容作为后续上下文，简短确认即可。等我明确要求后再执行建议。";

pub(crate) fn contains_side_handoff(text: &str) -> bool {
    text.lines().any(|line| line.trim() == HANDOFF_HEADING)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct HandoffRequest {
    pub(super) id: Uuid,
    source: ThreadId,
    parent: ThreadId,
    backend: BackendId,
    history_items: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ExpiredSideHandoff {
    source: ThreadId,
    parent: ThreadId,
    backend: BackendId,
    history: String,
}

#[derive(Default)]
pub(super) struct SideHandoffState {
    pub(super) preparing: Option<HandoffRequest>,
    expired: VecDeque<ExpiredSideHandoff>,
    recovering: Option<ExpiredSideHandoff>,
    previews: VecDeque<(HandoffRequest, Vec<HandoffSection>)>,
    awaiting_delivery: HashMap<String, (BackendId, ThreadId)>,
    notices: Vec<(ThreadId, String)>,
}

impl SideHandoffState {
    pub(super) fn reset_in_flight(&mut self) {
        self.preparing = None;
        if let Some(offer) = self.recovering.take() {
            self.expired.push_front(offer);
        }
    }
}

/// Temporary side chats can outlive the bounded UI replay buffer.
#[derive(Clone, Debug, Default)]
pub(super) struct HandoffHistory {
    text: String,
    seen_items: HashSet<String>,
    has_assistant_message: bool,
    drafted_items: usize,
    last_proposal_turn: Option<String>,
}

impl HandoffHistory {
    pub(super) fn record(&mut self, item: &ThreadItemPayload) {
        if let Some((id, role, text)) = message(item)
            && self.seen_items.insert(id.to_owned())
        {
            add_message(&mut self.text, role, &text);
            self.has_assistant_message |= role == "Assistant" && !text.trim().is_empty();
        }
    }

    fn has_undrafted_conclusions(&self) -> bool {
        self.has_assistant_message && self.seen_items.len() > self.drafted_items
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

#[derive(Debug)]
pub(crate) struct HandoffSection {
    label: &'static str,
    text: String,
}

fn section_markdown<'a>(sections: impl IntoIterator<Item = &'a HandoffSection>) -> String {
    sections
        .into_iter()
        .map(|section| format!("**{}**\n{}", section.label, section.text))
        .collect::<Vec<_>>()
        .join("\n\n")
}

impl Handoff {
    fn from_tool_arguments(arguments: &serde_json::Value) -> Option<Self> {
        let arguments = arguments.as_object()?;
        let mut handoff = Self {
            conclusion: None,
            evidence: None,
            open_questions: None,
            next_action: None,
        };
        for (key, value) in arguments {
            let field = match key.as_str() {
                "conclusion" => &mut handoff.conclusion,
                "evidence" => &mut handoff.evidence,
                "open_questions" => &mut handoff.open_questions,
                "next_action" => &mut handoff.next_action,
                _ => return None,
            };
            let value = value.as_str()?.trim();
            if value.chars().count() > FIELD_MAX_CHARS {
                return None;
            }
            if !value.is_empty() {
                *field = Some(value.to_string());
            }
        }
        handoff.conclusion.is_some().then_some(handoff)
    }

    fn into_sections(self) -> Vec<HandoffSection> {
        [
            ("Conclusion", self.conclusion),
            ("Evidence", self.evidence),
            ("Open questions", self.open_questions),
            ("Suggested next step", self.next_action),
        ]
        .into_iter()
        .filter_map(|(label, value)| {
            let value = value?;
            let text = value.trim();
            (!text.is_empty()).then(|| HandoffSection {
                label,
                text: text.to_string(),
            })
        })
        .collect()
    }
}

struct HandoffPreview {
    sections: Vec<HandoffSection>,
    selected: AtomicU8,
}

impl HandoffPreview {
    fn new(sections: Vec<HandoffSection>) -> Self {
        let selected = AtomicU8::new((1 << sections.len()) - 1);
        Self { sections, selected }
    }

    fn set_selected(&self, index: usize, enabled: bool) {
        if enabled {
            self.selected.fetch_or(1 << index, Ordering::Relaxed);
        } else {
            self.selected.fetch_and(!(1 << index), Ordering::Relaxed);
        }
    }

    fn selected_sections(&self) -> impl Iterator<Item = &HandoffSection> {
        let selected = self.selected.load(Ordering::Relaxed);
        self.sections
            .iter()
            .enumerate()
            .filter_map(move |(index, section)| (selected & (1 << index) != 0).then_some(section))
    }

    fn draft(&self) -> Option<String> {
        let body = section_markdown(self.selected_sections());
        (!body.is_empty())
            .then(|| format!("{HANDOFF_HEADING}\n\n{HANDOFF_INTRO}\n\n{body}\n\n{HANDOFF_FOOTER}"))
    }

    fn paragraph(&self) -> Paragraph<'_> {
        let mut sections = self.selected_sections().peekable();
        if sections.peek().is_none() {
            return Paragraph::new(Line::from("No sections selected").dim());
        }
        let mut lines = vec![Line::from(HANDOFF_INTRO), Line::default()];
        for section in sections {
            lines.push(Line::from(section.label).bold());
            lines.extend(section.text.lines().map(Line::from));
            lines.push(Line::default());
        }
        lines.push(Line::from(HANDOFF_FOOTER).dim());
        Paragraph::new(lines).wrap(Wrap { trim: false })
    }
}

impl Renderable for HandoffPreview {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.paragraph().render(area, buf);
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.paragraph().desired_height(width)
    }
}

impl App {
    pub(super) fn prepare_side_handoff_from_tool(
        &mut self,
        server: &AppServerSession,
        source: Option<ThreadId>,
        params: &DynamicToolCallParams,
    ) -> DynamicToolCallResponse {
        let backend = server.backend_id();
        let Some((source, side)) = source
            .filter(|source| {
                server.thread_params_mode().settings_owner() == ThreadSettingsOwner::Client
                    && !self.abandoned_side_threads.contains(source)
                    && self
                        .thread_event_channels
                        .get(source)
                        .is_some_and(|channel| {
                            channel.backend_id.is_none_or(|owner| owner == backend)
                                && channel.attachment() == ThreadEventAttachment::Live
                                && !channel.archived
                        })
            })
            .and_then(|source| self.side_threads.get(&source).map(|side| (source, side)))
            .filter(|(_, side)| side.close_request.is_none())
        else {
            return crate::dynamic_tools::failure_response(
                "Only a live side conversation can prepare a handoff.",
            );
        };

        let parent = side.parent_thread_id;
        if side.handoff_history.last_proposal_turn.as_deref() != Some(params.turn_id.as_str()) {
            let Some(handoff) = Handoff::from_tool_arguments(&params.arguments) else {
                return crate::dynamic_tools::failure_response(
                    "Provide a nonempty conclusion and keep each field within 400 characters.",
                );
            };
            if self
                .side_handoff
                .preparing
                .is_some_and(|request| request.source == source)
            {
                return crate::dynamic_tools::failure_response(
                    "A handoff is already being prepared for this side chat.",
                );
            }
            let request = HandoffRequest {
                id: Uuid::new_v4(),
                source,
                parent,
                backend,
                history_items: side.handoff_history.seen_items.len(),
            };
            self.queue_side_handoff_preview(request, handoff.into_sections());
            if let Some(side) = self.side_threads.get_mut(&source) {
                side.handoff_history.last_proposal_turn = Some(params.turn_id.clone());
            }
        }
        DynamicToolCallResponse {
            success: true,
            content_items: vec![DynamicToolCallOutputContentItem::InputText {
                text: "A handoff preview is ready in the parent chat. The user can choose what to add to the draft and send.".into(),
            }],
        }
    }

    fn queue_side_handoff_preview(
        &mut self,
        request: HandoffRequest,
        sections: Vec<HandoffSection>,
    ) {
        if let Some(side) = self.side_threads.get_mut(&request.source) {
            side.handoff_history.drafted_items = side
                .handoff_history
                .drafted_items
                .max(request.history_items);
        }
        self.side_handoff.previews.push_back((request, sections));
        if self.current_displayed_thread_id() == Some(request.source) {
            self.chat_widget.add_info_message(
                "Handoff ready to review in the parent chat.".into(),
                /*hint*/ None,
            );
        }
        self.chat_widget.request_redraw();
    }

    fn show_side_handoff_preview(
        &mut self,
        request: HandoffRequest,
        sections: Vec<HandoffSection>,
    ) {
        let preview = Arc::new(HandoffPreview::new(sections));
        let mut items: Vec<_> = preview
            .sections
            .iter()
            .enumerate()
            .map(|(index, section)| {
                let preview = Arc::clone(&preview);
                SelectionItem {
                    name: section.label.into(),
                    toggle: Some(SelectionToggle {
                        is_on: true,
                        action: Box::new(move |enabled, _| preview.set_selected(index, enabled)),
                    }),
                    checkbox_toggle: true,
                    ..Default::default()
                }
            })
            .collect();
        items.push(SelectionItem {
            name: "Apply to draft".into(),
            actions: vec![Box::new({
                let preview = Arc::clone(&preview);
                move |tx| {
                    if let Some(text) = preview.draft() {
                        tx.send(AppEvent::ApplySideHandoffPreview { request, text });
                    }
                }
            })],
            dismiss_on_select: true,
            ..Default::default()
        });
        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Review side chat handoff".into()),
            subtitle: Some("Choose the sections to include, then apply them to the draft.".into()),
            items,
            side_content: Box::new(preview),
            side_content_width: SideContentWidth::Half,
            ..SelectionViewParams::confirmation()
        });
    }

    async fn append_side_handoff_to_parent(
        &mut self,
        server: &AppServerSession,
        backend: BackendId,
        parent: ThreadId,
        text: &str,
    ) -> bool {
        if server.backend_id() != backend {
            return false;
        }
        if self.current_displayed_thread_id() == Some(parent) {
            return !self.chat_widget.is_read_only_view()
                && self.chat_widget.append_to_composer(text);
        }
        let Some(channel) = self.thread_event_channels.get(&parent).filter(|channel| {
            channel.backend_id.is_none_or(|owner| owner == backend)
                && channel.attachment() == ThreadEventAttachment::Live
                && !channel.archived
        }) else {
            return false;
        };
        let mut store = channel.store.lock().await;
        store
            .input_state
            .as_mut()
            .or_else(|| self.agents_overview.input_states.get_mut(&parent))
            .is_some_and(|input| input.append_to_composer(text))
    }

    pub(super) fn confirm_temporary_side_close(&mut self, source: ThreadId) -> bool {
        let Some(side) = self.side_threads.get(&source) else {
            return false;
        };
        if side.storage != SideChatStorage::Temporary
            || !side.handoff_history.has_undrafted_conclusions()
            || self.chat_widget.is_user_turn_pending_or_running()
            || self.side_handoff.preparing.is_some()
        {
            return false;
        }
        let parent = side.parent_thread_id;
        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Prepare a handoff before closing the side chat?".into()),
            items: vec![
                SelectionItem {
                    name: "Prepare handoff".into(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::StartSideHandoff {
                            thread_id: source,
                            focus: String::new(),
                        });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Close without handoff".into(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::CloseSideWithoutHandoff { source, parent });
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
        true
    }

    pub(super) fn remember_expired_side_handoff(&mut self, source: ThreadId, backend: BackendId) {
        let Some(side) = self.side_threads.get_mut(&source) else {
            return;
        };
        if side.storage != SideChatStorage::Temporary
            || side.close_request.is_some()
            || !side.handoff_history.has_undrafted_conclusions()
            || self
                .side_handoff
                .preparing
                .is_some_and(|request| request.source == source)
        {
            return;
        }
        let history = std::mem::take(&mut side.handoff_history).text;
        self.side_handoff.expired.push_back(ExpiredSideHandoff {
            source,
            parent: side.parent_thread_id,
            backend,
            history,
        });
        self.chat_widget.request_redraw();
    }

    pub(super) fn show_side_handoff_updates(&mut self) {
        let Some(parent) = self.current_displayed_thread_id() else {
            return;
        };
        let notices = self
            .side_handoff
            .notices
            .extract_if(.., |(thread, _)| *thread == parent);
        for (_, message) in notices {
            self.chat_widget.add_info_message(message, /*hint*/ None);
        }
        if self.side_handoff.preparing.is_some()
            || self.reconnect.offline
            || self.overlay.is_some()
            || !self.chat_widget.no_modal_or_popup_active()
            || self.chat_widget.has_pending_protected_request()
            || self.chat_widget.is_read_only_view()
        {
            return;
        }
        if let Some(index) = self.side_handoff.previews.iter().position(|(request, _)| {
            request.parent == parent
                && self
                    .thread_event_channels
                    .get(&parent)
                    .is_none_or(|channel| {
                        channel
                            .backend_id
                            .is_none_or(|owner| owner == request.backend)
                    })
        }) && let Some((request, sections)) = self.side_handoff.previews.remove(index)
        {
            self.show_side_handoff_preview(request, sections);
            return;
        }
        let Some(index) = self
            .side_handoff
            .expired
            .iter()
            .position(|offer| offer.parent == parent)
        else {
            return;
        };
        let Some(offer) = self.side_handoff.expired.remove(index) else {
            return;
        };
        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Recover conclusions from the closed side chat?".into()),
            subtitle: Some(
                "You can review the summary in this conversation's draft before sending.".into(),
            ),
            items: vec![
                SelectionItem {
                    name: "Prepare handoff".into(),
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::PrepareExpiredSideHandoff(offer.clone()));
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                },
                SelectionItem {
                    name: "Discard conclusions".into(),
                    dismiss_on_select: true,
                    ..Default::default()
                },
            ],
            ..SelectionViewParams::confirmation()
        });
    }

    pub(super) fn start_expired_side_handoff(
        &mut self,
        server: &AppServerSession,
        offer: ExpiredSideHandoff,
    ) {
        if offer.backend != server.backend_id()
            || self.current_displayed_thread_id() != Some(offer.parent)
            || server.thread_params_mode().settings_owner() == ThreadSettingsOwner::Server
        {
            return;
        }
        if self.side_handoff.preparing.is_some() {
            self.side_handoff.expired.push_front(offer);
            return;
        }
        self.side_handoff.recovering = Some(offer.clone());
        self.prepare_side_handoff(
            server,
            HandoffRequest {
                id: Uuid::new_v4(),
                source: offer.source,
                parent: offer.parent,
                backend: offer.backend,
                history_items: 0,
            },
            Some(offer.history),
            String::new(),
        );
    }

    pub(super) fn track_side_handoff_submission(
        &mut self,
        backend: BackendId,
        parent: ThreadId,
        client_id: &str,
    ) {
        self.side_handoff
            .awaiting_delivery
            .insert(client_id.to_owned(), (backend, parent));
    }

    pub(super) fn forget_side_handoff_submission(&mut self, client_id: &str) {
        self.side_handoff.awaiting_delivery.remove(client_id);
    }

    pub(super) fn confirm_side_handoff_delivery(
        &mut self,
        backend: BackendId,
        parent: ThreadId,
        client_id: &str,
    ) {
        if self.side_handoff.awaiting_delivery.get(client_id) == Some(&(backend, parent)) {
            self.forget_side_handoff_submission(client_id);
            self.side_handoff.notices.push((
                parent,
                "Side chat handoff delivered to this conversation.".into(),
            ));
            self.chat_widget.request_redraw();
        }
    }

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
        let unavailable = if self.side_handoff.preparing.is_some() {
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
            history_items: side.handoff_history.seen_items.len(),
        };
        let history =
            (side.storage == SideChatStorage::Temporary).then(|| side.handoff_history.text.clone());
        self.prepare_side_handoff(server, request, history, focus);
    }

    fn prepare_side_handoff(
        &mut self,
        server: &AppServerSession,
        request: HandoffRequest,
        history: Option<String>,
        focus: String,
    ) {
        let source = request.source;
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

        self.side_handoff.preparing = Some(request);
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

    pub(super) fn finish_side_handoff(
        &mut self,
        server: &AppServerSession,
        request: HandoffRequest,
        result: std::result::Result<Option<Vec<HandoffSection>>, String>,
    ) {
        if self.side_handoff.preparing.map(|pending| pending.id) != Some(request.id) {
            return;
        }
        self.side_handoff.preparing = None;
        let recovery = self.side_handoff.recovering.take();
        let displayed = self.current_displayed_thread_id();
        let status_visible = server.backend_id() == request.backend
            && matches!(displayed, Some(id) if id == request.source || id == request.parent);
        let sections = match result {
            Ok(Some(sections)) => sections,
            Ok(None) => {
                if status_visible {
                    self.chat_widget
                        .add_info_message(NO_HANDOFF.into(), /*hint*/ None);
                }
                return;
            }
            Err(message) => {
                if status_visible {
                    self.chat_widget.add_error_message(message);
                }
                if let Some(offer) = recovery {
                    self.side_handoff.expired.push_front(offer);
                    self.chat_widget.request_redraw();
                }
                return;
            }
        };
        if server.backend_id() == request.backend {
            self.queue_side_handoff_preview(request, sections);
        }
    }

    pub(super) async fn apply_side_handoff_preview(
        &mut self,
        server: &AppServerSession,
        request: HandoffRequest,
        text: String,
    ) {
        if server.backend_id() != request.backend {
            return;
        }
        let appended = self
            .append_side_handoff_to_parent(server, request.backend, request.parent, &text)
            .await;
        let message = if appended {
            "Handoff added to the parent chat draft. Review it before sending.".into()
        } else {
            format!("The parent chat draft is unavailable. You can copy this handoff:\n\n{text}")
        };
        if self.current_displayed_thread_id() == Some(request.parent) {
            self.chat_widget.add_info_message(message, /*hint*/ None);
        } else {
            self.side_handoff.notices.push((request.parent, message));
        }
        self.chat_widget.request_redraw();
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
        ensure!(
            seen_cursors.insert(next.clone()),
            "repeated side chat cursor"
        );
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
) -> Result<Option<Vec<HandoffSection>>> {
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
            let sections = run_handoff_turn(handle, events, request_id, options, prompt)
                .await?
                .into_sections();
            if !sections.is_empty() {
                summaries.push(sections);
            }
        }
        if summaries.len() <= 1 {
            return Ok(summaries.pop());
        }
        history = summaries
            .iter()
            .map(section_markdown)
            .collect::<Vec<_>>()
            .join("\n\n");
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
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() <= HISTORY_CHUNK_BYTES)
        );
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
            section_markdown(&handoff.into_sections()),
            "**Conclusion**\nOld rows may contain null IDs.\n\n**Suggested next step**\nCount affected rows."
        );
    }

    #[test]
    fn handoff_preview_only_includes_selected_sections_and_skips_empty_drafts() {
        let preview = HandoffPreview::new(vec![
            HandoffSection {
                label: "Conclusion",
                text: "Use a 45-second timeout.".into(),
            },
            HandoffSection {
                label: "Evidence",
                text: "The old timeout expired.".into(),
            },
        ]);
        preview.set_selected(0, false);
        let draft = preview.draft().expect("the evidence is selected");
        assert_eq!(
            draft,
            format!(
                "{HANDOFF_HEADING}\n\n{HANDOFF_INTRO}\n\n**Evidence**\nThe old timeout expired.\n\n{HANDOFF_FOOTER}"
            )
        );
        assert!(contains_side_handoff(&draft));
        preview.set_selected(1, false);
        assert_eq!(preview.draft(), None);
        preview.set_selected(0, true);
        let draft = preview.draft().expect("the conclusion was selected again");
        assert!(draft.contains("Use a 45-second timeout."));
        assert!(!draft.contains("Evidence"));
    }

    #[test]
    fn handoff_tool_arguments_require_a_conclusion_and_cannot_select_a_destination() {
        let summary = Handoff::from_tool_arguments(&json!({
            "conclusion": "Use a 45-second timeout.",
            "evidence": "The 30-second timeout was too short.",
        }))
        .expect("valid tool arguments");
        assert_eq!(
            section_markdown(&summary.into_sections()),
            "**Conclusion**\nUse a 45-second timeout.\n\n**Evidence**\nThe 30-second timeout was too short."
        );
        for invalid in [
            json!({}),
            json!({"conclusion": "  "}),
            json!({"conclusion": true}),
            json!({"conclusion": "Finding", "next_action": "文".repeat(FIELD_MAX_CHARS + 1)}),
            json!({"conclusion": "Finding", "thread_id": "another conversation"}),
        ] {
            assert!(Handoff::from_tool_arguments(&invalid).is_none());
        }
    }

    #[tokio::test]
    async fn side_handoff_tool_only_previews_once_per_turn_for_its_parent() -> Result<()> {
        let mut app = super::super::test_support::make_test_app().await;
        let server = Box::pin(crate::start_embedded_app_server_for_picker(&app.config)).await?;
        let parent = ThreadId::new();
        let source = ThreadId::new();
        app.chat_widget.insert_str("Parent draft");
        let draft = app.chat_widget.capture_thread_input_state();
        let parent_channel = app.ensure_thread_channel(parent);
        parent_channel.mark_live();
        parent_channel.store.lock().await.input_state = draft;
        let source_channel = app.ensure_thread_channel(source);
        source_channel.mark_live();
        source_channel.backend_id = Some(server.backend_id());
        app.side_threads
            .insert(source, super::super::side::SideThreadState::new(parent));
        app.active_thread_id = Some(source);
        let params = DynamicToolCallParams {
            thread_id: source.to_string(),
            turn_id: "side-turn".into(),
            call_id: "tool-call".into(),
            namespace: Some(codex_app_server_client::side_chat_handoff::NAMESPACE.into()),
            tool: codex_app_server_client::side_chat_handoff::TOOL_NAME.into(),
            arguments: json!({"conclusion": "Use a 45-second timeout."}),
        };
        assert!(
            !app.prepare_side_handoff_from_tool(&server, Some(parent), &params)
                .success
        );
        for _ in 0..2 {
            assert!(
                app.prepare_side_handoff_from_tool(&server, Some(source), &params)
                    .success
            );
        }
        assert!(app.side_handoff.awaiting_delivery.is_empty());
        assert_eq!(app.side_handoff.previews.len(), 1);
        let (request, sections) = &app.side_handoff.previews[0];
        assert_eq!(request.parent, parent);
        assert_eq!(request.source, source);
        assert_eq!(
            section_markdown(sections),
            "**Conclusion**\nUse a 45-second timeout."
        );
        assert!(
            app.thread_event_channels[&parent]
                .store
                .lock()
                .await
                .input_state
                .is_some()
        );
        Ok(())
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
    async fn expired_side_handoff_keeps_history_for_the_parent_after_close() {
        let mut app = super::super::test_support::make_test_app().await;
        let parent = ThreadId::new();
        let source = ThreadId::new();
        let backend = BackendId::new();
        let mut side = super::super::side::SideThreadState::new(parent);
        side.handoff_history
            .record(&ThreadItemPayload::AgentMessage {
                moderation: None,
                id: "reply".into(),
                text: "A finding from the side chat.".into(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            });
        app.side_threads.insert(source, side);

        app.remember_expired_side_handoff(source, backend);
        app.remember_expired_side_handoff(source, backend);
        app.side_threads.remove(&source);

        assert_eq!(app.side_handoff.expired.len(), 1);
        let offer = &app.side_handoff.expired[0];
        assert_eq!(offer.parent, parent);
        assert_eq!(offer.source, source);
        assert_eq!(offer.backend, backend);
        assert!(offer.history.contains("A finding from the side chat."));
    }

    #[tokio::test]
    async fn side_handoff_receipt_requires_the_same_backend_thread_and_message() {
        let mut app = super::super::test_support::make_test_app().await;
        let parent = ThreadId::new();
        let backend = BackendId::new();
        app.track_side_handoff_submission(backend, parent, "handoff");

        app.confirm_side_handoff_delivery(BackendId::new(), parent, "handoff");
        app.confirm_side_handoff_delivery(backend, ThreadId::new(), "handoff");
        app.confirm_side_handoff_delivery(backend, parent, "other message");
        assert!(app.side_handoff.notices.is_empty());

        app.confirm_side_handoff_delivery(backend, parent, "handoff");
        app.confirm_side_handoff_delivery(backend, parent, "handoff");
        assert!(app.side_handoff.awaiting_delivery.is_empty());
        assert_eq!(app.side_handoff.notices.len(), 1);
        assert_eq!(app.side_handoff.notices[0].0, parent);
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
        app.ensure_thread_channel(parent)
            .store
            .lock()
            .await
            .input_state = draft;
        app.active_thread_id = Some(source);
        let request = HandoffRequest {
            id: Uuid::new_v4(),
            source,
            parent,
            backend: server.backend_id(),
            history_items: 0,
        };
        app.side_handoff.preparing = Some(request);
        app.finish_side_handoff(
            &server,
            request,
            Ok(Some(vec![HandoffSection {
                label: "Conclusion",
                text: "Handoff".into(),
            }])),
        );

        assert_eq!(app.active_thread_id, Some(source));
        assert_eq!(app.chat_widget.composer_text_with_pending(), "Parent draft");
        let (request, sections) = app
            .side_handoff
            .previews
            .pop_front()
            .expect("prepared preview");
        let text = HandoffPreview::new(sections)
            .draft()
            .expect("a selected section");
        app.apply_side_handoff_preview(&server, request, text.clone())
            .await;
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
            format!("Parent draft\n\n{text}")
        );
    }
}
