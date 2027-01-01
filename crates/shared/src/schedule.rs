//! When a scheduled job runs: the five fields of cron, in UTC or on the
//! clock of a time zone.
//!
//! `minute hour day-of-month month day-of-week`, each a `*`, a number, a
//! range `a-b`, a list `a,b,c`, or any of those with a step `/n`. Months
//! and weekdays may be named (`jan`, `mon`); Sunday is 0 or 7. As in cron,
//! when both the day of the month and the weekday are given, either one
//! matching is enough. `@hourly`, `@daily`, `@weekly`, `@monthly` and
//! `@yearly` stand for the usual five fields.

use chrono::offset::LocalResult;
use chrono::{DateTime, Datelike, Duration, NaiveDateTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;

/// A parsed schedule. Each field is a set of the values it allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    /// Whether the field was something other than `*`.
    days_given: bool,
    weekdays_given: bool,
    /// The time zone whose clock the fields are read on. UTC without one.
    zone: Option<Tz>,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// One of the five fields: its name for messages, the values it takes, and
/// the names that may be written for them.
struct Field {
    name: &'static str,
    low: u32,
    high: u32,
    names: &'static [&'static str],
}

const FIELDS: [Field; 5] = [
    Field {
        name: "minute",
        low: 0,
        high: 59,
        names: &[],
    },
    Field {
        name: "hour",
        low: 0,
        high: 23,
        names: &[],
    },
    Field {
        name: "day of the month",
        low: 1,
        high: 31,
        names: &[],
    },
    Field {
        name: "month",
        low: 1,
        high: 12,
        names: &MONTHS,
    },
    Field {
        name: "day of the week",
        low: 0,
        // 7 is Sunday too.
        high: 7,
        names: &WEEKDAYS,
    },
];

impl Field {
    fn number(&self, text: &str) -> Result<u32, String> {
        let lower = text.to_ascii_lowercase();
        if let Some(index) = self.names.iter().position(|name| *name == lower) {
            return Ok(index as u32 + self.low);
        }
        let value: u32 = text
            .parse()
            .map_err(|_| format!("`{text}` is not a {}", self.name))?;
        if value < self.low || value > self.high {
            return Err(format!(
                "the {} is {} to {}, not {value}",
                self.name, self.low, self.high
            ));
        }
        Ok(value)
    }

    /// The values a field allows, as bits.
    fn parse(&self, text: &str) -> Result<u64, String> {
        let mut allowed = 0u64;
        for part in text.split(',') {
            if part.is_empty() {
                return Err(format!("the {} has an empty part", self.name));
            }
            let (range, step) = match part.split_once('/') {
                Some((range, step)) => {
                    let step: u32 =
                        step.parse().ok().filter(|step| *step > 0).ok_or_else(|| {
                            format!("`{step}` is not a step for the {}", self.name)
                        })?;
                    (range, Some(step))
                }
                None => (part, None),
            };
            let (from, to) = if range == "*" {
                (self.low, self.high)
            } else if let Some((from, to)) = range.split_once('-') {
                (self.number(from)?, self.number(to)?)
            } else {
                let from = self.number(range)?;
                // `5/15` in the minutes is 5, 20, 35, 50.
                (from, if step.is_some() { self.high } else { from })
            };
            if from > to {
                return Err(format!(
                    "the {} goes from {from} to {to}, which is backwards",
                    self.name
                ));
            }
            let mut value = from;
            while value <= to {
                allowed |= 1 << value;
                value += step.unwrap_or(1);
            }
        }
        Ok(allowed)
    }
}

