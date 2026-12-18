//! The scheduled dynamic profile refresh and the event-driven section refresh:
//! phases, slots, the first run, the catch-up after downtime, the daily window,
//! the concurrency limit, the per-day cap, and what `PROFILE_INPUT` holds.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use analyst::profile::admin;
use analyst::profile::dynamic::{DynamicPlanner, FIRST_RUN_DELAY};
use analyst::profile::events::{EventOutcome, EventRefresh};
use analyst::profile::job::ProfileLauncher;
use analyst::profile::phase::{Phase, Schedule, SCHEDULE_ZONE};
use analyst::profile::queue::Enqueued;
use analyst::profile::scheduler::ProfileScheduler;
use analyst::profile::triggers::{ManualOutcome, ProfileTriggers, DYNAMIC_DISABLED};
use analyst::profile::{validate, ProfileKind, ProfileRunEnd, ProfileSchema};
use analyst::store::RunRecord;
use analyst::{Clock, Store};
use chrono::{DateTime, Duration as Span, TimeZone, Utc};
use common::{utc, FakeProfileLauncher, Settings, World};
use model::generated::SpecialEvent;
use prost::Message;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::Notify;

const INTERVAL: Duration = Duration::from_secs(21 * 24 * 3600);
const SPREAD: Duration = Duration::from_secs(4 * 3600);

fn schedule(window: &str) -> Schedule {
    Schedule::new(INTERVAL, window.parse().expect("window")).expect("schedule")
}

struct Rig {
    world: World,
    planner: DynamicPlanner,
    scheduler: ProfileScheduler,
    launcher: Arc<FakeProfileLauncher>,
    wake: Arc<Notify>,
    schedule: Schedule,
}

impl Rig {
    async fn new(pool: PgPool) -> Rig {
        Rig::with(pool, Settings::default(), schedule("00:00-24:00"), 2).await
    }

    async fn with(pool: PgPool, settings: Settings, schedule: Schedule, slots: u32) -> Rig {
        let world = World::with(pool, utc(2026, 12, 7, 8, 0), settings).await;
        let wake = Arc::new(Notify::new());
        let launcher = Arc::new(FakeProfileLauncher::new());
        let scheduler = ProfileScheduler::new(
            world.store.clone(),
            world.signal.clone(),
            launcher.clone() as Arc<dyn ProfileLauncher>,
            world.clock.clone(),
            slots,
            Duration::from_secs(10),
        );
        let planner = Rig::planner(&world, &wake, schedule);
        Rig {
            world,
            planner,
            scheduler,
            launcher,
            wake,
            schedule,
        }
    }

    fn planner(world: &World, wake: &Arc<Notify>, schedule: Schedule) -> DynamicPlanner {
        DynamicPlanner::new(
            world.store.clone(),
            world.signal.clone(),
            world.clock.clone(),
            wake.clone(),
            schedule,
            SPREAD,
        )
    }

    fn now(&self) -> DateTime<Utc> {
        self.world.clock.now()
    }

    async fn company(&self, ticker: &str) {
        self.world.add_company(ticker, "XSTO").await;
    }

    async fn phase(&self, ticker: &str, phase: Phase) {
        self.world
            .store
            .set_profile_phase(ticker, "XSTO", phase, self.now())
            .await
            .expect("phase");
    }

    async fn phase_of(&self, ticker: &str) -> Phase {
        self.world
            .store
            .profile_phases()
            .await
            .expect("phases")
            .into_iter()
            .find(|((t, _), _)| t == ticker)
            .map(|(_, phase)| phase)
            .expect("a phase")
    }

    async fn static_done(&self, ticker: &str, at: DateTime<Utc>) {
        let store = &self.world.store;
        let kind = ProfileKind::Static;
        let Enqueued::Queued(id) = store
            .enqueue_profile_run(
                ticker,
                "XSTO",
                &kind,
                analyst::profile::Trigger::Manual,
                None,
                at,
            )
            .await
            .expect("queued")
        else {
            panic!("expected a new static run")
        };
        store
            .claim_profile_run(at, &[])
            .await
            .expect("claim")
            .expect("a run");
        let facts = validate(
            ProfileSchema::bundled(),
            &kind.scope(),
            &json!([{"section": "identity", "key": "reporting_currency", "value": "SEK",
                     "source_name": "annual report"}]),
            at,
        )
        .expect("valid");
        store
            .store_profile_upload(id, &facts, &RunRecord::default(), at)
            .await
            .expect("stored");
    }

    async fn dynamic_runs(&self) -> Vec<(String, String, String, DateTime<Utc>)> {
        sqlx::query_as(
            "SELECT ticker, trigger, status, run_after FROM profile_runs
             WHERE kind = 'dynamic' ORDER BY run_after, id",
        )
        .fetch_all(&self.world.analyst)
        .await
        .expect("runs")
    }

    async fn succeed_all_running(&self) {
        sqlx::query(
            "UPDATE profile_runs SET status = 'succeeded', finished_at = $1 WHERE status = 'running'",
        )
        .bind(self.now())
        .execute(&self.world.analyst)
        .await
        .expect("succeeded");
    }

    async fn finish_all_running(&self) {
        for run in self
            .world
            .store
            .running_profile_runs()
            .await
            .expect("running")
        {
            self.world
                .store
                .finish_profile_run(
                    run.id,
                    ProfileRunEnd::Failed,
                    Some("test"),
                    &RunRecord::default(),
                    self.now(),
                )
                .await
                .expect("finished");
        }
    }
}

fn gap(schedule: &Schedule, phase: Phase, from: DateTime<Utc>) -> Span {
    schedule.next_slot(phase, from) - from
}

fn phase_with_next_slot(
    schedule: &Schedule,
    from: DateTime<Utc>,
    wanted: impl Fn(Span) -> bool,
) -> Phase {
    (0..schedule.interval_days)
        .map(|day| Phase {
            day,
            minute: 12 * 60,
        })
        .find(|phase| wanted(gap(schedule, *phase, from)))
        .expect("a phase with such a slot")
}

#[sqlx::test]
async fn every_registered_company_gets_a_phase_once_and_new_ones_do_not_move_it(pool: PgPool) {
    let rig = Rig::new(pool).await;
    for n in 0..30 {
        rig.company(&format!("C{n:02}")).await;
    }
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(report.assigned, 30);
    let before = rig.world.store.profile_phases().await.expect("phases");
    assert_eq!(before.len(), 30);
    assert_eq!(
        rig.planner.pass().await.expect("pass").assigned,
        0,
        "a phase is chosen once"
    );

    for n in 30..45 {
        rig.company(&format!("C{n:02}")).await;
    }
    assert_eq!(rig.planner.pass().await.expect("pass").assigned, 15);
    let after: BTreeMap<_, _> = rig
        .world
        .store
        .profile_phases()
        .await
        .expect("phases")
        .into_iter()
        .collect();
    for (company, phase) in before {
        assert_eq!(after[&company], phase, "{company:?} did not move");
    }
    let mut per_day = vec![0usize; 21];
    for phase in after.values() {
        per_day[phase.day as usize] += 1;
    }
    assert!(
        per_day.iter().max().copied().unwrap_or(0) <= 45usize.div_ceil(21),
        "{per_day:?}"
    );

    let restarted = Rig::planner(&rig.world, &rig.wake, rig.schedule);
    assert_eq!(
        restarted.pass().await.expect("pass").assigned,
        0,
        "a restart keeps the phases"
    );
}

