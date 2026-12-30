//! How much processor time and memory each app uses, read from the
//! accounting Linux keeps for the app's systemd units.
//!
//! An app without a unit has none to read: one that is not running, or
//! any app of an agent started by hand.

use crate::launch::unit_prefix;
use shared::AppUsage;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Where the kernel keeps the count of an app's unit: the control group
/// its process is in, as the kernel itself names it. Where that is differs
/// from machine to machine (in a container it lies inside the container's
/// own group), so it is asked for and not assumed. `None` when the process
/// is gone, or is not in a unit of this app: a number that was given to
/// another process since.
fn unit_group(proc: &Path, groups: &Path, app_id: Uuid, pid: i64) -> Option<PathBuf> {
    let listed = std::fs::read_to_string(proc.join(pid.to_string()).join("cgroup")).ok()?;
    // `0::/merkeb.slice/merkeb-apps.slice/merkeb-app-….service`
    let path = listed.lines().find_map(|line| line.strip_prefix("0::"))?;
    let group = groups.join(path.trim().trim_start_matches('/'));
    group
        .file_name()?
        .to_string_lossy()
        .starts_with(&unit_prefix(app_id))
        .then_some(group)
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
    /// `/proc`, and where the control groups are mounted.
    proc: PathBuf,
    groups: PathBuf,
    seen: HashMap<Uuid, Seen>,
}

impl Sampler {
    pub fn new() -> Self {
        Self::at(PathBuf::from("/proc"), PathBuf::from("/sys/fs/cgroup"))
    }

    fn at(proc: PathBuf, groups: PathBuf) -> Self {
        Self {
            proc,
            groups,
            seen: HashMap::new(),
        }
    }

    /// What an app uses now. Processor use is the share of one processor
    /// it kept busy since the reading before, so the first reading of an
    /// app has none.
    pub fn sample(&mut self, app_id: Uuid, pid: Option<i64>, now: Instant) -> Option<AppUsage> {
        let counted = pid
            .and_then(|pid| unit_group(&self.proc, &self.groups, app_id, pid))
            .and_then(|group| read(group.parent()?, app_id));
        let Some((busy, memory)) = counted else {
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
/// app together, in the slice they lie in: while a release replaces
/// another there are two.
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

    /// A machine as the sampler sees it: `proc` and the control groups,
    /// with the app units in `slice` below them.
    struct Machine {
        dir: PathBuf,
        slice: &'static str,
    }

    impl Machine {
        fn new(slice: &'static str) -> Self {
            let dir = std::env::temp_dir().join(format!("merkeb-metrics-{}", Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("proc")).unwrap();
            std::fs::create_dir_all(dir.join("groups").join(slice)).unwrap();
            Self { dir, slice }
        }

        fn sampler(&self) -> Sampler {
            Sampler::at(self.dir.join("proc"), self.dir.join("groups"))
        }

        fn slice(&self) -> PathBuf {
            self.dir.join("groups").join(self.slice)
        }

        /// A process `pid` in the unit `name`, as the kernel lists it.
        fn process(&self, pid: i64, name: &str) {
            let dir = self.dir.join("proc").join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("cgroup"), format!("0::/{}/{name}\n", self.slice)).unwrap();
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    const SLICE: &str = "merkeb.slice/merkeb-apps.slice";

    #[test]
    fn processor_use_is_the_share_of_one_processor_since_the_reading_before() {
        let machine = Machine::new(SLICE);
        let root = machine.slice();
        let app = Uuid::new_v4();
        let name = format!("{}abcd1234.service", unit_prefix(app));
        unit(&root, &name, 1_000_000, 50_000_000);
        machine.process(700, &name);
        let pid = Some(700);
        let mut sampler = machine.sampler();
        let start = Instant::now();

        let first = sampler.sample(app, pid, start).unwrap();
        assert_eq!((first.cpu, first.memory), (None, 50_000_000));

        // Ten seconds later it has been busy for two and a half of them.
        unit(&root, &name, 3_500_000, 60_000_000);
        let second = sampler
            .sample(app, pid, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!((second.cpu, second.memory), (Some(25.0), 60_000_000));

        // Asked again at once, it says the same instead of dividing by
        // next to no time.
        unit(&root, &name, 3_600_000, 70_000_000);
        let again = sampler
            .sample(app, pid, start + Duration::from_secs(11))
            .unwrap();
        assert_eq!(again, second);

        // Two processors kept busy are 200.
        unit(&root, &name, 23_500_000, 70_000_000);
        let busy = sampler
            .sample(app, pid, start + Duration::from_secs(20))
            .unwrap();
        assert_eq!(busy.cpu, Some(200.0));
    }

    #[test]
    fn the_count_is_found_where_the_kernel_says_the_process_is() {
        // In a container the units lie inside the container's own group.
        let machine = Machine::new("system.slice/docker-0a1b.scope/merkeb.slice/merkeb-apps.slice");
        let app = Uuid::new_v4();
        let name = format!("{}abcd1234.service", unit_prefix(app));
        unit(&machine.slice(), &name, 1_000_000, 42);
        machine.process(700, &name);
        let mut sampler = machine.sampler();
        assert_eq!(
            sampler
                .sample(app, Some(700), Instant::now())
                .unwrap()
                .memory,
            42
        );

        // A process that is gone, one that is not in a unit of this app
        // (its number was given to another since), and an app without one.
        let other = Uuid::new_v4();
        machine.process(701, "ssh.service");
        machine.process(702, &format!("{}abcd1234.service", unit_prefix(other)));
        for pid in [Some(999), Some(701), Some(702), None] {
            assert_eq!(sampler.sample(app, pid, Instant::now()), None, "{pid:?}");
        }
    }

    #[test]
    fn two_units_of_one_app_count_together_and_others_do_not() {
        let machine = Machine::new(SLICE);
        let root = machine.slice();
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
        // The process of the new release; the old one's unit is beside it.
        machine.process(800, &format!("{}22222222.service", unit_prefix(app)));
        let pid = Some(800);
        let mut sampler = machine.sampler();
        let start = Instant::now();
        assert_eq!(sampler.sample(app, pid, start).unwrap().memory, 30);

        // The old release is gone: its count went with it, so nothing can
        // be said of the time since.
        std::fs::remove_dir_all(root.join(format!("{}11111111.service", unit_prefix(app))))
            .unwrap();
        let after = sampler
            .sample(app, pid, start + Duration::from_secs(10))
            .unwrap();
        assert_eq!((after.cpu, after.memory), (None, 20));

        unit(
            &root,
            &format!("{}22222222.service", unit_prefix(app)),
            3_000_000,
            20,
        );
        let next = sampler
            .sample(app, pid, start + Duration::from_secs(20))
            .unwrap();
        assert_eq!(next.cpu, Some(10.0));
    }

    #[test]
    fn where_nothing_is_counted_there_is_nothing_to_read() {
        // A machine without control groups of this kind, as Windows is.
        let app = Uuid::new_v4();
        let mut nowhere = Sampler::at(PathBuf::from("/nowhere/proc"), PathBuf::from("/nowhere"));
        assert_eq!(nowhere.sample(app, Some(700), Instant::now()), None);
        // A unit whose memory is not counted.
        let machine = Machine::new(SLICE);
        let name = format!("{}abcd1234.service", unit_prefix(app));
        std::fs::create_dir_all(machine.slice().join(&name)).unwrap();
        machine.process(700, &name);
        assert_eq!(
            machine.sampler().sample(app, Some(700), Instant::now()),
            None
        );
    }
}
