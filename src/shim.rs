//! The two small helpers that run inside a job's scope.
//!
//! `ramq shim` stays next to the command. It samples the scope's real memory
//! use, and when the command ends it reads the kernel's memory-kill counters
//! and leaves a report for `ramq run`, before the scope disappears.
//!
//! `ramq exec-job` raises its own `oom_score_adj` and then becomes the
//! command, so the kernel picks the command, not the shim, when memory runs out.

use crate::cgroup;
use crate::proto::Report;
use std::ffi::OsString;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

/// How often the job's memory use is sampled for the peak figure.
const SAMPLE_EVERY: Duration = Duration::from_millis(100);

pub struct ShimArgs {
    pub report: PathBuf,
    pub oom_score_adj: i32,
    pub command: Vec<OsString>,
}

pub fn shim(args: ShimArgs) -> u8 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("ramq: cannot start the job: {e}");
            return 126;
        }
    };
    runtime.block_on(watch(args))
}

async fn watch(args: ShimArgs) -> u8 {
    // A scope stop signals every process in it. The shim must outlive the
    // command to report, so it takes these signals and carries on.
    let caught = [
        SignalKind::terminate(),
        SignalKind::interrupt(),
        SignalKind::hangup(),
        SignalKind::quit(),
    ];
    let mut signals = Vec::new();
    for kind in caught {
        match signal(kind) {
            Ok(stream) => signals.push(stream),
            Err(e) => {
                eprintln!("ramq: cannot start the job: {e}");
                return 126;
            }
        }
    }
    let [mut term, mut int, mut hup, mut quit] = match <[_; 4]>::try_from(signals) {
        Ok(streams) => streams,
        Err(_) => return 126,
    };

    let scope = cgroup::of_process(None).map(|path| cgroup::dir(&path));
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("ramq: cannot start the job: {e}");
            return 126;
        }
    };
    let began = Instant::now();
    let spawned = tokio::process::Command::new(exe)
        .arg("exec-job")
        .arg("--oom-score-adj")
        .arg(args.oom_score_adj.to_string())
        .arg("--")
        .args(&args.command)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            eprintln!("ramq: cannot start the job: {e}");
            return 126;
        }
    };

    // One sample now and one at the end, so that even a command shorter
    // than the sampling interval is measured.
    let mut peak = scope.as_deref().and_then(cgroup::used);
    let mut sample = tokio::time::interval(SAMPLE_EVERY);
    sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            _ = sample.tick() => {
                if let Some(used) = scope.as_deref().and_then(cgroup::used) {
                    peak = peak.max(Some(used));
                }
            }
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = hup.recv() => {}
            _ = quit.recv() => {}
        }
    };

    peak = peak.max(scope.as_deref().and_then(cgroup::used));
    let kills = scope.as_deref().and_then(cgroup::kills);
    let (code, signal) = match &status {
        Ok(status) => (status.code(), status.signal()),
        Err(_) => (Some(1), None),
    };
    let report = Report {
        code,
        signal,
        took_ms: began.elapsed().as_millis() as u64,
        peak,
        kills,
    };
    if let Err(e) = write_report(&args.report, &report) {
        eprintln!(
            "ramq: cannot write the job's report to {}: {e}",
            args.report.display()
        );
    }
    match (code, signal) {
        (Some(code), _) => code as u8,
        (None, Some(signal)) => (128 + signal) as u8,
        (None, None) => 1,
    }
}

/// Written in one step, so `ramq run` never reads half a report.
fn write_report(path: &Path, report: &Report) -> std::io::Result<()> {
    let staged = path.with_extension("tmp");
    std::fs::write(&staged, serde_json::to_vec(report)?)?;
    std::fs::rename(staged, path)
}

/// Reads and removes the report the shim left, if it got that far.
pub fn take_report(path: &Path) -> Option<Report> {
    let bytes = std::fs::read(path).ok()?;
    let _ = std::fs::remove_file(path);
    serde_json::from_slice(&bytes).ok()
}

pub fn exec_job(oom_score_adj: i32, command: Vec<OsString>) -> u8 {
    raise_oom_score(oom_score_adj);
    let Some(program) = command.first() else {
        return 126;
    };
    let error = std::process::Command::new(program)
        .args(&command[1..])
        .exec();
    eprintln!(
        "ramq: cannot start `{}`: {error}",
        program.to_string_lossy()
    );
    if error.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

/// Sets this process's `oom_score_adj` to the configured value, and in any
/// case above the shim's, which has the value this process started with.
/// Raising it needs no privilege.
fn raise_oom_score(configured: i32) {
    const FILE: &str = "/proc/self/oom_score_adj";
    let current: i32 = std::fs::read_to_string(FILE)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    let wanted = configured.max(current.saturating_add(1)).min(1000);
    if wanted > current {
        let _ = std::fs::write(FILE, wanted.to_string());
    }
}