#[sqlx::test]
async fn phases_stay_inside_the_daily_window(pool: PgPool) {
    let window = schedule("09:00-17:00");
    let rig = Rig::with(pool, Settings::default(), window, 2).await;
    for n in 0..42 {
        rig.company(&format!("W{n:02}")).await;
    }
    rig.planner.pass().await.expect("pass");
    let mut per_day: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (_, phase) in rig.world.store.profile_phases().await.expect("phases") {
        assert!(window.window.contains(phase.minute), "{phase:?}");
        let local = window.slot(phase, 0).with_timezone(&SCHEDULE_ZONE);
        let minute = local.format("%H").to_string().parse::<u32>().expect("hour") * 60
            + local
                .format("%M")
                .to_string()
                .parse::<u32>()
                .expect("minute");
        assert!((540..1020).contains(&minute), "the slot is at {local}");
        per_day.entry(phase.day).or_default().push(phase.minute);
    }
    for (day, minutes) in &mut per_day {
        minutes.sort_unstable();
        assert_eq!(minutes.len(), 2);
        assert!(
            minutes[1] - minutes[0] >= 120,
            "day {day} is spread: {minutes:?}"
        );
    }
}

#[sqlx::test]
async fn a_phase_that_no_longer_fits_the_interval_or_window_is_chosen_again(pool: PgPool) {
    let rig = Rig::with(pool, Settings::default(), schedule("08:00-18:00"), 2).await;
    for ticker in ["KEEP", "LONG", "EARLY"] {
        rig.company(ticker).await;
    }
    rig.phase(
        "KEEP",
        Phase {
            day: 4,
            minute: 600,
        },
    )
    .await;
    rig.phase(
        "LONG",
        Phase {
            day: 40,
            minute: 600,
        },
    )
    .await;
    rig.phase("EARLY", Phase { day: 5, minute: 60 }).await;
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(report.assigned, 2);
    assert_eq!(
        rig.phase_of("KEEP").await,
        Phase {
            day: 4,
            minute: 600
        }
    );
    for ticker in ["LONG", "EARLY"] {
        assert!(rig.schedule.fits(rig.phase_of(ticker).await), "{ticker}");
    }
}

#[sqlx::test]
async fn the_first_run_is_at_the_next_slot_when_it_is_within_three_days(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let built = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, built, |gap| {
        gap > Span::hours(2) && gap < Span::days(3)
    });
    rig.phase("ACM", phase).await;
    rig.static_done("ACM", built).await;

    assert_eq!(
        rig.planner.pass().await.expect("pass").first_runs,
        0,
        "not before the slot"
    );
    let slot = rig.schedule.next_slot(phase, built);
    rig.world.clock.set(slot - Span::minutes(1));
    assert_eq!(rig.planner.pass().await.expect("pass").first_runs, 0);
    rig.world.clock.set(slot + Span::minutes(1));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!((report.first_runs, report.queued), (1, 0));
    assert!(notified(&rig.wake).await, "the scheduler is woken");
    let runs = rig.dynamic_runs().await;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].1.as_str(), runs[0].2.as_str()),
        ("schedule", "queued")
    );
    assert_eq!(
        rig.planner.pass().await.expect("pass").first_runs,
        0,
        "queued once"
    );
}

#[sqlx::test]
async fn the_first_run_is_soon_after_the_static_profile_when_the_slot_is_far_away(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let built = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, built, |gap| gap > Span::days(4));
    rig.phase("ACM", phase).await;
    rig.static_done("ACM", built).await;

    assert_eq!(rig.planner.pass().await.expect("pass").first_runs, 0);
    let delay = Span::from_std(FIRST_RUN_DELAY).expect("delay");
    assert!(
        delay <= Span::hours(1),
        "within an hour of the static profile"
    );
    rig.world.clock.set(built + delay + Span::minutes(1));
    assert_eq!(rig.planner.pass().await.expect("pass").first_runs, 1);
    assert_eq!(rig.dynamic_runs().await.len(), 1);
}

#[sqlx::test]
async fn a_company_without_a_static_profile_is_not_refreshed(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    rig.phase(
        "ACM",
        Phase {
            day: 0,
            minute: 600,
        },
    )
    .await;
    rig.world.clock.set(utc(2027, 3, 1, 12, 0));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (report.queued, report.first_runs, report.caught_up),
        (0, 0, 0)
    );
    assert!(rig.dynamic_runs().await.is_empty());
}

#[sqlx::test]
async fn a_company_is_refreshed_at_its_slot_every_interval(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let built = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, built, |gap| {
        gap > Span::hours(2) && gap < Span::days(3)
    });
    rig.phase("ACM", phase).await;
    rig.static_done("ACM", built).await;
    let first = rig.schedule.next_slot(phase, built);
    rig.world.clock.set(first + Span::minutes(1));
    assert_eq!(rig.planner.pass().await.expect("pass").first_runs, 1);
    rig.scheduler.pass().await.expect("started");
    rig.succeed_all_running().await;

    let second = rig.schedule.next_slot(phase, first);
    assert_eq!(second - first, Span::days(21));
    rig.world.clock.set(second - Span::minutes(5));
    assert_eq!(
        rig.planner.pass().await.expect("pass").queued,
        0,
        "not before the slot"
    );
    rig.world.clock.set(second + Span::minutes(2));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (report.queued, report.caught_up),
        (1, 0),
        "within the hour: at once, not a catch-up"
    );
    let runs = rig.dynamic_runs().await;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].3, rig.now(), "queued to run at once");
    assert_eq!(
        rig.planner.pass().await.expect("pass").queued,
        0,
        "once per slot"
    );
}

#[sqlx::test]
async fn slots_that_collide_wait_for_a_free_slot_and_never_run_above_the_limit(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let built = rig.now();
    let tickers = ["A1", "A2", "A3", "A4"];
    let phase = phase_with_next_slot(&rig.schedule, built, |gap| {
        gap > Span::hours(2) && gap < Span::days(3)
    });
    for ticker in tickers {
        rig.company(ticker).await;
        rig.phase(ticker, phase).await;
        rig.static_done(ticker, built).await;
    }
    rig.world
        .clock
        .set(rig.schedule.next_slot(phase, built) + Span::minutes(1));
    assert_eq!(
        rig.planner.pass().await.expect("pass").first_runs,
        4,
        "all four are due"
    );
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 2);
    assert_eq!(
        rig.world
            .store
            .running_profile_count()
            .await
            .expect("count"),
        2
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        0,
        "never above the limit"
    );
    assert_eq!(
        rig.world
            .store
            .profile_queue_depth(rig.now())
            .await
            .expect("depth"),
        2
    );
    rig.finish_all_running().await;
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        2,
        "the rest follow when slots free"
    );
    assert_eq!(rig.launcher.tickers().len(), 4);
}

