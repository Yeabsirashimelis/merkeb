//! `merkeb metrics` — what the app uses of the processor and of memory.

use crate::api::ApiClient;
use crate::{config, output};
use anyhow::{Result, bail};
use chrono::{DateTime, Duration, Utc};
use shared::MetricPoint;

/// As wide as the little charts are drawn.
const WIDTH: usize = 60;
const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The time from `from` to `to` as a row of bars, the highest reading a
/// full one. Each bar shows the highest reading of its stretch of time,
/// and a stretch without readings (the app was not running) is left empty.
fn chart(
    readings: &[(DateTime<Utc>, f64)],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    width: usize,
) -> String {
    let whole = (to - from).num_seconds().max(1) as f64;
    let mut columns: Vec<Option<f64>> = vec![None; width];
    for (at, value) in readings {
        let passed = (*at - from).num_seconds() as f64;
        if width == 0 || passed < 0.0 || *at > to {
            continue;
        }
        let column = ((passed / whole * width as f64) as usize).min(width - 1);
        columns[column] = Some(columns[column].map_or(*value, |old| old.max(*value)));
    }
    let highest = columns.iter().flatten().copied().fold(0.0, f64::max);
    let drawn: String = columns
        .iter()
        .map(|column| match column {
            None => ' ',
            Some(_) if highest <= 0.0 => BARS[0],
            Some(value) => {
                let step = (value / highest * (BARS.len() - 1) as f64).round() as usize;
                BARS[step.min(BARS.len() - 1)]
            }
        })
        .collect();
    drawn.trim_end().to_string()
}

/// The latest value, the average and the highest.
fn summary(values: &[f64]) -> Option<(f64, f64, f64)> {
    let last = *values.last()?;
    let average = values.iter().sum::<f64>() / values.len() as f64;
    let highest = values.iter().copied().fold(f64::MIN, f64::max);
    Some((last, average, highest))
}

fn memory(bytes: f64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes >= 1024.0 * MB {
        format!("{:.1} GB", bytes / 1024.0 / MB)
    } else if bytes >= 10.0 * MB {
        format!("{:.0} MB", bytes / MB)
    } else {
        format!("{:.1} MB", bytes / MB)
    }
}

fn percent(value: f64) -> String {
    format!("{value:.1}%")
}

fn period(hours: i64) -> String {
    match hours {
        1 => "the last hour".to_string(),
        hours if hours % 24 == 0 && hours > 24 => format!("the last {} days", hours / 24),
        24 => "the last day".to_string(),
        hours => format!("the last {hours} hours"),
    }
}

/// What is printed for the readings of an app in the `hours` before `now`.
fn report(name: &str, hours: i64, points: &[MetricPoint], now: DateTime<Utc>) -> Vec<String> {
    let from = now - Duration::hours(hours);
    let over_time = |pick: &dyn Fn(&MetricPoint) -> Option<f64>| -> String {
        let readings: Vec<(DateTime<Utc>, f64)> = points
            .iter()
            .filter_map(|point| Some((point.at, pick(point)?)))
            .collect();
        chart(&readings, from, now, WIDTH)
    };
    let mut lines = vec![format!(
        "{name}, {}: {} reading{}",
        period(hours),
        points.len(),
        if points.len() == 1 { "" } else { "s" }
    )];
    let used: Vec<f64> = points.iter().map(|point| point.memory as f64).collect();
    if let Some((now, average, highest)) = summary(&used) {
        lines.push(String::new());
        lines.push(format!(
            "  Memory  latest {}   average {}   highest {}",
            memory(now),
            memory(average),
            memory(highest)
        ));
        lines.push(format!(
            "          {}",
            over_time(&|point| Some(point.memory as f64))
        ));
    }
    let busy: Vec<f64> = points.iter().filter_map(|point| point.cpu).collect();
    if let Some((now, average, highest)) = summary(&busy) {
        lines.push(String::new());
        lines.push(format!(
            "  CPU     latest {}   average {}   highest {}",
            percent(now),
            percent(average),
            percent(highest)
        ));
        lines.push(format!("          {}", over_time(&|point| point.cpu)));
    }
    lines
}

