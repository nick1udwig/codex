use super::*;
use crate::app_server_session::StartupResumePreview;
use crate::app_server_session::StartupResumePreviewEntry;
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
        .set_queue_submissions(/*queue_submissions*/ true);
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.handle_startup_resume_preview_loaded(
        &mut tui,
        thread_id,
        test_preview("preview prompt", "preview answer"),
    )?;
    assert!(app.transcript_cells.iter().all(|cell| {
        !lines_to_single_string(&cell.display_lines(/*width*/ 80)).contains("preview answer")
    }));
    app.insert_history_cell(
        &mut tui,
        Box::new(crate::history_cell::new_info_event(
            "notice while resume is pending".to_string(),
            /*hint*/ None,
        )),
    );
    assert!(app.transcript_cells.iter().all(|cell| {
        !lines_to_single_string(&cell.display_lines(/*width*/ 80))
            .contains("notice while resume is pending")
    }));

    app.chat_widget
        .apply_external_edit("continue while loading".to_string());
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        crate::tui::TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .await?;
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        interrupted_turn_completed(&thread_id, "live-interrupted-turn"),
    )));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["continue while loading".to_string()]
    );
    assert!(app.chat_widget.composer_text_with_pending().is_empty());
    assert!(take_submitted_user_turn(&mut op_rx).is_none());
    insta::assert_snapshot!(
        "startup_resume_queued_input_during_preview",
        render_chat_widget_for_snapshot(&mut app, /*width*/ 80)
    );

    let canonical_turns = (0..12)
        .map(|index| {
            let mut turn = test_message_turn(
                &format!("canonical-turn-{index}"),
                &format!("canonical prompt {index}"),
                &format!("canonical answer {index}"),
            );
            if index == 6 {
                turn.status = TurnStatus::Interrupted;
            }
            turn
        })
        .collect();
    app.handle_startup_thread_resumed(
        &mut tui,
        &mut app_server,
        thread_id,
        Ok(Box::new(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: canonical_turns,
            blocks_direct_input: false,
            history_hydration_warning: Some("older history unavailable".to_string()),
        })),
    )
    .await?;
    assert!(
        !app.startup_resume.is_idle(),
        "canonical replay should return control before walking the transcript"
    );
    app.enqueue_thread_notification(
        thread_id,
        interrupted_turn_completed(&thread_id, "buffered-live-interrupted-turn"),
    )
    .await?;
    app.chat_widget
        .apply_external_edit("queue during canonical replay".to_string());
    app.handle_tui_event(
        &mut tui,
        &mut app_server,
        crate::tui::TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    )
    .await?;
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec![
            "continue while loading".to_string(),
            "queue during canonical replay".to_string(),
        ]
    );
    assert!(app.chat_widget.composer_text_with_pending().is_empty());

    insta::assert_snapshot!(
        "startup_resume_composer_visible_during_canonical_replay",
        render_chat_widget_for_snapshot(&mut app, /*width*/ 80)
    );
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec![
            "continue while loading".to_string(),
            "queue during canonical replay".to_string(),
        ]
    );
    assert!(take_submitted_user_turn(&mut op_rx).is_none());

    drain_startup_resume_events(&mut app, &mut tui, &mut app_server, &mut app_event_rx).await?;

    let canonical_transcript = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 80))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(canonical_transcript.contains("canonical answer 11"));
    assert!(canonical_transcript.contains("older history unavailable"));
    assert!(!canonical_transcript.contains("preview answer"));
    assert!(
        canonical_transcript
            .find("canonical answer 11")
            .expect("canonical answer")
            < canonical_transcript
                .find("notice while resume is pending")
                .expect("pending notice"),
        "cells painted below the preview must remain below canonical history after the swap"
    );
    assert!(app.pending_inline_history_replacement.is_some());
    assert!(app.chat_widget.composer_text_with_pending().is_empty());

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
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["queue during canonical replay".to_string()]
    );
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        interrupted_turn_completed(&thread_id, "late-before-turn-start"),
    )));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["queue during canonical replay".to_string()]
    );
    assert!(app.chat_widget.composer_text_with_pending().is_empty());
    assert!(take_submitted_user_turn(&mut op_rx).is_none());

    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        ServerNotification::TurnStarted(TurnStartedNotification {
            thread_id: thread_id.to_string(),
            turn: test_turn("queued-live-turn", TurnStatus::InProgress, Vec::new()),
        }),
    )));
    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        interrupted_turn_completed(&thread_id, "late-after-turn-start"),
    )));
    assert_eq!(
        app.chat_widget.queued_user_message_texts(),
        vec!["queue during canonical replay".to_string()]
    );
    assert!(app.chat_widget.composer_text_with_pending().is_empty());
    assert!(take_submitted_user_turn(&mut op_rx).is_none());

    app.handle_thread_event_now(ThreadBufferedEvent::Notification(Box::new(
        interrupted_turn_completed(&thread_id, "queued-live-turn"),
    )));
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "queue during canonical replay"
    );
    assert!(take_submitted_user_turn(&mut op_rx).is_none());
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn startup_resume_blocks_interrupt_before_canonical_attach() -> Result<()> {
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    app.backtrack.primed = true;
    while app_event_rx.try_recv().is_ok() {}
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::CodexOp(AppCommand::interrupt()),
    )
    .await?;

    assert!(app.backtrack.primed);
    assert!(!app.thread_event_channels.contains_key(&thread_id));
    assert_eq!(app.current_displayed_thread_id(), Some(thread_id));
    assert!(next_history_text(&mut app_event_rx).contains("still resuming"));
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

