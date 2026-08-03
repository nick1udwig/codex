//! Startup thread resume that hydrates history through the paginated resume boundary.
//!
//! Resuming a long thread with `thread/resume` alone forces the app server to project the whole
//! rollout into the response. Threads recorded in paginated history mode instead expose backwards
//! cursors at the resume boundary, so this module activates the thread with a bounded snapshot and
//! pages the rest of the transcript in afterwards.

mod preview;

use super::AppServerSession;
use super::AppServerStartedThread;
use super::ResumeModelSettings;
use super::ThreadParamsMode;
use super::bootstrap_request_error;
use super::started_thread_from_resume_response;
use super::thread_resume_params_from_config;
use crate::legacy_core::config::Config;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItemEntry;
use codex_app_server_protocol::ThreadItemsListParams;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeInitialTurnsPageParams;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnItemsView;
use codex_protocol::ThreadId;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::bail;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use uuid::Uuid;

#[cfg(test)]
use preview::STARTUP_RESUME_PREVIEW_ITEM_LIMIT;
#[cfg(test)]
use preview::STARTUP_RESUME_PREVIEW_MESSAGE_MAX_BYTES;
#[cfg(test)]
use preview::STARTUP_RESUME_PREVIEW_TOTAL_MAX_BYTES;
pub(crate) use preview::StartupResumePreview;
pub(crate) use preview::StartupResumePreviewEntry;
use preview::bound_preview_turns;
#[cfg(test)]
use preview::bounded_preview_text_with_limit;
use preview::recent_turns_preview;

/// How many recent turns the resume activation snapshot covers.
pub(crate) const STARTUP_RESUME_PREVIEW_TURN_LIMIT: u32 = 25;
const RESUME_HISTORY_PAGE_LIMIT: u32 = 100;
const RESUME_HISTORY_MAX_PAGES: usize = 10_000;

fn startup_request_id(prefix: &str) -> RequestId {
    RequestId::String(format!("{prefix}-{}", Uuid::new_v4()))
}

/// A `thread/resume` that can be issued without holding `&mut AppServerSession`.
pub(crate) struct BackgroundResumeRequest {
    request_handle: AppServerRequestHandle,
    config: Config,
    session_config: Config,
    thread_id: ThreadId,
    history_mode: ThreadHistoryMode,
    thread_params_mode: ThreadParamsMode,
    remote_cwd_override: Option<PathBuf>,
    model_settings: ResumeModelSettings,
}

/// An activated paginated thread whose history has not been paged in yet.
pub(crate) struct PaginatedBackgroundResume {
    request_handle: AppServerRequestHandle,
    config: Config,
    thread_id: ThreadId,
    thread_params_mode: ThreadParamsMode,
    response: ThreadResumeResponse,
}

impl AppServerSession {
    pub(crate) fn background_resume_request(
        &self,
        config: Config,
        thread_id: ThreadId,
        history_mode: ThreadHistoryMode,
        model_settings: ResumeModelSettings,
    ) -> BackgroundResumeRequest {
        let session_config = if model_settings == ResumeModelSettings::RestoreFromThread {
            config.clone()
        } else {
            self.session_config_with_effective_service_tier(&config)
        };
        BackgroundResumeRequest {
            request_handle: self.request_handle(),
            config,
            session_config,
            thread_id,
            history_mode,
            thread_params_mode: self.thread_params_mode(),
            remote_cwd_override: self.remote_cwd_override.clone(),
            model_settings,
        }
    }
}

impl BackgroundResumeRequest {
    pub(crate) fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    pub(crate) fn history_mode(&self) -> ThreadHistoryMode {
        self.history_mode
    }