pub async fn show(hours: i64) -> Result<()> {
    if !(1..=168).contains(&hours) {
        bail!("Readings are kept for a week: --hours takes 1 to 168.");
    }
    let client = ApiClient::from_login()?;
    let config = config::load_config()?;
    let app_id = config.require_id()?;
    let points: Vec<MetricPoint> = client
        .get(&format!("/apps/{app_id}/metrics?hours={hours}"))
        .await?;
    if points.is_empty() {
        output::info(&format!(
            "No readings of {} in {}.",
            config.name,
            period(hours)
        ));
        output::hint(
            "They are taken every 20 seconds or so while the app runs, on a Linux server set up by merkeb. A static site has none: the proxy serves it.",
        );
        return Ok(());
    }
    for line in report(&config.name, hours, &points, Utc::now()) {
        println!("{line}");
    }
    println!();
    output::hint(
        "From then to now, each bar the highest reading of its time; empty where the app was not running. CPU is the share of one processor: 200% is two kept busy.",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn minute(minute: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + minute * 60, 0).unwrap()
    }

    #[test]
    fn a_chart_is_as_high_as_its_highest_value_and_empty_where_nothing_was_read() {
        let readings = [(minute(0), 0.0), (minute(1), 50.0), (minute(4), 100.0)];
        assert_eq!(chart(&readings, minute(0), minute(6), 6), "▁▅  █");
        // Nothing used at all is a flat line, not a division by nothing.
        let idle = [(minute(0), 0.0), (minute(1), 0.0)];
        assert_eq!(chart(&idle, minute(0), minute(6), 6), "▁▁");
        assert_eq!(chart(&[], minute(0), minute(6), 6), "");
        // A reading of this very moment is in the last bar, and one from
        // before the time shown in none.
        let edges = [(minute(-1), 9.0), (minute(6), 7.0)];
        assert_eq!(chart(&edges, minute(0), minute(6), 6), "     █");
    }

    #[test]
    fn more_readings_than_room_share_a_bar_that_shows_the_peak() {
        let mut readings: Vec<_> = (0..600).map(|at| (minute(at), 1.0)).collect();
        readings[305].1 = 100.0;
        let drawn = chart(&readings, minute(0), minute(600), 60);
        assert_eq!(drawn.chars().count(), 60);
        assert_eq!(drawn.chars().filter(|bar| *bar == '█').count(), 1);
        assert_eq!(drawn.chars().nth(30), Some('█'));
    }

    #[test]
    fn memory_and_time_are_written_to_be_read() {
        assert_eq!(memory(5.0 * 1024.0 * 1024.0), "5.0 MB");
        assert_eq!(memory(48.6 * 1024.0 * 1024.0), "49 MB");
        assert_eq!(memory(1536.0 * 1024.0 * 1024.0), "1.5 GB");
        assert_eq!(period(1), "the last hour");
        assert_eq!(period(6), "the last 6 hours");
        assert_eq!(period(24), "the last day");
        assert_eq!(period(168), "the last 7 days");
    }

    #[test]
    fn the_report_says_the_latest_the_average_and_the_highest() {
        let point = |at: i64, cpu: Option<f64>, megabytes: i64| MetricPoint {
            at: minute(at),
            cpu,
            memory: megabytes * 1024 * 1024,
        };
        let lines = report(
            "web",
            1,
            &[
                point(57, None, 20),
                point(58, Some(10.0), 40),
                point(59, Some(30.0), 30),
            ],
            minute(60),
        );
        assert_eq!(
            lines,
            [
                "web, the last hour: 3 readings",
                "",
                "  Memory  latest 30 MB   average 30 MB   highest 40 MB",
                &format!("          {}▅█▆", " ".repeat(57)),
                "",
                "  CPU     latest 30.0%   average 20.0%   highest 30.0%",
                &format!("          {}▃█", " ".repeat(58)),
            ]
        );
        // The first reading of an app has no processor use yet.
        let lines = report("web", 1, &[point(30, None, 20)], minute(60));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "web, the last hour: 1 reading");
    }
}
