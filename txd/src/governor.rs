use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Machine-wide CPU permit backed by kernel `flock(2)` unit files so concurrent worktree
/// daemons share one concurrency budget without a central coordinator process.
pub struct CpuPermit {
    _unit_locks: Vec<File>,
    parallelism: usize,
}

impl CpuPermit {
    pub fn parallelism(&self) -> usize {
        self.parallelism
    }
}

pub fn governor_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("TXD_GOVERNOR_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if cfg!(test) {
        return std::env::temp_dir().join(format!("txd_test_gov_{}", std::process::id()));
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(home).join(".txd/governor")
}

pub fn host_cpu_budget() -> usize {
    if let Ok(raw) = std::env::var("TXD_CPU_BUDGET") {
        if let Ok(val) = raw.trim().parse::<usize>() {
            return val.clamp(1, 32);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 16))
        .unwrap_or(8)
}

pub fn acquire_cpu_units(requested: usize) -> CpuPermit {
    let dir = governor_dir();
    let total = host_cpu_budget();
    acquire_cpu_units_in_dir(&dir, total, requested)
}

pub fn acquire_for_typecheck() -> CpuPermit {
    acquire_cpu_units(1)
}

pub fn acquire_for_specs(spec_count: usize, run_all_suites: bool) -> CpuPermit {
    let total = host_cpu_budget();
    let units = if run_all_suites || spec_count > 8 {
        total.div_ceil(2).clamp(1, 6)
    } else if spec_count > 2 {
        (total / 3).clamp(1, 4)
    } else {
        2.min(total)
    };
    acquire_cpu_units(units)
}

pub fn acquire_cpu_units_in_dir(dir: &Path, total: usize, requested: usize) -> CpuPermit {
    let total = total.max(1);
    let needed = requested.clamp(1, total);

    if fs::create_dir_all(dir).is_err() {
        return CpuPermit {
            _unit_locks: Vec::new(),
            parallelism: needed,
        };
    }

    let turnstile_path = dir.join("turnstile.lock");
    let Ok(turnstile) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&turnstile_path)
    else {
        return CpuPermit {
            _unit_locks: Vec::new(),
            parallelism: needed,
        };
    };

    if !flock_blocking(&turnstile) {
        return CpuPermit {
            _unit_locks: Vec::new(),
            parallelism: needed,
        };
    }

    // Hold the turnstile across retries so heavy multi-unit callers cannot starve behind
    // continuous small callers, while releasing partial unit locks between polls to avoid deadlock.
    let acquired = loop {
        let mut units = Vec::with_capacity(needed);
        for i in 0..total {
            let unit_path = dir.join(format!("unit_{i}.lock"));
            let Ok(file) = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&unit_path)
            else {
                continue;
            };
            if flock_try_exclusive(&file) {
                units.push(file);
                if units.len() == needed {
                    break;
                }
            }
        }
        if units.len() == needed {
            break units;
        }
        drop(units);
        std::thread::sleep(Duration::from_millis(15));
    };

    drop(turnstile);
    CpuPermit {
        _unit_locks: acquired,
        parallelism: needed,
    }
}

fn flock_blocking(file: &File) -> bool {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return false;
        }
    }
}

fn flock_try_exclusive(file: &File) -> bool {
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Instant;

    #[test]
    fn heavy_permits_serialize_cleanly_and_never_exceed_budget() {
        let dir = std::env::temp_dir().join(format!("txd_gov_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let active_units = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let p1 = acquire_cpu_units_in_dir(&dir, 4, 3);
        assert_eq!(p1.parallelism(), 3);
        active_units.fetch_add(3, Ordering::SeqCst);
        max_seen.fetch_max(active_units.load(Ordering::SeqCst), Ordering::SeqCst);

        let dir_clone = dir.clone();
        let active_clone = Arc::clone(&active_units);
        let max_clone = Arc::clone(&max_seen);
        let handle = std::thread::spawn(move || {
            let t0 = Instant::now();
            let p2 = acquire_cpu_units_in_dir(&dir_clone, 4, 3);
            let waited = t0.elapsed();
            let cur = active_clone.fetch_add(p2.parallelism(), Ordering::SeqCst) + p2.parallelism();
            max_clone.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            active_clone.fetch_sub(p2.parallelism(), Ordering::SeqCst);
            drop(p2);
            waited
        });

        std::thread::sleep(Duration::from_millis(120));
        // Second caller must still be blocked while 3/4 units are held.
        assert_eq!(max_seen.load(Ordering::SeqCst), 3);

        active_units.fetch_sub(3, Ordering::SeqCst);
        drop(p1);

        let waited = handle.join().unwrap();
        assert!(
            waited >= Duration::from_millis(80),
            "expected second 3-unit caller to wait until drop, waited {waited:?}"
        );
        assert!(max_seen.load(Ordering::SeqCst) <= 4);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_permits_can_share_budget_concurrently() {
        let dir = std::env::temp_dir().join(format!("txd_gov_share_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p1 = acquire_cpu_units_in_dir(&dir, 4, 2);
        let p2 = acquire_cpu_units_in_dir(&dir, 4, 2);
        assert_eq!(p1.parallelism(), 2);
        assert_eq!(p2.parallelism(), 2);
        drop(p1);
        drop(p2);

        // Immediately reusable after drop.
        let p3 = acquire_cpu_units_in_dir(&dir, 4, 4);
        assert_eq!(p3.parallelism(), 4);
        drop(p3);

        let _ = fs::remove_dir_all(&dir);
    }
}
