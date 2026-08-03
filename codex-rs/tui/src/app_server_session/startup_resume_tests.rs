use super::*;
use crate::legacy_core::config::ConfigBuilder;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_rollout;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_protocol::config_types::ModeKind;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnStartedEvent;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

async fn build_config(temp_dir: &TempDir) -> Config {
    ConfigBuilder::default()
        .codex_home(temp_dir.path().to_path_buf())
        .build()
        .await
        .expect("config should build")
}

fn expect_resumed(outcome: StartupResumeOutcome) -> AppServerStartedThread {
    match outcome {
        StartupResumeOutcome::Resumed(started) => started,
        StartupResumeOutcome::FastResumeUnsupported { thread_id } => {
            panic!("expected thread {thread_id} to support paginated resume")
        }
    }
}

#[tokio::test]
async fn cursorless_paginated_activation_does_not_issue_a_second_resume() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let filename_ts = "2025-01-05T12-00-00";
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        filename_ts,
        "2025-01-05T12:00:00Z",
        "Saved user message",
        Some(config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .expect("create paginated rollout");
    let thread_id = ThreadId::from_string(&thread_id)?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;

    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let mut pending_resume = request.activate_paginated().await?;
    pending_resume.response.turns_backwards_cursor = None;
    pending_resume.response.items_backwards_cursor = None;
    let outcome = pending_resume.finish().await?;

    assert!(matches!(
        outcome,
        StartupResumeOutcome::FastResumeUnsupported {
            thread_id: unsupported_thread_id
        } if unsupported_thread_id == thread_id
    ));
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn background_resume_loads_full_legacy_history() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let thread_id = ThreadId::from_string(
        &create_fake_rollout(
            codex_home.path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "Saved user message",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create legacy rollout"),
    )?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;

    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Legacy,
        ResumeModelSettings::RestoreFromThread,
    );
    let started = request.send().await?;

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns.len(), 1);
    assert_eq!(started.turns[0].items_view, TurnItemsView::Full);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn background_resume_loads_paginated_turn_without_items() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let filename_ts = "2025-01-05T12-00-00";
    let thread_id = ThreadId::from_string(
        &create_fake_paginated_rollout(
            codex_home.path(),
            filename_ts,
            "2025-01-05T12:00:00Z",
            "Saved user message",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create paginated rollout"),
    )?;
    let rollout_path =
        app_test_support::rollout_path(codex_home.path(), filename_ts, &thread_id.to_string());
    let expected_turn = Turn {
        id: "turn-without-items".to_string(),
        items: Vec::new(),
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: Some(10),
        completed_at: Some(11),
        duration_ms: Some(1_000),
    };
    for item in [
        codex_protocol::protocol::RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
            turn_id: expected_turn.id.clone(),
            trace_id: None,
            started_at: expected_turn.started_at,
            model_context_window: None,
            collaboration_mode_kind: ModeKind::default(),
        })),
        codex_protocol::protocol::RolloutItem::EventMsg(EventMsg::TurnComplete(
            TurnCompleteEvent {
                turn_id: expected_turn.id.clone(),
                last_agent_message: None,
                error: None,
                started_at: expected_turn.started_at,
                completed_at: expected_turn.completed_at,
                duration_ms: expected_turn.duration_ms,
                time_to_first_token_ms: None,
            },
        )),
    ] {
        codex_rollout::append_rollout_item_to_path(&rollout_path, &item).await?;
    }
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;

    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let started = expect_resumed(request.activate_paginated().await?.finish().await?);

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns, vec![expected_turn]);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn backwards_pagination_rejects_two_cursor_cycles() {
    let result = collect_backwards_pages(
        Some("a".to_string()),
        HydrationBudget::new(Duration::from_secs(/*secs*/ 1), /*max_pages*/ 10),
        |cursor| async move {
            let next = if cursor == "a" { "b" } else { "a" };
            Ok((Vec::<()>::new(), Some(next.to_string())))
        },
    )
    .await
    .expect_err("two-cursor cycle should fail");

    assert!(result.to_string().contains("cursor cycle"));
}

#[tokio::test]
async fn backwards_pagination_has_an_overall_page_limit() {
    let result = collect_backwards_pages(
        Some("0".to_string()),
        HydrationBudget::new(Duration::from_secs(/*secs*/ 1), /*max_pages*/ 2),
        |cursor| async move {
            let next = cursor.parse::<usize>().expect("numeric cursor") + 1;
            Ok((Vec::<()>::new(), Some(next.to_string())))
        },
    )
    .await
    .expect_err("page limit should fail");

    assert!(result.to_string().contains("2-page safety limit"));
}

#[tokio::test]
async fn backwards_pagination_has_an_overall_deadline() {
    let result = collect_backwards_pages(
        Some("cursor".to_string()),
        HydrationBudget::new(Duration::ZERO, /*max_pages*/ 1),
        |_cursor| async { std::future::pending::<Result<(Vec<()>, Option<String>)>>().await },
    )
    .await
    .expect_err("deadline should fail");

    assert!(result.to_string().contains("overall deadline"));
}

#[test]
fn activation_turns_win_and_unmatched_items_are_discarded() {
    let thread_id = ThreadId::new();
    let item = |id: &str, text: &str| ThreadItem::UserMessage {
        id: id.to_string(),
        client_id: None,
        content: vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }],
    };
    let initial_turn = Turn {
        id: "turn-1".to_string(),
        items: vec![item("activation-item", "authoritative")],
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    let mut paged_turns = vec![Turn {
        items_view: TurnItemsView::NotLoaded,
        items: Vec::new(),
        ..initial_turn.clone()
    }];
    let items = vec![
        ThreadItemEntry {
            turn_id: "turn-1".to_string(),
            item: item("stale-item", "stale"),
        },
        ThreadItemEntry {
            turn_id: "missing-turn".to_string(),
            item: item("orphan-item", "orphan"),
        },
    ];

    assert_eq!(
        reconcile_hydrated_history(
            thread_id,
            &mut paged_turns,
            items,
            std::slice::from_ref(&initial_turn),
        ),
        vec![initial_turn]
    );
}
