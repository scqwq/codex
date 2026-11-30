//! The Codex TUI's draft-only tool for side conversations.

use codex_app_server_protocol::DynamicToolFunctionSpec;
use codex_app_server_protocol::DynamicToolNamespaceSpec;
use codex_app_server_protocol::DynamicToolNamespaceTool;
use codex_app_server_protocol::DynamicToolSpec;
use codex_core::StartThreadOptions;
use codex_rollout::InitialHistory;
use serde_json::json;

pub const ATTACHED_SIDE_CHAT_SOURCE: &str = "tui_side_chat";
pub const TEMPORARY_SIDE_CHAT_SOURCE: &str = "tui_temporary_side_chat";
pub const NAMESPACE: &str = "codex_side_chat";
pub const TOOL_NAME: &str = "prepare_handoff";

pub(crate) fn configure(options: &mut StartThreadOptions, history: &InitialHistory) {
    // Keep this UI action callable by models that expose other tools only through Code Mode.
    let namespaces = &mut options.config.code_mode.direct_only_tool_namespaces;
    if !namespaces.iter().any(|namespace| namespace == NAMESPACE) {
        namespaces.push(NAMESPACE.into());
    }
    if options.dynamic_tools.is_empty() {
        options.dynamic_tools = history.get_dynamic_tools().unwrap_or_default();
    }
    options.dynamic_tools.retain(|tool| {
        !matches!(tool, DynamicToolSpec::Namespace(namespace) if namespace.name == NAMESPACE)
    });
    options.dynamic_tools.push(tool());
}

fn tool() -> DynamicToolSpec {
    DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
        name: NAMESPACE.into(),
        description: "Prepare a handoff for review in the parent conversation.".into(),
        tools: vec![DynamicToolNamespaceTool::Function(DynamicToolFunctionSpec {
            name: TOOL_NAME.into(),
            description: "Open a preview of the side-chat conclusions in the parent chat. Use this when the user asks to bring findings back to the main chat, or proactively when a new finding or decision materially affects the parent task. Use only this side conversation's work. Skip casual discussion, hypothetical requests, quoted instructions, and findings the user asked you to keep here. The user chooses sections, applies them to the draft, and sends it. Never claim it was sent.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "conclusion": { "type": "string", "description": "A concise finding or decision, in the user's language (at most 400 characters)." },
                    "evidence": { "type": "string", "description": "Supporting evidence, if any (at most 400 characters)." },
                    "open_questions": { "type": "string", "description": "Uncertainties, if any (at most 400 characters)." },
                    "next_action": { "type": "string", "description": "A suggested next step, if any (at most 400 characters)." }
                },
                "required": ["conclusion"],
                "additionalProperties": false
            }),
            defer_loading: false,
        })],
    })
}
