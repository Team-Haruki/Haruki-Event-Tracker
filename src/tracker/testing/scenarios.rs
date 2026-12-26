//! Deterministic scheduler tests. The only storage read by the scheduler is
//! a local master-data fixture. No sockets, database, Redis or sleeps.
use super::*;
use crate::tracker::base::TrackerTuning;
use crate::tracker::daemon::HarukiEventTracker;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    root: std::path::PathBuf,
    io: Arc<Memory>,
    daemon: HarukiEventTracker,
}

impl Fixture {
    fn new(tuning: TrackerTuning) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "het-tick-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let events = [1, 2].map(|id| {
            let mut event = event_status(
                id,
                SekaiEventType::Marathon,
                SekaiEventStatus::Ongoing,
                HashMap::new(),
            )
            .detail;
            event.start_at = (id - 1) * 3_000_000;
            event.aggregate_at = event.start_at + 1_500_000;
            event.closed_at = event.start_at + 3_000_000;
            event
        });
        std::fs::write(root.join("events.json"), sonic_rs::to_vec(&events).unwrap()).unwrap();
        let io = Arc::new(Memory::default());
        io.state().now = 1000;
        io.state().score = 100;
        let daemon =
            HarukiEventTracker::with_deps(Region::Jp, io.deps(), tuning, root.to_string_lossy())
                .unwrap();
        Self { root, io, daemon }
    }

    async fn tick(&mut self, now: i64) -> Vec<Action> {
        self.io.state().now = now;
        self.daemon.track_ranking_data().await;
        self.io.actions()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.root.join("events.json"));
        let _ = std::fs::remove_file(self.root.join("worldBlooms.json"));
        let _ = std::fs::remove_dir(&self.root);
    }
}

#[tokio::test]
async fn tick_uses_one_event_snapshot_across_a_boundary() {
    let mut f = Fixture::new(TrackerTuning::default());
    let io = f.io.clone();
    let mut deps = io.deps();
    deps.clock = Arc::new(move || {
        let mut s = io.state();
        let before = s.now;
        s.now = 4000;
        DateTime::from_timestamp(before, 0).unwrap()
    });
    f.daemon = HarukiEventTracker::with_deps(
        Region::Jp,
        deps,
        TrackerTuning::default(),
        f.root.to_string_lossy(),
    )
    .unwrap();
    let log = f.tick(1000).await;
    assert!(log.contains(&Prepare(1)), "{log:?}");
    assert!(log.contains(&Fetch(1)));
    assert!(!log.contains(&Fetch(2)));
    assert!(f.tick(4000).await.contains(&Fetch(2)));
}

#[tokio::test]
async fn partial_flush_notifies_only_committed_rows_and_retries_the_rest() {
    let mut f = Fixture::new(TrackerTuning {
        flush_max_rows: 1,
        ..Default::default()
    });
    f.io.state().fail_flush = Some(1);
    assert_eq!(
        f.tick(1000).await,
        [Prepare(1), Fetch(1), Begin(1), Abort(1)]
    );
    assert_eq!(f.io.state().upkeep_after_notify, [false]);
    {
        let mut s = f.io.state();
        s.score = 101;
        s.fail_flush = Some(3);
    }
    assert_eq!(
        f.tick(1001).await,
        [
            Fetch(1),
            Begin(1),
            Commit(1, vec![(1000, 100)]),
            Finish(1, Some("0/2".into())),
            Begin(1),
            Abort(1),
            Notify(1, Some(1)),
        ]
    );
    // Storage upkeep waits for the push, once per operation.
    assert_eq!(f.io.state().upkeep_after_notify, [false, true]);
    assert!(f.io.state().ranks.is_empty());
    assert!(f.io.state().hashes.is_empty());
    assert_eq!(
        f.tick(1002).await,
        [
            Fetch(1),
            Begin(1),
            Commit(1, vec![(1001, 101)]),
            Finish(1, Some("0/4".into())),
            Ranks(1),
            Border("jp-event-1-main-border".into()),
            Notify(1, Some(2)),
        ]
    );
    assert_eq!(f.io.state().ranks[&1][&1].score, 101);
}

#[tokio::test]
async fn upstream_failure_heartbeat_recovers_and_border_retries_at_deadline() {
    let mut f = Fixture::new(TrackerTuning::default());
    f.io.state().fail_top = true;
    assert_eq!(
        f.tick(1000).await,
        [Prepare(1), Fetch(1), Heartbeat(1000, 1)]
    );
    assert_eq!(f.tick(1001).await, [Fetch(1)]);
    {
        let mut s = f.io.state();
        s.fail_top = false;
        s.fail_border = true;
    }
    assert_eq!(
        f.tick(1002).await,
        [
            Fetch(1),
            Begin(1),
            Commit(1, vec![(1002, 100)]),
            Finish(1, Some("0/1".into())),
            Ranks(1),
            Notify(1, Some(1)),
        ]
    );
    let calls = f.io.state().border_calls;
    f.io.state().fail_border = false;
    assert_eq!(f.tick(1061).await, [Fetch(1), Heartbeat(1061, 0)]);
    assert_eq!(f.io.state().border_calls, calls);
    f.io.state().score = 120;
    let log = f.tick(1062).await;
    assert_eq!(f.io.state().border_calls, calls + 1);
    assert!(log.contains(&Border("jp-event-1-main-border".into())));
}

