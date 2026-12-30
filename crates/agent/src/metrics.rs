//! How much processor time and memory each app uses, read from the
//! accounting Linux keeps for the app's systemd units.
//!
//! An app without a unit has none to read: one that is not running, a
//! static site the proxy serves, or any app of an agent started by hand.

use crate::launch::{APPS_SLICE, unit_prefix};
use shared::AppUsage;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Where the kernel keeps the accounting of the app units. A slice named
/// `a-b.slice` lies inside `a.slice`.
pub fn apps_accounting() -> PathBuf {
    let parent = APPS_SLICE.split('-').next().unwrap_or("merkeb");
    Path::new("/sys/fs/cgroup")
        .join(format!("{parent}.slice"))
        .join(APPS_SLICE)
}

/// Two readings closer together than this say little about the time
/// between them, so the earlier answer is given again.
const SHORTEST: Duration = Duration::from_secs(5);

struct Seen {
    at: Instant,
    /// Processor time used since the units started, in microseconds.
    busy: u64,
    usage: AppUsage,
}

pub struct Sampler {
    root: PathBuf,
    seen: HashMap<Uuid, Seen>,
}

impl Sampler {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            seen: HashMap::new(),
        }
    }

    /// What an app uses now. Processor use is the share of one processor
    /// it kept busy since the reading before, so the first reading of an
    /// app has none.
    pub fn sample(&mut self, app_id: Uuid, now: Instant) -> Option<AppUsage> {
        let Some((busy, memory)) = read(&self.root, app_id) else {
            self.seen.remove(&app_id);
            return None;
        };
        let cpu = match self.seen.get(&app_id) {
            Some(seen) if now.duration_since(seen.at) < SHORTEST => {
                return Some(seen.usage.clone());
            }
            // Less than before: a unit was replaced by a new one, whose
            // count started again.
            Some(seen) if busy < seen.busy => None,
            Some(seen) => {
                let passed = now.duration_since(seen.at).as_micros() as f64;
                Some(((busy - seen.busy) as f64 / passed * 1000.0).round() / 10.0)
            }
            None => None,
        };
        let usage = AppUsage {
            app_id,
            cpu,
            memory,
        };
        self.seen.insert(
            app_id,
            Seen {
                at: now,
                busy,
                usage: usage.clone(),
            },
        );
        Some(usage)
    }
}

/// Processor time in microseconds and memory in bytes of all units of an
/// app together: while a release replaces another there are two.
fn read(root: &Path, app_id: Uuid) -> Option<(u64, i64)> {
    let prefix = unit_prefix(app_id);
    let mut found = None;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let unit = entry.path();
        let Some(memory) = std::fs::read_to_string(unit.join("memory.current"))
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok())
        else {
            continue;
        };
        let busy = std::fs::read_to_string(unit.join("cpu.stat"))
            .ok()
            .and_then(|text| busy_time(&text))
            .unwrap_or(0);
        let (all_busy, all_memory) = found.unwrap_or((0, 0));
        found = Some((all_busy + busy, all_memory + memory));
    }
    found
}

/// The processor time in a `cpu.stat` file.
fn busy_time(stat: &str) -> Option<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|value| value.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(root: &Path, name: &str, busy: u64, memory: i64) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("cpu.stat"),
            format!("usage_usec {busy}\nuser_usec 1\nsystem_usec 2\n"),
        )
        .unwrap();
        std::fs::write(dir.join("memory.current"), format!("{memory}\n")).unwrap();
    }

    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("merkeb-metrics-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn the_accounting_of_app_units_is_inside_the_slice_of_merkeb() {
        assert_eq!(
            apps_accounting(),
            Path::new("/sys/fs/cgroup/merkeb.slice/merkeb-apps.slice")
        );
    }

    #[test]
    fn processor_use_is_the_share_of_one_processor_since_the_reading_before() {
        let root = root();
        let app = Uuid::new_v4();
        let name = format!("{}abcd1234.service", unit_prefix(app));
        unit(&root, &name, 1_000_000, 50_000_000);
        let mut sampler = Sampler::new(root.clone());
        let start = Instant::now();

        let first = sampler.sample(app, start).unwrap();
        assert_eq!((first.cpu, first.memory), (None, 50_000_000));

        // Ten seconds later it has been busy for two and a half of them.
        unit(&root, &name, 3_500_000, 60_000_000);
        let second = sampler
            .sample(app, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!((second.cpu, second.memory), (Some(25.0), 60_000_000));

        // Asked again at once, it says the same instead of dividing by
        // next to no time.
        unit(&root, &name, 3_600_000, 70_000_000);
        let again = sampler
            .sample(app, start + Duration::from_secs(11))
            .unwrap();
        assert_eq!(again, second);

        // Two processors kept busy are 200.
        unit(&root, &name, 23_500_000, 70_000_000);
        let busy = sampler
            .sample(app, start + Duration::from_secs(20))
            .unwrap();
        assert_eq!(busy.cpu, Some(200.0));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn two_units_of_one_app_count_together_and_others_do_not() {
        let root = root();
        let (app, other) = (Uuid::new_v4(), Uuid::new_v4());
        unit(
            &root,
            &format!("{}11111111.service", unit_prefix(app)),
            1_000_000,
            10,
        );
        unit(
            &root,
            &format!("{}22222222.service", unit_prefix(app)),
            2_000_000,
            20,
        );
        unit(
            &root,
            &format!("{}33333333.service", unit_prefix(other)),
            9_000_000,
            900,
        );
        let mut sampler = Sampler::new(root.clone());
        let start = Instant::now();
        assert_eq!(sampler.sample(app, start).unwrap().memory, 30);

        // The old release is gone: its count went with it, so nothing can
        // be said of the time since.
        std::fs::remove_dir_all(root.join(format!("{}11111111.service", unit_prefix(app))))
            .unwrap();
        let after = sampler
            .sample(app, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!((after.cpu, after.memory), (None, 20));

        unit(
            &root,
            &format!("{}22222222.service", unit_prefix(app)),
            3_000_000,
            20,
        );
        let next = sampler
            .sample(app, start + Duration::from_secs(20))
            .unwrap();
        assert_eq!(next.cpu, Some(10.0));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn an_app_without_a_unit_has_nothing_to_read() {
        let root = root();
        let app = Uuid::new_v4();
        let mut sampler = Sampler::new(root.clone());
        assert_eq!(sampler.sample(app, Instant::now()), None);
        // And where there is no accounting at all.
        let mut nowhere = Sampler::new(root.join("missing"));
        assert_eq!(nowhere.sample(app, Instant::now()), None);
        std::fs::remove_dir_all(root).ok();
    }
}
