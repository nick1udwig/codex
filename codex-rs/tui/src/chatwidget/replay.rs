//! Thread replay rendering for `ChatWidget`.
//!
//! This module rehydrates turns and items into transcript state while avoiding
//! live-only side effects.

use super::*;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

/// Amount of event-loop time one resumable replay slice may consume.
const THREAD_REPLAY_SLICE_BUDGET: Duration = Duration::from_millis(3);

/// Resumable cursor over the turns of a thread replay.
///
/// Replaying a long thread can render thousands of history cells, so callers that must stay
/// responsive drive this cursor one bounded step at a time instead of replaying in one pass.
pub(crate) struct ThreadReplay {
    turns: Arc<[Turn]>,
    turn_index: usize,
    item_index: usize,
    turn_started: bool,
}

impl ThreadReplay {
    pub(crate) fn new(turns: Arc<[Turn]>) -> Self {
        Self {
            turns,
            turn_index: 0,
            item_index: 0,
            turn_started: false,
        }
    }

    fn is_complete(&self) -> bool {
        self.turn_index == self.turns.len()
    }

    fn current_turn_is_hidden_nested_review(&self) -> bool {
        let Some(previous_index) = self.turn_index.checked_sub(1) else {
            return false;
        };
        crate::app_backtrack::is_hidden_nested_review_turn(
            &self.turns[previous_index],
            &self.turns[self.turn_index],
        )
    }
}

impl ChatWidget {
    /// Replay a subset of initial events into the UI to seed the transcript when
    /// resuming an existing session. This approximates the live event flow and
    /// is intentionally conservative: only safe-to-replay items are rendered to
    /// avoid triggering side effects. Event ids are passed as `None` to
    /// distinguish replayed events from live ones.
    pub(crate) fn replay_thread_turns(
        &mut self,
        turns: impl Into<Arc<[Turn]>>,
        replay_kind: ReplayKind,
    ) {
        let mut replay = ThreadReplay::new(turns.into());
        let _ = self.replay_thread_turns_step_until(&mut replay, replay_kind, |_| false);
    }

    /// Apply a bounded slice of `replay` and report whether the replay is now complete.
    ///
    /// A single item stays atomic, but large turns and threads are split across calls so callers
    /// can service input and draw events while history is still being applied.
    pub(crate) fn replay_thread_turns_step(
        &mut self,
        replay: &mut ThreadReplay,
        replay_kind: ReplayKind,
    ) -> bool {
        let deadline = Instant::now() + THREAD_REPLAY_SLICE_BUDGET;
        self.replay_thread_turns_step_until(replay, replay_kind, |_items_replayed| {
            Instant::now() >= deadline
        })
    }

    /// Replay until `should_yield` requests control back.
    ///
    /// The callback receives the number of items visited in this slice. Tests use that count for
    /// deterministic slicing, while production uses the wall-clock deadline above. Turn boundary
    /// transitions are folded into advancing the cursor and do not increment the item count.
    pub(crate) fn replay_thread_turns_step_until(
        &mut self,
        replay: &mut ThreadReplay,
        replay_kind: ReplayKind,
        should_yield: impl FnMut(usize) -> bool,
    ) -> bool {
        let _redraw_suppression = self.suppress_redraws();
        self.replay_thread_turns_step_until_inner(replay, replay_kind, should_yield)
    }

    fn replay_thread_turns_step_until_inner(
        &mut self,
        replay: &mut ThreadReplay,
        replay_kind: ReplayKind,
        mut should_yield: impl FnMut(usize) -> bool,
    ) -> bool {
        let mut items_replayed = 0;
        loop {
            if replay.is_complete() {
                return true;
            }
            if should_yield(items_replayed) {
                return false;
            }

            let hidden_nested_review_turn = replay.current_turn_is_hidden_nested_review();
            if !replay.turn_started {
                self.start_turn_replay(&replay.turns[replay.turn_index]);
                replay.turn_started = true;
                continue;
            }
            let turn = &replay.turns[replay.turn_index];
            let Some(item) = turn.items.get(replay.item_index).cloned() else {
                self.finish_turn_replay(turn, hidden_nested_review_turn, replay_kind);
                replay.turn_index += 1;
                replay.item_index = 0;
                replay.turn_started = false;
                continue;
            };
            let turn_id = turn.id.clone();
            replay.item_index += 1;
            items_replayed += 1;
            if hidden_nested_review_turn && matches!(item, ThreadItem::UserMessage { .. }) {
                continue;
            }
            self.replay_thread_item(item, turn_id, replay_kind);
        }
    }

    fn start_turn_replay(&mut self, turn: &Turn) {
        if matches!(turn.status, TurnStatus::InProgress) {
            self.turn_lifecycle.last_turn_id = Some(turn.id.clone());
            self.last_non_retry_error = None;
            self.on_task_started();
        }
    }