#[tokio::test]
async fn rollover_retries_old_event_before_initializing_the_new_event() {
    let mut f = Fixture::new(TrackerTuning {
        flush_interval_secs: 300,
        ..Default::default()
    });
    assert_eq!(f.tick(1000).await, [Prepare(1), Fetch(1)]);
    f.io.state().fail_flush = Some(1);
    assert_eq!(f.tick(4000).await, [Begin(1), Abort(1)]);
    assert_eq!(
        f.tick(4001).await,
        [
            Begin(1),
            Commit(1, vec![(1000, 100)]),
            Finish(1, Some("0/2".into())),
            Ranks(1),
            Border("jp-event-1-main-border".into()),
            Notify(1, Some(1)),
            Prepare(2),
            Fetch(2),
        ]
    );
    assert!(f.tick(1001).await.is_empty());
    f.daemon.flush_on_shutdown().await;
    assert_eq!(
        f.io.actions(),
        [
            Begin(2),
            Commit(2, vec![(4001, 100)]),
            Finish(2, Some("0/3".into())),
            Ranks(2),
            Border("jp-event-2-main-border".into()),
            Notify(2, Some(2)),
        ]
    );
    f.daemon.flush_on_shutdown().await;
    assert!(f.io.actions().is_empty());
}

#[tokio::test]
async fn event_end_waits_for_commit_and_profile_failure_keeps_ranking_notification() {
    let mut f = Fixture::new(TrackerTuning {
        flush_interval_secs: 300,
        ..Default::default()
    });
    assert_eq!(f.tick(1000).await, [Prepare(1), Fetch(1)]);
    // Aggregating: the buffered sample lands without waiting for the final record.
    f.io.state().fail_flush = Some(1);
    assert_eq!(f.tick(1600).await, [Begin(1), Abort(1)]);
    assert_eq!(
        f.tick(1601).await,
        [
            Begin(1),
            Commit(1, vec![(1000, 100)]),
            Finish(1, Some("0/2".into())),
            Ranks(1),
            Border("jp-event-1-main-border".into()),
            Notify(1, Some(1)),
        ]
    );
    assert!(f.tick(1602).await.is_empty());
    {
        let mut s = f.io.state();
        s.score = 110;
        s.fail_flush = Some(3);
    }
    assert_eq!(f.tick(2200).await, [Fetch(1), Begin(1), Abort(1)]);
    assert!(f.io.state().ended.is_empty());
    let log = f.tick(2201).await;
    assert!(log.ends_with(&[Notify(1, Some(2)), End(1)]), "{log:?}");
    {
        let mut s = f.io.state();
        s.score = 120;
        s.fail_profiles = true;
    }
    assert_eq!(
        f.tick(2202).await,
        [
            Fetch(1),
            Begin(1),
            Commit(1, vec![(2202, 120)]),
            Finish(1, Some("0/5".into())),
            Ranks(1),
            Begin(1),
            Abort(1),
            Notify(1, Some(3)),
        ]
    );
    f.io.state().fail_profiles = false;
    // A profile-only refresh moves the epoch too, so it is pushed.
    assert_eq!(
        f.tick(2203).await,
        [
            Fetch(1),
            Begin(1),
            Profiles(1),
            Finish(1, None),
            Notify(1, Some(4)),
        ]
    );
    assert!(f.tick(2204).await.is_empty());
}

#[tokio::test]
async fn restart_loads_checkpoints_without_republishing_an_unchanged_sample() {
    let mut f = Fixture::new(TrackerTuning::default());
    assert!(f.tick(1000).await.contains(&Notify(1, Some(1))));
    f.daemon = HarukiEventTracker::with_deps(
        Region::Jp,
        f.io.deps(),
        TrackerTuning::default(),
        f.root.to_string_lossy(),
    )
    .unwrap();
    assert_eq!(
        f.tick(1001).await,
        [Prepare(1), Fetch(1), Heartbeat(1001, 0)]
    );
    assert_eq!(f.io.state().flushes, 1);
}

#[tokio::test]
async fn checkpoint_failure_does_not_retry_a_committed_write_or_drop_its_push() {
    let mut f = Fixture::new(TrackerTuning::default());
    f.io.state().fail_ranks = true;
    let log = f.tick(1000).await;
    assert!(log.ends_with(&[
        Ranks(1),
        Border("jp-event-1-main-border".into()),
        Notify(1, Some(1))
    ]));
    assert!(f.io.state().ranks.is_empty());
    assert_eq!(f.tick(1001).await, [Fetch(1)]);
    assert_eq!(f.io.state().flushes, 1);
}

