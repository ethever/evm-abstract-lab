//! Linux CPU affinity is per thread. Forks inherit the spawning thread's mask,
//! including restarts of a persistent worker after a deadline.
use rustix::{
    process::{Pid, getpid},
    thread::{CpuSet, sched_getaffinity, sched_setaffinity},
};
use std::{collections::HashSet, fs, io, num::NonZeroUsize, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Profile {
    Half,
    Full,
    Cores(NonZeroUsize),
}

#[derive(Clone, Debug)]
pub(super) struct Affinity {
    full: CpuSet,
}

impl Affinity {
    pub(super) fn inherited() -> io::Result<Self> {
        // Fail before the run starts on kernels without per-thread child lists.
        fs::metadata("/proc/thread-self/children")?;
        let full = sched_getaffinity(None)?;
        Self::from_mask(full)
    }

    fn from_mask(full: CpuSet) -> io::Result<Self> {
        if full.count() == 0 {
            return Err(io::Error::other("inherited CPU affinity is empty"));
        }
        Ok(Self { full })
    }

    pub(super) fn count_profile(&self, count: usize) -> Result<Profile, String> {
        let available = self.full.count() as usize;
        NonZeroUsize::new(count)
            .filter(|n| n.get() <= available)
            .map(Profile::Cores)
            .ok_or_else(|| format!("CPU 核数须在 1 到 {available} 之间"))
    }

    fn mask(&self, profile: Profile) -> CpuSet {
        let available = self.full.count() as usize;
        let keep = match profile {
            Profile::Half => (available / 2).max(1),
            Profile::Full => return self.full,
            Profile::Cores(count) => count.get(),
        };
        let mut selected = self.full;
        // Keep the highest eligible IDs, even if the launcher's mask has gaps.
        for cpu in cpu_ids(&self.full).take(available.saturating_sub(keep)) {
            selected.unset(cpu);
        }
        selected
    }

    pub(super) fn cpus(&self, profile: Profile) -> Vec<usize> {
        cpu_ids(&self.mask(profile)).collect()
    }

    pub(super) fn describe(&self, profile: Profile) -> String {
        display_mask(&self.mask(profile))
    }

    pub(super) fn apply_tree(&self, profile: Profile) -> io::Result<()> {
        // Set parents before examining their children. A thread created during
        // enumeration can still have inherited the old mask; rescan until no
        // surviving thread needs a change. Normal worker churn then costs only
        // one traversal because new children already inherit the desired mask.
        let desired = self.mask(profile);
        for _ in 0..4 {
            if !apply_once(&desired)? {
                return Ok(());
            }
        }
        Err(io::Error::other(
            "CPU affinity kept changing during the profile switch",
        ))
    }
}

fn cpu_ids(set: &CpuSet) -> impl Iterator<Item = usize> + '_ {
    (0..CpuSet::MAX_CPU).filter(|&n| set.is_set(n))
}

fn display_mask(mask: &CpuSet) -> String {
    let cpus: Vec<_> = cpu_ids(mask).collect();
    cpus.chunk_by(|a, b| a + 1 == *b)
        .map(|group| match group {
            [one] => one.to_string(),
            [first, .., last] => format!("{first}-{last}"),
            [] => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error())
}

fn parent_pid(process: &Path) -> io::Result<i32> {
    fs::read_to_string(process.join("status"))?
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .and_then(|pid| pid.trim().parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing PPid in /proc status"))
}

fn set_thread(tid: Pid, desired: &CpuSet) -> io::Result<bool> {
    if sched_getaffinity(Some(tid))? == *desired {
        return Ok(false);
    }
    sched_setaffinity(Some(tid), desired)?;
    let actual = sched_getaffinity(Some(tid))?;
    if actual != *desired {
        return Err(io::Error::other(format!(
            "thread {tid} requested CPUs {}, kernel granted {}",
            display_mask(desired),
            display_mask(&actual)
        )));
    }
    Ok(true)
}

fn apply_process(
    pid: i32,
    parent: Option<i32>,
    desired: &CpuSet,
    pending: &mut Vec<(i32, Option<i32>)>,
) -> io::Result<bool> {
    let process = Path::new("/proc").join(pid.to_string());
    // A completed/reaped child can disappear between enumeration and
    // this visit. Check current ownership before operating on its TIDs.
    if let Some(parent) = parent
        && parent_pid(&process)? != parent
    {
        return Ok(false);
    }
    let mut changed = false;
    for entry in fs::read_dir(process.join("task"))? {
        let entry = entry?;
        let tid = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse().ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("invalid TID in /proc task directory"))?;
        // Verify membership immediately before the syscall. Only threads
        // in this process's task directory qualify.
        match fs::metadata(entry.path()) {
            Ok(_) => {}
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error),
        }
        match set_thread(tid, desired) {
            Ok(updated) => changed |= updated,
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error),
        }
        let children = match fs::read_to_string(entry.path().join("children")) {
            Ok(children) => children,
            Err(error) if vanished(&error) => continue,
            Err(error) => return Err(error),
        };
        for child in children.split_whitespace() {
            let child = child
                .parse::<i32>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            pending.push((child, Some(pid)));
        }
    }
    Ok(changed)
}

fn apply_once(desired: &CpuSet) -> io::Result<bool> {
    let mut pending = vec![(getpid().as_raw_pid(), None)];
    let mut visited = HashSet::new();
    let mut changed = false;
    while let Some((pid, parent)) = pending.pop() {
        if visited.insert(pid) {
            match apply_process(pid, parent, desired, &mut pending) {
                Ok(updated) => changed |= updated,
                Err(error) if vanished(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_split_only_the_inherited_cpus() {
        let mut set = CpuSet::new();
        for cpu in [1, 3, 5, 9, 10] {
            set.set(cpu);
        }
        let affinity = Affinity::from_mask(set).unwrap();
        assert_eq!(affinity.cpus(Profile::Half), [9, 10]);
        assert_eq!(affinity.describe(Profile::Half), "9-10");
        assert_eq!(affinity.describe(Profile::Full), "1,3,5,9-10");
        let mut set = CpuSet::new();
        set.set(8);
        let one_cpu = Affinity::from_mask(set).unwrap();
        assert_eq!(one_cpu.cpus(Profile::Half), [8]);
        assert_eq!(one_cpu.cpus(one_cpu.count_profile(1).unwrap()), [8]);
    }

    #[test]
    fn explicit_count_selects_highest_eligible_cpus_and_checks_limits() {
        let mut set = CpuSet::new();
        for cpu in [1, 3, 5, 9, 10] {
            set.set(cpu);
        }
        let affinity = Affinity::from_mask(set).unwrap();
        let select = |count| affinity.cpus(affinity.count_profile(count).unwrap());
        assert_eq!(select(1), [10]);
        assert_eq!(select(2), affinity.cpus(Profile::Half));
        assert_eq!(select(3), [5, 9, 10]);
        assert_eq!(select(4), [3, 5, 9, 10]);
        assert_eq!(select(5), affinity.cpus(Profile::Full));
        assert!(affinity.count_profile(0).is_err());
        assert!(affinity.count_profile(6).is_err());
        assert!(affinity.count_profile(usize::MAX).is_err());
    }
}