fn interrupted_turn_completed(thread_id: &ThreadId, turn_id: &str) -> ServerNotification {
    ServerNotification::TurnCompleted(TurnCompletedNotification {
        thread_id: thread_id.to_string(),
        turn: test_turn(turn_id, TurnStatus::Interrupted, Vec::new()),
    })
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

fn test_preview(prompt: &str, answer: &str) -> StartupResumePreview {
    StartupResumePreview::new(vec![
        StartupResumePreviewEntry::User(prompt.to_string()),
        StartupResumePreviewEntry::Agent(answer.to_string()),
    ])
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

#[tokio::test]
async fn canonical_resume_is_not_delayed_by_a_slow_or_failed_preview() {
    let (app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    tokio::time::timeout(
        std::time::Duration::from_millis(50),
        startup_resume::run_startup_thread_resume(
            thread_id,
            std::future::ready(Err("canonical result".to_string())),
            std::future::pending::<StartupResumePreview>(),
            app.app_event_tx.clone(),
        ),
    )
    .await
    .expect("slow preview must not delay canonical completion");
    assert!(matches!(
        app_event_rx.recv().await,
        Some(AppEvent::StartupThreadResumed { result: Err(_), .. })
    ));

    startup_resume::run_startup_thread_resume(
        thread_id,
        std::future::ready(Err("canonical after failed preview".to_string())),
        std::future::ready(StartupResumePreview::new(Vec::new())),
        app.app_event_tx.clone(),
    )
    .await;
    assert!(matches!(
        app_event_rx.recv().await,
        Some(AppEvent::StartupThreadResumed { result: Err(_), .. })
    ));
}

#[tokio::test]
async fn preview_event_precedes_completion() {
    let (app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let task = tokio::spawn(startup_resume::run_startup_thread_resume(
        thread_id,
        std::future::ready(Err("canonical result".to_string())),
        std::future::ready(test_preview("prompt", "answer")),
        app.app_event_tx.clone(),
    ));

    task.await.expect("resume coordinator");
    assert!(matches!(
        app_event_rx.recv().await,
        Some(AppEvent::StartupResumePreviewLoaded { .. })
    ));
    assert!(matches!(
        app_event_rx.recv().await,
        Some(AppEvent::StartupThreadResumed { result: Err(_), .. })
    ));
}

#[tokio::test]
async fn preview_paints_without_waiting_for_legacy_resume() {
    let (app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::new();
    let (canonical_tx, canonical_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(startup_resume::run_startup_thread_resume(
        thread_id,
        async move {
            canonical_rx
                .await
                .expect("canonical test result should be sent")
        },
        std::future::ready(test_preview("prompt", "answer")),
        app.app_event_tx.clone(),
    ));

    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_millis(50), app_event_rx.recv())
            .await
            .expect("preview should not wait for canonical legacy resume"),
        Some(AppEvent::StartupResumePreviewLoaded { .. })
    ));
    canonical_tx
        .send(Err("canonical result".to_string()))
        .expect("finish canonical test future");
    task.await.expect("resume coordinator");
    assert!(matches!(
        app_event_rx.recv().await,
        Some(AppEvent::StartupThreadResumed { result: Err(_), .. })
    ));
}

#[tokio::test]
async fn startup_resume_preview_remains_reflowable_during_canonical_replay() -> Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let answer = format!(
        "preview-reflow-marker {}",
        "wrap this loaded preview text ".repeat(8)
    );
    app.handle_startup_resume_preview_loaded(
        &mut tui,
        thread_id,
        test_preview("preview prompt", &answer),
    )?;
    let wide_line_count = app
        .render_transcript_lines_for_reflow(/*width*/ 80)
        .lines
        .len();

    app.handle_startup_thread_resumed(
        &mut tui,
        &mut app_server,
        thread_id,
        Ok(Box::new(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: Vec::new(),
            blocks_direct_input: false,
            history_hydration_warning: None,
        })),
    )
    .await?;
    app.insert_history_cell(
        &mut tui,
        Box::new(crate::history_cell::PlainHistoryCell::new(vec![
            "partially replayed canonical history".into(),
        ])),
    );
    let narrow = app.render_transcript_lines_for_reflow(/*width*/ 24).lines;

    assert!(narrow.len() > wide_line_count);
    let rendered = narrow
        .iter()
        .map(|line| line.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("preview-reflow-marker"));
    assert!(!rendered.contains("partially replayed canonical history"));
    insta::assert_snapshot!(
        "startup_resume_preview_reflows_during_canonical_replay",
        rendered
    );
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stale_startup_preview_is_ignored_without_painting() -> Result<()> {
    let mut app = make_test_app().await;
    let mut tui = crate::tui::test_support::make_test_tui()?;

    app.handle_startup_resume_preview_loaded(
        &mut tui,
        ThreadId::new(),
        test_preview("prompt", "answer"),
    )?;

    assert!(app.transcript_cells.is_empty());
    Ok(())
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
async fn startup_resume_failure_preserves_input_without_starting_a_different_thread() -> Result<()>
{
    let (mut app, mut app_event_rx, _op_rx) = make_test_app_with_channels().await;
    let thread_id = ThreadId::from_string("123e4567-e89b-12d3-a456-426614174000")?;
    app.startup_resume = pending_startup_resume(thread_id);
    app.chat_widget
        .set_queue_submissions(/*queue_submissions*/ true);
    app.chat_widget
        .apply_external_edit("keep this draft".into());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    while app_event_rx.try_recv().is_ok() {}
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_startup_resume_preview_loaded(
        &mut tui,
        thread_id,
        test_preview("preview prompt", "preview answer"),
    )?;

    app.handle_startup_thread_resumed(
        &mut tui,
        &mut app_server,
        thread_id,
        Err(format!(
            "session {thread_id} is archived. Run `codex unarchive {thread_id}` to restore it"
        )),
    )
    .await?;

    assert!(app.startup_resume.is_idle());
    assert!(!app.pending_startup_thread_start);
    assert!(app.pending_inline_history_replacement.is_some());
    assert_eq!(
        app.chat_widget.composer_text_with_pending(),
        "keep this draft"
    );
    assert!(app.chat_widget.queued_user_message_texts().is_empty());
    let failure_transcript = app
        .transcript_cells
        .iter()
        .flat_map(|cell| cell.display_lines(/*width*/ 120))
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(failure_transcript.contains("codex unarchive"));
    insta::assert_snapshot!("startup_resume_failure_is_visible", failure_transcript);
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
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut cancellation_rx = app
        .startup_resume
        .cancellation_receiver()
        .expect("pending resume cancellation receiver");

    app.reset_thread_event_state();
    cancellation_rx
        .changed()
        .await
        .expect("pending resume cancellation signal");
    assert!(*cancellation_rx.borrow());
    app.handle_startup_thread_resumed(&mut tui, &mut app_server, thread_id, Ok(Box::new(started)))
        .await?;

    assert!(app.startup_resume.is_idle());
    assert_eq!(app.primary_thread_id, None);
    assert!(!app.thread_event_channels.contains_key(&thread_id));
    app_server.shutdown().await?;
    Ok(())
}

async fn cancel_activated_startup_resume(advance_to_ready: bool) -> Result<()> {
    let mut app = make_test_app().await;
    let mut app_server =
        crate::start_embedded_app_server_for_picker(app.chat_widget.config_ref()).await?;
    let thread_id = ThreadId::new();
    app.startup_resume = pending_startup_resume(thread_id);
    app.chat_widget
        .set_queue_submissions(/*queue_submissions*/ true);
    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.handle_startup_thread_resumed(
        &mut tui,
        &mut app_server,
        thread_id,
        Ok(Box::new(AppServerStartedThread {
            session: test_thread_session(thread_id, test_path_buf("/tmp/project")),
            turns: Vec::new(),
            blocks_direct_input: false,
            history_hydration_warning: None,
        })),
    )
    .await?;
    if advance_to_ready {
        app.advance_startup_resume_replay();
    }

    app.reset_thread_event_state();

    assert!(app.startup_resume.is_idle());
    assert_eq!(app.primary_thread_id, None);
    assert!(!app.thread_event_channels.contains_key(&thread_id));
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_cleans_up_replaying_startup_resume() -> Result<()> {
    cancel_activated_startup_resume(/*advance_to_ready*/ false).await
}

#[tokio::test]
async fn cancellation_cleans_up_ready_to_swap_startup_resume() -> Result<()> {
    cancel_activated_startup_resume(/*advance_to_ready*/ true).await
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
