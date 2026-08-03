use super::*;
use crate::app_server_session::StartupResumeOutcome;
use codex_app_server_protocol::ThreadHistoryMode;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
#[tokio::test]
async fn startup_resume_paints_and_queues_input_during_canonical_replay() -> Result<()> {
    let (mut app, mut app_event_rx, mut op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    app.chat_widget
        .set_queue_submissions_until_session_configured(/*queue*/ true);
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    let canonical_turns = (0..12)
        .map(|index| {
            test_message_turn(
                &format!("canonical-turn-{index}"),
                &format!("canonical prompt {index}"),
                &format!("canonical answer {index}"),
            )
        })
        .collect();
    app.handle_startup_thread_resumed(
        &mut app_server,
        thread_id,
        Ok(StartupResumeOutcome::Resumed(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: canonical_turns,
            blocks_direct_input: false,
        })),
    )
    .await?;
    assert!(
        !app.startup_resume.is_idle(),
        "canonical replay should return control before walking the transcript"
    );

    app.chat_widget
        .apply_external_edit("continue while loading".to_string());

    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "continue while loading"
    );
    insta::assert_snapshot!(
        "startup_resume_composer_visible_during_canonical_replay",
        render_chat_widget_for_snapshot(&mut app, /*width*/ 80)
    );
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["continue while loading".to_string()]
    );
    assert!(take_submitted_user_turn(&mut op_rx).is_none());

    drain_startup_resume_events(&mut app, &mut tui, &mut app_server, &mut app_event_rx).await?;

    match take_submitted_user_turn(&mut op_rx).expect("queued input after canonical attach") {
        Op::UserTurn { items, .. } => assert_eq!(
            items,
            vec![UserInput::Text {
                text: "continue while loading".to_string(),
                text_elements: Vec::new(),
            }]
        ),
        other => panic!("expected queued startup input submission, got {other:?}"),
    }
    app_server.shutdown().await?;
    Ok(())
}
#[tokio::test]
async fn startup_resume_routes_interrupt_before_canonical_attach() -> Result<()> {
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let started = app_server
        .start_thread(app.chat_widget.config_ref())
        .await?;
    let thread_id = started.session.thread_id;
    app.startup_resume = pending_startup_resume(thread_id);
    app.backtrack.primed = true;

    app.submit_active_thread_op(&mut app_server, AppCommand::interrupt())
        .await?;

    assert!(!app.backtrack.primed);
    assert!(app.thread_event_channels.contains_key(&thread_id));
    assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
    app_server.shutdown().await?;
    Ok(())
}

fn take_submitted_user_turn(op_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Op>) -> Option<Op> {
    while let Ok(op) = op_rx.try_recv() {
        if matches!(op, Op::UserTurn { .. }) {
            return Some(op);
        }
    }
    None
}

async fn drain_startup_resume_events(
    app: &mut App,
    tui: &mut tui::Tui,
    app_server: &mut AppServerSession,
    app_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    for _ in 0..10_000 {
        if app.startup_resume.is_idle() {
            return Ok(());
        }
        let event = app_event_rx.recv().await.expect("startup replay event");
        app.handle_event(tui, app_server, event).await?;
    }
    panic!("startup replay did not finish within the event safety limit")
}

fn render_chat_widget_for_snapshot(app: &mut App, width: u16) -> String {
    let mut rendered = String::new();
    app.with_chat_widget_frame(width, |height, chat_widget| {
        let area = Rect::new(/*x*/ 0, /*y*/ 0, width, height);
        let mut buffer = Buffer::empty(area);
        chat_widget.render(area, &mut buffer);
        rendered = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_string();
    });
    rendered
}

fn test_message_turn(turn_id: &str, prompt: &str, answer: &str) -> Turn {
    test_turn(
        turn_id,
        TurnStatus::Completed,
        vec![
            ThreadItem::UserMessage {
                id: format!("{turn_id}-user"),
                client_id: None,
                content: vec![UserInput::Text {
                    text: prompt.to_string(),
                    text_elements: Vec::new(),
                }],
            },
            ThreadItem::AgentMessage {
                id: format!("{turn_id}-agent"),
                text: answer.to_string(),
                phase: None,
                memory_citation: None,
            },
        ],
    )
}

fn pending_startup_resume(thread_id: ThreadId) -> startup_resume::StartupResumeState {
    startup_resume::StartupResumeState::pending(
        crate::resume_picker::SessionTarget {
            path: Some(test_path_buf("/tmp/project")),
            thread_id,
            history_mode: ThreadHistoryMode::Legacy,
        },
        /*prompt_for_paused_goal*/ false,
    )
}

fn next_history_text(app_event_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>) -> String {
    std::iter::from_fn(|| app_event_rx.try_recv().ok())
        .find_map(|event| match event {
            AppEvent::InsertHistoryCell(cell) => {
                Some(lines_to_single_string(&cell.display_lines(/*width*/ 120)))
            }
            _ => None,
        })
        .expect("history cell")
}

#[tokio::test]
async fn startup_resume_failure_preserves_input_and_starts_a_fresh_shell() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    app.chat_widget
        .set_queue_submissions_until_session_configured(/*queue*/ true);
    app.chat_widget
        .apply_external_edit("keep this draft".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    while app_event_rx.try_recv().is_ok() {}
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;

    app.handle_startup_thread_resumed(
        &mut app_server,
        thread_id,
        Err(format!(
            "session {thread_id} is archived. Run `codex unarchive {thread_id}` to restore it"
        )),
    )
    .await?;

    assert!(app.startup_resume.is_idle());
    assert!(app.pending_startup_thread_start);
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    let error = next_history_text(&mut app_event_rx);
    assert!(error.contains("codex unarchive"));
    assert!(error.contains("Starting a fresh session"));
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_startup_resume_discards_a_stale_activation() -> Result<()> {
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let started = app_server
        .start_thread(app.chat_widget.config_ref())
        .await?;
    let thread_id = started.session.thread_id;
    app.startup_resume = pending_startup_resume(thread_id);

    app.reset_thread_event_state();
    app.handle_startup_thread_resumed(
        &mut app_server,
        thread_id,
        Ok(StartupResumeOutcome::Resumed(started)),
    )
    .await?;

    assert!(app.startup_resume.is_idle());
    assert_eq!(app.primary_thread_id, None);
    assert!(!app.thread_event_channels.contains_key(&thread_id));
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn context_mutation_is_gated_while_startup_resume_is_pending() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    while app_event_rx.try_recv().is_ok() {}
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CodexOp(AppCommand::compact()),
    )
    .await?;

    assert_eq!(app.startup_resume.thread_id(), Some(thread_id));
    assert!(next_history_text(&mut app_event_rx).contains("still resuming"));
    app_server.shutdown().await?;
    Ok(())
}