impl Schedule {
    /// A schedule on the clock of a time zone, named as the tz database
    /// names it (`Africa/Addis_Ababa`). Without one, or with `UTC`, in UTC.
    pub fn parse_in(text: &str, timezone: Option<&str>) -> Result<Self, String> {
        let mut schedule = Self::parse(text)?;
        schedule.zone = zone(timezone)?;
        Ok(schedule)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let text = match text.to_ascii_lowercase().as_str() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            _ => text,
        };
        let parts: Vec<&str> = text.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!(
                "a schedule has five parts (minute, hour, day of the month, month, day of the week), like `0 3 * * *` for every day at 03:00 UTC; this one has {}",
                parts.len()
            ));
        }
        let mut sets = [0u64; 5];
        for (index, part) in parts.iter().enumerate() {
            sets[index] = FIELDS[index].parse(part)?;
        }
        // Sunday written as 7 is Sunday.
        let mut weekdays = sets[4];
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & 0x7f;
        }
        let schedule = Schedule {
            minutes: sets[0],
            hours: sets[1] as u32,
            days: sets[2] as u32,
            months: sets[3] as u16,
            weekdays: weekdays as u8,
            days_given: parts[2] != "*",
            weekdays_given: parts[4] != "*",
            zone: None,
        };
        // A day no month has, like the 31st of February: it would never run.
        if schedule
            .next_on_clock(DateTime::UNIX_EPOCH.naive_utc())
            .is_none()
        {
            return Err("that day never comes".to_string());
        }
        Ok(schedule)
    }

    fn day_matches<T: Datelike>(&self, at: &T) -> bool {
        let day = self.days & (1 << at.day()) != 0;
        let weekday = self.weekdays & (1 << at.weekday().num_days_from_sunday()) != 0;
        match (self.days_given, self.weekdays_given) {
            (true, true) => day || weekday,
            _ => day && weekday,
        }
    }

    fn matches_clock<T: Datelike + Timelike>(&self, at: &T) -> bool {
        self.minutes & (1 << at.minute()) != 0
            && self.hours & (1 << at.hour()) != 0
            && self.months & (1 << at.month()) != 0
            && self.day_matches(at)
    }

    /// Whether the job runs in the minute `at` lies in.
    pub fn matches(&self, at: DateTime<Utc>) -> bool {
        match self.zone {
            Some(zone) => self.matches_clock(&at.with_timezone(&zone)),
            None => self.matches_clock(&at),
        }
    }

    /// The next minute after `at` the schedule names, on a clock that
    /// knows no time zone.
    fn next_on_clock(&self, at: NaiveDateTime) -> Option<NaiveDateTime> {
        let mut at = at
            .with_second(0)
            .and_then(|at| at.with_nanosecond(0))
            .unwrap_or(at)
            + Duration::minutes(1);
        // Every schedule that runs at all runs within eight years: the
        // 29th of February of a year that begins on a given weekday.
        let limit = at + Duration::days(366 * 8 + 2);
        while at < limit {
            if self.months & (1 << at.month()) == 0 || !self.day_matches(&at) {
                // On to the start of the next day.
                at = (at + Duration::days(1))
                    .with_hour(0)
                    .and_then(|at| at.with_minute(0))?;
            } else if self.hours & (1 << at.hour()) == 0 {
                at = (at + Duration::hours(1)).with_minute(0)?;
            } else if self.minutes & (1 << at.minute()) == 0 {
                at += Duration::minutes(1);
            } else {
                return Some(at);
            }
        }
        None
    }

    /// The start of the next minute after `at` in which the job runs.
    pub fn next_after(&self, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self.zone {
            Some(zone) => self.next_in(zone, at),
            None => self
                .next_on_clock(at.naive_utc())
                .map(|next| next.and_utc()),
        }
    }

    /// The same where clocks are put forward and back. A job of a certain
    /// hour runs once a day whatever the clocks do: when its time comes
    /// twice it runs the first time, and when its time is skipped it runs
    /// as soon as the skipped hour is over. A job of every hour runs by
    /// the time that really passes.
    fn next_in(&self, zone: Tz, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let every_hour = self.hours == (1 << 24) - 1;
        // From a little before: a time on the clock may lie later than
        // one that follows it, where the clock was put back.
        let mut clock = at.with_timezone(&zone).naive_local() - Duration::hours(3);
        let mut best: Option<DateTime<Utc>> = None;
        let mut until: Option<NaiveDateTime> = None;
        for _ in 0..1000 {
            let Some(candidate) = self.next_on_clock(clock) else {
                break;
            };
            if until.is_some_and(|until| candidate > until) {
                break;
            }
            clock = candidate;
            let (first, second) = match zone.from_local_datetime(&candidate) {
                LocalResult::Single(when) => (Some(when.with_timezone(&Utc)), None),
                LocalResult::Ambiguous(first, second) => (
                    Some(first.with_timezone(&Utc)),
                    every_hour.then(|| second.with_timezone(&Utc)),
                ),
                LocalResult::None if every_hour => (None, None),
                LocalResult::None => (after_gap(zone, candidate), None),
            };
            for when in [first, second].into_iter().flatten() {
                if when > at && best.is_none_or(|best| when < best) {
                    best = Some(when);
                    until.get_or_insert(candidate + Duration::hours(3));
                }
            }
        }
        best
    }
}

