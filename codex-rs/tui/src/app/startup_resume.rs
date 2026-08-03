//! Event-driven startup resume from background request through canonical transcript swap.

use super::session_lifecycle::ThreadAttachPresentation;
use super::thread_attach::PrimaryThreadSessionAttach;
use super::*;
use crate::app_server_session::BackgroundResumeRequest;
use crate::app_server_session::StartupResumeOutcome;
use crate::app_server_session::resume_thread_for_startup;
use crate::resume_picker::SessionTarget;

pub(super) enum StartupResumeState {
    Idle,
    Pending(PendingStartupResume),
    Replaying(ReplayingStartupResume),
    ReadyToSwap(StartupResumeAttach),
}

pub(super) struct PendingStartupResume {
    target: SessionTarget,
    prompt_for_paused_goal: bool,
}

pub(super) struct ReplayingStartupResume {
    replay: ThreadReplay,
    resume: StartupResumeAttach,
}

pub(super) struct StartupResumeAttach {
    target: SessionTarget,
    attach: PrimaryThreadSessionAttach,
    initial_user_message: Option<UserMessage>,
    prompt_for_paused_goal: bool,
}

impl StartupResumeState {
    pub(super) fn pending(target: SessionTarget, prompt_for_paused_goal: bool) -> Self {
        Self::Pending(PendingStartupResume {
            target,
            prompt_for_paused_goal,
        })
    }

    pub(super) fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::Idle => None,
            Self::Pending(state) => Some(state.target.thread_id),
            Self::Replaying(state) => Some(state.resume.target.thread_id),
            Self::ReadyToSwap(state) => Some(state.target.thread_id),
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn blocks(&self, op: &AppCommand) -> bool {
        !self.is_idle() && !matches!(op, AppCommand::Interrupt)
    }
}

pub(super) fn spawn_startup_thread_resume(
    request: BackgroundResumeRequest,
    app_event_tx: AppEventSender,
) {
    let thread_id = request.thread_id();
    tokio::spawn(async move {
        let result = resume_thread_for_startup(request)
            .await
            .map_err(|err| format!("{err:#}"));
        app_event_tx.send(AppEvent::StartupThreadResumed { thread_id, result });
    });
}

impl App {
    pub(super) async fn handle_startup_thread_resumed(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        result: Result<StartupResumeOutcome, String>,
    ) -> Result<()> {
        let state = std::mem::replace(&mut self.startup_resume, StartupResumeState::Idle);
        let StartupResumeState::Pending(pending) = state else {
            self.startup_resume = state;
            self.discard_stale_startup_resume(app_server, thread_id, result)
                .await;
            return Ok(());
        };
        if pending.target.thread_id != thread_id {
            self.startup_resume = StartupResumeState::Pending(pending);
            self.discard_stale_startup_resume(app_server, thread_id, result)
                .await;
            return Ok(());
        }

        let started = match result {
            Ok(StartupResumeOutcome::Resumed(started))
                if started.session.thread_id == thread_id =>
            {
                started
            }
            result => {
                let (discard_thread_id, err) = match result {
                    Ok(StartupResumeOutcome::Resumed(started)) => (
                        started.session.thread_id,
                        format!(
                            "app server resumed thread {} instead of requested thread {thread_id}",
                            started.session.thread_id
                        ),
                    ),
                    Ok(StartupResumeOutcome::FastResumeUnsupported { thread_id }) => (
                        thread_id,
                        format!("fast resume is unsupported for thread {thread_id}"),
                    ),
                    Err(err) => (thread_id, err),
                };
                self.discard_resumed_thread(app_server, discard_thread_id)
                    .await;
                let initial_user_message = self.chat_widget.take_initial_user_message();
                self.recover_from_startup_resume_failure(
                    app_server,
                    pending,
                    initial_user_message,
                    err,
                )
                .await;
                return Ok(());
            }
        };

        if started.blocks_direct_input {
            self.mark_primary_thread_parent_owned(thread_id);
        }
        let initial_user_message = self.chat_widget.take_initial_user_message();
        let replay_turns: Arc<[Turn]> = started.turns.into();
        let attach = {
            let _redraw_suppression = self.chat_widget.suppress_redraws();
            self.begin_primary_thread_session_attach(
                started.session,
                Arc::clone(&replay_turns),
                ThreadAttachPresentation::SessionLineage,
            )
            .await
        };
        let attach = match attach {
            Ok(attach) => attach,
            Err(err) => {
                self.recover_from_startup_resume_failure(
                    app_server,
                    pending,
                    initial_user_message,
                    format!("{err:#}"),
                )
                .await;
                return Ok(());
            }
        };
        self.begin_startup_history_replay_buffer();
        self.startup_resume = StartupResumeState::Replaying(ReplayingStartupResume {
            replay: ThreadReplay::new(replay_turns),
            resume: StartupResumeAttach {
                target: pending.target,
                attach,
                initial_user_message,
                prompt_for_paused_goal: pending.prompt_for_paused_goal,
            },
        });
        self.app_event_tx.send(AppEvent::AdvanceStartupResumeReplay);
        Ok(())
    }

