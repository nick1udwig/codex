//! Event-driven startup resume from background request through canonical transcript swap.

mod background;

#[cfg(test)]
pub(super) use background::run_startup_thread_resume;
pub(super) use background::spawn_startup_thread_resume;

use super::session_lifecycle::ThreadAttachPresentation;
use super::thread_attach::PrimaryThreadSessionAttach;
use super::*;
use crate::app_server_session::StartupResumePreview;
use crate::app_server_session::StartupResumePreviewEntry;
use crate::history_cell::HistoryCell;
use crate::resume_picker::SessionTarget;
use std::sync::Arc;
use tokio::sync::watch;

pub(super) enum StartupResumeState {
    Idle,
    Active(Box<ActiveStartupResume>),
}

pub(super) struct ActiveStartupResume {
    target: SessionTarget,
    prompt_for_paused_goal: bool,
    cancellation_tx: watch::Sender<bool>,
    preview: ProvisionalPreview,
    phase: StartupResumePhase,
}

enum StartupResumePhase {
    Pending,
    Replaying {
        replay: ThreadReplay,
        attach: StartupResumeAttach,
    },
    ReadyToSwap(StartupResumeAttach),
}

#[derive(Default)]
struct ProvisionalPreview {
    cells: Vec<Arc<dyn HistoryCell>>,
    trailing_cells: Vec<Arc<dyn HistoryCell>>,
    painted: bool,
}

struct StartupResumeAttach {
    attach: PrimaryThreadSessionAttach,
    initial_user_message: Option<UserMessage>,
    history_hydration_warning: Option<String>,
}

impl StartupResumeState {
    pub(super) fn pending(target: SessionTarget, prompt_for_paused_goal: bool) -> Self {
        let (cancellation_tx, _cancellation_rx) = watch::channel(false);
        Self::Active(Box::new(ActiveStartupResume {
            target,
            prompt_for_paused_goal,
            cancellation_tx,
            preview: ProvisionalPreview::default(),
            phase: StartupResumePhase::Pending,
        }))
    }

    pub(super) fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::Idle => None,
            Self::Active(state) => Some(state.target.thread_id),
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn cancellation_receiver(&self) -> Option<watch::Receiver<bool>> {
        match self {
            Self::Idle => None,
            Self::Active(state) => Some(state.cancellation_tx.subscribe()),
        }
    }

    fn take_active(&mut self) -> Option<Box<ActiveStartupResume>> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => None,
            Self::Active(state) => Some(state),
        }
    }

    pub(super) fn buffer_trailing_cell(&mut self, cell: Arc<dyn HistoryCell>) -> bool {
        let Self::Active(state) = self else {
            return false;
        };
        if !matches!(state.phase, StartupResumePhase::Pending) {
            return false;
        }
        state.preview.trailing_cells.push(cell);
        true
    }
}

impl App {
    pub(super) fn displayed_transcript_cells(&self) -> Vec<Arc<dyn HistoryCell>> {
        match &self.startup_resume {
            StartupResumeState::Idle => self.transcript_cells.clone(),
            StartupResumeState::Active(state) => state
                .preview
                .cells
                .iter()
                .chain(&state.preview.trailing_cells)
                .cloned()
                .collect(),
        }
    }