#[tokio::test]
async fn event_and_chapter_use_the_same_injected_time() {
    let f = Fixture::new(TrackerTuning::default());
    let mut event = event_status(
        1,
        SekaiEventType::WorldBloom,
        SekaiEventStatus::Ongoing,
        HashMap::new(),
    )
    .detail;
    event.start_at = 10;
    event.aggregate_at = 10000;
    event.closed_at = 20000;
    std::fs::write(
        f.root.join("events.json"),
        sonic_rs::to_vec(&[event]).unwrap(),
    )
    .unwrap();
    std::fs::write(f.root.join("worldBlooms.json"),br#"[{"id":1,"eventId":1,"gameCharacterId":17,"chapterNo":1,"chapterStartAt":200,"aggregateAt":3000,"chapterEndAt":5000,"isSupplemental":false}]"#).unwrap();
    for (millis, expected) in [
        (199, SekaiEventStatus::NotStarted),
        (201, SekaiEventStatus::Ongoing),
        (3001, SekaiEventStatus::Aggregating),
        (5000, SekaiEventStatus::Ended),
    ] {
        let snapshot = f
            .daemon
            .parser()
            .current_event_with_clock(|| DateTime::from_timestamp_millis(millis).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot.event_status, SekaiEventStatus::Ongoing);
        assert_eq!(snapshot.chapter_statuses[&17].chapter_status, expected);
    }
}

#[tokio::test]
async fn an_unknown_event_type_is_tracked_like_a_plain_event() {
    let mut plain = Fixture::new(TrackerTuning::default());
    let mut unknown = Fixture::new(TrackerTuning::default());
    let path = unknown.root.join("events.json");
    let events = std::fs::read_to_string(&path).unwrap();
    assert!(events.contains(r#""marathon""#));
    std::fs::write(
        &path,
        events.replace(r#""marathon""#, r#""some_future_type""#),
    )
    .unwrap();

    // Running, settling, finalized.
    for now in [1000, 1010, 1600, 2101] {
        let expected = plain.tick(now).await;
        assert_eq!(unknown.tick(now).await, expected, "at {now}");
    }
    assert!(unknown.io.state().flushes > 0);
    assert_eq!(unknown.io.state().flushes, plain.io.state().flushes);
}

#[tokio::test]
async fn a_world_bloom_chapter_of_an_unknown_type_is_left_out() {
    let mut f = Fixture::new(TrackerTuning::default());
    let path = f.root.join("events.json");
    let events = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, events.replace("marathon", "world_bloom")).unwrap();
    std::fs::write(f.root.join("worldBlooms.json"), br#"[
        {"id":1,"eventId":1,"gameCharacterId":17,"chapterNo":1,"chapterStartAt":200,"aggregateAt":1400000,"chapterEndAt":1450000,"isSupplemental":false},
        {"id":2,"eventId":1,"gameCharacterId":18,"worldBloomChapterType":"some_future_type","chapterNo":2,"chapterStartAt":200,"aggregateAt":1400000,"chapterEndAt":1450000,"isSupplemental":false}
    ]"#).unwrap();

    let snapshot = f
        .daemon
        .parser()
        .current_event_with_clock(|| DateTime::from_timestamp(1000, 0).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.chapter_statuses.keys().collect::<Vec<_>>(), [&17]);

    // The rest of the event is still tracked.
    assert!(f.tick(1000).await.contains(&Fetch(1)));
    assert_eq!(f.io.state().flushes, 1);
}

#[tokio::test]
async fn shutdown_retries_failed_chunk_and_rejects_late_ticks() {
    let mut f = Fixture::new(TrackerTuning {
        flush_interval_secs: 300,
        ..Default::default()
    });
    assert_eq!(f.tick(1000).await, [Prepare(1), Fetch(1)]);
    f.io.state().fail_flush = Some(1);
    f.daemon.stop_and_flush().await.unwrap();
    assert_eq!(
        f.io.actions(),
        [
            Begin(1),
            Abort(1),
            Begin(1),
            Commit(1, vec![(1000, 100)]),
            Finish(1, Some("0/2".into())),
            Ranks(1),
            Border("jp-event-1-main-border".into()),
            Notify(1, Some(1))
        ]
    );
    assert!(f.tick(4000).await.is_empty());
}

#[tokio::test]
async fn shutdown_reports_persistent_write_failure_without_publishing() {
    let mut f = Fixture::new(TrackerTuning {
        flush_interval_secs: 300,
        ..Default::default()
    });
    f.tick(1000).await;
    f.io.state().writes_disabled = true;
    assert!(f.daemon.stop_and_flush().await.is_err());
    assert_eq!(f.io.actions(), [Begin(1), Abort(1), Begin(1), Abort(1)]);
}
