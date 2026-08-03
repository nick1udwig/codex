//! Bounded, side-effect-free projection of recent turns for startup paint.

use super::STARTUP_RESUME_PREVIEW_TURN_LIMIT;
use super::startup_request_id;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::UserInput;
use codex_protocol::ThreadId;

pub(super) const STARTUP_RESUME_PREVIEW_ITEM_LIMIT: usize = 50;
pub(super) const STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES: usize = 16 * 1024;
pub(super) const STARTUP_RESUME_PREVIEW_TOTAL_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StartupResumePreview {
    entries: Vec<StartupResumePreviewEntry>,
}

impl StartupResumePreview {
    pub(crate) fn new(entries: Vec<StartupResumePreviewEntry>) -> Self {
        Self { entries }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn entries(&self) -> &[StartupResumePreviewEntry] {
        &self.entries
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StartupResumePreviewEntry {
    User(String),
    Agent(String),
}

/// Load a server-authored, bounded summary of the newest turns.
pub(super) async fn recent_turns_preview(
    request_handle: AppServerRequestHandle,
    thread_id: ThreadId,
) -> StartupResumePreview {
    let response: Result<ThreadTurnsListResponse, _> = request_handle
        .request_typed(ClientRequest::ThreadTurnsList {
            request_id: startup_request_id("startup-resume-turns-list"),
            params: ThreadTurnsListParams {
                thread_id: thread_id.to_string(),
                cursor: None,
                limit: Some(STARTUP_RESUME_PREVIEW_TURN_LIMIT),
                sort_direction: Some(SortDirection::Desc),
                items_view: Some(TurnItemsView::Summary),
            },
        })
        .await;
    match response {
        Ok(mut response) => {
            response.data.reverse();
            bound_preview_turns(response.data)
        }
        Err(err) => {
            tracing::warn!(
                %thread_id,
                error = %err,
                "failed to load startup resume preview; continuing with canonical resume"
            );
            StartupResumePreview::new(Vec::new())
        }
    }
}

pub(super) fn bound_preview_turns(turns: Vec<Turn>) -> StartupResumePreview {
    let mut remaining_bytes = STARTUP_RESUME_PREVIEW_TOTAL_MAX_BYTES;
    let mut remaining_items = STARTUP_RESUME_PREVIEW_ITEM_LIMIT;
    // Keep this client-side turn cap even though both current server sources are requested with the
    // same limit. A remote or older server is not trusted to honor the requested bound.
    let mut entries_by_turn = Vec::new();
    for turn in turns
        .into_iter()
        .rev()
        .take(STARTUP_RESUME_PREVIEW_TURN_LIMIT as usize)
    {
        let mut entries = Vec::new();
        for item in turn.items.into_iter().rev() {
            if remaining_items == 0 || remaining_bytes == 0 {
                break;
            }
            let entry = match item {
                ThreadItem::UserMessage {
                    id: _,
                    client_id: _,
                    content,
                } => bounded_user_preview(content, &mut remaining_bytes)
                    .map(StartupResumePreviewEntry::User),
                ThreadItem::AgentMessage {
                    id: _,
                    text,
                    phase: _,
                    memory_citation: _,
                } => bounded_preview_text(text, &mut remaining_bytes)
                    .map(StartupResumePreviewEntry::Agent),
                ThreadItem::HookPrompt { .. }
                | ThreadItem::Plan { .. }
                | ThreadItem::Reasoning { .. }
                | ThreadItem::CommandExecution { .. }
                | ThreadItem::FileChange { .. }
                | ThreadItem::McpToolCall { .. }
                | ThreadItem::DynamicToolCall { .. }
                | ThreadItem::CollabAgentToolCall { .. }
                | ThreadItem::WebSearch { .. }
                | ThreadItem::ImageGeneration { .. }
                | ThreadItem::SubAgentActivity { .. }
                | ThreadItem::ImageView { .. }
                | ThreadItem::Sleep(_)
                | ThreadItem::EnteredReviewMode { .. }
                | ThreadItem::ExitedReviewMode { .. }
                | ThreadItem::ContextCompaction { .. } => None,
            };
            if let Some(entry) = entry {
                entries.push(entry);
                remaining_items -= 1;
            }
        }
        entries.reverse();
        if !entries.is_empty() {
            entries_by_turn.push(entries);
        }
    }
    entries_by_turn.reverse();
    let entries = entries_by_turn.into_iter().flatten().collect();
    StartupResumePreview::new(entries)
}

fn bounded_user_preview(content: Vec<UserInput>, remaining_bytes: &mut usize) -> Option<String> {
    let mut message_bytes = STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES.min(*remaining_bytes);
    let mut message = String::new();
    for input in content {
        match input {
            UserInput::Text {
                text,
                text_elements: _,
            } => {
                let limit = message_bytes.min(*remaining_bytes);
                let Some(text) = bounded_preview_text_with_limit(text, remaining_bytes, limit)
                else {
                    break;
                };
                message_bytes = message_bytes.saturating_sub(text.len());
                message.push_str(&text);
            }
            UserInput::Image { .. }
            | UserInput::LocalImage { .. }
            | UserInput::Audio { .. }
            | UserInput::LocalAudio { .. }
            | UserInput::Skill { .. }
            | UserInput::Mention { .. } => {}
        }
    }
    (!message.is_empty()).then_some(message)
}

fn bounded_preview_text(text: String, remaining_bytes: &mut usize) -> Option<String> {
    let limit = STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES.min(*remaining_bytes);
    bounded_preview_text_with_limit(text, remaining_bytes, limit)
}

pub(super) fn bounded_preview_text_with_limit(
    text: String,
    remaining_bytes: &mut usize,
    limit: usize,
) -> Option<String> {
    if limit == 0 {
        return None;
    }
    let text = if text.len() <= limit {
        text
    } else {
        let content_limit = limit.saturating_sub(3);
        let mut truncated = String::with_capacity(limit);
        for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text.as_str(), true) {
            if truncated.len().saturating_add(grapheme.len()) > content_limit {
                break;
            }
            truncated.push_str(grapheme);
        }
        truncated.push_str(&"..."[..limit.min(3)]);
        truncated
    };
    *remaining_bytes = remaining_bytes.saturating_sub(text.len());
    Some(text)
}
