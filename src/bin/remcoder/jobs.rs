use std::num::NonZeroUsize;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

const PEAK_OF_ANY_FILE: u64 = 300_000_000;
const PEAK_PER_BYTE_OF_THE_FILE: u64 = 6;
const BUDGET_WHEN_MEMORY_IS_UNKNOWN: u64 = 4_000_000_000;

#[derive(Clone, Copy)]
pub enum Jobs {
    Automatic,
    AtMost(NonZeroUsize),
}

pub struct Admission {
    budget: u64,
    at_once: usize,
    running: Mutex<Running>,
    turn: Condvar,
}

#[derive(Default)]
struct Running {
    files: usize,
    peak: u64,
    next: usize,
}

pub struct Admitted<'a> {
    admission: &'a Admission,
    peak: u64,
}

pub fn peak_of(file_bytes: u64) -> u64 {
    PEAK_OF_ANY_FILE.saturating_add(file_bytes.saturating_mul(PEAK_PER_BYTE_OF_THE_FILE))
}

pub fn may_start(
    running_files: usize,
    running_peak: u64,
    peak: u64,
    budget: u64,
    at_once: usize,
) -> bool {
    running_files == 0 || (running_files < at_once && running_peak.saturating_add(peak) <= budget)
}

impl Jobs {
    pub fn at_once(self, threads: usize) -> NonZeroUsize {
        match self {
            Jobs::Automatic => NonZeroUsize::new(threads).unwrap_or(NonZeroUsize::MIN),
            Jobs::AtMost(jobs) => jobs,
        }
    }

    pub fn admission(self, threads: usize) -> Admission {
        let budget = match self {
            Jobs::Automatic => memory_budget(),
            Jobs::AtMost(_) => u64::MAX,
        };
        Admission {
            budget,
            at_once: self.at_once(threads).get(),
            running: Mutex::default(),
            turn: Condvar::new(),
        }
    }
}

impl Admission {
    pub fn admit(&self, at: usize, file_bytes: u64) -> Admitted<'_> {
        let peak = peak_of(file_bytes);
        let mut running = self
            .turn
            .wait_while(self.running(), |running| {
                running.next != at
                    || !may_start(running.files, running.peak, peak, self.budget, self.at_once)
            })
            .unwrap_or_else(PoisonError::into_inner);
        running.next += 1;
        running.files += 1;
        running.peak = running.peak.saturating_add(peak);
        drop(running);
        self.turn.notify_all();
        Admitted {
            admission: self,
            peak,
        }
    }

    fn running(&self) -> MutexGuard<'_, Running> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        let mut running = self.admission.running();
        running.files = running.files.saturating_sub(1);
        running.peak = running.peak.saturating_sub(self.peak);
        drop(running);
        self.admission.turn.notify_all();
    }
}

fn memory_budget() -> u64 {
    available_memory().map_or(BUDGET_WHEN_MEMORY_IS_UNKNOWN, |available| available / 2)
}

#[cfg(target_os = "linux")]
fn available_memory() -> Option<u64> {
    mem_available_in(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(windows)]
fn available_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: u32::try_from(size_of::<MEMORYSTATUSEX>()).ok()?,
        ..unsafe { std::mem::zeroed() }
    };
    let read = unsafe { GlobalMemoryStatusEx(&mut status) };
    (read != 0).then_some(status.ullAvailPhys)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn available_memory() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn mem_available_in(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;
    const MB: u64 = 1_000_000;

    fn starting_together(sizes: &[u64], budget: u64, at_once: usize) -> usize {
        sizes
            .iter()
            .try_fold((0, 0), |(files, peak), &size| {
                may_start(files, peak, peak_of(size), budget, at_once)
                    .then(|| (files + 1, peak + peak_of(size)))
                    .ok_or(files)
            })
            .map_or_else(|files| files, |(files, _)| files)
    }

    #[test]
    fn small_replays_start_together_up_to_the_number_of_threads() {
        assert_eq!(starting_together(&[60 * MB; 8], 8 * GB, 6), 6);
        assert_eq!(starting_together(&[60 * MB; 8], 8 * GB, 12), 8);
        assert_eq!(starting_together(&[60 * MB; 3], 8 * GB, 1), 1);
    }

    #[test]
    fn large_replays_start_only_as_many_as_the_memory_budget_holds() {
        assert_eq!(peak_of(635 * MB), 4_110 * MB);
        assert_eq!(starting_together(&[635 * MB; 4], 8 * GB, 12), 1);
        assert_eq!(starting_together(&[306 * MB; 4], 8 * GB, 12), 3);
        assert_eq!(
            starting_together(&[306 * MB, 60 * MB, 60 * MB], 3 * GB, 12),
            2
        );
    }

    #[test]
    fn a_replay_larger_than_the_whole_budget_still_starts_alone() {
        assert!(may_start(0, 0, peak_of(2 * GB), GB, 4));
        assert!(!may_start(1, peak_of(2 * GB), peak_of(MB), GB, 4));
        assert_eq!(starting_together(&[2 * GB, MB], GB, 4), 1);
    }

    #[test]
    fn a_fixed_number_of_jobs_ignores_memory() {
        let admission =
            Jobs::AtMost(NonZeroUsize::new(3).unwrap_or(NonZeroUsize::MIN)).admission(12);
        assert_eq!((admission.budget, admission.at_once), (u64::MAX, 3));
        assert_eq!(Jobs::Automatic.at_once(6).get(), 6);
    }

    #[test]
    fn available_memory_is_read_from_meminfo_in_bytes() {
        let meminfo =
            "MemTotal:       32000000 kB\nMemFree:  100 kB\nMemAvailable:   11000000 kB\n";
        assert_eq!(mem_available_in(meminfo), Some(11_264_000_000));
        assert_eq!(mem_available_in("MemTotal: 1 kB\n"), None);
    }
}
