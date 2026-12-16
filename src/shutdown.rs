//! Cancel background services, stop scheduling, then drain each tracker
//! under its tick lock before releasing application and database handles.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_cron_scheduler::JobScheduler;

use crate::api::state::AppState;
use crate::db::engine::DatabaseEngine;
use crate::model::enums::SekaiServerRegion;
use crate::tracker::daemon::HarukiEventTracker;

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Long-running, cancellation-safe services only. Database writes are
/// owned by the tracker lock and must run to completion.
#[derive(Default)]
pub(crate) struct BackgroundTasks {
    stop: CancellationToken,
    tasks: JoinSet<()>,
}

impl BackgroundTasks {
    pub(crate) fn spawn(&mut self, work: impl Future<Output = ()> + Send + 'static) {
        let stop = self.stop.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {},
                _ = work => {},
            }
        });
    }

    pub(crate) async fn stop(mut self) -> bool {
        self.stop.cancel();
        let mut ok = true;
        while let Some(result) = self.tasks.join_next().await {
            if let Err(err) = result {
                ok = false;
                tracing::error!(%err, "background task failed");
            }
        }
        ok
    }
}

pub async fn run(
    scheduler: Option<JobScheduler>,
    trackers: HashMap<SekaiServerRegion, Arc<Mutex<HarukiEventTracker>>>,
    dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
    state: AppState,
) {
    drain(scheduler, trackers, dbs, state).await;
}

pub(crate) async fn drain(
    scheduler: Option<JobScheduler>,
    trackers: HashMap<SekaiServerRegion, Arc<Mutex<HarukiEventTracker>>>,
    dbs: HashMap<SekaiServerRegion, Arc<DatabaseEngine>>,
    state: AppState,
) -> bool {
    let mut ok = true;
    if let Some(mut scheduler) = scheduler {
        tracing::info!("shutting down scheduler");
        if let Err(err) = scheduler.shutdown().await {
            ok = false;
            tracing::error!(%err, "scheduler shutdown failed");
        }
    }
    // The scheduler is stopped, so the lock is at worst held by one
    // still-running tick; waiting on it means the flush sees that tick's
    // samples too.
    for (server, tracker) in &trackers {
        tracing::debug!(%server, "flushing tracker before shutdown");
        if let Err(err) = tracker.lock().await.stop_and_flush().await {
            ok = false;
            tracing::error!(%server, %err, "shutdown flush failed after retry; buffered samples lost");
        }
    }
    drop(trackers);
    drop(state);
    drop(dbs);
    tracing::info!(ok, "shutdown complete");
    ok
}

/// Resolves once SIGINT or SIGTERM is observed (Ctrl+C on Windows).
pub async fn signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = sigint.recv() => tracing::info!("SIGINT received"),
            _ = sigterm.recv() => tracing::info!("SIGTERM received"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Ctrl+C received");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::limiter::ApiQueryLimiter;
    use crate::api::ws_ticket::WsTicketStore;
    use crate::config::ApiQueryConfig;
    use crate::privacy::UidAnonymizer;
    use crate::realtime::RealtimeHub;

    #[tokio::test]
    async fn shuts_down_without_scheduler_or_trackers() {
        let state = AppState::new(
            HashMap::new(),
            None,
            ApiQueryLimiter::new(ApiQueryConfig::default(), []),
            UidAnonymizer::disabled(),
            None,
            RealtimeHub::new(),
            WsTicketStore::default(),
        );
        run(None, HashMap::new(), HashMap::new(), state).await;
    }
}
