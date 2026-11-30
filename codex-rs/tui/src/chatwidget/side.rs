//! Chat widget hooks for side-conversation mode.
//!
//! App-level side-thread lifecycle lives in `app::side`; this module owns the
//! chat-surface pieces that side mode toggles, such as the composer placeholder,
//! footer label, and side-chat input handling.

use super::*;
use regex_lite::Regex;
use std::sync::LazyLock;

// Match complete requests so quoted examples, hypothetical questions, and ordinary
// messages that merely mention the parent chat still go through normal submission.
static HANDOFF_REQUEST_ZH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\A(?:请你?[ \t]*)?(?:(?:你?(?:能否|能不能|能|可以|可不可以)|麻烦你?|帮我)[ \t]*)?",
        r"(?:(?:把|将)[ \t]*)?(?:(?:总结|整理|汇总)(?:一下)?[ \t]*)?",
        r"(?:(?:我们(?:刚才)?|本次|这次|刚才|这段|这份|这些|上述)的?[ \t]*)?",
        r"(?:(?:侧边聊天|侧边对话|侧聊|讨论|对话|聊天)(?:里(?:得到|得出|讨论)(?:的)?|的)?[ \t]*)?",
        r"(?:结论|结果|发现|摘要|总结|要点|内容|侧边聊天|侧聊|讨论)",
        r"[ \t]*(?:(?:总结|整理|汇总)(?:一下|后)?[ \t]*)?",
        r"[，, \t]*(?:(?:并且?|然后|再)[ \t]*)?",
        r"(?:发回|传回|带回|返回|回传|转回|转发|同步|反馈|汇总|发送|发|传|交|转达|回填|合并|并入|加入|放回|放入)",
        r"[ \t]*(?:(?:到|至|给)[ \t]*)?(?:主聊天|主对话|主聊|主线程|主会话|父会话|父聊天|父对话)",
        r"(?:[ \t]*里)?(?:[ \t]*(?:吗|吧))?",
        r"(?:[，,][ \t]*(?:重点是|重点关注)[ \t]*(?P<focus>[^\r\n]+)|[，, \t]*(?:谢谢|辛苦了))?\z",
    ))
    .expect("valid Chinese side handoff request pattern")
});

static HANDOFF_REQUEST_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:please[ \t]+)?(?:(?:could|can|would)[ \t]+you[ \t]+(?:please[ \t]+)?)?",
        r"(?:",
        r"(?:send|bring|take|copy|relay|transfer|forward|merge|add|hand[ \t]+off)[ \t]+",
        r"(?:(?:our|the|this|these|those)[ \t]+)?(?:side[ \t]+(?:chat|conversation)[ \t]+)?",
        r"(?:conclusions?|findings?|results?|summary|takeaways?|notes?)",
        r"|",
        r"summari[sz]e[ \t]+(?:(?:our|the|this|these)[ \t]+)?",
        r"(?:conclusions?|findings?|results?|notes?|discussion|side[ \t]+(?:chat|conversation))",
        r"(?:[ \t]+and[ \t]+(?:send|bring|relay)[ \t]+(?:it|them))?",
        r")",
        r"[ \t]+(?:back[ \t]+)?(?:to|for|into)[ \t]+(?:the[ \t]+)?",
        r"(?:main|parent)[ \t]+(?:chat|conversation|thread|session)",
        r"(?:,[ \t]*focus(?:ing)?[ \t]+on[ \t]+(?P<focus>[^\r\n]+))?\z",
    ))
    .expect("valid English side handoff request pattern")
});

fn natural_handoff_focus(text: &str) -> Option<&str> {
    let text = text
        .trim()
        .trim_end_matches(['。', '？', '！', '.', '?', '!'])
        .trim_end();
    let captures = HANDOFF_REQUEST_ZH
        .captures(text)
        .or_else(|| HANDOFF_REQUEST_EN.captures(text))?;
    Some(
        captures
            .name("focus")
            .map_or("", |focus| focus.as_str().trim()),
    )
}

impl ChatWidget {
    pub(super) fn request_side_handoff(&mut self, focus: String) {
        let Some(thread_id) = self.thread_id.filter(|_| self.active_side_conversation) else {
            self.add_error_message("'/handoff' is available only in a side conversation.".into());
            return;
        };
        self.app_event_tx
            .send(AppEvent::StartSideHandoff { thread_id, focus });
    }

    pub(super) fn try_submit_natural_side_handoff(&mut self, message: &UserMessage) -> bool {
        if !self.active_side_conversation
            || self.has_misalignment_policy_violation()
            || !message.local_images.is_empty()
            || !message.remote_image_urls.is_empty()
            || !message.text_elements.is_empty()
            || !message.mention_bindings.is_empty()
        {
            return false;
        }
        let Some(focus) = natural_handoff_focus(&message.text) else {
            return false;
        };
        self.request_side_handoff(focus.to_owned());
        true
    }

    pub(crate) fn side_chat_creation_state(&self) -> crate::sidebar_chooser::NewChatState {
        if self.thread_id.is_some() && self.turn_lifecycle.has_turn_history {
            crate::sidebar_chooser::NewChatState::Available
        } else {
            crate::sidebar_chooser::NewChatState::WaitingForMainMessage
        }
    }

    pub(crate) fn submit_user_message_as_plain_user_turn(
        &mut self,
        user_message: UserMessage,
    ) -> Option<AppCommand> {
        self.submit_user_message_with_shell_escape_policy(user_message, ShellEscapePolicy::Disallow)
    }

    pub(crate) fn set_side_conversation_active(&mut self, active: bool) {
        self.active_side_conversation = active;
        let placeholder = if active {
            self.side_placeholder_text.clone()
        } else {
            self.normal_placeholder_text.clone()
        };
        self.bottom_pane.set_placeholder_text(placeholder);
        self.bottom_pane.set_side_conversation_active(active);
        if self.blocks_direct_input && !active {
            self.bottom_pane.set_parent_owned_thread();
        }
    }

    pub(crate) fn side_conversation_active(&self) -> bool {
        self.active_side_conversation
    }

    pub(crate) fn set_side_conversation_context_label(&mut self, label: Option<String>) {
        self.bottom_pane.set_side_conversation_context_label(label);
    }
}
