use super::*;
use pretty_assertions::assert_eq;

fn thread_settings_updated(thread_id: ThreadId, model: &str) -> ThreadSettingsUpdatedNotification {
    ThreadSettingsUpdatedNotification {
        thread_id: thread_id.to_string(),
        thread_settings: ThreadSettings {
            cwd: test_path_buf("/tmp/thread-attach").abs(),
            approval_policy: AskForApproval::OnRequest,
            approvals_reviewer: codex_app_server_protocol::ApprovalsReviewer::AutoReview,
            sandbox_policy: codex_app_server_protocol::SandboxPolicy::ReadOnly {
                network_access: false,
            },
            active_permission_profile: Some(
                codex_app_server_protocol::ActivePermissionProfile::read_only(),
            ),
            model: model.to_string(),
            model_provider: "openai".to_string(),
            service_tier: None,
            effort: None,
            summary: None,
            collaboration_mode: CollaborationMode {
                mode: ModeKind::Default,
                settings: Settings {
                    model: model.to_string(),
                    reasoning_effort: None,
                    developer_instructions: None,
                },
            },
            multi_agent_mode: Default::default(),
            personality: None,
        },
    }
}

#[tokio::test]
async fn pending_thread_settings_are_applied_after_session_installation() -> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let model = "pending-settings-model";

    app.enqueue_primary_thread_notification(ServerNotification::ThreadSettingsUpdated(
        thread_settings_updated(thread_id, model),
    ))
    .await?;
    app.enqueue_primary_thread_session(
        test_thread_session(thread_id, test_path_buf("/tmp/session")),
        Vec::new(),
    )
    .await?;

    assert_eq!(app.chat_widget.current_model(), model);
    let cached_session = app
        .thread_event_channels
        .get(&thread_id)
        .expect("primary thread channel")
        .store
        .lock()
        .await
        .session
        .clone()
        .expect("primary session");
    assert_eq!(cached_session.model, model);
    Ok(())
}

#[tokio::test]
async fn live_completion_is_drained_once_after_replay() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let turns: Arc<[Turn]> = vec![test_turn("turn-1", TurnStatus::InProgress, Vec::new())].into();
    let attach = app
        .begin_primary_thread_session_attach(
            test_thread_session(thread_id, test_path_buf("/tmp/session")),
            Arc::clone(&turns),
            crate::app::session_lifecycle::ThreadAttachPresentation::SessionLineage,
        )
        .await?;
    while app_event_rx.try_recv().is_ok() {}

    app.chat_widget
        .replay_thread_turns(turns, ReplayKind::ResumeInitialMessages);
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::TurnCompleted(TurnCompletedNotification {
            thread_id: thread_id.to_string(),
            turn: Turn {
                items: vec![ThreadItem::AgentMessage {
                    id: "agent-1".to_string(),
                    text: "live completion marker".to_string(),
                    phase: None,
                    memory_citation: None,
                }],
                completed_at: Some(1),
                duration_ms: Some(1),
                ..test_turn("turn-1", TurnStatus::Completed, Vec::new())
            },
        }),
    )
    .await?;

    app.finish_primary_thread_session_attach(attach).await?;

    let rendered = std::iter::from_fn(|| app_event_rx.try_recv().ok())
        .filter_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 120)))
            }
            _ => None,
        })
        .collect::<String>();
    assert_eq!(rendered.matches("live completion marker").count(), 1);
    assert!(
        app.active_thread_rx
            .as_mut()
            .expect("active thread receiver")
            .try_recv()
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_attach_restores_input_suppression_and_pending_events() -> Result<()> {
    let (mut app, _app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.enqueue_primary_thread_notification(ServerNotification::Warning(WarningNotification {
        thread_id: Some(thread_id.to_string()),
        message: "pending warning".to_string(),
    }))
    .await?;
    let attach = app
        .begin_primary_thread_session_attach(
            test_thread_session(thread_id, test_path_buf("/tmp/session")),
            Arc::default(),
            crate::app::session_lifecycle::ThreadAttachPresentation::SessionLineage,
        )
        .await?;

    app.cancel_primary_thread_session_attach(attach);

    assert_eq!(app.pending_primary_events.len(), 1);
    let restored = app.chat_widget.replace_input_submission_suppression(
        crate::chatwidget::InputSubmissionSuppression::FOR_THREAD_ATTACH,
    );
    assert_eq!(
        restored,
        crate::chatwidget::InputSubmissionSuppression::UNSUPPRESSED
    );
    Ok(())
}