    pub(crate) fn recent_turns_preview(
        &self,
    ) -> impl Future<Output = StartupResumePreview> + Send + 'static {
        recent_turns_preview(self.request_handle.clone(), self.thread_id)
    }

    pub(crate) fn cancellation_cleanup(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        let request_handle = self.request_handle.clone();
        let thread_id = self.thread_id;
        async move {
            let _: ThreadUnsubscribeResponse = request_handle
                .request_typed(ClientRequest::ThreadUnsubscribe {
                    request_id: startup_request_id("startup-thread-unsubscribe-after-cancellation"),
                    params: ThreadUnsubscribeParams {
                        thread_id: thread_id.to_string(),
                    },
                })
                .await
                .wrap_err("failed to unsubscribe cancelled startup resume")?;
            Ok(())
        }
    }

    /// Resume the thread and capture its canonical history in a single request.
    ///
    /// Issuing a metadata-only resume followed by a second full resume would create an overlap
    /// window where live events appear both in the second snapshot and in the subscription queue,
    /// so the compatibility path never splits the two.
    pub(crate) async fn send(self) -> Result<AppServerStartedThread> {
        let params = self.resume_params();
        let response = send_resume_request(&self.request_handle, params).await?;
        started_thread(
            &self.request_handle,
            &self.config,
            self.thread_params_mode,
            response,
            /*turns*/ None,
        )
        .await
    }

    /// Resume the thread with a bounded snapshot, deferring the rest of the history.
    pub(crate) async fn activate_paginated(&self) -> Result<PaginatedBackgroundResume> {
        let params = ThreadResumeParams {
            exclude_turns: true,
            initial_turns_page: Some(ThreadResumeInitialTurnsPageParams {
                limit: Some(STARTUP_RESUME_PREVIEW_TURN_LIMIT),
                sort_direction: Some(SortDirection::Desc),
                items_view: Some(TurnItemsView::Full),
            }),
            ..self.resume_params()
        };
        let response = send_resume_request(&self.request_handle, params).await?;
        Ok(PaginatedBackgroundResume {
            request_handle: self.request_handle.clone(),
            config: self.config.clone(),
            thread_id: self.thread_id,
            thread_params_mode: self.thread_params_mode,
            response,
        })
    }

    fn resume_params(&self) -> ThreadResumeParams {
        thread_resume_params_from_config(
            self.session_config.clone(),
            self.thread_id,
            self.thread_params_mode,
            self.remote_cwd_override.as_deref(),
            self.model_settings,
        )
    }
}

impl PaginatedBackgroundResume {
    fn requires_full_resume_fallback(&self) -> bool {
        self.response.initial_turns_page.is_none()
            && self.response.turns_backwards_cursor.is_none()
            && self.response.items_backwards_cursor.is_none()
            && self.response.thread.turns.is_empty()
    }

    /// Finish bounded hydration, falling back when an older server accepted the new params without
    /// returning any bounded-resume fields. A current server represents a genuinely empty thread
    /// as `Some(TurnsPage { data: [] })`, so it stays on the bounded path.
    pub(crate) async fn finish_with_full_resume_fallback(
        self,
        fallback: BackgroundResumeRequest,
    ) -> Result<AppServerStartedThread> {
        if !self.requires_full_resume_fallback() {
            return self.finish().await;
        }

        let thread_id = self.thread_id;
        let unsubscribe: Result<ThreadUnsubscribeResponse, _> = self
            .request_handle
            .request_typed(ClientRequest::ThreadUnsubscribe {
                request_id: startup_request_id("startup-thread-unsubscribe-before-full-resume"),
                params: ThreadUnsubscribeParams {
                    thread_id: self.thread_id.to_string(),
                },
            })
            .await;
        if let Err(err) = unsubscribe {
            tracing::warn!(
                %thread_id,
                error = %err,
                "failed to unsubscribe bounded startup resume before full fallback"
            );
        }
        fallback
            .send()
            .await
            .wrap_err("full startup resume fallback failed")
    }