/// The first moment after a time the clocks skipped.
fn after_gap(zone: Tz, skipped: NaiveDateTime) -> Option<DateTime<Utc>> {
    (1..=240).find_map(|minutes| {
        zone.from_local_datetime(&(skipped + Duration::minutes(minutes)))
            .earliest()
            .map(|when| when.with_timezone(&Utc))
    })
}

/// A time zone by its name, as the tz database has it. `None` for UTC.
pub fn zone(name: Option<&str>) -> Result<Option<Tz>, String> {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        None => Ok(None),
        Some(name) if name.eq_ignore_ascii_case("utc") => Ok(None),
        Some(name) => name.parse::<Tz>().map(Some).map_err(|_| {
            format!(
                "`{name}` is not a time zone. They are named after a region and a city, like `Africa/Addis_Ababa` or `Europe/Berlin`"
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        format!("{text}:00Z").parse().unwrap()
    }

    fn next(schedule: &str, after: &str) -> String {
        Schedule::parse(schedule)
            .unwrap()
            .next_after(at(after))
            .unwrap()
            .format("%Y-%m-%dT%H:%M")
            .to_string()
    }

    #[test]
    fn every_minute_and_fixed_times() {
        let every = Schedule::parse("* * * * *").unwrap();
        assert!(every.matches(at("2030-01-02T03:04")));
        let nightly = Schedule::parse("0 3 * * *").unwrap();
        assert!(nightly.matches(at("2030-01-02T03:00")));
        // Anywhere inside that minute.
        assert!(nightly.matches("2030-01-02T03:00:59Z".parse().unwrap()));
        assert!(!nightly.matches(at("2030-01-02T03:01")));
        assert!(!nightly.matches(at("2030-01-02T04:00")));
        assert_eq!(next("0 3 * * *", "2030-01-02T03:00"), "2030-01-03T03:00");
        assert_eq!(next("0 3 * * *", "2030-01-02T02:59"), "2030-01-02T03:00");
        assert_eq!(next("* * * * *", "2030-12-31T23:59"), "2031-01-01T00:00");
    }

    #[test]
    fn steps_ranges_and_lists() {
        let quarter = Schedule::parse("*/15 * * * *").unwrap();
        for minute in [0, 15, 30, 45] {
            assert!(quarter.matches(at(&format!("2030-01-02T03:{minute:02}"))));
        }
        assert!(!quarter.matches(at("2030-01-02T03:10")));
        assert_eq!(next("*/15 * * * *", "2030-01-02T03:46"), "2030-01-02T04:00");
        // From 5 on, every 20.
        assert_eq!(next("5/20 * * * *", "2030-01-02T03:26"), "2030-01-02T03:45");
        // Working hours on working days.
        let office = Schedule::parse("0 9-17 * * 1-5").unwrap();
        assert!(office.matches(at("2030-01-02T09:00"))); // a Wednesday
        assert!(office.matches(at("2030-01-02T17:00")));
        assert!(!office.matches(at("2030-01-02T18:00")));
        assert!(!office.matches(at("2030-01-05T09:00"))); // a Saturday
        assert_eq!(
            next("0 9-17 * * 1-5", "2030-01-04T17:00"),
            "2030-01-07T09:00"
        );
        assert_eq!(
            next("0,30 8,20 * * *", "2030-01-02T08:30"),
            "2030-01-02T20:00"
        );
        assert_eq!(
            next("0 0 1-7/3 * *", "2030-01-04T00:00"),
            "2030-01-07T00:00"
        );
    }

    #[test]
    fn names_and_sunday_as_seven() {
        assert_eq!(
            Schedule::parse("0 0 * jan,JUL mon").unwrap(),
            Schedule::parse("0 0 * 1,7 1").unwrap()
        );
        assert_eq!(
            Schedule::parse("*/15 9-17 * * mon-fri").unwrap(),
            Schedule::parse("0,15,30,45 9-17 * * 1-5").unwrap()
        );
        assert_eq!(
            Schedule::parse("0 0 * * 7").unwrap(),
            Schedule::parse("0 0 * * sun").unwrap()
        );
        assert_eq!(
            Schedule::parse("0 0 * * 5-7").unwrap(),
            Schedule::parse("0 0 * * 0,5,6").unwrap()
        );
        // 2030-01-06 is a Sunday.
        assert_eq!(next("30 6 * * 0", "2030-01-02T00:00"), "2030-01-06T06:30");
        assert_eq!(next("30 6 * * 7", "2030-01-02T00:00"), "2030-01-06T06:30");
    }

    #[test]
    fn a_day_of_the_month_and_a_weekday_together_mean_either() {
        // The 13th, and every Friday.
        let schedule = Schedule::parse("0 0 13 * 5").unwrap();
        assert!(schedule.matches(at("2030-01-13T00:00"))); // a Sunday
        assert!(schedule.matches(at("2030-01-04T00:00"))); // a Friday
        assert!(!schedule.matches(at("2030-01-05T00:00")));
        // With one of them a star, the other decides alone.
        let thirteenth = Schedule::parse("0 0 13 * *").unwrap();
        assert!(!thirteenth.matches(at("2030-01-04T00:00")));
        let fridays = Schedule::parse("0 0 * * 5").unwrap();
        assert!(!fridays.matches(at("2030-01-13T00:00")));
    }

    #[test]
    fn the_usual_words() {
        for (word, fields) in [
            ("@hourly", "0 * * * *"),
            ("@daily", "0 0 * * *"),
            ("@midnight", "0 0 * * *"),
            ("@weekly", "0 0 * * 0"),
            ("@monthly", "0 0 1 * *"),
            ("@yearly", "0 0 1 1 *"),
            ("@Annually", "0 0 1 1 *"),
        ] {
            assert_eq!(
                Schedule::parse(word).unwrap(),
                Schedule::parse(fields).unwrap()
            );
        }
        assert_eq!(next("@monthly", "2030-01-31T12:00"), "2030-02-01T00:00");
    }

    #[test]
    fn months_of_different_lengths_and_leap_years() {
        assert_eq!(next("0 0 31 * *", "2030-01-31T00:00"), "2030-03-31T00:00");
        assert_eq!(next("0 0 29 2 *", "2030-01-01T00:00"), "2032-02-29T00:00");
        assert_eq!(next("0 12 1 jan *", "2030-01-01T12:00"), "2031-01-01T12:00");
    }

    #[test]
    fn what_is_not_a_schedule_is_said() {
        for (text, why) in [
            ("", "five parts"),
            ("* * * *", "five parts"),
            ("* * * * * *", "five parts"),
            ("every day", "five parts"),
            ("60 * * * *", "the minute is 0 to 59, not 60"),
            ("* 24 * * *", "the hour is 0 to 23, not 24"),
            ("* * 0 * *", "the day of the month is 1 to 31, not 0"),
            ("* * * 13 *", "the month is 1 to 12, not 13"),
            ("* * * * 8", "the day of the week is 0 to 7, not 8"),
            ("x * * * *", "`x` is not a minute"),
            ("* * * foo *", "`foo` is not a month"),
            ("*/0 * * * *", "`0` is not a step"),
            ("*/x * * * *", "`x` is not a step"),
            ("5-1 * * * *", "backwards"),
            ("1,,2 * * * *", "empty part"),
            ("-1 * * * *", "is not a minute"),
            ("0 0 31 2 *", "never comes"),
            ("0 0 30 feb *", "never comes"),
            ("@sometimes", "five parts"),
        ] {
            let error = Schedule::parse(text).unwrap_err();
            assert!(error.contains(why), "{text:?}: {error}");
        }
    }

    fn next_in(schedule: &str, zone: &str, after: &str) -> String {
        Schedule::parse_in(schedule, Some(zone))
            .unwrap()
            .next_after(at(after))
            .unwrap()
            .format("%Y-%m-%dT%H:%M")
            .to_string()
    }

    #[test]
    fn a_schedule_is_read_on_the_clock_of_its_time_zone() {
        // Three hours ahead of UTC all year.
        assert_eq!(
            next_in("0 3 * * *", "Africa/Addis_Ababa", "2029-12-31T23:00"),
            "2030-01-01T00:00"
        );
        assert_eq!(
            next_in("0 3 * * *", "Africa/Addis_Ababa", "2030-01-01T00:00"),
            "2030-01-02T00:00"
        );
        // A zone of a quarter to an hour.
        assert_eq!(
            next_in("0 9 * * *", "Asia/Kathmandu", "2030-01-01T00:00"),
            "2030-01-01T03:15"
        );
        // The day of the week is the one there: Monday begins in Auckland
        // while it is Sunday morning in UTC.
        assert_eq!(
            next_in("0 0 * * mon", "Pacific/Auckland", "2030-01-05T00:00"),
            "2030-01-06T11:00"
        );
        // UTC by name is UTC, and no name is.
        assert_eq!(
            next_in("0 3 * * *", "UTC", "2030-01-01T00:00"),
            "2030-01-01T03:00"
        );
        assert_eq!(
            Schedule::parse_in("0 3 * * *", None).unwrap(),
            Schedule::parse("0 3 * * *").unwrap()
        );
        let zoned = Schedule::parse_in("0 3 * * *", Some("Africa/Addis_Ababa")).unwrap();
        assert!(zoned.matches(at("2030-01-01T00:00")));
        assert!(!zoned.matches(at("2030-01-01T03:00")));

        let wrong = Schedule::parse_in("0 3 * * *", Some("Addis")).unwrap_err();
        assert!(wrong.contains("`Addis` is not a time zone"), "{wrong}");
    }

    #[test]
    fn a_job_of_a_certain_hour_runs_once_a_day_when_the_clocks_change() {
        // Berlin, 31 March 2030: 02:00 becomes 03:00. A job at 02:30 has
        // no 02:30 that day, and runs when the skipped hour is over.
        assert_eq!(
            next_in("30 2 * * *", "Europe/Berlin", "2030-03-30T12:00"),
            "2030-03-31T01:00"
        );
        assert_eq!(
            next_in("30 2 * * *", "Europe/Berlin", "2030-03-31T01:00"),
            "2030-04-01T00:30"
        );
        // Two times in the skipped hour are one run.
        assert_eq!(
            next_in("15,45 2 * * *", "Europe/Berlin", "2030-03-31T01:00"),
            "2030-04-01T00:15"
        );
        // 27 October 2030: 03:00 becomes 02:00, and 02:30 comes twice.
        // It runs the first time only.
        assert_eq!(
            next_in("30 2 * * *", "Europe/Berlin", "2030-10-26T12:00"),
            "2030-10-27T00:30"
        );
        assert_eq!(
            next_in("30 2 * * *", "Europe/Berlin", "2030-10-27T00:30"),
            "2030-10-28T01:30"
        );
        // Before and after, the same time on the clock is another in UTC.
        assert_eq!(
            next_in("0 9 * * *", "Europe/Berlin", "2030-03-30T00:00"),
            "2030-03-30T08:00"
        );
        assert_eq!(
            next_in("0 9 * * *", "Europe/Berlin", "2030-03-31T00:00"),
            "2030-03-31T07:00"
        );
    }

    #[test]
    fn a_job_of_every_hour_runs_by_the_time_that_passes() {
        // Every half hour through the night the clocks go back: no hour
        // without a run, and none run twice as often.
        let mut when = "2030-10-26T23:00".to_string();
        let mut ran = Vec::new();
        for _ in 0..7 {
            when = next_in("*/30 * * * *", "Europe/Berlin", &when);
            ran.push(when.clone());
        }
        assert_eq!(
            ran,
            [
                "2030-10-26T23:30",
                "2030-10-27T00:00",
                "2030-10-27T00:30",
                "2030-10-27T01:00",
                "2030-10-27T01:30",
                "2030-10-27T02:00",
                "2030-10-27T02:30",
            ]
        );
        // And through the night they go forward.
        let mut when = "2030-03-31T00:00".to_string();
        let mut ran = Vec::new();
        for _ in 0..4 {
            when = next_in("*/30 * * * *", "Europe/Berlin", &when);
            ran.push(when.clone());
        }
        assert_eq!(
            ran,
            [
                "2030-03-31T00:30",
                "2030-03-31T01:00",
                "2030-03-31T01:30",
                "2030-03-31T02:00",
            ]
        );
    }
}
