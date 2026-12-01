// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Abandoned lookup and command processes stop promptly, including a lookup cancelled before launch.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

/// One random value per process boot: this standalone binary has no shared support module, and
/// a pid alone is not unique across runs (the pid-recycling class). Unix-only like the
/// test it names, so non-unix targets never see it unused.
#[cfg(unix)]
fn boot_nonce() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static NONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *NONCE.get_or_init(|| RandomState::new().hash_one(0u64))
}

#[cfg(unix)]
#[test]
fn a_lookup_that_is_no_longer_wanted_stops_its_process() {
    use beamcraft_host::control::Cancellation;
    use beamcraft_ui::command::{self, run_cancellable};
    use beamcraft_ui::stats::Stats;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let stats = Stats::default();
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cancel-{}", boot_nonce()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    // A stand-in CLI that never answers; `exec` makes the sleep the process itself, so killing
    // the child ends it.
    let slow = dir.join("slow-cli");
    fs::write(&slow, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let giving_up = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let (killed, runs) = (stats.cli_killed.get(), stats.cli_runs.get());
    let started = Instant::now();
    let result = run_cancellable(
        &slow,
        &[],
        command::DEADLINE,
        command::MAX_OUTPUT,
        &cancel,
        &stats,
    );
    giving_up.join().unwrap();
    assert_eq!(result.unwrap_err().code, "CANCELLED");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stats.cli_runs.get(), runs + 1);
    assert_eq!(stats.cli_killed.get(), killed + 1);
    assert_eq!(stats.cli_active.get(), 0, "the process is gone");

    let cancel = Cancellation::default();
    let flag = cancel.clone();
    let giving_up = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.cancel();
    });
    let started = Instant::now();
    let properties = command::lookup(&slow, &dir, "019a7bf0-0000-7000-8000-000000000001", &cancel);
    giving_up.join().unwrap();
    assert_eq!(properties.unwrap_err().code, "CANCELLED");
    assert!(started.elapsed() < Duration::from_secs(10));
    // The pre-cancelled lookup returns its cancellation even for an absent executable.
    let properties = command::lookup(
        &dir.join("no-worker"),
        &dir,
        "019a7bf0-0000-7000-8000-000000000001",
        &cancel,
    );
    assert_eq!(properties.unwrap_err().code, "CANCELLED");
    let _ = fs::remove_dir_all(&dir);
}