    pub(crate) fn recent_turns_preview(
        &self,
    ) -> impl Future<Output = StartupResumePreview> + Send + 'static {
        let initial_turns = self
            .response
            .initial_turns_page
            .as_ref()
            .map(|page| page.data.clone());
        let request_handle = self.request_handle.clone();
        let thread_id = self.thread_id;
        async move {
            if let Some(mut turns) = initial_turns {
                // The activation page is descending so the server can return the newest turns
                // directly. Replay always consumes chronological history.
                turns.reverse();
                return bound_preview_turns(turns);
            }
            recent_turns_preview(request_handle, thread_id).await
        }
    }

    /// Page in the history behind the resume boundary and build the started thread.
    pub(crate) async fn finish(self) -> Result<AppServerStartedThread> {
        let Self {
            request_handle,
            config,
            thread_id,
            thread_params_mode,
            mut response,
        } = self;
        let initial_turns = response
            .initial_turns_page
            .as_mut()
            .map_or_else(Vec::new, |page| {
                // Normalize the activation page once. This keeps every merge and replay chronological.
                page.data.reverse();
                page.data.clone()
            });
        let has_backwards_cursors =
            response.turns_backwards_cursor.is_some() || response.items_backwards_cursor.is_some();
        let (mut turns, items, history_hydration_warning) = if has_backwards_cursors {
            match hydrate_resume_history(
                &request_handle,
                thread_id,
                response.turns_backwards_cursor.clone(),
                response.items_backwards_cursor.clone(),
            )
            .await
            {
                Ok((turns, items)) => (turns, items, None),
                Err(err) => {
                    tracing::warn!(
                        %thread_id,
                        error = %err,
                        "failed to hydrate older resumed history; using the activation snapshot"
                    );
                    (
                        Vec::new(),
                        Vec::new(),
                        Some(format!(
                            "Resumed the session, but older history could not be loaded: {err:#}"
                        )),
                    )
                }
            }
        } else {
            (std::mem::take(&mut response.thread.turns), Vec::new(), None)
        };
        merge_initial_turns(&mut turns, &initial_turns);
        if has_backwards_cursors && history_hydration_warning.is_none() {
            turns = reconcile_hydrated_history(thread_id, turns, items, &initial_turns);
        }
        let mut started = started_thread(
            &request_handle,
            &config,
            thread_params_mode,
            response,
            Some(turns),
        )
        .await?;
        started.history_hydration_warning = history_hydration_warning;
        Ok(started)
    }
}

/// Overlay the activation snapshot on top of the paged history.
///
/// The snapshot is the authoritative view of the thread at the moment the subscription started;
/// anything the paging requests observed afterwards is also queued as a live event. Both inputs
/// are chronological by the time they reach this function.
fn merge_initial_turns(turns: &mut Vec<Turn>, initial_turns: &[Turn]) {
    for initial_turn in initial_turns {
        match turns.iter_mut().find(|turn| turn.id == initial_turn.id) {
            Some(turn) => turn.clone_from(initial_turn),
            None => turns.push(initial_turn.clone()),
        }
    }
}

struct HydrationBudget {
    pages_fetched: usize,
    max_pages: usize,
}

impl HydrationBudget {
    fn new(max_pages: usize) -> Self {
        Self {
            pages_fetched: 0,
            max_pages,
        }
    }

    fn claim_page(&mut self) -> Result<()> {
        if self.pages_fetched >= self.max_pages {
            let max_pages = self.max_pages;
            bail!("resumed history pagination exceeded the {max_pages}-page safety limit");
        }
        self.pages_fetched += 1;
        Ok(())
    }
}

async fn hydrate_resume_history(
    request_handle: &AppServerRequestHandle,
    thread_id: ThreadId,
    turns_cursor: Option<String>,
    items_cursor: Option<String>,
) -> Result<(Vec<Turn>, Vec<ThreadItemEntry>)> {
    let turns = collect_backwards_pages(
        turns_cursor,
        HydrationBudget::new(RESUME_HISTORY_MAX_PAGES),
        |cursor| async move {
            let response: ThreadTurnsListResponse = request_handle
                .request_typed(ClientRequest::ThreadTurnsList {
                    request_id: startup_request_id("startup-thread-turns-list"),
                    params: ThreadTurnsListParams {
                        thread_id: thread_id.to_string(),
                        cursor: Some(cursor),
                        limit: Some(RESUME_HISTORY_PAGE_LIMIT),
                        sort_direction: Some(SortDirection::Desc),
                        items_view: Some(TurnItemsView::NotLoaded),
                    },
                })
                .await
                .wrap_err("thread/turns/list failed while hydrating resumed history")?;
            Ok((response.data, response.next_cursor))
        },
    );
    let items = collect_backwards_pages(
        items_cursor,
        HydrationBudget::new(RESUME_HISTORY_MAX_PAGES),
        |cursor| async move {
            let response: ThreadItemsListResponse = request_handle
                .request_typed(ClientRequest::ThreadItemsList {
                    request_id: startup_request_id("startup-thread-items-list"),
                    params: ThreadItemsListParams {
                        thread_id: thread_id.to_string(),
                        turn_id: None,
                        cursor: Some(cursor),
                        limit: Some(RESUME_HISTORY_PAGE_LIMIT),
                        sort_direction: Some(SortDirection::Desc),
                    },
                })
                .await
                .wrap_err("thread/items/list failed while hydrating resumed history")?;
            Ok((response.data, response.next_cursor))
        },
    );

    tokio::try_join!(turns, items)
}

