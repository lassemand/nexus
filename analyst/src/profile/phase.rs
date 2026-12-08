//! The schedule of the dynamic profile refresh: where in the interval each
//! company's runs fall, and when its slots are.
//!
//! A company has a **phase**: a day inside the interval and a minute of the
//! local day inside the daily window. Its slots are that minute on day `phase
//! + k * interval` counted from a fixed origin, in the schedule's time zone.
//!
//! A phase is chosen once ([`assign_phase`]) and stored, so adding a company
//! never moves another. It starts from a hash of `ticker:mic` (a company's
//! preferred day), and takes the first day from there that has the fewest
//! companies, so with `N` companies and `D` days no day has more than
//! `ceil(N / D)`. Inside the day the minute is the middle of the widest gap
//! between the companies already there and the window's edges, so the runs of
//! a day are spread over the window.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use sha2::{Digest, Sha256};

/// The time zone of the daily window and of the slots' local days.
pub const SCHEDULE_ZONE: Tz = chrono_tz::Europe::Stockholm;

/// A Monday; the slots of every company are counted from here.
pub const ORIGIN: NaiveDate = match NaiveDate::from_ymd_opt(2026, 1, 5) {
    Some(date) => date,
    None => panic!("the origin is a valid date"),
};

const DAY_MINUTES: u32 = 24 * 60;

/// Why a schedule setting is not usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleError(pub String);

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScheduleError {}

/// The hours of the local day in which scheduled runs are placed: `HH:MM-HH:MM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyWindow {
    /// The first minute of the window.
    pub start: u32,
    /// The minute the window ends at (exclusive); at most 1440.
    pub end: u32,
}

impl DailyWindow {
    /// The whole day.
    pub const ALL_DAY: DailyWindow = DailyWindow {
        start: 0,
        end: DAY_MINUTES,
    };

    /// Whether `minute` of the local day is inside the window.
    pub fn contains(&self, minute: u32) -> bool {
        minute >= self.start && minute < self.end
    }
}

fn minutes(text: &str) -> Option<u32> {
    let (hours, mins) = text.trim().split_once(':')?;
    let (hours, mins): (u32, u32) = (hours.parse().ok()?, mins.parse().ok()?);
    (mins < 60 && (hours < 24 || (hours == 24 && mins == 0))).then_some(hours * 60 + mins)
}

impl FromStr for DailyWindow {
    type Err = ScheduleError;

    fn from_str(text: &str) -> Result<DailyWindow, ScheduleError> {
        let bad = || {
            ScheduleError(format!(
                "`{text}` is not a daily window HH:MM-HH:MM that ends after it starts"
            ))
        };
        let (start, end) = text.split_once('-').ok_or_else(bad)?;
        let (start, end) = (
            minutes(start).ok_or_else(bad)?,
            minutes(end).ok_or_else(bad)?,
        );
        if start >= end || start >= DAY_MINUTES {
            return Err(bad());
        }
        Ok(DailyWindow { start, end })
    }
}

impl fmt::Display for DailyWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start / 60,
            self.start % 60,
            self.end / 60,
            self.end % 60
        )
    }
}

/// Where in the interval a company's runs fall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Phase {
    /// The day inside the interval, from 0.
    pub day: u32,
    /// The minute of the local day.
    pub minute: u32,
}

/// The interval and the window of the dynamic refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// The refresh interval in whole days.
    pub interval_days: u32,
    /// The hours slots are placed in.
    pub window: DailyWindow,
}

impl Schedule {
    /// A schedule of `interval` (a whole number of days, at least one) and `window`.
    pub fn new(
        interval: std::time::Duration,
        window: DailyWindow,
    ) -> Result<Schedule, ScheduleError> {
        let day = std::time::Duration::from_secs(24 * 3600);
        if interval < day
            || !interval.as_secs().is_multiple_of(day.as_secs())
            || interval.subsec_nanos() != 0
        {
            return Err(ScheduleError(format!(
                "the interval {interval:?} is not a whole number of days"
            )));
        }
        let days = u32::try_from(interval.as_secs() / day.as_secs())
            .map_err(|_| ScheduleError("the interval is too long".to_owned()))?;
        Ok(Schedule {
            interval_days: days,
            window,
        })
    }