    fn finish_turn_replay(
        &mut self,
        turn: &Turn,
        hidden_nested_review_turn: bool,
        replay_kind: ReplayKind,
    ) {
        let status = if hidden_nested_review_turn {
            TurnStatus::Completed
        } else {
            turn.status.clone()
        };
        if matches!(
            status,
            TurnStatus::Completed | TurnStatus::Interrupted | TurnStatus::Failed
        ) {
            self.handle_turn_completed_notification(
                TurnCompletedNotification {
                    thread_id: self.thread_id.map(|id| id.to_string()).unwrap_or_default(),
                    turn: Turn {
                        id: turn.id.clone(),
                        items: Vec::new(),
                        items_view: codex_app_server_protocol::TurnItemsView::NotLoaded,
                        status,
                        error: turn.error.clone(),
                        started_at: turn.started_at,
                        completed_at: turn.completed_at,
                        duration_ms: turn.duration_ms,
                    },
                },
                Some(replay_kind),
            );
        }
    }

    pub(crate) fn replay_thread_item(
        &mut self,
        item: ThreadItem,
        turn_id: String,
        replay_kind: ReplayKind,
    ) {
        self.handle_thread_item(item, turn_id, ThreadItemRenderSource::Replay(replay_kind));
    }

    pub(super) fn handle_thread_item(
        &mut self,
        item: ThreadItem,
        turn_id: String,
        render_source: ThreadItemRenderSource,
    ) {
        let from_replay = render_source.is_replay();
        let replay_kind = render_source.replay_kind();
        match item {
            ThreadItem::UserMessage { content, .. } => {
                self.on_committed_user_message(&content, from_replay);
            }
            ThreadItem::AgentMessage {
                id,
                text,
                phase,
                memory_citation,
            } => {
                self.on_agent_message_item_completed(
                    AgentMessageItem {
                        id,
                        content: vec![AgentMessageContent::Text { text }],
                        phase,
                        memory_citation: memory_citation.map(|citation| {
                            codex_protocol::memory_citation::MemoryCitation {
                                entries: citation
                                    .entries
                                    .into_iter()
                                    .map(|entry| {
                                        codex_protocol::memory_citation::MemoryCitationEntry {
                                            path: entry.path,
                                            line_start: entry.line_start,
                                            line_end: entry.line_end,
                                            note: entry.note,
                                        }
                                    })
                                    .collect(),
                                rollout_ids: citation.thread_ids,
                            }
                        }),
                    },
                    &turn_id,
                    from_replay,
                );
            }
            ThreadItem::Plan { text, .. } => self.on_plan_item_completed(text),
            ThreadItem::Reasoning {
                summary, content, ..
            } => {
                if from_replay {
                    let reasoning_parts = summary.into_iter().chain(
                        self.config
                            .show_raw_agent_reasoning
                            .then_some(content)
                            .into_iter()
                            .flatten(),
                    );
                    for (index, delta) in reasoning_parts.enumerate() {
                        if index > 0 {
                            self.on_reasoning_section_break();
                        }
                        self.on_agent_reasoning_delta(delta);
                    }
                }
                self.on_agent_reasoning_final();
            }
            item @ ThreadItem::CommandExecution {
                status: codex_app_server_protocol::CommandExecutionStatus::InProgress,
                ..
            } => self.on_command_execution_started(item),
            item @ ThreadItem::CommandExecution { .. } => self.on_command_execution_completed(item),
            ThreadItem::FileChange {
                status: codex_app_server_protocol::PatchApplyStatus::InProgress,
                ..
            } => {}
            item @ ThreadItem::FileChange { .. } => self.on_file_change_completed(item),
            item @ ThreadItem::McpToolCall {
                status: codex_app_server_protocol::McpToolCallStatus::InProgress,
                ..
            } => self.on_mcp_tool_call_started(item),
            item @ ThreadItem::McpToolCall { .. } => self.on_mcp_tool_call_completed(item),
            ThreadItem::WebSearch(item) => {
                self.on_web_search_begin(item.id.clone());
                self.on_web_search_end(
                    item.id,
                    item.query,
                    item.action
                        .unwrap_or(codex_app_server_protocol::WebSearchAction::Other),
                );
            }
            ThreadItem::ImageView { id: _, path } => {
                self.on_view_image_tool_call(path);
            }
            ThreadItem::ImageGeneration(item) => {
                self.on_image_generation_end(
                    item.id,
                    item.status,
                    item.revised_prompt,
                    item.saved_path,
                );
            }
            ThreadItem::EnteredReviewMode { review, .. } => {
                if from_replay {
                    self.enter_review_mode_with_hint(review, /*from_replay*/ true);
                }
            }
            ThreadItem::ExitedReviewMode { .. } => {
                self.exit_review_mode_after_item();
            }
            ThreadItem::ContextCompaction { .. } => {
                self.add_info_message("Context compacted".to_string(), /*hint*/ None);
            }
            ThreadItem::HookPrompt { .. } => {}
            ThreadItem::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            } => self.on_collab_agent_tool_call(ThreadItem::CollabAgentToolCall {
                id,
                tool,
                status,
                sender_thread_id,
                receiver_thread_ids,
                prompt,
                model,
                reasoning_effort,
                agents_states,
            }),
            item @ ThreadItem::SubAgentActivity { .. } => self.on_sub_agent_activity(item),
            ThreadItem::DynamicToolCall { .. } => {}
            ThreadItem::Sleep(_) => {}
        }

        if matches!(replay_kind, Some(ReplayKind::ThreadSnapshot)) && turn_id.is_empty() {
            self.request_redraw();
        }
    }
}
