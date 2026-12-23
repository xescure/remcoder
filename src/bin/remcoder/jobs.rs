use std::num::NonZeroUsize;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use remcoder::archive::Profile;

const PEAK_OF_ANY_FILE: u64 = 300_000_000;
const PEAK_PER_TWO_BYTES_LIGHT_OR_BALANCED: u64 = 9;
const PEAK_PER_TWO_BYTES_MAX: u64 = 12;
const BUDGET_WHEN_MEMORY_IS_UNKNOWN: u64 = 4_000_000_000;
const BUDGET_IN_FIFTHS_OF_AVAILABLE: u64 = 4;

#[derive(Clone, Copy)]
pub enum Jobs {
    Automatic(Profile),
    AtMost(NonZeroUsize),
}

pub struct Admission {
    profile: Profile,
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

pub fn peak_of(profile: Profile, file_bytes: u64) -> u64 {
    let per_two_bytes = match profile {
        Profile::Light | Profile::Balanced => PEAK_PER_TWO_BYTES_LIGHT_OR_BALANCED,
        Profile::Max => PEAK_PER_TWO_BYTES_MAX,
    };
    PEAK_OF_ANY_FILE.saturating_add(file_bytes.saturating_mul(per_two_bytes) / 2)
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
            Jobs::Automatic(_) => NonZeroUsize::new(threads).unwrap_or(NonZeroUsize::MIN),
            Jobs::AtMost(jobs) => jobs,
        }
    }

    pub fn admission(self, threads: usize) -> Admission {
        let (profile, budget) = match self {
            Jobs::Automatic(profile) => (profile, memory_budget()),
            Jobs::AtMost(_) => (Profile::default(), u64::MAX),
        };
        Admission {
            profile,
            budget,
            at_once: self.at_once(threads).get(),
            running: Mutex::default(),
            turn: Condvar::new(),
        }
    }
}

impl Admission {
    pub fn admit(&self, at: usize, file_bytes: u64) -> Admitted<'_> {
        let peak = peak_of(self.profile, file_bytes);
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
    available_memory().map_or(BUDGET_WHEN_MEMORY_IS_UNKNOWN, |available| {
        available / 5 * BUDGET_IN_FIFTHS_OF_AVAILABLE
    })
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

    fn starting_together(profile: Profile, sizes: &[u64], budget: u64, at_once: usize) -> usize {
        sizes
            .iter()
            .try_fold((0, 0), |(files, peak), &size| {
                let more = peak_of(profile, size);
                may_start(files, peak, more, budget, at_once)
                    .then(|| (files + 1, peak + more))
                    .ok_or(files)
            })
            .map_or_else(|files| files, |(files, _)| files)
    }

    #[test]
    fn the_estimate_covers_the_measured_peaks_of_each_profile() {
        assert_eq!(peak_of(Profile::Balanced, 60 * MB), 570 * MB);
        assert_eq!(peak_of(Profile::Light, 306 * MB), 1_677 * MB);
        assert_eq!(peak_of(Profile::Balanced, 635 * MB), 3_157_500_000);
        assert_eq!(peak_of(Profile::Max, 635 * MB), 4_110 * MB);
    }

    #[test]
    fn small_replays_start_together_up_to_the_number_of_threads() {
        let balanced = Profile::Balanced;
        assert_eq!(starting_together(balanced, &[60 * MB; 8], 8 * GB, 6), 6);
        assert_eq!(starting_together(balanced, &[60 * MB; 8], 8 * GB, 12), 8);
        assert_eq!(starting_together(balanced, &[60 * MB; 3], 8 * GB, 1), 1);
    }

    #[test]
    fn large_replays_start_only_as_many_as_the_memory_budget_holds() {
        let budget_of_18_gb_available = 18 * GB / 5 * 4;
        assert_eq!(
            starting_together(
                Profile::Balanced,
                &[306 * MB; 12],
                budget_of_18_gb_available,
                12
            ),
            8
        );
        assert_eq!(
            starting_together(
                Profile::Balanced,
                &[635 * MB; 12],
                budget_of_18_gb_available,
                12
            ),
            4
        );
        assert_eq!(
            starting_together(Profile::Max, &[635 * MB; 12], budget_of_18_gb_available, 12),
            3
        );
        assert_eq!(
            starting_together(Profile::Balanced, &[306 * MB, 60 * MB, 60 * MB], 2 * GB, 12),
            1
        );
        assert_eq!(
            starting_together(
                Profile::Balanced,
                &[306 * MB, 60 * MB, 60 * MB],
                2_500 * MB,
                12
            ),
            2
        );
    }

    #[test]
    fn a_replay_larger_than_the_whole_budget_still_starts_alone() {
        let huge = peak_of(Profile::Max, 2 * GB);
        assert!(may_start(0, 0, huge, GB, 4));
        assert!(!may_start(1, huge, peak_of(Profile::Max, MB), GB, 4));
        assert_eq!(starting_together(Profile::Max, &[2 * GB, MB], GB, 4), 1);
    }

    #[test]
    fn a_fixed_number_of_jobs_ignores_memory() {
        let admission =
            Jobs::AtMost(NonZeroUsize::new(3).unwrap_or(NonZeroUsize::MIN)).admission(12);
        assert_eq!((admission.budget, admission.at_once), (u64::MAX, 3));
        assert_eq!(Jobs::Automatic(Profile::Max).at_once(6).get(), 6);
    }

    #[test]
    fn available_memory_is_read_from_meminfo_in_bytes() {
        let meminfo =
            "MemTotal:       32000000 kB\nMemFree:  100 kB\nMemAvailable:   11000000 kB\n";
        assert_eq!(mem_available_in(meminfo), Some(11_264_000_000));
        assert_eq!(mem_available_in("MemTotal: 1 kB\n"), None);
    }
}
