//! Staged primary-thread attachment around transcript replay.

use super::session_lifecycle::ThreadAttachPresentation;
use super::*;
use crate::chatwidget::InputSubmissionSuppression;

/// Owns the state that must be committed or restored around a primary-thread replay.
#[must_use = "primary thread attachment must be finished or cancelled"]
pub(super) struct PrimaryThreadSessionAttach {
    thread_id: ThreadId,
    presentation: ThreadAttachPresentation,
    previous_input_suppression: InputSubmissionSuppression,
    pre_attach_events: VecDeque<ThreadBufferedEvent>,
}

impl App {
    pub(super) async fn enqueue_primary_thread_session(
        &mut self,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Result<()> {
        self.enqueue_primary_thread_session_with_presentation(
            session,
            turns,
            ThreadAttachPresentation::SessionLineage,
        )
        .await
    }

    pub(super) async fn enqueue_primary_thread_session_with_presentation(
        &mut self,
        session: ThreadSessionState,
        turns: Vec<Turn>,
        presentation: ThreadAttachPresentation,
    ) -> Result<()> {
        let replay_turns: Arc<[Turn]> = turns.into();
        let attach = self
            .begin_primary_thread_session_attach(session, Arc::clone(&replay_turns), presentation)
            .await;
        let should_buffer_initial_replay = !replay_turns.is_empty();
        if should_buffer_initial_replay {
            self.app_event_tx
                .send(AppEvent::BeginInitialHistoryReplayBuffer);
        }
        self.chat_widget
            .replay_thread_turns(replay_turns, ReplayKind::ResumeInitialMessages);
        if should_buffer_initial_replay {
            self.app_event_tx
                .send(AppEvent::EndInitialHistoryReplayBuffer);
        }
        self.finish_primary_thread_session_attach(attach).await
    }

    /// Bind `session` to the primary thread without replaying its history.
    ///
    /// Callers must replay `turns` and then call [`Self::finish_primary_thread_session_attach`];
    /// splitting the attach lets a caller spread a long replay across frames.
    pub(super) async fn begin_primary_thread_session_attach(
        &mut self,
        session: ThreadSessionState,
        turns: Arc<[Turn]>,
        presentation: ThreadAttachPresentation,
    ) -> PrimaryThreadSessionAttach {
        let thread_id = session.thread_id;
        self.primary_thread_id = Some(thread_id);
        self.primary_session_configured = Some(session.clone());
        self.upsert_agent_picker_thread(
            thread_id, /*agent_nickname*/ None, /*agent_role*/ None,
            /*is_closed*/ false,
        );
        let channel = self.ensure_thread_channel(thread_id);
        {
            let mut store = channel.store.lock().await;
            store.set_session(session.clone(), turns);
        }
        self.activate_thread_channel(thread_id).await;
        let previous_input_suppression = self
            .chat_widget
            .replace_input_submission_suppression(InputSubmissionSuppression::FOR_THREAD_ATTACH);
        {
            let _redraw_suppression = self.chat_widget.suppress_redraws();
            match presentation {
                ThreadAttachPresentation::SessionLineage => {
                    self.chat_widget.handle_thread_session(session);
                }
                ThreadAttachPresentation::PromptEdit => {
                    self.chat_widget.handle_prompt_edit_thread_session(session);
                }
            }
        }
        PrimaryThreadSessionAttach {
            thread_id,
            presentation,
            previous_input_suppression,
            pre_attach_events: std::mem::take(&mut self.pending_primary_events),
        }
    }

    pub(super) async fn finish_primary_thread_session_attach(
        &mut self,
        attach: PrimaryThreadSessionAttach,
    ) -> Result<()> {
        if matches!(attach.presentation, ThreadAttachPresentation::PromptEdit) {
            self.chat_widget.emit_prompt_edit_thread_event();
        }

        // Store the pre-attach FIFO without appending it behind live events that arrived during
        // replay. Apply this prefix first, then drain the receiver that captured events during it.
        self.set_thread_active(attach.thread_id, /*active*/ false)
            .await;
        let mut store_result = Ok(());
        for pending_event in attach.pre_attach_events.iter().cloned() {
            let result = match pending_event {
                ThreadBufferedEvent::Notification(notification) => {
                    self.enqueue_thread_notification(attach.thread_id, *notification)
                        .await
                }
                ThreadBufferedEvent::Request(request) => {
                    self.enqueue_thread_request(attach.thread_id, *request)
                        .await
                }
                ThreadBufferedEvent::HistoryEntryResponse(event) => {
                    self.enqueue_thread_history_entry_response(attach.thread_id, event)
                        .await
                }
                ThreadBufferedEvent::FeedbackSubmission(event) => {
                    self.enqueue_thread_feedback_event(attach.thread_id, event)
                        .await;
                    Ok(())
                }
            };
            if let Err(err) = result {
                tracing::warn!(
                    thread_id = %attach.thread_id,
                    error = %err,
                    "failed to apply a buffered event during thread attach"
                );
                if store_result.is_ok() {
                    store_result = Err(err);
                }
            }
        }
        self.set_thread_active(attach.thread_id, /*active*/ true)
            .await;
        for pending_event in attach.pre_attach_events {
            self.handle_thread_event_now(pending_event);
        }
        let drain_result = self.drain_active_thread_events().await;
        self.chat_widget
            .replace_input_submission_suppression(attach.previous_input_suppression);
        self.chat_widget.submit_initial_user_message_if_pending();
        store_result.and(drain_result)
    }

    pub(super) fn cancel_primary_thread_session_attach(
        &mut self,
        mut attach: PrimaryThreadSessionAttach,
    ) {
        attach
            .pre_attach_events
            .append(&mut self.pending_primary_events);
        self.pending_primary_events = attach.pre_attach_events;
        self.chat_widget
            .replace_input_submission_suppression(attach.previous_input_suppression);
    }
}