#[sqlx::test]
async fn a_new_registration_is_not_held_up_by_a_queue_of_refreshes(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let built = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, built, |gap| {
        gap > Span::hours(2) && gap < Span::days(3)
    });
    for ticker in ["D1", "D2", "D3"] {
        rig.company(ticker).await;
        rig.phase(ticker, phase).await;
        rig.static_done(ticker, built).await;
    }
    rig.world
        .clock
        .set(rig.schedule.next_slot(phase, built) + Span::minutes(1));
    rig.planner.pass().await.expect("pass");
    rig.company("NEW").await;
    rig.world
        .store
        .enqueue_profile_run(
            "NEW",
            "XSTO",
            &ProfileKind::Static,
            analyst::profile::Trigger::Registered,
            None,
            rig.now(),
        )
        .await
        .expect("queued");
    rig.scheduler.pass().await.expect("pass");
    assert_eq!(
        rig.launcher.tickers()[0],
        "NEW",
        "a static run goes before the refreshes"
    );
}

fn stale_since(rig: &Rig) -> DateTime<Utc> {
    rig.now() - Span::days(60)
}

async fn downtime(rig: &Rig, count: usize) -> Vec<String> {
    let tickers: Vec<String> = (0..count).map(|n| format!("M{n:02}")).collect();
    let long_ago = stale_since(rig);
    for ticker in &tickers {
        rig.company(ticker).await;
    }
    rig.planner.pass().await.expect("assign");
    for ticker in &tickers {
        rig.static_done(ticker, long_ago).await;
        sqlx::query(
            "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at,
                 finished_at, run_after)
             VALUES ($1, 'XSTO', 'dynamic', 'schedule', 'succeeded', $2, $2, $2, $2)",
        )
        .bind(ticker)
        .bind(long_ago)
        .execute(&rig.world.analyst)
        .await
        .expect("an old dynamic run");
    }
    tickers
}

#[sqlx::test]
async fn slots_missed_during_downtime_run_once_spread_over_the_first_hours(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let tickers = downtime(&rig, 12).await;
    let now = rig.now();
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (report.caught_up, report.queued, report.first_runs),
        (12, 0, 0)
    );

    let runs: Vec<_> = rig
        .dynamic_runs()
        .await
        .into_iter()
        .filter(|(_, _, status, _)| status == "queued")
        .collect();
    assert_eq!(
        runs.len(),
        12,
        "each missed company once, whatever number of slots it missed"
    );
    let offsets: Vec<Span> = runs.iter().map(|(_, _, _, at)| *at - now).collect();
    assert_eq!(offsets[0], Span::zero());
    assert!(
        offsets.windows(2).all(|pair| pair[1] > pair[0]),
        "strictly spread: {offsets:?}"
    );
    assert!(
        offsets.iter().all(|offset| *offset < Span::hours(4)),
        "inside the spread: {offsets:?}"
    );
    assert_eq!(
        offsets[1],
        Span::minutes(20),
        "4h over 12 companies is 20 minutes apart"
    );
    let distinct: HashSet<&String> = runs.iter().map(|(ticker, ..)| ticker).collect();
    assert_eq!(distinct.len(), tickers.len());

    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        1,
        "only the one that is due"
    );
    rig.world.clock.advance(Span::minutes(25));
    rig.finish_all_running().await;
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        1,
        "the next is due 20 minutes after"
    );
    rig.world.clock.advance(Span::minutes(20));
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        1,
        "and the one after that at 40 minutes"
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        0,
        "the next is not due yet"
    );
}

#[sqlx::test]
async fn a_restart_neither_forgets_nor_repeats_a_catch_up(pool: PgPool) {
    let rig = Rig::new(pool).await;
    downtime(&rig, 6).await;
    assert_eq!(rig.planner.pass().await.expect("pass").caught_up, 6);
    rig.world.clock.advance(Span::minutes(90));
    let restarted = Rig::planner(&rig.world, &rig.wake, rig.schedule);
    let report = restarted.pass().await.expect("pass");
    assert_eq!(
        (report.caught_up, report.queued, report.first_runs),
        (0, 0, 0)
    );
    assert_eq!(
        rig.dynamic_runs().await.len(),
        12,
        "6 old runs and 6 queued, not 18"
    );
}

#[sqlx::test]
async fn a_catch_up_is_placed_inside_the_daily_window(pool: PgPool) {
    let window = schedule("08:00-18:00");
    let rig = Rig::with(pool, Settings::default(), window, 2).await;
    rig.world.clock.set(utc(2026, 12, 7, 19, 30));
    downtime(&rig, 8).await;
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(report.caught_up, 8);
    let queued: Vec<_> = rig
        .dynamic_runs()
        .await
        .into_iter()
        .filter(|r| r.2 == "queued")
        .collect();
    let times: Vec<DateTime<Utc>> = queued.iter().map(|r| r.3).collect();
    assert!(
        times.windows(2).all(|pair| pair[1] > pair[0]),
        "still spread when the pod comes back outside the window: {times:?}"
    );
    assert_eq!(
        times[0],
        utc(2026, 12, 8, 7, 0),
        "the first at the next window start (08:00 CET)"
    );
    assert_eq!(
        times[7],
        utc(2026, 12, 8, 10, 30),
        "4h of window time over 8 companies"
    );
    for (_, _, status, at) in queued {
        let local = at.with_timezone(&SCHEDULE_ZONE);
        let minute = local.format("%H").to_string().parse::<u32>().expect("hour") * 60
            + local
                .format("%M")
                .to_string()
                .parse::<u32>()
                .expect("minute");
        assert!((480..1080).contains(&minute), "{status} run at {local}");
    }
}

#[sqlx::test]
async fn the_allowlist_limits_the_schedule(pool: PgPool) {
    let settings = Settings {
        allowlist: vec![("AAA".to_owned(), "XSTO".to_owned())],
        ..Settings::default()
    };
    let rig = Rig::with(pool, settings, schedule("00:00-24:00"), 2).await;
    rig.company("AAA").await;
    rig.company("BBB").await;
    assert_eq!(rig.planner.pass().await.expect("pass").assigned, 1);
    let phases = rig.world.store.profile_phases().await.expect("phases");
    assert_eq!(phases.len(), 1);
    assert_eq!(phases[0].0 .0, "AAA");
}

async fn notified(wake: &Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(50), wake.notified())
        .await
        .is_ok()
}

const RECENT: i64 = 1_796_600_000;

fn announcement(ticker: &str, title: &str, text: &str, id: &str) -> Vec<u8> {
    announcement_at(ticker, title, text, id, RECENT)
}