    /// The interval in seconds.
    pub fn interval_seconds(&self) -> i64 {
        i64::from(self.interval_days) * 24 * 3600
    }

    /// Whether `phase` fits this interval and window.
    pub fn fits(&self, phase: Phase) -> bool {
        phase.day < self.interval_days && self.window.contains(phase.minute)
    }

    fn local_instant(&self, date: NaiveDate, minute: u32) -> DateTime<Utc> {
        let time = NaiveTime::from_hms_opt((minute / 60).min(23), minute % 60, 0)
            .unwrap_or(NaiveTime::MIN);
        let naive = date.and_time(time);
        SCHEDULE_ZONE
            .from_local_datetime(&naive)
            .earliest()
            .or_else(|| {
                SCHEDULE_ZONE
                    .from_local_datetime(&(naive + Duration::hours(1)))
                    .earliest()
            })
            .map(|local| local.with_timezone(&Utc))
            .unwrap_or_else(|| naive.and_utc())
    }

    /// The instant of `phase`'s slot number `k`.
    pub fn slot(&self, phase: Phase, k: i64) -> DateTime<Utc> {
        let days = i64::from(phase.day) + k * i64::from(self.interval_days);
        self.local_instant(ORIGIN + Duration::days(days), phase.minute)
    }

    /// The newest slot of `phase` at or before `t`.
    pub fn latest_slot(&self, phase: Phase, t: DateTime<Utc>) -> (i64, DateTime<Utc>) {
        let local_day = t.with_timezone(&SCHEDULE_ZONE).date_naive();
        let days = (local_day - ORIGIN).num_days();
        let mut k = (days - i64::from(phase.day)).div_euclid(i64::from(self.interval_days));
        while self.slot(phase, k) > t {
            k -= 1;
        }
        while self.slot(phase, k + 1) <= t {
            k += 1;
        }
        (k, self.slot(phase, k))
    }

    /// The first slot of `phase` after `t`.
    pub fn next_slot(&self, phase: Phase, t: DateTime<Utc>) -> DateTime<Utc> {
        let (k, _) = self.latest_slot(phase, t);
        self.slot(phase, k + 1)
    }

    /// The instant `offset` of **window time** after `from`: only the hours
    /// inside the daily window count, so an offset that runs past the end of
    /// a day's window carries over to the start of the next day's. `from` is
    /// first moved into the window. With the whole day as the window this is
    /// `from + offset`.
    pub fn add_window_time(
        &self,
        from: DateTime<Utc>,
        offset: std::time::Duration,
    ) -> DateTime<Utc> {
        let mut at = self.into_window(from);
        let mut left = Duration::from_std(offset).unwrap_or_else(|_| Duration::days(365));
        for _ in 0..4000 {
            let local_day = at.with_timezone(&SCHEDULE_ZONE).date_naive();
            let end_day = if self.window.end >= DAY_MINUTES {
                local_day + Duration::days(1)
            } else {
                local_day
            };
            let end = self.local_instant(end_day, self.window.end % DAY_MINUTES);
            let available = end - at;
            if left < available {
                return at + left;
            }
            left -= available;
            at = self.local_instant(local_day + Duration::days(1), self.window.start);
        }
        at
    }

    /// `t`, or the start of the next window if `t` is outside the window.
    pub fn into_window(&self, t: DateTime<Utc>) -> DateTime<Utc> {
        let local = t.with_timezone(&SCHEDULE_ZONE);
        let minute = local.format("%H").to_string().parse::<u32>().unwrap_or(0) * 60
            + local.format("%M").to_string().parse::<u32>().unwrap_or(0);
        if self.window.contains(minute) {
            return t;
        }
        let date = local.date_naive();
        let date = if minute < self.window.start {
            date
        } else {
            date + Duration::days(1)
        };
        self.local_instant(date, self.window.start)
    }
}

