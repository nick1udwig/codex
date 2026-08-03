use super::*;
use crate::legacy_core::config::ConfigBuilder;
use app_test_support::create_fake_paginated_rollout;
use app_test_support::create_fake_rollout;
use codex_app_server_protocol::ByteRange;
use codex_app_server_protocol::TextElement;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::TurnsPage;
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

#[tokio::test]
async fn cursorless_paginated_activation_uses_its_initial_page() -> Result<()> {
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
    pending_resume.response.initial_turns_page = None;
    pending_resume.response.turns_backwards_cursor = None;
    pending_resume.response.items_backwards_cursor = None;
    pending_resume.response.thread.turns.clear();
    assert!(pending_resume.requires_full_resume_fallback());
    let expected_turn = Turn {
        id: "activation-turn".to_string(),
        items: vec![ThreadItem::UserMessage {
            id: "activation-user-message".to_string(),
            client_id: None,
            content: vec![UserInput::Text {
                text: "Saved user message".to_string(),
                text_elements: Vec::new(),
            }],
        }],
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    pending_resume.response.initial_turns_page = Some(TurnsPage {
        data: vec![expected_turn.clone()],
        next_cursor: None,
        backwards_cursor: None,
    });
    pending_resume.response.turns_backwards_cursor = None;
    pending_resume.response.items_backwards_cursor = None;
    assert!(!pending_resume.requires_full_resume_fallback());
    let started = pending_resume
        .finish_with_full_resume_fallback(request)
        .await?;

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns, vec![expected_turn]);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn missing_bounded_snapshot_falls_back_to_full_resume() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let thread_id = ThreadId::from_string(
        &create_fake_rollout(
            codex_home.path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "loaded by full fallback",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create rollout"),
    )?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;
    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let mut pending = request.activate_paginated().await?;
    pending.response.initial_turns_page = None;
    pending.response.turns_backwards_cursor = None;
    pending.response.items_backwards_cursor = None;
    pending.response.thread.turns.clear();
    assert!(pending.requires_full_resume_fallback());

    let started = pending.finish_with_full_resume_fallback(request).await?;

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns.len(), 1);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn paginated_preview_uses_the_activation_page_without_another_request() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let thread_id = ThreadId::from_string(
        &create_fake_paginated_rollout(
            codex_home.path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "preview from activation",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create paginated rollout"),
    )?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;
    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let mut pending = request.activate_paginated().await?;
    let activation_turn = Turn {
        id: "activation-turn".to_string(),
        items: vec![ThreadItem::AgentMessage {
            id: "activation-agent-message".to_string(),
            text: "preview from activation".to_string(),
            phase: None,
            memory_citation: None,
        }],
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    pending.response.initial_turns_page = Some(TurnsPage {
        data: vec![activation_turn.clone()],
        next_cursor: None,
        backwards_cursor: None,
    });
    let preview = pending.recent_turns_preview();
    app_server.shutdown().await?;

    let preview = preview.await;

    assert_eq!(preview, bound_preview_turns(vec![activation_turn]));
    Ok(())
}

#[tokio::test]
async fn empty_paginated_thread_resumes_without_cursors() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let filename_ts = "2025-01-05T12-00-00";
    let thread_id = create_fake_paginated_rollout(
        codex_home.path(),
        filename_ts,
        "2025-01-05T12:00:00Z",
        "message removed below",
        Some(config.model_provider_id.as_str()),
        /*git_info*/ None,
    )
    .expect("create paginated rollout");
    let rollout_path = app_test_support::rollout_path(codex_home.path(), filename_ts, &thread_id);
    let metadata = std::fs::read_to_string(&rollout_path)?
        .lines()
        .next()
        .expect("rollout metadata")
        .to_string();
    std::fs::write(&rollout_path, format!("{metadata}\n"))?;
    let thread_id = ThreadId::from_string(&thread_id)?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;

    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let pending = request.activate_paginated().await?;
    assert!(pending.response.initial_turns_page.is_some());
    assert!(!pending.requires_full_resume_fallback());
    let started = pending.finish_with_full_resume_fallback(request).await?;

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns, Vec::new());
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn pagination_failure_degrades_to_the_activation_snapshot() -> Result<()> {
    let codex_home = tempfile::tempdir().expect("tempdir");
    let config = build_config(&codex_home).await;
    let thread_id = ThreadId::from_string(
        &create_fake_paginated_rollout(
            codex_home.path(),
            "2025-01-05T12-00-00",
            "2025-01-05T12:00:00Z",
            "newest activation message",
            Some(config.model_provider_id.as_str()),
            /*git_info*/ None,
        )
        .expect("create paginated rollout"),
    )?;
    let app_server = crate::start_embedded_app_server_for_picker(&config).await?;
    let request = app_server.background_resume_request(
        config,
        thread_id,
        ThreadHistoryMode::Paginated,
        ResumeModelSettings::RestoreFromThread,
    );
    let mut pending = request.activate_paginated().await?;
    let mut activation_turns = pending
        .response
        .initial_turns_page
        .as_ref()
        .expect("activation page")
        .data
        .clone();
    activation_turns.reverse();
    pending.response.turns_backwards_cursor = Some("invalid startup cursor".to_string());
    pending.response.items_backwards_cursor = None;

    let started = pending.finish().await?;

    assert_eq!(started.turns, activation_turns);
    assert!(
        started
            .history_hydration_warning
            .as_deref()
            .is_some_and(|warning| warning.contains("older history could not be loaded"))
    );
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
    let pending = request.activate_paginated().await?;
    let preview = pending.recent_turns_preview().await;
    assert!(preview.is_empty());
    let started = pending.finish().await?;

    assert_eq!(started.session.thread_id, thread_id);
    assert_eq!(started.turns, vec![expected_turn]);
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn backwards_pagination_rejects_two_cursor_cycles() {
    let result = collect_backwards_pages(
        Some("a".to_string()),
        HydrationBudget::new(/*max_pages*/ 10),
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
        HydrationBudget::new(/*max_pages*/ 2),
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
async fn backwards_pagination_normalizes_multiple_pages_to_chronological_order() -> Result<()> {
    let values = collect_backwards_pages(
        Some("newest".to_string()),
        HydrationBudget::new(/*max_pages*/ 3),
        |cursor| async move {
            match cursor.as_str() {
                "newest" => Ok((vec![4, 3], Some("older".to_string()))),
                "older" => Ok((vec![2, 1], None)),
                other => panic!("unexpected cursor {other}"),
            }
        },
    )
    .await?;

    assert_eq!(values, vec![1, 2, 3, 4]);
    Ok(())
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
    merge_initial_turns(&mut paged_turns, std::slice::from_ref(&initial_turn));

    assert_eq!(
        reconcile_hydrated_history(
            thread_id,
            paged_turns,
            items,
            std::slice::from_ref(&initial_turn),
        ),
        vec![initial_turn]
    );
}

#[test]
fn chronological_activation_turns_append_in_chronological_order() {
    let turn = |id: &str| Turn {
        id: id.to_string(),
        items: Vec::new(),
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    let mut turns = vec![turn("old")];

    merge_initial_turns(&mut turns, &[turn("new-1"), turn("new-2")]);

    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec!["old", "new-1", "new-2"]
    );
}

#[test]
fn bounded_preview_keeps_user_only_and_agent_only_summary_turns() {
    let turn = |id: &str, items: Vec<ThreadItem>| Turn {
        id: id.to_string(),
        items,
        items_view: TurnItemsView::Summary,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };
    let user = ThreadItem::UserMessage {
        id: "user".to_string(),
        client_id: Some("discarded-client-id".to_string()),
        content: vec![UserInput::Text {
            text: "user only".to_string(),
            text_elements: Vec::new(),
        }],
    };
    let agent = ThreadItem::AgentMessage {
        id: "agent".to_string(),
        text: "agent only".to_string(),
        phase: None,
        memory_citation: None,
    };

    let bounded = bound_preview_turns(vec![
        turn("user-turn", vec![user]),
        turn("agent-turn", vec![agent]),
    ]);

    assert_eq!(
        bounded.entries(),
        &[
            StartupResumePreviewEntry::User("user only".to_string()),
            StartupResumePreviewEntry::Agent("agent only".to_string()),
        ]
    );
}

#[test]
fn bounded_preview_prioritizes_the_newest_turns_and_caps_text() {
    let turns = (0..30)
        .map(|index| Turn {
            id: format!("turn-{index}"),
            items: vec![
                ThreadItem::UserMessage {
                    id: format!("user-{index}"),
                    client_id: None,
                    content: vec![UserInput::Text {
                        text: format!(
                            "u{index}-{}",
                            "u".repeat(STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES * 2)
                        ),
                        text_elements: Vec::new(),
                    }],
                },
                ThreadItem::AgentMessage {
                    id: format!("agent-{index}"),
                    text: format!(
                        "a{index}-{}",
                        "a".repeat(STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES * 2)
                    ),
                    phase: None,
                    memory_citation: None,
                },
            ],
            items_view: TurnItemsView::Summary,
            status: TurnStatus::Completed,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        })
        .collect();

    let bounded = bound_preview_turns(turns);
    let text_bytes = bounded
        .entries()
        .iter()
        .map(|entry| match entry {
            StartupResumePreviewEntry::User(text) | StartupResumePreviewEntry::Agent(text) => {
                text.len()
            }
        })
        .collect::<Vec<_>>();

    assert!(matches!(
        bounded.entries().first(),
        Some(StartupResumePreviewEntry::User(text)) if text.starts_with("u28-")
    ));
    assert!(matches!(
        bounded.entries().last(),
        Some(StartupResumePreviewEntry::Agent(text)) if text.starts_with("a29-")
    ));
    assert!(text_bytes.len() <= STARTUP_RESUME_PREVIEW_ITEM_LIMIT);
    assert!(
        text_bytes
            .iter()
            .all(|bytes| *bytes <= STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES)
    );
    assert!(text_bytes.iter().sum::<usize>() <= STARTUP_RESUME_PREVIEW_TOTAL_MAX_BYTES);
}

#[test]
fn bounded_preview_truncates_on_grapheme_boundaries_and_drops_unbounded_metadata() {
    let mut remaining_bytes = 5;
    assert_eq!(
        bounded_preview_text_with_limit("a👩‍💻b".to_string(), &mut remaining_bytes, /*limit*/ 5),
        Some("a...".to_string())
    );
    assert_eq!(remaining_bytes, 1);

    let turn = Turn {
        id: "turn".to_string(),
        items: vec![ThreadItem::UserMessage {
            id: "user".to_string(),
            client_id: Some("client".to_string()),
            content: vec![
                UserInput::Text {
                    text: "x".repeat(STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES + 1),
                    text_elements: vec![TextElement::new(
                        ByteRange { start: 0, end: 1 },
                        Some("m".repeat(STARTUP_RESUME_PREVIEW_TOTAL_MAX_BYTES * 2)),
                    )],
                },
                UserInput::Text {
                    text: "text after the per-message cap".to_string(),
                    text_elements: Vec::new(),
                },
            ],
        }],
        items_view: TurnItemsView::Full,
        status: TurnStatus::Completed,
        error: None,
        started_at: None,
        completed_at: None,
        duration_ms: None,
    };

    let bounded = bound_preview_turns(vec![turn]);
    let [StartupResumePreviewEntry::User(text)] = bounded.entries() else {
        panic!("expected one bounded user message")
    };
    assert!(text.len() <= STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES);
}