fn announcement_at(ticker: &str, title: &str, text: &str, id: &str, secs: i64) -> Vec<u8> {
    SpecialEvent {
        ticker: ticker.to_owned(),
        exchange_mic: "XSTO".to_owned(),
        event_type: "company_announcement".to_owned(),
        source: "mfn".to_owned(),
        source_id: id.to_owned(),
        description: title.to_owned(),
        text: text.to_owned(),
        occurred_at_unix_secs: secs,
        ..SpecialEvent::default()
    }
    .encode_to_vec()
}

struct Events {
    world: World,
    refresh: EventRefresh,
    wake: Arc<Notify>,
}

async fn events(pool: PgPool) -> Events {
    let world = World::new(pool, utc(2026, 12, 7, 8, 0)).await;
    let wake = Arc::new(Notify::new());
    let refresh = EventRefresh::new(
        world.store.clone(),
        world.signal.clone(),
        world.clock.clone(),
        wake.clone(),
    );
    Events {
        world,
        refresh,
        wake,
    }
}

async fn section_runs(events: &Events) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT ticker, section, trigger, status FROM profile_runs WHERE kind = 'section' ORDER BY id",
    )
    .fetch_all(&events.world.analyst)
    .await
    .expect("runs")
}

#[sqlx::test]
async fn an_announcement_about_a_management_change_queues_a_section_refresh(pool: PgPool) {
    let events = events(pool).await;
    events.world.add_company("ACM", "XSTO").await;
    let outcome = events
        .refresh
        .on_event(&announcement(
            "ACM",
            "Acme appoints new CFO",
            "Jane Doe joins in March.",
            "n1",
        ))
        .await
        .expect("handled");
    let EventOutcome::Matched(results) = outcome else {
        panic!("expected a match, got {outcome:?}")
    };
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, "management");
    assert!(matches!(results[0].1, Enqueued::Queued(_)));
    assert!(
        notified(&events.wake).await,
        "the scheduler is woken at once"
    );
    assert_eq!(
        section_runs(&events).await,
        vec![(
            "ACM".into(),
            "management".into(),
            "event".into(),
            "queued".into()
        )]
    );
    let run: (String, Option<String>, DateTime<Utc>) = sqlx::query_as(
        "SELECT kind, trigger_key, run_after FROM profile_runs WHERE kind = 'section'",
    )
    .fetch_one(&events.world.analyst)
    .await
    .expect("run");
    assert_eq!(run.1.as_deref(), Some("2026-12-07"));
    assert_eq!(run.2, events.world.clock.now(), "due at once");
}

#[sqlx::test]
async fn an_old_announcement_queues_no_section_run_and_a_new_one_does(pool: PgPool) {
    let events = events(pool).await;
    events.world.add_company("ACM", "XSTO").await;
    let now = events.world.clock.now().timestamp();
    for (index, age_days) in [8, 30, 200].into_iter().enumerate() {
        let old = announcement_at(
            "ACM",
            "Acme appoints new CEO",
            "Jane Doe is the new CEO.",
            &format!("old{index}"),
            now - age_days * 24 * 3600,
        );
        assert_eq!(
            events.refresh.on_event(&old).await.expect("handled"),
            EventOutcome::Ignored("too_old")
        );
    }
    assert!(section_runs(&events).await.is_empty());

    let fresh = announcement_at(
        "ACM",
        "Acme appoints new CEO",
        "Jane Doe is the new CEO.",
        "new",
        now - 3600,
    );
    assert!(matches!(
        events.refresh.on_event(&fresh).await.expect("handled"),
        EventOutcome::Matched(ref r) if matches!(r[0].1, Enqueued::Queued(_))
    ));
}

#[sqlx::test]
async fn one_refresh_per_company_section_and_day(pool: PgPool) {
    let events = events(pool).await;
    events.world.add_company("ACM", "XSTO").await;
    events.world.add_company("OTH", "XSTO").await;
    let board = announcement("ACM", "Board member resigns", "", "n1");
    assert!(matches!(
        events.refresh.on_event(&board).await.expect("handled"),
        EventOutcome::Matched(ref r) if matches!(r[0].1, Enqueued::Queued(_))
    ));
    let twin = announcement("ACM", "Styrelseledamot avgår", "", "n1-sv");
    let capped = events.refresh.on_event(&twin).await.expect("handled");
    let EventOutcome::Matched(results) = capped else {
        panic!("{capped:?}")
    };
    assert!(
        matches!(
            results[0].1,
            Enqueued::AlreadyActive(_) | Enqueued::AlreadyFired
        ),
        "{results:?}"
    );
    assert_eq!(
        section_runs(&events).await.len(),
        1,
        "the language twin queues nothing"
    );

    let mgmt = announcement("ACM", "CEO steps down", "", "n2");
    assert!(matches!(
        events.refresh.on_event(&mgmt).await.expect("handled"),
        EventOutcome::Matched(ref r) if matches!(r[0].1, Enqueued::Queued(_))
    ));
    assert_eq!(
        section_runs(&events).await.len(),
        2,
        "another section is another run"
    );
    assert!(
        matches!(
            events.refresh.on_event(&announcement("OTH", "Board member resigns", "", "n3")).await.expect("handled"),
            EventOutcome::Matched(ref r) if matches!(r[0].1, Enqueued::Queued(_))
        ),
        "another company is another run"
    );

    sqlx::query(
        "UPDATE profile_runs SET status = 'cancelled', finished_at = now() WHERE status = 'queued'",
    )
    .execute(&events.world.analyst)
    .await
    .expect("closed");
    let same_day = events.refresh.on_event(&board).await.expect("handled");
    let EventOutcome::Matched(results) = same_day else {
        panic!("{same_day:?}")
    };
    assert_eq!(
        results[0].1,
        Enqueued::AlreadyFired,
        "the day's cap holds after the run ended"
    );

    events.world.clock.advance(Span::days(1));
    let next_day = events.refresh.on_event(&board).await.expect("handled");
    let EventOutcome::Matched(results) = next_day else {
        panic!("{next_day:?}")
    };
    assert!(
        matches!(results[0].1, Enqueued::Queued(_)),
        "the next day is a new day"
    );
}

#[sqlx::test]
async fn an_announcement_can_queue_both_sections(pool: PgPool) {
    let events = events(pool).await;
    events.world.add_company("ACM", "XSTO").await;
    let outcome = events
        .refresh
        .on_event(&announcement(
            "ACM",
            "Styrelsen utser ny VD och ordförande i styrelsen avgår",
            "",
            "n1",
        ))
        .await
        .expect("handled");
    let EventOutcome::Matched(results) = outcome else {
        panic!("{outcome:?}")
    };
    let sections: Vec<&str> = results.iter().map(|(section, _)| *section).collect();
    assert_eq!(sections, ["board", "management"]);
    assert_eq!(section_runs(&events).await.len(), 2);
}