    pub(super) fn advance_startup_resume_replay(&mut self) {
        let state = std::mem::replace(&mut self.startup_resume, StartupResumeState::Idle);
        let StartupResumeState::Replaying(mut replaying) = state else {
            self.startup_resume = state;
            return;
        };

        let complete = self
            .chat_widget
            .replay_thread_turns_step(&mut replaying.replay, ReplayKind::ResumeInitialMessages);
        if complete {
            self.startup_resume = StartupResumeState::ReadyToSwap(replaying.resume);
            self.app_event_tx.send(AppEvent::FinishStartupResumeReplay);
        } else {
            self.startup_resume = StartupResumeState::Replaying(replaying);
            self.app_event_tx.send(AppEvent::AdvanceStartupResumeReplay);
        }
    }

    pub(super) async fn finish_startup_resume_replay(
        &mut self,
        tui: &mut tui::Tui,
        app_server: &mut AppServerSession,
    ) {
        let state = std::mem::replace(&mut self.startup_resume, StartupResumeState::Idle);
        let StartupResumeState::ReadyToSwap(ready) = state else {
            self.startup_resume = state;
            return;
        };

        let StartupResumeAttach {
            target,
            attach,
            initial_user_message,
            prompt_for_paused_goal,
        } = ready;
        self.chat_widget
            .set_initial_user_message(initial_user_message);
        if let Err(err) = self.finish_primary_thread_session_attach(attach).await {
            self.reset_transcript_state_after_clear();
            let initial_user_message = self.chat_widget.take_initial_user_message();
            self.recover_from_startup_resume_failure(
                app_server,
                PendingStartupResume {
                    target,
                    prompt_for_paused_goal,
                },
                initial_user_message,
                format!("{err:#}"),
            )
            .await;
            return;
        }

        self.finish_initial_history_replay_buffer(tui);
        self.chat_widget.maybe_send_next_queued_input();
        if prompt_for_paused_goal {
            self.maybe_prompt_resume_paused_goal_after_resume(app_server, target.thread_id)
                .await;
        }
        tui.frame_requester().schedule_frame();
    }

    pub(super) fn cancel_startup_resume(&mut self) {
        let state = std::mem::replace(&mut self.startup_resume, StartupResumeState::Idle);
        let resume = match state {
            StartupResumeState::Replaying(state) => Some(state.resume),
            StartupResumeState::ReadyToSwap(state) => Some(state),
            StartupResumeState::Idle | StartupResumeState::Pending(_) => None,
        };
        if let Some(resume) = resume {
            self.cancel_primary_thread_session_attach(resume.attach);
            self.chat_widget
                .set_initial_user_message(resume.initial_user_message);
        }
        self.initial_history_replay_buffer = None;
        self.pending_inline_history_replacement = false;
    }

    async fn recover_from_startup_resume_failure(
        &mut self,
        app_server: &AppServerSession,
        pending: PendingStartupResume,
        initial_user_message: Option<UserMessage>,
        error: String,
    ) {
        self.startup_resume = StartupResumeState::Idle;
        self.initial_history_replay_buffer = None;
        self.pending_inline_history_replacement = false;
        self.pending_primary_events.clear();
        self.pending_app_server_requests.clear();
        self.chat_widget
            .set_queue_submissions_until_session_configured(/*queue*/ true);
        if let Some(initial_user_message) = initial_user_message {
            self.chat_widget
                .restore_user_message_to_composer(initial_user_message);
        }
        self.chat_widget.restore_pending_messages_to_composer();

        let detail = session_start_error("resume", &pending.target, color_eyre::eyre::eyre!(error));
        self.chat_widget.add_error_message(format!(
            "{detail}. Starting a fresh session; your pending input remains in the composer."
        ));
        self.pending_startup_thread_start = true;
        spawn_startup_thread_start(app_server, self.config.clone(), self.app_event_tx.clone());
        self.chat_widget.request_redraw();
    }

    async fn discard_stale_startup_resume(
        &mut self,
        app_server: &mut AppServerSession,
        thread_id: ThreadId,
        result: Result<StartupResumeOutcome, String>,
    ) {
        let resumed_thread_id = match result {
            Ok(StartupResumeOutcome::Resumed(started)) => started.session.thread_id,
            Ok(StartupResumeOutcome::FastResumeUnsupported { thread_id }) => thread_id,
            Err(_) => thread_id,
        };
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
