//! Cancellation-aware adapters connecting reusable jobs to the facade.

use crate::{
    Engine, EngineError, EngineEvent, TorrentTemplate,
    disk_space::{self, DiskSpaceAction},
    watch_folder::{self, WatchInput},
};
use std::{
    convert::Infallible,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::task::JoinHandle;

pub(crate) fn spawn(engine: &Engine) -> Vec<JoinHandle<()>> {
    let poller = engine.clone();
    let provider = tokio::spawn(async move {
        provider_loop(poller).await;
    });
    let watcher = engine.clone();
    let watch = tokio::spawn(async move {
        let importer = watcher.clone();
        watch_folder::run(
            watcher.inner.watch_config.subscribe(),
            watcher.inner.cancel.clone(),
            move |input| {
                let engine = importer.clone();
                async move {
                    let settings = engine.settings();
                    let template = TorrentTemplate::from_defaults(
                        &settings.watch.default,
                        settings.download_client.client,
                    );
                    match input {
                        WatchInput::Magnet(magnet) => engine.add_magnet(&magnet, template).await?,
                        WatchInput::Torrent(bytes) => {
                            engine.add_torrent_file(&bytes, template).await?
                        }
                    };
                    Ok::<_, EngineError>(())
                }
            },
        )
        .await;
    });
    let disk = engine.clone();
    let disk_job = tokio::spawn(async move {
        let apply = disk.clone();
        disk_space::run(
            disk.inner.disk_config.subscribe(),
            disk.inner.cancel.clone(),
            move |action| {
                let engine = apply.clone();
                async move {
                    match action {
                        DiskSpaceAction::Pause => {
                            engine.inner.low_disk.store(true, Ordering::Relaxed);
                            engine.inner.registry.pause_internal().await;
                        }
                        DiskSpaceAction::Resume => {
                            engine.inner.low_disk.store(false, Ordering::Relaxed);
                            engine.inner.registry.resume_internal().await;
                        }
                        DiskSpaceAction::StatusChanged(status) => {
                            *engine
                                .inner
                                .disk_status
                                .write()
                                .expect("disk status lock poisoned") = Some(status.clone());
                            let _ = engine
                                .inner
                                .events
                                .send(EngineEvent::DiskSpaceStatus(status));
                        }
                    }
                    Ok::<_, Infallible>(())
                }
            },
        )
        .await;
    });
    let update = engine.clone();
    let update_job = tokio::spawn(async move {
        update.inner.updater.run(update.inner.cancel.clone()).await;
    });
    let rate = engine.clone();
    let rate_job = tokio::spawn(async move {
        rate_expiry_loop(rate).await;
    });
    let runner = engine.clone();
    let tick = tokio::spawn(async move {
        tick_loop(runner).await;
    });
    let seeder = engine.clone();
    let seeds = tokio::spawn(async move {
        tokio::select! {
            () = seeder.inner.cancel.cancelled() => {},
            () = crate::seeding::run(&seeder) => {},
        }
    });
    vec![provider, watch, disk_job, update_job, rate_job, tick, seeds]
}

pub(crate) async fn tick_loop(engine: Engine) {
    let mut failures = 0_u32;
    loop {
        if engine.inner.cancel.is_cancelled() {
            return;
        }
        let delay = match engine.tick_once().await {
            Ok(()) => {
                failures = 0;
                Duration::from_secs(1)
            }
            Err(_) if engine.stopping() => return,
            Err(error) => {
                failures = failures.saturating_add(1);
                tracing::error!(%error, "lifecycle tick failed");
                Duration::from_secs(1_u64 << failures.min(6))
            }
        };
        tokio::select! {
            () = engine.inner.cancel.cancelled() => return,
            () = tokio::time::sleep(delay) => {},
        }
    }
}

/// Polls the provider, waiting out the current interval between polls.
///
/// The wait follows the check interval, the UI connection and the provider settings as they
/// change; a poll never runs sooner after the previous one than they allow.
pub(crate) async fn provider_loop(engine: Engine) {
    let mut failures = 0_u32;
    loop {
        let provider = engine.provider();
        let poller = engine.clone();
        let result = engine
            .uninterrupted(async move { poller.poll_provider().await })
            .await;
        if engine.stopping() {
            return;
        }
        let backoff = match result {
            Ok(()) => {
                failures = 0;
                Duration::ZERO
            }
            Err(error) => {
                tracing::warn!(%error, "provider poll failed");
                failures = failures.saturating_add(1);
                Duration::from_secs(1_u64 << failures.min(8))
                    .max(engine.inner.coordinator.max_remaining_cooldown())
            }
        };
        let finished = tokio::time::Instant::now();
        // A provider with other settings starts over: neither the wait nor the failures of
        // the previous one concern it.
        while Arc::ptr_eq(&provider, &engine.provider()) {
            let interval = poll_interval(
                engine.settings().provider.check_interval,
                engine.inner.ui_connected.load(Ordering::Relaxed),
            );
            tokio::select! {
                () = engine.inner.cancel.cancelled() => return,
                () = engine.inner.poll_changed.notified() => {}
                () = tokio::time::sleep_until(finished + interval.max(backoff)) => break,
            }
        }
        if !Arc::ptr_eq(&provider, &engine.provider()) {
            failures = 0;
        }
    }
}

fn poll_interval(configured: i32, connected: bool) -> Duration {
    let seconds = u64::try_from(configured).unwrap_or(0);
    Duration::from_secs(if connected {
        seconds.max(5)
    } else {
        seconds.saturating_mul(3).max(30)
    })
}

/// Without an active cooldown, the expiry job only rechecks for cooldowns that started
/// without passing through [`Engine::record_provider_error`].
const IDLE_RATE_CHECK: Duration = Duration::from_secs(5);

/// Broadcasts cooldown changes, sleeping until the current cooldown expires or a new one is
/// recorded.
pub(crate) async fn rate_expiry_loop(engine: Engine) {
    loop {
        let status = engine.rate_limit_status();
        let next = status.next_dequeue_time;
        {
            let mut previous = engine
                .inner
                .rate_observed
                .lock()
                .expect("rate status lock poisoned");
            if *previous != next {
                *previous = next;
                let _ = engine
                    .inner
                    .events
                    .send(EngineEvent::RateLimitStatus(status));
            }
        }
        let wait = next.map_or(IDLE_RATE_CHECK, |at| {
            Duration::try_from(at.duration_since(jiff::Timestamp::now())).unwrap_or_default()
        });
        tokio::select! {
            () = engine.inner.cancel.cancelled() => return,
            () = engine.inner.rate_changed.notified() => {},
            () = tokio::time::sleep(wait) => {},
        }
    }
}

impl Engine {
    async fn poll_provider(&self) -> Result<(), EngineError> {
        if self.needs_provider_poll().await? {
            self.sync_provider().await?;
            self.dispatch_queued().await?;
        }
        Ok(())
    }

    /// Whether anyone is interested in the provider's state; the torrents are only read when
    /// that alone decides.
    async fn needs_provider_poll(&self) -> Result<bool, EngineError> {
        let settings = self.settings();
        if settings.provider.api_key.trim().is_empty() {
            return Ok(false);
        }
        if settings.provider.auto_import || self.inner.ui_connected.load(Ordering::Relaxed) {
            return Ok(true);
        }
        Ok(self.inner.store.torrents().has_incomplete().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn polling_engine(interval: i32) -> crate::testing::TestEngine {
        let mut settings = rdc_model::settings::Settings::default();
        settings.provider.api_key = "fake".to_owned();
        settings.provider.auto_import = false;
        settings.provider.check_interval = interval;
        crate::testing::TestEngine::with_settings(settings)
            .await
            .expect("engine")
    }

    fn listings(test: &crate::testing::TestEngine) -> usize {
        test.fake
            .calls()
            .iter()
            .filter(|call| matches!(call, crate::testing::ProviderCall::ListTorrents))
            .count()
    }

    async fn wait_for_listings(test: &crate::testing::TestEngine, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while listings(test) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("provider polled");
    }

    #[tokio::test]
    async fn completed_errors_do_not_keep_polling_without_import_or_connected_ui() {
        let test = polling_engine(10).await;
        let needed = async || test.engine.needs_provider_poll().await.expect("decision");
        assert!(!needed().await, "nothing to follow");
        let torrent = test
            .store
            .torrents()
            .add(&rdc_store::NewTorrent {
                rd_id: Some("one"),
                hash: "hash",
                payload: None,
                is_file: false,
                download_client: rdc_model::DownloadClient::Internal,
                template: &rdc_model::Torrent::default(),
            })
            .await
            .expect("torrent");
        assert!(needed().await, "an incomplete torrent");
        test.store
            .torrents()
            .update_complete(
                torrent.torrent_id,
                Some("failed"),
                Some(jiff::Timestamp::now()),
                rdc_store::RetryOnError::Skip,
            )
            .await
            .expect("completed");
        assert!(!needed().await, "only a completed error");
        test.engine.set_ui_connected(true);
        assert!(needed().await, "a connected UI");
        test.engine.set_ui_connected(false);
        test.engine
            .update_setting("Provider:AutoImport", Some("True"))
            .await
            .expect("import");
        assert!(needed().await, "automatic imports");
        test.engine
            .update_setting("Provider:ApiKey", Some(""))
            .await
            .expect("key");
        test.engine.set_ui_connected(true);
        assert!(!needed().await, "no account");
        test.engine.shutdown().await;
    }

    #[tokio::test]
    async fn the_poller_follows_a_new_provider_at_once_but_keeps_the_interval_otherwise() {
        let test = polling_engine(3600).await;
        test.engine.set_ui_connected(true);
        let poller = tokio::spawn(provider_loop(test.engine.clone()));
        wait_for_listings(&test, 1).await;
        // Neither reconnecting UIs nor unrelated settings may poll ahead of the interval.
        for _ in 0..5 {
            test.engine.set_ui_connected(false);
            test.engine.set_ui_connected(true);
            tokio::task::yield_now().await;
        }
        test.engine
            .update_setting("General:DownloadLimit", Some("4"))
            .await
            .expect("unrelated setting");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(listings(&test), 1);
        test.engine
            .update_setting("Provider:ApiKey", Some("corrected"))
            .await
            .expect("account");
        wait_for_listings(&test, 2).await;
        test.engine.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), poller)
            .await
            .expect("poller stops")
            .expect("poller task");
    }

    #[tokio::test]
    async fn an_account_change_ends_the_backoff_of_a_failing_provider() {
        let test = polling_engine(5).await;
        test.engine.set_ui_connected(true);
        test.fake.queue_failure(
            crate::testing::ProviderOperation::ListTorrents,
            rdc_debrid::DebridError::Provider("bad token".to_owned()),
        );
        let poller = tokio::spawn(provider_loop(test.engine.clone()));
        wait_for_listings(&test, 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(listings(&test), 1, "the failure is waited out");
        test.engine
            .update_setting("Provider:ApiKey", Some("corrected"))
            .await
            .expect("account");
        wait_for_listings(&test, 2).await;
        test.engine.shutdown().await;
        poller.await.expect("poller task");
    }

    #[test]
    fn polling_cadence_applies_connected_and_idle_floors() {
        assert_eq!(poll_interval(10, false), Duration::from_secs(30));
        assert_eq!(poll_interval(10, true), Duration::from_secs(10));
        assert_eq!(poll_interval(1, false), Duration::from_secs(30));
        assert_eq!(poll_interval(1, true), Duration::from_secs(5));
        assert_eq!(poll_interval(i32::MAX, false).as_secs(), 6_442_450_941);
    }

    #[tokio::test]
    async fn cooldown_expiration_broadcasts_clear_status_even_after_getter_purges_it() {
        let test = crate::testing::TestEngine::new().await.expect("engine");
        let mut events = test.engine.subscribe();
        test.engine
            .record_provider_error(&rdc_debrid::DebridError::RateLimited {
                message: "slow down".to_owned(),
                retry_after: Duration::from_millis(20),
            });
        assert!(
            matches!(events.recv().await.expect("start event"), EngineEvent::RateLimitStatus(status) if status.next_dequeue_time.is_some())
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(test.engine.rate_limit_status().next_dequeue_time.is_none());
        let task = tokio::spawn(rate_expiry_loop(test.engine.clone()));
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("expiry timeout")
            .expect("expiry event");
        assert_eq!(
            event,
            EngineEvent::RateLimitStatus(crate::RateLimitStatus::default())
        );
        test.engine.shutdown().await;
        task.await.expect("expiry job stopped");
    }

    #[tokio::test]
    async fn an_idle_expiry_job_wakes_for_a_new_cooldown_and_clears_it_on_time() {
        let test = crate::testing::TestEngine::new().await.expect("engine");
        let mut events = test.engine.subscribe();
        let task = tokio::spawn(rate_expiry_loop(test.engine.clone()));
        tokio::task::yield_now().await;
        test.engine
            .record_provider_error(&rdc_debrid::DebridError::RateLimited {
                message: "slow down".to_owned(),
                retry_after: Duration::from_millis(50),
            });
        assert!(
            matches!(events.recv().await.expect("start event"), EngineEvent::RateLimitStatus(status) if status.next_dequeue_time.is_some())
        );
        // Well before the idle recheck, the job slept exactly until the cooldown ended.
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("expiry timeout")
            .expect("expiry event");
        assert_eq!(
            event,
            EngineEvent::RateLimitStatus(crate::RateLimitStatus::default())
        );
        test.engine.shutdown().await;
        task.await.expect("expiry job stopped");
    }
}