#[sqlx::test]
async fn events_that_are_not_board_or_management_changes_queue_nothing(pool: PgPool) {
    let events = events(pool).await;
    events.world.add_company("ACM", "XSTO").await;
    let report = SpecialEvent {
        event_type: "quarterly_report".to_owned(),
        ..SpecialEvent::decode(announcement("ACM", "CEO steps down", "", "n1").as_slice())
            .expect("event")
    }
    .encode_to_vec();
    assert_eq!(
        events.refresh.on_event(&report).await.expect("handled"),
        EventOutcome::Ignored("event_type")
    );
    assert_eq!(
        events
            .refresh
            .on_event(&announcement(
                "ACM",
                "Acme wins a major order",
                "Worth 40 MSEK.",
                "n2"
            ))
            .await
            .expect("handled"),
        EventOutcome::NoMatch
    );
    assert_eq!(
        events
            .refresh
            .on_event(&announcement("ACM", "Board approves dividend", "", "n3"))
            .await
            .expect("handled"),
        EventOutcome::NoMatch
    );
    assert_eq!(
        events
            .refresh
            .on_event(&announcement("", "CEO steps down", "", "n4"))
            .await
            .expect("handled"),
        EventOutcome::Ignored("invalid")
    );
    assert_eq!(
        events
            .refresh
            .on_event(b"\xff\xfe junk")
            .await
            .expect("handled"),
        EventOutcome::Ignored("undecodable")
    );
    assert_eq!(
        events
            .refresh
            .on_event(&announcement("GONE", "CEO steps down", "", "n5"))
            .await
            .expect("handled"),
        EventOutcome::NotRegistered
    );
    assert!(section_runs(&events).await.is_empty());
}

#[sqlx::test]
async fn the_event_refresh_stays_inside_the_allowlist(pool: PgPool) {
    let world = World::with(
        pool,
        utc(2026, 12, 7, 8, 0),
        Settings {
            allowlist: vec![("AAA".to_owned(), "XSTO".to_owned())],
            ..Settings::default()
        },
    )
    .await;
    world.add_company("BBB", "XSTO").await;
    let refresh = EventRefresh::new(
        world.store.clone(),
        world.signal.clone(),
        world.clock.clone(),
        Arc::new(Notify::new()),
    );
    assert_eq!(
        refresh
            .on_event(&announcement("BBB", "CEO steps down", "", "n1"))
            .await
            .expect("handled"),
        EventOutcome::NotRegistered
    );
}

async fn released(world: &World, ticker: &str, id: &str, title: &str, at: DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, description, status,
             source, source_id, url, lang, is_correction)
         VALUES ($1, 'XSTO', 'company_announcement', $2, $3, 'occurred', 'mfn', $4, $5, 'en', false)",
    )
    .bind(ticker)
    .bind(at)
    .bind(title)
    .bind(id)
    .bind(format!("https://mfn.se/a/acme/{id}"))
    .execute(&world.signal_writer)
    .await
    .expect("announcement");
}

