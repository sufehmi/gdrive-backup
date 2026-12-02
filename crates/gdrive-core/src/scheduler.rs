//! Backup scheduling.
//!
//! The scheduler computes the next run from the persisted configuration and is
//! re-evaluated after every run, so a schedule changed in the UI takes effect
//! immediately — the settings are read from disk on every execution.

use chrono::{DateTime, Datelike, Duration, Local, Timelike, Weekday};

use crate::config::{parse_hhmm, weekday_index, Frequency, ScheduleConfig};

/// Result of a scheduling decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextRun {
    pub at: DateTime<Local>,
    pub reason: String,
}

impl NextRun {
    pub fn in_seconds(&self, now: DateTime<Local>) -> i64 {
        (self.at - now).num_seconds()
    }
}

/// Compute the next run time for the given configuration.
pub fn next_run(schedule: &ScheduleConfig, now: DateTime<Local>) -> Option<NextRun> {
    if !schedule.enabled || schedule.frequency == Frequency::Manual {
        return None;
    }
    match schedule.frequency {
        Frequency::Manual => None,
        Frequency::Hourly => {
            let mut candidate = now
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(now);
            if candidate <= now {
                candidate += Duration::hours(1);
            }
            Some(NextRun {
                at: candidate,
                reason: "hourly".into(),
            })
        }
        Frequency::Daily => {
            let (hour, minute) = parse_hhmm(&schedule.at).ok()?;
            let candidate = now
                .with_hour(hour)?
                .with_minute(minute)?
                .with_second(0)?
                .with_nanosecond(0)?;
            let candidate = if candidate > now {
                candidate
            } else {
                candidate + Duration::days(1)
            };
            Some(NextRun {
                at: candidate,
                reason: "daily".into(),
            })
        }
        Frequency::Weekly => {
            let (hour, minute) = parse_hhmm(&schedule.at).ok()?;
            let target_index = weekday_index(&schedule.weekday)?;
            let mut candidate = now
                .with_hour(hour)?
                .with_minute(minute)?
                .with_second(0)?
                .with_nanosecond(0)?;
            let mut delta = (target_index as i64
                - candidate.weekday().num_days_from_sunday() as i64)
                .rem_euclid(7);
            if delta == 0 && candidate <= now {
                delta = 7;
            }
            candidate += Duration::days(delta);
            Some(NextRun {
                at: candidate,
                reason: "weekly".into(),
            })
        }
    }
}

/// Should the app run a backup right now, at start-up?
pub fn should_run_on_start(schedule: &ScheduleConfig, _now: DateTime<Local>) -> bool {
    schedule.enabled && schedule.run_on_start && schedule.frequency != Frequency::Manual
}

/// Human readable description of the schedule, for the UI.
pub fn describe(schedule: &ScheduleConfig) -> String {
    if !schedule.enabled {
        return "Disabled — backups run only on request".into();
    }
    match schedule.frequency {
        Frequency::Manual => "Manual only".into(),
        Frequency::Hourly => "Every hour".into(),
        Frequency::Daily => format!("Daily at {}", schedule.at),
        Frequency::Weekly => format!("Every {} at {}", schedule.weekday, schedule.at),
    }
}

/// Map a weekday name to chrono's `Weekday` (helper for the UI dropdown).
pub fn weekday_from_name(name: &str) -> Option<Weekday> {
    Some(match weekday_index(name)? {
        0 => Weekday::Sun,
        1 => Weekday::Mon,
        2 => Weekday::Tue,
        3 => Weekday::Wed,
        4 => Weekday::Thu,
        5 => Weekday::Fri,
        _ => Weekday::Sat,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn schedule(freq: Frequency, at: &str, weekday: &str) -> ScheduleConfig {
        ScheduleConfig {
            enabled: true,
            frequency: freq,
            at: at.into(),
            weekday: weekday.into(),
            run_on_start: true,
            only_if_idle: false,
        }
    }

    fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    #[test]
    fn disabled_schedule_has_no_next_run() {
        let mut s = schedule(Frequency::Daily, "02:00", "sunday");
        s.enabled = false;
        assert_eq!(next_run(&s, local(2026, 12, 2, 10, 0)), None);
    }

    #[test]
    fn manual_frequency_has_no_next_run() {
        let s = schedule(Frequency::Manual, "02:00", "sunday");
        assert_eq!(next_run(&s, local(2026, 12, 2, 10, 0)), None);
    }

    #[test]
    fn daily_runs_today_when_the_time_is_still_ahead() {
        let s = schedule(Frequency::Daily, "02:00", "sunday");
        let next = next_run(&s, local(2026, 12, 2, 10, 0)).unwrap();
        assert_eq!(next.at, local(2026, 12, 3, 2, 0));
    }

    #[test]
    fn daily_runs_today_when_before_the_configured_time() {
        let s = schedule(Frequency::Daily, "02:00", "sunday");
        let next = next_run(&s, local(2026, 12, 2, 1, 0)).unwrap();
        assert_eq!(next.at, local(2026, 12, 2, 2, 0));
    }

    #[test]
    fn weekly_picks_the_next_matching_weekday() {
        // 2026-12-02 is a Wednesday.
        let s = schedule(Frequency::Weekly, "03:30", "friday");
        let next = next_run(&s, local(2026, 12, 2, 10, 0)).unwrap();
        assert_eq!(next.at, local(2026, 12, 4, 3, 30));
    }

    #[test]
    fn weekly_rolls_to_next_week_when_the_time_already_passed() {
        let s = schedule(Frequency::Weekly, "03:30", "wednesday");
        let next = next_run(&s, local(2026, 12, 2, 10, 0)).unwrap();
        assert_eq!(next.at, local(2026, 12, 9, 3, 30));
    }

    #[test]
    fn hourly_rolls_to_the_next_full_hour() {
        let s = schedule(Frequency::Hourly, "02:00", "sunday");
        let next = next_run(&s, local(2026, 12, 2, 10, 20)).unwrap();
        assert_eq!(next.at, local(2026, 12, 2, 11, 0));
    }

    #[test]
    fn run_on_start_flag() {
        let mut s = schedule(Frequency::Daily, "02:00", "sunday");
        assert!(should_run_on_start(&s, local(2026, 12, 2, 10, 0)));
        s.run_on_start = false;
        assert!(!should_run_on_start(&s, local(2026, 12, 2, 10, 0)));
    }

    #[test]
    fn description_is_human_readable() {
        assert_eq!(
            describe(&schedule(Frequency::Daily, "02:00", "sunday")),
            "Daily at 02:00"
        );
        assert_eq!(
            describe(&schedule(Frequency::Weekly, "03:30", "friday")),
            "Every friday at 03:30"
        );
    }
}
