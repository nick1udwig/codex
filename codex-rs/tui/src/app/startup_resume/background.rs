//! Background coordination for the fast preview and canonical startup resume.

use std::future::Future;
use std::pin::Pin;

use codex_app_server_protocol::ThreadHistoryMode;
use codex_protocol::ThreadId;
use tokio::sync::watch;

use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::app_server_session::AppServerStartedThread;
use crate::app_server_session::BackgroundResumeRequest;
use crate::app_server_session::StartupResumePreview;

pub(in crate::app) fn spawn_startup_thread_resume(
    request: BackgroundResumeRequest,
    app_event_tx: AppEventSender,
    mut cancellation_rx: watch::Receiver<bool>,
) {
    let thread_id = request.thread_id();
    let cancellation_cleanup = request.cancellation_cleanup();
    tokio::spawn(async move {
        let resume = async move {
            let canonical: Pin<
                Box<dyn Future<Output = Result<Box<AppServerStartedThread>, String>> + Send>,
            >;
            let preview: Pin<Box<dyn Future<Output = StartupResumePreview> + Send>>;
            match request.history_mode() {
                ThreadHistoryMode::Paginated => match request.activate_paginated().await {
                    Ok(pending) => {
                        // The activation response already contains the newest full turns. The preview
                        // projects that page locally, avoiding another app-server round trip.
                        preview = Box::pin(pending.recent_turns_preview());
                        canonical = Box::pin(async move {
                            pending
                                .finish_with_full_resume_fallback(request)
                                .await
                                .map(Box::new)
                                .map_err(|err| format!("{err:#}"))
                        });
                    }
                    Err(activation_error) => {
                        // Servers predating bounded paginated activation can still perform the legacy
                        // one-shot resume. Because activation returned an error, there is no successful
                        // snapshot boundary to overlap with this fallback request.
                        tracing::warn!(
                            %thread_id,
                            error = %activation_error,
                            "bounded startup resume failed; retrying with a full resume"
                        );
                        preview = Box::pin(request.recent_turns_preview());
                        canonical =
                            Box::pin(async move {
                                request.send().await.map(Box::new).map_err(|fallback_error| {
                                format!(
                                    "bounded resume failed: {activation_error:#}; full resume \
                                     fallback failed: {fallback_error:#}"
                                )
                            })
                            });
                    }
                },
                ThreadHistoryMode::Legacy => {
                    // This intentionally performs a second legacy rollout projection. Measured
                    // 29k-item, 39.9 MB debug runs painted the summary in about 1.5s while canonical
                    // replacement took 11.7-12.4s. Keep the ~10s first-paint win until a cheap tail
                    // API exists.
                    preview = Box::pin(request.recent_turns_preview());
                    canonical = Box::pin(async move {
                        request
                            .send()
                            .await
                            .map(Box::new)
                            .map_err(|err| format!("{err:#}"))
                    });
                }
            }
            run_startup_thread_resume(thread_id, canonical, preview, app_event_tx).await;
        };
        let wait_for_cancellation = async {
            loop {
                if *cancellation_rx.borrow() {
                    break;
                }
                if cancellation_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            biased;
            () = wait_for_cancellation => {
                if let Err(err) = cancellation_cleanup.await {
                    tracing::warn!(%thread_id, error = %err, "failed to clean up cancelled startup resume");
                }
            }
            () = resume => {}
        }
    });
}

pub(in crate::app) async fn run_startup_thread_resume(
    thread_id: ThreadId,
    canonical: impl Future<Output = Result<Box<AppServerStartedThread>, String>>,
    preview: impl Future<Output = StartupResumePreview>,
    app_event_tx: AppEventSender,
) {
    tokio::pin!(canonical);
    tokio::pin!(preview);
    let result = tokio::select! {
        biased;
        preview = &mut preview => {
            if !preview.is_empty() {
                app_event_tx.send(AppEvent::StartupResumePreviewLoaded {
                    thread_id,
                    preview,
                });
            }
            canonical.await
        }
        result = &mut canonical => result,
    };
    app_event_tx.send(AppEvent::StartupThreadResumed { thread_id, result });
}