#[sqlx::test]
async fn a_dynamic_run_is_given_the_announcements_since_the_last_refresh(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    sqlx::query("UPDATE companies SET name = 'Acme AB', mfn_slug = 'acme' WHERE ticker = 'ACM'")
        .execute(&rig.world.signal_writer)
        .await
        .expect("details");
    let now = rig.now();
    released(
        &rig.world,
        "ACM",
        "old",
        "Before the last refresh",
        now - Span::days(30),
    )
    .await;
    released(
        &rig.world,
        "ACM",
        "newer",
        "After the last refresh",
        now - Span::days(10),
    )
    .await;
    released(
        &rig.world,
        "ACM",
        "newest",
        "Yesterday",
        now - Span::days(1),
    )
    .await;
    rig.static_done("ACM", now - Span::days(40)).await;
    sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at,
             finished_at, run_after)
         VALUES ('ACM', 'XSTO', 'dynamic', 'schedule', 'succeeded', $1, $1, $1, $1)",
    )
    .bind(now - Span::days(21))
    .execute(&rig.world.analyst)
    .await
    .expect("the last refresh");
    rig.world
        .store
        .enqueue_profile_run(
            "ACM",
            "XSTO",
            &ProfileKind::Dynamic,
            analyst::profile::Trigger::Schedule,
            None,
            now,
        )
        .await
        .expect("queued");

    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    let (run, input) = rig.launcher.launched().remove(0);
    assert_eq!(run.kind, "dynamic");
    let input: Value = serde_json::from_str(&input).expect("JSON");
    assert_eq!(input["mode"], "dynamic");
    assert_eq!(input["section"], Value::Null);
    assert_eq!(
        input["since"],
        (now - Span::days(21)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let ids: Vec<&str> = input["announcements"]
        .as_array()
        .expect("announcements")
        .iter()
        .map(|a| a["news_id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        ["newest", "newer"],
        "newest first, none from before the last refresh"
    );
    assert_eq!(input["announcements"][0]["title"], "Yesterday");
    assert_eq!(
        input["announcements"][0]["url"],
        "https://mfn.se/a/acme/newest"
    );
    assert_eq!(input["reports"], json!([]));
    assert_eq!(input["company"]["name"], "Acme AB");
    assert_eq!(
        input["current_profile"]["identity"]["reporting_currency"]["value"], "SEK",
        "the current profile is part of the input"
    );
}

#[sqlx::test]
async fn a_company_never_refreshed_is_given_three_months_of_announcements(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.now();
    released(
        &rig.world,
        "ACM",
        "in",
        "Two months ago",
        now - Span::days(60),
    )
    .await;
    released(
        &rig.world,
        "ACM",
        "out",
        "Five months ago",
        now - Span::days(150),
    )
    .await;
    rig.world
        .store
        .enqueue_profile_run(
            "ACM",
            "XSTO",
            &ProfileKind::Dynamic,
            analyst::profile::Trigger::Manual,
            None,
            now,
        )
        .await
        .expect("queued");
    rig.scheduler.pass().await.expect("pass");
    let (_, input) = rig.launcher.launched().remove(0);
    let input: Value = serde_json::from_str(&input).expect("JSON");
    let ids: Vec<&str> = input["announcements"]
        .as_array()
        .expect("announcements")
        .iter()
        .map(|a| a["news_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["in"]);
    assert_eq!(
        input["since"],
        (now - Span::days(90)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
}

#[sqlx::test]
async fn a_section_run_names_its_section_and_counts_from_that_sections_last_refresh(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.now();
    released(
        &rig.world,
        "ACM",
        "a",
        "Three days ago",
        now - Span::days(3),
    )
    .await;
    released(&rig.world, "ACM", "b", "Ten days ago", now - Span::days(10)).await;
    sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, section, trigger, status, queued_at, started_at,
             finished_at, run_after)
         VALUES ('ACM', 'XSTO', 'section', 'board', 'event', 'succeeded', $1, $1, $1, $1),
                ('ACM', 'XSTO', 'section', 'management', 'event', 'succeeded', $2, $2, $2, $2)",
    )
    .bind(now - Span::days(5))
    .bind(now - Span::days(15))
    .execute(&rig.world.analyst)
    .await
    .expect("section runs");
    rig.world
        .store
        .enqueue_profile_run(
            "ACM",
            "XSTO",
            &ProfileKind::Section("board".into()),
            analyst::profile::Trigger::Event,
            Some("2026-12-07"),
            now,
        )
        .await
        .expect("queued");
    rig.scheduler.pass().await.expect("pass");
    let (run, input) = rig.launcher.launched().remove(0);
    assert_eq!(
        (run.kind.as_str(), run.section.as_deref()),
        ("section", Some("board"))
    );
    let input: Value = serde_json::from_str(&input).expect("JSON");
    assert_eq!(
        (input["mode"].as_str(), input["section"].as_str()),
        (Some("section"), Some("board"))
    );
    let ids: Vec<&str> = input["announcements"]
        .as_array()
        .expect("announcements")
        .iter()
        .map(|a| a["news_id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        ["a"],
        "since the board section was last refreshed, 5 days ago"
    );
}

#[sqlx::test]
async fn the_database_allows_one_dynamic_run_and_one_section_run_at_a_time(pool: PgPool) {
    let store = Store::new(pool);
    let now = Utc
        .with_ymd_and_hms(2026, 12, 7, 8, 0, 0)
        .single()
        .expect("instant");
    let schedule = analyst::profile::Trigger::Schedule;
    let dynamic = ProfileKind::Dynamic;
    let first = store
        .enqueue_profile_run("ACM", "XSTO", &dynamic, schedule, None, now)
        .await
        .expect("queued");
    let Enqueued::Queued(id) = first else {
        panic!("{first:?}")
    };
    assert_eq!(
        store
            .enqueue_profile_run("ACM", "XSTO", &dynamic, schedule, None, now)
            .await
            .expect("queued"),
        Enqueued::AlreadyActive(id)
    );
    let board = ProfileKind::Section("board".into());
    let event = analyst::profile::Trigger::Event;
    assert!(matches!(
        store
            .enqueue_profile_run("ACM", "XSTO", &board, event, Some("2026-12-07"), now)
            .await
            .expect("queued"),
        Enqueued::Queued(_)
    ));
    assert!(matches!(
        store
            .enqueue_profile_run(
                "ACM",
                "XSTO",
                &ProfileKind::Section("management".into()),
                event,
                Some("2026-12-07"),
                now
            )
            .await
            .expect("queued"),
        Enqueued::Queued(_)
    ));
    assert_eq!(
        store
            .enqueue_profile_run("ACM", "XSTO", &board, event, Some("2026-12-07"), now)
            .await
            .expect("queued"),
        Enqueued::AlreadyFired
    );
    assert!(
        matches!(
            store
                .enqueue_profile_run(
                    "ACM",
                    "XSTO",
                    &ProfileKind::Static,
                    analyst::profile::Trigger::Manual,
                    None,
                    now
                )
                .await
                .expect("queued"),
            Enqueued::Queued(_)
        ),
        "a static run is another kind"
    );
}

#[sqlx::test]
async fn first_runs_that_are_overdue_are_spread_like_a_catch_up(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let long_ago = rig.now() - Span::days(30);
    for n in 0..10 {
        let ticker = format!("F{n:02}");
        rig.company(&ticker).await;
        rig.static_done(&ticker, long_ago).await;
    }
    let now = rig.now();
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (report.first_runs, report.caught_up, report.queued),
        (0, 10, 0),
        "turning the feature on with old static profiles is a catch-up, not ten runs at once"
    );
    let offsets: Vec<Span> = rig.dynamic_runs().await.iter().map(|r| r.3 - now).collect();
    assert_eq!(offsets.len(), 10);
    assert_eq!(offsets[0], Span::zero());
    assert!(
        offsets.windows(2).all(|pair| pair[1] > pair[0]),
        "{offsets:?}"
    );
    assert!(
        offsets.iter().all(|offset| *offset < Span::hours(4)),
        "{offsets:?}"
    );
    assert_eq!(
        rig.scheduler.pass().await.expect("pass").started,
        1,
        "one is due, not all of them"
    );
    assert_eq!(
        rig.planner.pass().await.expect("pass").caught_up,
        0,
        "queued once"
    );
}

#[sqlx::test]
async fn a_failed_scheduled_run_is_tried_once_more_after_a_backoff(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, now, |gap| {
        gap > Span::days(1) && gap < Span::days(15)
    });
    rig.phase("ACM", phase).await;
    rig.static_done("ACM", now - Span::days(40)).await;
    let queued = now - Span::hours(3);
    let insert = |status: &'static str,
                  key: Option<&'static str>,
                  finished: DateTime<Utc>,
                  queued: DateTime<Utc>| {
        let pool = rig.world.analyst.clone();
        async move {
            sqlx::query(
                "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, trigger_key, status, queued_at,
                     started_at, finished_at, run_after)
                 VALUES ('ACM', 'XSTO', 'dynamic', 'schedule', $1, $2, $4, $4, $3, $4)",
            )
            .bind(key)
            .bind(status)
            .bind(finished)
            .bind(queued)
            .execute(&pool)
            .await
            .expect("run");
        }
    };
    insert("failed", None, now - Span::minutes(30), queued).await;

    assert_eq!(
        rig.planner.pass().await.expect("pass").retried,
        0,
        "not before the backoff"
    );
    rig.world.clock.advance(Span::minutes(31));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(report.retried, 1);
    let key: Option<String> = sqlx::query_scalar(
        "SELECT trigger_key FROM profile_runs WHERE kind = 'dynamic' AND status = 'queued'",
    )
    .fetch_one(&rig.world.analyst)
    .await
    .expect("the retry");
    assert_eq!(key.as_deref(), Some("retry"));
    assert_eq!(
        rig.planner.pass().await.expect("pass").retried,
        0,
        "a queued retry is not queued again"
    );

    sqlx::query(
        "UPDATE profile_runs SET status = 'failed', finished_at = $1 WHERE status = 'queued'",
    )
    .bind(rig.now())
    .execute(&rig.world.analyst)
    .await
    .expect("the retry fails too");
    rig.world.clock.advance(Span::hours(5));
    assert_eq!(
        rig.planner.pass().await.expect("pass").retried,
        0,
        "only once"
    );
    assert_eq!(rig.dynamic_runs().await.len(), 2);

    let slot = rig.schedule.next_slot(phase, rig.now());
    rig.world.clock.set(slot + Span::minutes(3));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (report.queued, report.retried),
        (1, 0),
        "the next slot is a normal run again"
    );
}

#[sqlx::test]
async fn the_next_run_is_the_time_of_the_run_that_is_queued(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let tickers = downtime(&rig, 3).await;
    rig.company("NOSTATIC").await;
    let now = rig.now();
    let (report, _) = rig.planner.plan().await.expect("plan");
    assert_eq!(report.caught_up, 3);
    let (_, next) = rig.planner.plan().await.expect("plan");
    assert_eq!(
        next.len(),
        3,
        "a company without a static profile has no next run"
    );
    let runs = rig.dynamic_runs().await;
    for ((ticker, _), at) in &next {
        let queued = runs
            .iter()
            .find(|r| &r.0 == ticker && r.2 == "queued")
            .expect("a queued run");
        assert_eq!(
            *at, queued.3,
            "{ticker}: the time of its queued catch-up, not its slot 21 days away"
        );
        assert!(*at - now < Span::hours(4));
    }
    assert!(tickers
        .iter()
        .all(|t| next.iter().any(|((n, _), _)| n == t)));
    assert!(next.iter().all(|((ticker, _), _)| ticker != "NOSTATIC"));
}

#[sqlx::test]
async fn an_announcement_refresh_is_not_held_up_by_a_backlog_of_scheduled_ones(pool: PgPool) {
    let rig = Rig::with(pool, Settings::default(), schedule("00:00-24:00"), 1).await;
    let now = rig.now();
    for n in 0..4 {
        let ticker = format!("B{n}");
        rig.company(&ticker).await;
        rig.world
            .store
            .enqueue_profile_run(
                &ticker,
                "XSTO",
                &ProfileKind::Dynamic,
                analyst::profile::Trigger::Schedule,
                None,
                now - Span::hours(2),
            )
            .await
            .expect("queued");
    }
    rig.company("EVT").await;
    rig.world
        .store
        .enqueue_profile_run(
            "EVT",
            "XSTO",
            &ProfileKind::Section("management".into()),
            analyst::profile::Trigger::Event,
            Some("2026-12-07"),
            now,
        )
        .await
        .expect("queued");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    let (run, _) = rig.launcher.launched().remove(0);
    assert_eq!((run.ticker.as_str(), run.kind.as_str()), ("EVT", "section"));
}

fn triggers(rig: &Rig, dynamic: bool) -> ProfileTriggers {
    ProfileTriggers::new(
        rig.world.store.clone(),
        rig.world.signal.clone(),
        rig.world.clock.clone(),
        rig.wake.clone(),
        Duration::from_secs(365 * 24 * 3600),
    )
    .with_dynamic_enabled(dynamic)
}

struct AdminApi {
    base: String,
    client: reqwest::Client,
}

impl AdminApi {
    async fn start(triggers: ProfileTriggers) -> AdminApi {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free port");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(admin::serve(listener, triggers, std::future::pending()));
        AdminApi {
            base,
            client: reqwest::Client::new(),
        }
    }

    async fn post(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.base))
            .send()
            .await
            .expect("the server answers");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

#[sqlx::test]
async fn the_manual_dynamic_route_is_refused_while_dynamic_profiles_are_off(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let off = AdminApi::start(triggers(&rig, false)).await;
    let (status, body) = off.post("/profiles/ACM/XSTO/dynamic").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], DYNAMIC_DISABLED);
    assert_eq!(
        DYNAMIC_DISABLED,
        "dynamic profiles are disabled (PROFILE_DYNAMIC_ENABLED)"
    );
    let (status, body) = off.post("/profiles/NOPE/XSTO/dynamic").await;
    assert_eq!(
        status, 409,
        "refused before the company is looked up: {body}"
    );
    let queued: (i64,) = sqlx::query_as("SELECT count(*) FROM profile_runs")
        .fetch_one(&rig.world.analyst)
        .await
        .expect("count");
    assert_eq!(queued.0, 0, "nothing was queued");
    let (status, _) = off.post("/profiles/ACM/XSTO/static").await;
    assert_eq!(status, 202, "the static run is not behind that setting");

    let on = AdminApi::start(triggers(&rig, true)).await;
    let (status, body) = on.post("/profiles/ACM/XSTO/dynamic").await;
    assert_eq!(status, 202, "{body}");
    let run = rig
        .world
        .store
        .profile_run(body["run_id"].as_i64().expect("a run id"))
        .await
        .expect("run")
        .expect("exists");
    assert_eq!(
        (run.kind.as_str(), run.trigger.as_str()),
        ("dynamic", "manual")
    );
    let (status, again) = on.post("/profiles/ACM/XSTO/dynamic").await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["status"], "already_active");
    assert_eq!(
        triggers(&rig, false)
            .request_dynamic("ACM", "XSTO")
            .await
            .expect("handled"),
        ManualOutcome::Disabled
    );
}