    pub(super) fn handle_startup_resume_preview_loaded(
        &mut self,
        tui: &mut tui::Tui,
        thread_id: ThreadId,
        preview: StartupResumePreview,
    ) -> Result<()> {
        let should_paint = matches!(
            &self.startup_resume,
            StartupResumeState::Active(state)
                if state.target.thread_id == thread_id
                    && matches!(state.phase, StartupResumePhase::Pending)
                    && state.preview.cells.is_empty()
                    && !state.preview.painted
        );
        if !should_paint {
            return Ok(());
        }

        let cwd = self.chat_widget.config_ref().cwd.to_path_buf();
        let cells = preview
            .entries()
            .iter()
            .map(|entry| -> Arc<dyn HistoryCell> {
                match entry {
                    StartupResumePreviewEntry::User(message) => {
                        Arc::new(history_cell::new_user_prompt(
                            message.clone(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                        ))
                    }
                    StartupResumePreviewEntry::Agent(message) => Arc::new(
                        history_cell::AgentMarkdownCell::new_with_inline_visualizations(
                            message.clone(),
                            &cwd,
                            /*inline_visualization_context*/ None,
                        ),
                    ),
                }
            })
            .collect();
        if let StartupResumeState::Active(state) = &mut self.startup_resume {
            state.preview.cells = cells;
        }
        self.finish_startup_resume_preview(tui)
    }

    pub(super) fn finish_startup_resume_preview(&mut self, tui: &mut tui::Tui) -> Result<()> {
        let should_paint = matches!(
            &self.startup_resume,
            StartupResumeState::Active(state)
                if matches!(state.phase, StartupResumePhase::Pending)
                    && !state.preview.cells.is_empty()
        );
        if !should_paint {
            return Ok(());
        }

        let terminal_width = tui.terminal.size()?.width;
        let width = self.chat_widget.history_wrap_width(terminal_width);
        let visible_cells = self.displayed_transcript_cells();
        let lines = self
            .render_history_cells_for_reflow(&visible_cells, width)
            .lines;
        tui.queue_inline_history_replacement(
            lines,
            self.history_line_wrap_policy(),
            tui::InlineHistoryClearMode::PreserveScrollback,
        );
        if let StartupResumeState::Active(state) = &mut self.startup_resume
            && matches!(state.phase, StartupResumePhase::Pending)
        {
            state.preview.painted = true;
        }
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(super) async fn handle_startup_thread_resumed(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        result: Result<Box<AppServerStartedThread>, String>,
    ) -> Result<()> {
        let Some(active) = self.startup_resume.take_active() else {
            self.discard_stale_startup_resume(app_server, thread_id, result)
                .await;
            return Ok(());
        };
        let mut active = *active;
        if active.target.thread_id != thread_id
            || !matches!(active.phase, StartupResumePhase::Pending)
        {
            self.startup_resume = StartupResumeState::Active(Box::new(active));
            self.discard_stale_startup_resume(app_server, thread_id, result)
                .await;
            return Ok(());
        }

        let started = match result {
            Ok(started) if started.session.thread_id == thread_id => *started,
            Ok(started) => {
                let resumed_thread_id = started.session.thread_id;
                self.discard_resumed_thread(app_server, resumed_thread_id)
                    .await;
                let initial_user_message = self.chat_widget.take_initial_user_message();
                return self.fail_startup_resume(
                    tui,
                    active.target,
                    active.preview,
                    initial_user_message,
                    format!(
                        "app server resumed thread {resumed_thread_id} instead of requested thread \
                         {thread_id}"
                    ),
                );
            }
            Err(err) => {
                self.discard_resumed_thread(app_server, thread_id).await;
                let initial_user_message = self.chat_widget.take_initial_user_message();
                return self.fail_startup_resume(
                    tui,
                    active.target,
                    active.preview,
                    initial_user_message,
                    err,
                );
            }
        };

        let replacement_clear_mode = if active.preview.painted {
            tui::InlineHistoryClearMode::ClearScrollback
        } else {
            tui::InlineHistoryClearMode::PreserveScrollback
        };
        if started.blocks_direct_input {
            self.mark_primary_thread_parent_owned(thread_id);
        }
        let initial_user_message = self.chat_widget.take_initial_user_message();
        let history_hydration_warning = started.history_hydration_warning;
        let replay_turns: Arc<[Turn]> = started.turns.into();
        let attach = self
            .begin_primary_thread_session_attach(
                started.session,
                Arc::clone(&replay_turns),
                ThreadAttachPresentation::SessionLineage,
            )
            .await;
        self.chat_widget
            .set_queue_submissions(/*queue_submissions*/ true);
        self.begin_startup_history_replay_buffer(replacement_clear_mode);
        active.phase = StartupResumePhase::Replaying {
            replay: ThreadReplay::new(replay_turns),
            attach: StartupResumeAttach {
                attach,
                initial_user_message,
                history_hydration_warning,
            },
        };
        self.startup_resume = StartupResumeState::Active(Box::new(active));
        self.app_event_tx.send(AppEvent::AdvanceStartupResumeReplay);
        Ok(())
    }

    pub(super) fn advance_startup_resume_replay(&mut self) {
        let Some(active) = self.startup_resume.take_active() else {
            return;
        };
        let mut active = *active;
        let StartupResumePhase::Replaying { mut replay, attach } = active.phase else {
            self.startup_resume = StartupResumeState::Active(Box::new(active));
            return;
        };

        let complete = self
            .chat_widget
            .replay_thread_turns_step(&mut replay, ReplayKind::ResumeInitialMessages);
        if complete {
            active.phase = StartupResumePhase::ReadyToSwap(attach);
            self.app_event_tx.send(AppEvent::FinishStartupResumeReplay);
        } else {
            active.phase = StartupResumePhase::Replaying { replay, attach };
            self.app_event_tx.send(AppEvent::AdvanceStartupResumeReplay);
        }
        self.startup_resume = StartupResumeState::Active(Box::new(active));
    }

    pub(super) async fn finish_startup_resume_replay(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) -> Result<()> {
        let Some(active) = self.startup_resume.take_active() else {
            return Ok(());
        };
        let ActiveStartupResume {
            target,
            prompt_for_paused_goal,
            cancellation_tx,
            preview,
            phase,
        } = *active;
        let ready = match phase {
            StartupResumePhase::ReadyToSwap(ready) => ready,
            phase => {
                self.startup_resume = StartupResumeState::Active(Box::new(ActiveStartupResume {
                    target,
                    prompt_for_paused_goal,
                    cancellation_tx,
                    preview,
                    phase,
                }));
                return Ok(());
            }
        };

        self.chat_widget
            .set_initial_user_message(ready.initial_user_message);
        let attach_warning = self
            .finish_primary_thread_session_attach(ready.attach)
            .await
            .err()
            .map(|err| {
                format!(
                    "Resumed the session, but a buffered live event could not be applied: {err:#}"
                )
            });

        for warning in [ready.history_hydration_warning, attach_warning]
            .into_iter()
            .flatten()
        {
            self.insert_history_cell(tui, Box::new(history_cell::new_warning_event(warning)));
        }
        if !preview.trailing_cells.is_empty() {
            self.transcript_cells.extend(preview.trailing_cells);
        }

        self.chat_widget
            .set_queue_submissions(/*queue_submissions*/ false);
        self.finish_initial_history_replay_buffer(tui);
        self.chat_widget.maybe_send_next_queued_input();
        if prompt_for_paused_goal {
            self.maybe_prompt_resume_paused_goal_after_resume(app_server, target.thread_id)
                .await;
        }
        tui.frame_requester().schedule_frame();
        Ok(())
    }

    pub(super) fn cancel_startup_resume(&mut self) {
        let Some(active) = self.startup_resume.take_active() else {
            return;
        };
        let active = *active;
        active.cancellation_tx.send_replace(true);
        match active.phase {
            StartupResumePhase::Pending => {}
            StartupResumePhase::Replaying { attach, .. }
            | StartupResumePhase::ReadyToSwap(attach) => {
                self.cancel_primary_thread_session_attach(attach.attach);
                self.chat_widget
                    .set_initial_user_message(attach.initial_user_message);
            }
        }
        self.initial_history_replay_buffer = None;
        self.discard_startup_resume_preview(active.preview);
    }

    fn fail_startup_resume(
        &mut self,
        tui: &mut tui::Tui,
        target: SessionTarget,
        preview: ProvisionalPreview,
        initial_user_message: Option<UserMessage>,
        error: String,
    ) -> Result<()> {
        self.startup_resume = StartupResumeState::Idle;
        self.initial_history_replay_buffer = None;
        self.transcript_cells
            .extend(preview.trailing_cells.iter().cloned());
        self.discard_startup_resume_preview(preview);
        self.pending_primary_events.clear();
        self.pending_app_server_requests.clear();
        self.chat_widget
            .set_queue_submissions(/*queue_submissions*/ true);
        if let Some(initial_user_message) = initial_user_message {
            self.chat_widget
                .restore_user_message_to_composer(initial_user_message);
        }
        self.chat_widget.restore_pending_messages_to_composer();

        let detail = session_start_error("resume", &target, color_eyre::eyre::eyre!(error));
        self.insert_history_cell(
            tui,
            Box::new(history_cell::new_error_event(detail.to_string())),
        );
        self.chat_widget.request_redraw();
        Ok(())
    }

    fn discard_startup_resume_preview(&mut self, preview: ProvisionalPreview) {
        if preview.painted {
            self.pending_inline_history_replacement =
                Some(tui::InlineHistoryClearMode::ClearScrollback);
            self.chat_widget.request_redraw();
        }
    }

    async fn discard_stale_startup_resume(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        result: Result<Box<AppServerStartedThread>, String>,
    ) {
        let resumed_thread_id = result
            .map(|started| started.session.thread_id)
            .unwrap_or(thread_id);
        if self.primary_thread_id != Some(resumed_thread_id) {
            self.discard_resumed_thread(app_server, resumed_thread_id)
                .await;
        }
    }

    async fn discard_resumed_thread(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
    ) {
        if let Err(err) = app_server.thread_unsubscribe(thread_id).await {
            tracing::warn!(%thread_id, "failed to unsubscribe discarded startup resume: {err}");
        }
        self.discard_thread_local_state(thread_id).await;
    }
}