/// A hash of `key` that does not change between releases: the first eight
/// bytes of its SHA-256.
pub fn stable_hash(key: &str) -> u64 {
    let digest = Sha256::digest(key.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

/// The phase for the company `key` (`ticker:mic`), given the phases `existing`
/// companies already have. Phases that do not fit `schedule` are ignored.
pub fn assign_phase(key: &str, schedule: &Schedule, existing: &[Phase]) -> Phase {
    let days = schedule.interval_days as usize;
    let mut load = vec![0usize; days];
    for phase in existing.iter().filter(|phase| schedule.fits(**phase)) {
        load[phase.day as usize] += 1;
    }
    let lightest = load.iter().copied().min().unwrap_or(0);
    let start = (stable_hash(key) % days as u64) as usize;
    let day = (0..days)
        .map(|step| (start + step) % days)
        .find(|day| load[*day] == lightest)
        .unwrap_or(start);

    let mut taken: Vec<u32> = existing
        .iter()
        .filter(|phase| schedule.fits(**phase) && phase.day as usize == day)
        .map(|phase| phase.minute)
        .collect();
    taken.sort_unstable();
    let mut edges = vec![schedule.window.start];
    edges.extend(taken);
    edges.push(schedule.window.end);
    let (from, to) = edges
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .max_by_key(|(from, to)| (to - from, std::cmp::Reverse(*from)))
        .unwrap_or((schedule.window.start, schedule.window.end));
    let minute = (from + (to - from) / 2).min(schedule.window.end.saturating_sub(1));
    Phase {
        day: day as u32,
        minute,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    fn schedule(window: &str) -> Schedule {
        Schedule::new(
            std::time::Duration::from_secs(21 * 24 * 3600),
            window.parse().expect("a window"),
        )
        .expect("a schedule")
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .single()
            .expect("valid instant")
    }

    fn assign_all(count: usize, schedule: &Schedule) -> Vec<Phase> {
        let mut phases = Vec::new();
        for n in 0..count {
            let phase = assign_phase(&format!("C{n}:XSTO"), schedule, &phases);
            phases.push(phase);
        }
        phases
    }

    #[test]
    fn windows_parse_and_reject() {
        assert_eq!(
            "00:00-24:00".parse::<DailyWindow>().expect("window"),
            DailyWindow::ALL_DAY
        );
        let window: DailyWindow = "08:30-17:00".parse().expect("window");
        assert_eq!((window.start, window.end), (510, 1020));
        assert_eq!(window.to_string(), "08:30-17:00");
        assert!(window.contains(510) && window.contains(1019) && !window.contains(1020));
        for bad in [
            "",
            "08:00",
            "17:00-08:00",
            "08:00-08:00",
            "8-17",
            "08:60-17:00",
            "08:00-24:01",
            "24:00-24:00",
            "08:00-25:00",
            "a-b",
        ] {
            assert!(bad.parse::<DailyWindow>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_interval_is_a_whole_number_of_days() {
        let window = DailyWindow::ALL_DAY;
        let days = |secs| Schedule::new(std::time::Duration::from_secs(secs), window);
        assert_eq!(days(21 * 86_400).expect("21d").interval_days, 21);
        assert_eq!(days(86_400).expect("1d").interval_days, 1);
        assert!(days(3600).is_err());
        assert!(days(86_400 + 1).is_err());
        assert!(days(0).is_err());
    }

    #[test]
    fn forty_companies_over_twenty_one_days_stay_within_the_per_day_bound() {
        let schedule = schedule("00:00-24:00");
        let phases = assign_all(40, &schedule);
        let mut per_day: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for phase in &phases {
            per_day.entry(phase.day).or_default().push(phase.minute);
        }
        let bound = 40usize.div_ceil(21) + 1;
        assert_eq!(per_day.len(), 21, "every day has a run");
        for (day, minutes) in &mut per_day {
            assert!(minutes.len() <= bound, "day {day} has {}", minutes.len());
            assert!(minutes.len() <= 2, "balanced: ceil(40 / 21) is 2");
            minutes.sort_unstable();
            for pair in minutes.windows(2) {
                assert!(
                    pair[1] - pair[0] >= 6 * 60,
                    "runs of day {day} are spread: {minutes:?}"
                );
            }
        }
    }

    #[test]
    fn the_day_is_balanced_whatever_the_count() {
        let schedule = schedule("00:00-24:00");
        for count in [1, 7, 21, 22, 63, 100, 250] {
            let phases = assign_all(count, &schedule);
            let mut per_day = vec![0usize; 21];
            for phase in &phases {
                per_day[phase.day as usize] += 1;
            }
            let (min, max) = (
                per_day.iter().min().copied().unwrap_or(0),
                per_day.iter().max().copied().unwrap_or(0),
            );
            assert!(max - min <= 1, "{count}: {per_day:?}");
            assert!(max <= count.div_ceil(21), "{count}: {per_day:?}");
        }
    }

    #[test]
    fn a_new_company_leaves_the_others_where_they_are() {
        let schedule = schedule("00:00-24:00");
        let mut phases = assign_all(30, &schedule);
        let before = phases.clone();
        let added = assign_phase("NEW:XSTO", &schedule, &phases);
        phases.push(added);
        assert_eq!(
            &phases[..30],
            &before[..],
            "assigning one more changes no existing phase"
        );
        assert_eq!(
            assign_phase("NEW:XSTO", &schedule, &before),
            added,
            "the same company and the same others give the same phase"
        );
    }

    #[test]
    fn a_company_starts_looking_at_the_day_its_hash_gives() {
        let schedule = schedule("00:00-24:00");
        let mut starts = HashSet::new();
        for n in 0..200 {
            let key = format!("T{n}:XSTO");
            let phase = assign_phase(&key, &schedule, &[]);
            assert_eq!(u64::from(phase.day), stable_hash(&key) % 21, "{key}");
            starts.insert(phase.day);
        }
        assert_eq!(starts.len(), 21, "the hash reaches every day");
        assert_eq!(stable_hash("ACM:XSTO"), stable_hash("ACM:XSTO"));
        assert_ne!(stable_hash("ACM:XSTO"), stable_hash("ACM:XHEL"));
    }

    #[test]
    fn slots_stay_inside_the_window_and_are_spread_in_it() {
        let schedule = schedule("08:00-18:00");
        let phases = assign_all(63, &schedule);
        for phase in &phases {
            assert!(schedule.window.contains(phase.minute), "{phase:?}");
            let slot = schedule.slot(*phase, 0).with_timezone(&SCHEDULE_ZONE);
            let local = slot.format("%H:%M").to_string();
            assert!(
                ("08:00".to_owned().."18:00".to_owned()).contains(&local),
                "{local}"
            );
        }
        let mut per_day: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for phase in &phases {
            per_day.entry(phase.day).or_default().push(phase.minute);
        }
        for (day, minutes) in &mut per_day {
            assert_eq!(minutes.len(), 3);
            minutes.sort_unstable();
            for pair in minutes.windows(2) {
                assert!(pair[1] - pair[0] >= 150, "day {day}: {minutes:?}");
            }
            assert!(
                minutes[0] - 480 >= 120 && 1080 - minutes[2] >= 120,
                "day {day}: {minutes:?}"
            );
        }
    }

    #[test]
    fn a_phase_that_does_not_fit_is_ignored_and_not_assigned() {
        let schedule = schedule("08:00-18:00");
        let stray = [
            Phase {
                day: 40,
                minute: 600,
            },
            Phase {
                day: 2,
                minute: 100,
            },
        ];
        let phase = assign_phase("A:XSTO", &schedule, &stray);
        assert!(schedule.fits(phase));
        assert!(!schedule.fits(stray[0]) && !schedule.fits(stray[1]));
    }

    #[test]
    fn slots_are_the_phase_every_interval_in_local_time() {
        let schedule = schedule("00:00-24:00");
        let phase = Phase {
            day: 3,
            minute: 9 * 60 + 30,
        };
        assert_eq!(
            schedule.slot(phase, 0),
            at(2026, 1, 8, 8, 30),
            "Thursday 9:30 CET"
        );
        assert_eq!(schedule.slot(phase, 1), at(2026, 1, 29, 8, 30));
        assert_eq!(
            schedule.slot(phase, 6),
            at(2026, 5, 14, 7, 30),
            "9:30 CEST in May"
        );
        assert_eq!(schedule.slot(phase, -1), at(2025, 12, 18, 8, 30));
    }

    #[test]
    fn the_latest_and_next_slot_around_an_instant() {
        let schedule = schedule("00:00-24:00");
        let phase = Phase {
            day: 3,
            minute: 9 * 60 + 30,
        };
        let slot = at(2026, 1, 29, 8, 30);
        assert_eq!(
            schedule.latest_slot(phase, slot),
            (1, slot),
            "a slot is at or before itself"
        );
        assert_eq!(
            schedule.latest_slot(phase, slot + Duration::minutes(59)).1,
            slot
        );
        assert_eq!(
            schedule.latest_slot(phase, slot - Duration::seconds(1)).1,
            at(2026, 1, 8, 8, 30)
        );
        assert_eq!(schedule.next_slot(phase, slot), at(2026, 2, 19, 8, 30));
        assert_eq!(schedule.next_slot(phase, slot - Duration::seconds(1)), slot);
        let before_origin = at(2025, 6, 1, 0, 0);
        let (_, latest) = schedule.latest_slot(phase, before_origin);
        assert!(
            latest <= before_origin && schedule.next_slot(phase, before_origin) > before_origin
        );
    }

    #[test]
    fn a_slot_in_the_spring_gap_moves_an_hour() {
        let schedule = schedule("00:00-24:00");
        let phase = Phase {
            day: 84 % 21,
            minute: 2 * 60 + 30,
        };
        let day = ORIGIN + Duration::days(i64::from(phase.day) + 21 * 5);
        let slot = schedule.slot(phase, 5);
        let local = slot.with_timezone(&SCHEDULE_ZONE);
        assert_eq!(local.date_naive(), day);
        assert!(local.format("%H:%M").to_string().as_str() >= "02:30");
    }

    #[test]
    fn window_time_skips_the_hours_outside_the_window() {
        let hours = |h: u64| std::time::Duration::from_secs(h * 3600);
        let day = schedule("08:00-18:00");
        let night = at(2026, 6, 10, 17, 30);
        assert_eq!(
            day.add_window_time(night, hours(0)),
            at(2026, 6, 11, 6, 0),
            "moved into the window"
        );
        assert_eq!(day.add_window_time(night, hours(1)), at(2026, 6, 11, 7, 0));
        let morning = at(2026, 6, 10, 6, 0);
        assert_eq!(
            day.add_window_time(morning, hours(4)),
            at(2026, 6, 10, 10, 0)
        );
        assert_eq!(
            day.add_window_time(morning, hours(10)),
            at(2026, 6, 11, 6, 0),
            "the end of the window is the next start"
        );
        assert_eq!(
            day.add_window_time(morning, hours(11)),
            at(2026, 6, 11, 7, 0)
        );
        assert_eq!(
            day.add_window_time(morning, hours(25)),
            at(2026, 6, 12, 11, 0),
            "two full windows and five hours"
        );
        let all = schedule("00:00-24:00");
        assert_eq!(
            all.add_window_time(morning, hours(30)),
            morning + Duration::hours(30)
        );
        let times: Vec<_> = (0..8)
            .map(|i| day.add_window_time(night, std::time::Duration::from_secs(4 * 3600 * i / 8)))
            .collect();
        assert!(times.windows(2).all(|pair| pair[1] > pair[0]), "{times:?}");
        assert_eq!(times[0], at(2026, 6, 11, 6, 0));
        assert_eq!(times[7], at(2026, 6, 11, 9, 30));
    }

    #[test]
    fn a_time_outside_the_window_moves_to_its_start() {
        let schedule = schedule("08:00-18:00");
        let inside = at(2026, 6, 10, 8, 0);
        assert_eq!(
            schedule.into_window(inside),
            inside,
            "08:00 CEST is 06:00 UTC and inside"
        );
        let night = at(2026, 6, 10, 22, 30);
        assert_eq!(schedule.into_window(night), at(2026, 6, 11, 6, 0));
        let early = at(2026, 6, 10, 3, 0);
        assert_eq!(schedule.into_window(early), at(2026, 6, 10, 6, 0));
    }
}