#[sqlx::test]
async fn a_manual_run_starts_before_a_catch_up_backlog(pool: PgPool) {
    let rig = Rig::with(pool, Settings::default(), schedule("00:00-24:00"), 1).await;
    let now = rig.now();
    for n in 0..4 {
        let ticker = format!("B{n}");
        rig.company(&ticker).await;
        rig.world
            .store
            .enqueue_profile_run(
                &ticker,
                "XSTO",
                &ProfileKind::Dynamic,
                analyst::profile::Trigger::Schedule,
                None,
                now - Span::hours(3),
            )
            .await
            .expect("queued");
    }
    rig.company("ASKED").await;
    let outcome = triggers(&rig, true)
        .request_dynamic("ASKED", "XSTO")
        .await
        .expect("handled");
    assert!(matches!(outcome, ManualOutcome::Queued(_)), "{outcome:?}");
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    let (run, _) = rig.launcher.launched().remove(0);
    assert_eq!(
        (run.ticker.as_str(), run.trigger.as_str()),
        ("ASKED", "manual"),
        "a person who asks for a refresh does not wait behind the backlog"
    );
    rig.succeed_all_running().await;
    assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
    assert_eq!(rig.launcher.launched()[1].0.trigger, "schedule");
}

#[sqlx::test]
async fn static_runs_and_event_runs_keep_their_place_in_the_order(pool: PgPool) {
    let rig = Rig::with(pool, Settings::default(), schedule("00:00-24:00"), 1).await;
    let now = rig.now();
    for ticker in ["SCHED", "SECT", "EVT", "MAN", "STAT"] {
        rig.company(ticker).await;
    }
    let schedule = analyst::profile::Trigger::Schedule;
    let store = &rig.world.store;
    store
        .enqueue_profile_run(
            "SCHED",
            "XSTO",
            &ProfileKind::Dynamic,
            schedule,
            None,
            now - Span::hours(5),
        )
        .await
        .expect("queued");
    store
        .enqueue_profile_run(
            "SECT",
            "XSTO",
            &ProfileKind::Section("board".into()),
            schedule,
            None,
            now - Span::hours(4),
        )
        .await
        .expect("queued");
    store
        .enqueue_profile_run(
            "EVT",
            "XSTO",
            &ProfileKind::Section("board".into()),
            analyst::profile::Trigger::Event,
            Some("2026-12-07"),
            now - Span::hours(2),
        )
        .await
        .expect("queued");
    store
        .enqueue_profile_run(
            "MAN",
            "XSTO",
            &ProfileKind::Dynamic,
            analyst::profile::Trigger::Manual,
            None,
            now - Span::hours(1),
        )
        .await
        .expect("queued");
    store
        .enqueue_profile_run(
            "STAT",
            "XSTO",
            &ProfileKind::Static,
            analyst::profile::Trigger::Registered,
            None,
            now,
        )
        .await
        .expect("queued");
    let mut order = Vec::new();
    for _ in 0..5 {
        assert_eq!(rig.scheduler.pass().await.expect("pass").started, 1);
        rig.succeed_all_running().await;
        order.push(rig.launcher.tickers().last().cloned().expect("a launch"));
    }
    assert_eq!(
        order,
        ["STAT", "EVT", "MAN", "SECT", "SCHED"],
        "static, then asked for or caused by an announcement (oldest first), then other sections, then scheduled"
    );
}