fn reconcile_hydrated_history(
    thread_id: ThreadId,
    mut turns: Vec<Turn>,
    items: Vec<ThreadItemEntry>,
    initial_turns: &[Turn],
) -> Vec<Turn> {
    let initial_turn_ids: HashSet<&str> =
        initial_turns.iter().map(|turn| turn.id.as_str()).collect();
    let mut items_by_turn: HashMap<String, Vec<_>> = HashMap::new();
    for entry in items {
        items_by_turn
            .entry(entry.turn_id)
            .or_default()
            .push(entry.item);
    }
    for turn in turns.iter_mut() {
        let hydrated_items = items_by_turn.remove(&turn.id).unwrap_or_default();
        if !initial_turn_ids.contains(turn.id.as_str()) {
            turn.items = hydrated_items;
        }
        turn.items_view = TurnItemsView::Full;
    }
    if !items_by_turn.is_empty() {
        let orphan_item_count: usize = items_by_turn.values().map(Vec::len).sum();
        tracing::warn!(
            thread_id = %thread_id,
            orphan_turn_count = items_by_turn.len(),
            orphan_item_count,
            "discarding paginated resume items without matching turns"
        );
    }
    turns
}

/// Follow `cursor` backwards to exhaustion and return the pages in chronological order.
async fn collect_backwards_pages<T, F, Fut>(
    cursor: Option<String>,
    mut budget: HydrationBudget,
    mut fetch: F,
) -> Result<Vec<T>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>)>>,
{
    let Some(mut cursor) = cursor else {
        return Ok(Vec::new());
    };
    let mut collected = Vec::new();
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(cursor.clone()) {
            bail!("resumed history pagination returned a cursor cycle at {cursor}");
        }
        budget.claim_page()?;
        let (page, next_cursor) = fetch(cursor.clone()).await?;
        collected.extend(page);
        let Some(next_cursor) = next_cursor else {
            break;
        };
        cursor = next_cursor;
    }
    collected.reverse();
    Ok(collected)
}

async fn send_resume_request(
    request_handle: &AppServerRequestHandle,
    params: ThreadResumeParams,
) -> Result<ThreadResumeResponse> {
    request_handle
        .request_typed(ClientRequest::ThreadResume {
            request_id: startup_request_id("startup-thread-resume"),
            params,
        })
        .await
        .map_err(|err| bootstrap_request_error("thread/resume failed during TUI bootstrap", err))
}

async fn started_thread(
    request_handle: &AppServerRequestHandle,
    config: &Config,
    thread_params_mode: ThreadParamsMode,
    response: ThreadResumeResponse,
    turns: Option<Vec<Turn>>,
) -> Result<AppServerStartedThread> {
    let fork_parent_title =
        fork_parent_title(request_handle, response.thread.forked_from_id.as_deref()).await;
    let mut started =
        started_thread_from_resume_response(response, config, thread_params_mode).await?;
    if let Some(turns) = turns {
        started.turns = turns;
    }
    started.session.fork_parent_title = fork_parent_title;
    Ok(started)
}

async fn fork_parent_title(
    request_handle: &AppServerRequestHandle,
    forked_from_id: Option<&str>,
) -> Option<String> {
    let forked_from_id = forked_from_id?;
    let thread_id = ThreadId::from_string(forked_from_id)
        .inspect_err(|err| tracing::warn!("Failed to parse fork parent thread id: {err}"))
        .ok()?;
    let response: ThreadReadResponse = request_handle
        .request_typed(ClientRequest::ThreadRead {
            request_id: startup_request_id("startup-thread-parent-read"),
            params: ThreadReadParams {
                thread_id: thread_id.to_string(),
                include_turns: false,
            },
        })
        .await
        .inspect_err(|err| tracing::warn!("Failed to read fork parent metadata: {err}"))
        .ok()?;
    response.thread.name
}

#[cfg(test)]
#[path = "startup_resume_tests.rs"]
mod tests;
