//! The wire format: one JSON object per line over `$XDG_RUNTIME_DIR/ramq.sock`.
//!
//! A connection carries one claim, from `claim` (or `resume` after a daemon
//! restart) to `done`, or one status request. A connection that closes
//! without `done` means its client died: the daemon stops what is left of
//! the job and frees the claim once the job's scope is empty.

use crate::admission::{Blocker, JobId, Millis, Reason, Snapshot};
use crate::cgroup::Kills;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Claim {
        mem: u64,
        wait_ms: Millis,
        timeout_ms: Millis,
        cwd: String,
        action: String,
    },
    /// The job's scope exists and the command is running in it. `cgroup` is
    /// the scope's path as `/proc/<pid>/cgroup` shows it.
    Started {
        id: JobId,
        unit: String,
        cgroup: String,
    },
    /// The command has ended. `report` is missing if the shim died with it;
    /// the daemon then answers with its own last `reading`.
    /// `exit` is what `ramq run` itself exits with, which the history keeps.
    Done {
        id: JobId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<Report>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<u8>,
    },
    /// After a daemon restart: the claim this client already had.
    /// `elapsed_ms` is its time in the queue, or since the grant if `running`.
    Resume {
        id: JobId,
        mem: u64,
        wait_ms: Millis,
        timeout_ms: Millis,
        cwd: String,
        action: String,
        elapsed_ms: Millis,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running: Option<Running>,
    },
    Status,
}

/// What a client with a running job tells a restarted daemon about it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Running {
    /// Missing if the scope was still being created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<u64>,
}

/// What the shim measured, written before the job's scope disappears.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The command's exit code, or the signal that ended it.
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub took_ms: Millis,
    /// Highest `anon` plus `shmem` of the scope, sampled every 100 ms.
    /// Missing without a memory cgroup.
    pub peak: Option<u64>,
    /// The kernel's memory-kill counters for the scope. Missing without a
    /// memory cgroup.
    pub kills: Option<Kills>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum Reply {
    Queued {
        id: JobId,
        position: usize,
        reason: Reason,
        blocked_by: Blocker,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        behind: Option<JobId>,
        available: u64,
        margin: u64,
    },
    /// `unit` is the scope to run the job in. `cap` is its memory limit, and
    /// is missing when the kill setting is off.
    Granted {
        id: JobId,
        waited_ms: Millis,
        unit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<u64>,
    },
    /// The claim can never fit; `max` is the largest claim accepted.
    Rejected {
        id: JobId,
        reason: String,
        max: u64,
    },
    /// The `wait_ms` limit passed; the command must not run.
    TimedOut {
        id: JobId,
        waited_ms: Millis,
        available: u64,
        margin: u64,
    },
    /// No `started` arrived in time after the grant, so the claim was freed.
    Revoked {
        id: JobId,
    },
    /// The answer to `resume`.
    Resumed {
        id: JobId,
    },
    /// The answer to a `done` without a report: the memory-kill counters the
    /// daemon last read for the job, which may be older than its end.
    Reading {
        id: JobId,
        kills: Option<Kills>,
    },
    Status(Snapshot),
    Error {
        message: String,
    },
}

pub fn runtime_dir() -> Result<PathBuf, String> {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Err("XDG_RUNTIME_DIR is not set, so there is no ramq socket".into()),
    }
}

pub fn socket_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join("ramq.sock"))
}

/// `$XDG_RUNTIME_DIR/ramq`, for the daemon's state file and job reports.
/// Created for the user only.
pub fn state_dir() -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = runtime_dir()?.join("ramq");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

pub fn encode<T: Serialize>(message: &T) -> String {
    let mut line = serde_json::to_string(message).expect("wire messages always serialize");
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_from_the_spec_parse() {
        let claim = r#"{"op":"claim","mem":4294967296,"wait_ms":1200000,"timeout_ms":1200000,"cwd":"/home/me/api","action":"test-full"}"#;
        assert!(matches!(
            serde_json::from_str(claim),
            Ok(Request::Claim {
                mem: 4294967296,
                wait_ms: 1200000,
                ..
            })
        ));
        let queued = r#"{"ev":"queued","id":42,"position":2,"reason":"no_memory","blocked_by":"jobs","available":1,"margin":1}"#;
        assert!(matches!(
            serde_json::from_str(queued),
            Ok(Reply::Queued {
                id: 42,
                position: 2,
                ..
            })
        ));
        let granted =
            r#"{"ev":"granted","id":42,"waited_ms":0,"unit":"ramq-42.scope","cap":6442450944}"#;
        assert!(matches!(
            serde_json::from_str(granted),
            Ok(Reply::Granted {
                id: 42,
                cap: Some(6442450944),
                ..
            })
        ));
        let uncapped = r#"{"ev":"granted","id":42,"waited_ms":0,"unit":"ramq-42.scope"}"#;
        assert!(matches!(
            serde_json::from_str(uncapped),
            Ok(Reply::Granted { cap: None, .. })
        ));
        let started = r#"{"op":"started","id":42,"unit":"ramq-42.scope","cgroup":"/app.slice/ramq-42.scope"}"#;
        assert!(matches!(
            serde_json::from_str(started),
            Ok(Request::Started { id: 42, .. })
        ));
    }

    #[test]
    fn messages_are_one_line_each() {
        assert_eq!(encode(&Request::Status), "{\"op\":\"status\"}\n");
        let done = encode(&Request::Done {
            id: 7,
            report: None,
            exit: None,
        });
        assert_eq!(done, "{\"op\":\"done\",\"id\":7}\n");
        let report = Report {
            code: Some(0),
            took_ms: 5,
            peak: Some(9),
            ..Report::default()
        };
        let line = encode(&Request::Done {
            id: 7,
            exit: Some(76),
            report: Some(report.clone()),
        });
        assert_eq!(line.matches('\n').count(), 1);
        match serde_json::from_str(&line) {
            Ok(Request::Done { report: back, .. }) => assert_eq!(back, Some(report)),
            other => panic!("{other:?}"),
        }
    }
}