#[sqlx::test]
async fn two_concurrent_manual_requests_give_one_run(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let triggers = triggers(&rig, true);
    for n in 0..6 {
        let ticker = format!("R{n}");
        rig.company(&ticker).await;
        let (first, second) = tokio::join!(
            triggers.request_dynamic(&ticker, "XSTO"),
            triggers.request_dynamic(&ticker, "XSTO")
        );
        let (first, second) = (first.expect("handled"), second.expect("handled"));
        let queued: Vec<i64> = [first, second]
            .iter()
            .filter_map(|o| match o {
                ManualOutcome::Queued(id) => Some(*id),
                _ => None,
            })
            .collect();
        let active: Vec<i64> = [first, second]
            .iter()
            .filter_map(|o| match o {
                ManualOutcome::AlreadyActive(id) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(
            (queued.len(), active.len()),
            (1, 1),
            "{ticker}: {first:?} {second:?}"
        );
        assert_eq!(
            queued[0], active[0],
            "the second answers with the first's run"
        );
    }
    let runs: (i64,) = sqlx::query_as("SELECT count(*) FROM profile_runs WHERE kind = 'dynamic'")
        .fetch_one(&rig.world.analyst)
        .await
        .expect("count");
    assert_eq!(runs.0, 6, "one run per company");
}

#[sqlx::test]
async fn the_planner_leaves_a_company_alone_while_its_manual_run_is_active(pool: PgPool) {
    let rig = Rig::new(pool).await;
    rig.company("ACM").await;
    let now = rig.now();
    let phase = phase_with_next_slot(&rig.schedule, now, |gap| {
        gap > Span::days(2) && gap < Span::days(15)
    });
    rig.phase("ACM", phase).await;
    rig.static_done("ACM", now - Span::days(40)).await;
    let last_scheduled = now - Span::days(30);
    sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at,
             finished_at, run_after)
         VALUES ('ACM', 'XSTO', 'dynamic', 'schedule', 'succeeded', $1, $1, $1, $1)",
    )
    .bind(last_scheduled)
    .execute(&rig.world.analyst)
    .await
    .expect("the last scheduled refresh");
    let (_, slot) = rig.schedule.latest_slot(phase, now);
    assert!(
        slot > last_scheduled && slot < now,
        "a slot has come due since the last refresh"
    );
    rig.world.clock.set(slot + Span::minutes(2));

    let outcome = triggers(&rig, true)
        .request_dynamic("ACM", "XSTO")
        .await
        .expect("handled");
    assert!(matches!(outcome, ManualOutcome::Queued(_)), "{outcome:?}");
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        (
            report.queued,
            report.caught_up,
            report.first_runs,
            report.retried,
            report.already_active
        ),
        (0, 0, 0, 0, 0),
        "the planner does not touch a company with a manual run queued or running"
    );
    assert_eq!(
        rig.dynamic_runs()
            .await
            .iter()
            .filter(|r| r.1 == "schedule")
            .count(),
        1,
        "no scheduled run was added"
    );
    assert_eq!(
        rig.phase_of("ACM").await,
        phase,
        "a manual run does not move the phase"
    );

    sqlx::query(
        "UPDATE profile_runs SET status = 'succeeded', finished_at = $1 WHERE trigger = 'manual' AND kind = 'dynamic'",
    )
    .bind(rig.now())
    .execute(&rig.world.analyst)
    .await
    .expect("the manual run succeeds");
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        report.queued, 1,
        "the slot that was due waits for the manual run and is queued after it"
    );
    assert_eq!(rig.phase_of("ACM").await, phase);

    sqlx::query(
        "UPDATE profile_runs SET status = 'succeeded', finished_at = $1 WHERE status = 'queued'",
    )
    .bind(rig.now())
    .execute(&rig.world.analyst)
    .await
    .expect("the scheduled run succeeds");
    let next = rig.schedule.next_slot(phase, rig.now());
    rig.world.clock.set(next - Span::days(1));
    sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, trigger, status, queued_at, started_at,
             finished_at, run_after)
         VALUES ('ACM', 'XSTO', 'dynamic', 'manual', 'succeeded', $1, $1, $1, $1)",
    )
    .bind(rig.now())
    .execute(&rig.world.analyst)
    .await
    .expect("a manual refresh the day before the next slot");
    rig.world.clock.set(next + Span::minutes(2));
    let report = rig.planner.pass().await.expect("pass");
    assert_eq!(
        report.queued, 1,
        "a successful manual run does not cancel the next scheduled one"
    );
    assert_eq!(rig.phase_of("ACM").await, phase);
}

#[sqlx::test]
async fn last_dynamic_counts_a_section_refresh_too(pool: PgPool) {
    let rig = Rig::new(pool).await;
    let store = &rig.world.store;
    sqlx::query(
        "INSERT INTO profile_runs (ticker, exchange_mic, kind, section, trigger, status, queued_at, started_at,
             finished_at, run_after)
         VALUES ('ACM', 'XSTO', 'static', NULL, 'registered', 'succeeded', $1, $1, $1, $1),
                ('ACM', 'XSTO', 'dynamic', NULL, 'schedule', 'succeeded', $2, $2, $2, $2),
                ('ACM', 'XSTO', 'section', 'board', 'event', 'succeeded', $3, $3, $3, $3),
                ('ACM', 'XSTO', 'section', 'board', 'event', 'failed', $4, $4, $4, $4)",
    )
    .bind(utc(2026, 11, 1, 0, 0))
    .bind(utc(2026, 11, 20, 0, 0))
    .bind(utc(2026, 11, 25, 0, 0))
    .bind(utc(2026, 11, 28, 0, 0))
    .execute(&rig.world.analyst)
    .await
    .expect("runs");
    let last = |kind: &'static str, until: Option<DateTime<Utc>>| {
        let store = store.clone();
        async move {
            store
                .last_profile_success("ACM", "XSTO", kind, until)
                .await
                .expect("last")
        }
    };
    assert_eq!(
        last("dynamic", None).await,
        Some(utc(2026, 11, 25, 0, 0)),
        "the section refresh is newer"
    );
    assert_eq!(
        last("dynamic", Some(utc(2026, 11, 22, 0, 0))).await,
        Some(utc(2026, 11, 20, 0, 0)),
        "not after the as_of"
    );
    assert_eq!(
        last("static", None).await,
        Some(utc(2026, 11, 1, 0, 0)),
        "static is its own kind"
    );
    assert_eq!(last("section", None).await, Some(utc(2026, 11, 25, 0, 0)));
}
