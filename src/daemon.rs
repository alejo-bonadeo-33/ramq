//! `ramqd`: one single-threaded event loop that owns the ledger and the queue.
//!
//! Connection tasks only move lines between sockets and the loop. Every
//! decision is made in [`Daemon::event`], one event at a time, by the pure
//! rules in [`crate::admission`]. Around them the daemon reads each job's
//! cgroup, stops scopes whose owner is gone, and frees a claim only when its
//! scope is empty.

use crate::admission::{Claim, Effect, Event, JobId, Ledger, Limits, Millis, Reading};
use crate::cgroup::{self, Kills};
use crate::history::{self, Run};
use crate::proto::{self, Reply, Request};
use crate::units::{fmt_duration, fmt_size};
use crate::{config, logging, meminfo};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener as StdListener, UnixStream as StdStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// A granted claim with no `started` message is freed after this long.
const START_GRACE_MS: Millis = 5000;

/// After a restart that left clients behind, nothing is granted for this
/// long, so that they can reconnect and be charged first.
const RECOVERY_MS: Millis = 3000;

/// How often running jobs are read for their memory-kill counters.
const WATCH_RUNNING: Duration = Duration::from_secs(1);

/// How often a scope that is being stopped is checked for being empty.
const WATCH_STOPPING: Duration = Duration::from_millis(50);

/// Scopes get `TimeoutStopSec=5s`, so systemd sends SIGKILL five seconds
/// after SIGTERM. If a scope is still not empty this long after the stop,
/// the daemon sends SIGKILL itself.
const KILL_AFTER: Duration = Duration::from_secs(7);

/// Longest request line accepted from a client.
const MAX_LINE: u64 = 64 * 1024;

pub struct Options {
    /// Where to read memory figures from. Tests point this at a plain file.
    pub meminfo: PathBuf,
    /// Scopes are named `<prefix><id>.scope`. Tests use their own prefix.
    pub unit_prefix: String,
}

type ConnId = u64;

enum Inbound {
    Request(ConnId, Request),
    Invalid(ConnId, String),
    Closed(ConnId),
}

struct Conn {
    out: mpsc::UnboundedSender<String>,
    job: Option<JobId>,
}

/// A granted claim and what the daemon knows about its scope.
struct Job {
    unit: String,
    /// The scope's cgroup directory, once the client reported it.
    dir: Option<PathBuf>,
    /// The memory-kill counters as last read.
    kills: Option<Kills>,
    /// Set when the owner is gone and the scope was told to stop.
    stopping: Option<Instant>,
    killed: bool,
}

/// What survives a daemon restart, in `$XDG_RUNTIME_DIR/ramq/state.json`.
/// It is not a copy of the ledger: that is rebuilt from the clients that
/// reconnect and the scopes that still exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    /// So that a claim id, and with it a scope name, is never used twice.
    last_id: JobId,
    /// Whether any client was queued or running. If so, the next daemon
    /// waits for them before granting.
    busy: bool,
}

struct Recovery {
    until: Millis,
    /// Scopes found at start. Those nobody reclaims are stopped at `until`.
    survivors: Vec<(JobId, String)>,
}

struct Daemon {
    limits: Limits,
    ledger: Ledger,
    conns: HashMap<ConnId, Conn>,
    owner: HashMap<JobId, ConnId>,
    jobs: HashMap<JobId, Job>,
    meminfo: PathBuf,
    last_total: u64,
    /// The clock: wall time at start, then counted monotonically.
    epoch_ms: Millis,
    started: Instant,
    unit_prefix: String,
    state_file: Option<PathBuf>,
    saved: Option<Saved>,
    recovery: Option<Recovery>,
    config_error: Option<String>,
    /// How many runs of each action the history keeps.
    history_keep: usize,
    /// The config file as last loaded: its modification time and size.
    config_seen: Option<(SystemTime, u64)>,
    /// When the scopes were last looked at. Kept apart from the loop's sleep,
    /// which starts over with every message.
    watched: Instant,
}

pub fn main(options: Options) -> u8 {
    logging::init();
    let config = match config::load() {
        Ok(config) => config,
        Err(e) => {
            error!("{e}");
            return 78;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            error!("cannot start the event loop: {e}");
            return 1;
        }
    };
    match runtime.block_on(serve(config, options)) {
        Ok(()) => 0,
        Err(e) => {
            error!("{e}");
            1
        }
    }
}

fn limits(config: &config::Config) -> Limits {
    Limits {
        margin: config.margin,
        max_bypass: config.max_bypass,
        start_grace_ms: START_GRACE_MS,
        cap_factor: config.kill_over_cap.then_some(config.cap_factor),
    }
}

async fn serve(config: config::Config, options: Options) -> io::Result<()> {
    let first = meminfo::read(&options.meminfo)?;
    let (listener, bound) = listen()?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;

    let state_file = match proto::state_dir() {
        Ok(dir) => Some(dir.join("state.json")),
        Err(e) => {
            warn!("{e}; claim ids and the queue will not survive a restart");
            None
        }
    };
    let mut daemon = Daemon {
        limits: limits(&config),
        ledger: Ledger::default(),
        conns: HashMap::new(),
        owner: HashMap::new(),
        jobs: HashMap::new(),
        meminfo: options.meminfo,
        last_total: first.total,
        epoch_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as Millis),
        started: Instant::now(),
        unit_prefix: options.unit_prefix,
        state_file,
        saved: None,
        recovery: None,
        config_error: None,
        history_keep: config.runs_per_action,
        config_seen: config_stamp(),
        watched: Instant::now(),
    };
    info!(
        "ramqd ready: {} total, {} margin, max_bypass {}, {}, socket {}",
        fmt_size(first.total),
        fmt_size(config.margin),
        config.max_bypass,
        match daemon.limits.cap_factor {
            Some(factor) => format!("jobs killed at {factor} times their claim"),
            None => "jobs not capped".into(),
        },
        if bound.is_some() {
            "bound by ramqd"
        } else {
            "passed by systemd"
        },
    );
    daemon.recover();

    let (inbox, mut inbound) = mpsc::unbounded_channel();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut next_conn: ConnId = 0;

    loop {
        let nap = daemon.nap();
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    next_conn += 1;
                    let out = connect(next_conn, stream, inbox.clone());
                    daemon.conns.insert(next_conn, Conn { out, job: None });
                }
                Err(e) => {
                    warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(message) = inbound.recv() => daemon.handle(message),
            _ = sleep(nap) => {
                daemon.watch();
                daemon.event(Event::Tick);
            }
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
        }
    }

    // Jobs keep running in their scopes; the state file tells the next
    // daemon whether to wait for their clients.
    info!("ramqd stopping");
    if let Some(path) = bound {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

async fn sleep(nap: Option<Duration>) {
    match nap {
        Some(nap) => tokio::time::sleep(nap).await,
        None => std::future::pending().await,
    }
}

/// Takes the listening socket from systemd, or binds it when started by hand.
/// Returns the path to remove on exit when the daemon made the socket itself.
fn listen() -> io::Result<(StdListener, Option<PathBuf>)> {
    if let Some(listener) = inherited_listener() {
        return Ok((listener, None));
    }

    let path = proto::socket_path().map_err(io::Error::other)?;
    let listener = match StdListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if StdStream::connect(&path).is_ok() {
                return Err(io::Error::other(format!(
                    "another ramqd already listens on {}",
                    path.display()
                )));
            }
            // Left over from a daemon that died; nobody is listening.
            std::fs::remove_file(&path)?;
            StdListener::bind(&path)?
        }
        Err(e) => return Err(e),
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, Some(path)))
}

/// Under systemd the unit sets `StandardInput=socket`, so the listening
/// socket is stdin. systemd sets no `LISTEN_FDS` in that mode; the socket is
/// recognised by being in the listening state. Taking it from stdin needs no
/// raw file descriptor and so no unsafe code.
fn inherited_listener() -> Option<StdListener> {
    let stdin = io::stdin();
    if !rustix::net::sockopt::socket_acceptconn(&stdin).unwrap_or(false) {
        return None;
    }
    let listener = StdListener::from(stdin.as_fd().try_clone_to_owned().ok()?);
    listener.local_addr().ok()?;
    Some(listener)
}

/// Starts the two tasks of a connection and returns the channel to write to
/// it. Dropping the channel flushes what was queued and closes our side.
fn connect(
    id: ConnId,
    stream: UnixStream,
    inbox: mpsc::UnboundedSender<Inbound>,
) -> mpsc::UnboundedSender<String> {
    let (reader, mut writer) = stream.into_split();
    let (out, mut outgoing) = mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        while let Some(line) = outgoing.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            let read = (&mut reader).take(MAX_LINE).read_line(&mut line).await;
            let message = match read {
                Ok(0) | Err(_) => break,
                Ok(_) if !line.ends_with('\n') => {
                    Inbound::Invalid(id, "request line too long or cut short".into())
                }
                Ok(_) => match serde_json::from_str(&line) {
                    Ok(request) => Inbound::Request(id, request),
                    Err(e) => Inbound::Invalid(id, format!("bad request: {e}")),
                },
            };
            let invalid = matches!(message, Inbound::Invalid(..));
            if inbox.send(message).is_err() || invalid {
                break;
            }
        }
        let _ = inbox.send(Inbound::Closed(id));
    });

    out
}

/// The scopes named `<prefix><id>.scope` that the user manager still has.
fn surviving_scopes(prefix: &str) -> io::Result<Vec<(JobId, String)>> {
    let listed = std::process::Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--type=scope",
            "--plain",
            "--no-legend",
        ])
        .arg(format!("{prefix}*.scope"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !listed.status.success() {
        return Err(io::Error::other("systemctl --user list-units failed"));
    }
    let text = String::from_utf8_lossy(&listed.stdout);
    Ok(text
        .lines()
        .filter_map(|line| {
            let unit = line.split_whitespace().next()?;
            let id = unit
                .strip_prefix(prefix)?
                .strip_suffix(".scope")?
                .parse()
                .ok()?;
            Some((id, unit.to_string()))
        })
        .collect())
}

/// `systemctl --user stop`: SIGTERM to everything in the scope, then SIGKILL
/// after the scope's `TimeoutStopSec`. Does nothing if the scope is gone.
fn stop_unit(unit: &str) {
    systemctl(&["stop", unit]);
}

fn stop_unit_after(unit: &str, delay: Duration) {
    let unit = unit.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        stop_unit(&unit);
    });
}

/// The config file's modification time and size, to notice a change.
fn config_stamp() -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(config::path()?).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn systemctl(args: &[&str]) {
    let mut command = tokio::process::Command::new("systemctl");
    command.arg("--user").args(args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    tokio::spawn(async move {
        let _ = command.status().await;
    });
}

impl Daemon {
    fn now(&self) -> Millis {
        self.epoch_ms + self.started.elapsed().as_millis() as Millis
    }

    fn unit(&self, id: JobId) -> String {
        format!("{}{id}.scope", self.unit_prefix)
    }

    /// Rebuilds what an earlier daemon left: never a saved ledger, only the
    /// last id it gave out, whether it had clients, and the scopes that are
    /// still there. The clients bring the rest when they reconnect.
    fn recover(&mut self) {
        let previous: Option<Saved> = (self.state_file.as_deref())
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let survivors = match surviving_scopes(&self.unit_prefix) {
            Ok(scopes) => scopes,
            Err(e) => {
                warn!(
                    "cannot ask the systemd user manager for scopes ({e}); without it jobs cannot be capped, measured or stopped"
                );
                Vec::new()
            }
        };
        let last_seen = survivors.iter().map(|(id, _)| *id).max().unwrap_or(0);
        self.ledger
            .skip_ids_to(previous.map_or(0, |saved| saved.last_id).max(last_seen));

        if previous.is_some_and(|saved| saved.busy) || !survivors.is_empty() {
            let until = self.now() + RECOVERY_MS;
            self.ledger.hold_grants_until(until);
            info!(
                "restart: an earlier daemon left clients behind and {} scope(s) are still running; waiting {} for them to reconnect before granting",
                survivors.len(),
                fmt_duration(RECOVERY_MS),
            );
            self.recovery = Some(Recovery { until, survivors });
        }
        self.save();
    }

    fn end_recovery(&mut self) {
        let Some(recovery) = self.recovery.take() else {
            return;
        };
        for (id, unit) in recovery.survivors {
            if !self.jobs.contains_key(&id) {
                warn!("{unit}: no client came back for it, stopping it");
                stop_unit(&unit);
            }
        }
        info!(
            "restart: granting again, {} claimed by {} job(s) that came back",
            fmt_size(self.ledger.claimed()),
            self.jobs.len()
        );
        self.save();
    }

    fn save(&mut self) {
        let state = Saved {
            last_id: self.ledger.last_id(),
            busy: !self.ledger.is_empty() || self.recovery.is_some(),
        };
        let Some(path) = &self.state_file else {
            return;
        };
        if self.saved == Some(state) {
            return;
        }
        let staged = path.with_extension("tmp");
        let written = serde_json::to_vec(&state)
            .map_err(io::Error::other)
            .and_then(|bytes| std::fs::write(&staged, bytes))
            .and_then(|()| std::fs::rename(&staged, path));
        match written {
            Ok(()) => self.saved = Some(state),
            Err(e) => warn!("cannot write {}: {e}", path.display()),
        }
    }

    /// How long the loop may sleep before it must look again.
    fn nap(&self) -> Option<Duration> {
        let now = self.now();
        let until = |at: Millis| Duration::from_millis(at.saturating_sub(now));
        let ledger = self.ledger.next_wakeup(now).map(until);
        let recovery = self.recovery.as_ref().map(|r| until(r.until));
        let stopping = self.jobs.values().any(|job| job.stopping.is_some());
        let running = self.jobs.values().any(|job| job.dir.is_some());
        let every = if stopping {
            Some(WATCH_STOPPING)
        } else if running {
            Some(WATCH_RUNNING)
        } else {
            None
        };
        let watch = every.map(|every| every.saturating_sub(self.watched.elapsed()));
        ledger.into_iter().chain(recovery).chain(watch).min()
    }

    /// Looks at every job's scope: frees the claims of stopped scopes that
    /// are now empty, and keeps the last memory-kill counters of the others.
    fn watch(&mut self) {
        self.watched = Instant::now();
        let mut empty = Vec::new();
        for (&id, job) in &mut self.jobs {
            let Some(dir) = &job.dir else {
                continue;
            };
            match job.stopping {
                Some(_) if !cgroup::populated(dir) => empty.push(id),
                Some(since) if !job.killed && since.elapsed() >= KILL_AFTER => {
                    warn!(
                        "{}: still not empty {} after the stop, sending SIGKILL",
                        job.unit,
                        fmt_duration(KILL_AFTER.as_millis() as Millis)
                    );
                    job.killed = true;
                    systemctl(&["kill", "--signal=SIGKILL", &job.unit]);
                }
                Some(_) => {}
                None => {
                    if let Some(kills) = cgroup::kills(dir) {
                        job.kills = Some(kills);
                    }
                }
            }
        }
        for id in empty {
            if let Some(job) = self.jobs.remove(&id) {
                info!("claim {id}: {} is empty, claim freed", job.unit);
            }
            self.event(Event::Gone(id));
        }
        if self
            .recovery
            .as_ref()
            .is_some_and(|r| self.now() >= r.until)
        {
            self.end_recovery();
        }
    }

    /// A fresh reading of the machine and of each job's scope. If meminfo
    /// cannot be read, report no available memory, so nothing is granted on
    /// figures the daemon does not have.
    fn reading(&mut self) -> Reading {
        let mut reading = match meminfo::read(&self.meminfo) {
            Ok(mem) => {
                self.last_total = mem.total;
                mem
            }
            Err(e) => {
                warn!("cannot read {}: {e}", self.meminfo.display());
                Reading::new(self.last_total, 0)
            }
        };
        for (&id, job) in &self.jobs {
            if let Some(used) = job.dir.as_deref().and_then(cgroup::used) {
                reading.actual.insert(id, used);
            }
        }
        reading
    }

    /// The config file may change while the daemon runs. The kill setting,
    /// like the rest, applies to jobs started after the change.
    fn follow_config(&mut self) {
        let stamp = config_stamp();
        if stamp == self.config_seen {
            return;
        }
        self.config_seen = stamp;
        match config::load() {
            Ok(config) => {
                self.limits = limits(&config);
                self.history_keep = config.runs_per_action;
                self.config_error = None;
                info!(
                    "config changed: {} margin, max_bypass {}, kill_over_cap {}",
                    fmt_size(config.margin),
                    config.max_bypass,
                    config.kill_over_cap
                );
            }
            Err(e) => {
                if self.config_error.as_ref() != Some(&e) {
                    warn!("{e}; keeping the settings from before");
                }
                self.config_error = Some(e);
            }
        }
    }

    fn handle(&mut self, message: Inbound) {
        match message {
            Inbound::Closed(conn) => self.hang_up(conn),
            Inbound::Invalid(conn, message) => self.refuse(conn, message),
            Inbound::Request(
                conn,
                Request::Claim {
                    mem,
                    wait_ms,
                    timeout_ms,
                    cwd,
                    action,
                },
            ) => {
                let Some(entry) = self.conns.get_mut(&conn) else {
                    return;
                };
                if entry.job.is_some() {
                    return self.refuse(conn, "one claim per connection".into());
                }
                if mem == 0 {
                    return self.refuse(conn, "mem must be above zero".into());
                }
                let id = self.ledger.next_id();
                entry.job = Some(id);
                self.owner.insert(id, conn);
                info!(
                    "claim {id}: {} for `{action}` in {cwd}, wait {}, timeout {}",
                    fmt_size(mem),
                    fmt_duration(wait_ms),
                    fmt_duration(timeout_ms),
                );
                self.event(Event::Claim(Claim {
                    mem,
                    wait_ms,
                    timeout_ms,
                    cwd,
                    action,
                }));
            }
            Inbound::Request(
                conn,
                Request::Resume {
                    id,
                    mem,
                    wait_ms,
                    timeout_ms,
                    cwd,
                    action,
                    elapsed_ms,
                    running,
                },
            ) => {
                match self.conns.get(&conn) {
                    None => return,
                    Some(entry) if entry.job.is_some() => {
                        return self.refuse(conn, "one claim per connection".into());
                    }
                    Some(_) => {}
                }
                if id == 0 || mem == 0 || self.ledger.contains(id) {
                    return self.refuse(conn, format!("claim {id} cannot be resumed"));
                }
                let unit = self.unit(id);
                let scope = running.as_ref().and_then(|r| r.cgroup.as_deref());
                if scope.is_some_and(|path| !cgroup::is_scope_path(path, &unit)) {
                    return self.refuse(conn, format!("that is not the cgroup of {unit}"));
                }
                if let Some(entry) = self.conns.get_mut(&conn) {
                    entry.job = Some(id);
                }
                self.owner.insert(id, conn);
                if running.is_some() {
                    let dir = scope.map(cgroup::dir);
                    self.jobs.insert(
                        id,
                        Job {
                            unit,
                            dir,
                            kills: None,
                            stopping: None,
                            killed: false,
                        },
                    );
                }
                info!(
                    "claim {id}: back after a restart, {} for `{action}`, {}",
                    fmt_size(mem),
                    if running.is_some() {
                        "running"
                    } else {
                        "waiting"
                    },
                );
                self.send(conn, &Reply::Resumed { id });
                self.event(Event::Resume {
                    id,
                    claim: Claim {
                        mem,
                        wait_ms,
                        timeout_ms,
                        cwd,
                        action,
                    },
                    elapsed_ms,
                    running: running.is_some(),
                    cap: running.and_then(|r| r.cap),
                });
            }
            Inbound::Request(
                conn,
                Request::Started {
                    id,
                    unit,
                    cgroup: path,
                },
            ) => {
                if self.conns.get(&conn).and_then(|c| c.job) != Some(id) {
                    return self.refuse(
                        conn,
                        format!("claim {id} does not belong to this connection"),
                    );
                }
                let expected = self.unit(id);
                let Some(job) = self.jobs.get_mut(&id) else {
                    return self.refuse(conn, format!("claim {id} has not been granted"));
                };
                if unit != expected || !cgroup::is_scope_path(&path, &expected) {
                    return self.refuse(conn, format!("claim {id} must run in {expected}"));
                }
                job.dir = Some(cgroup::dir(&path));
                debug!("claim {id}: started in {path}");
                self.event(Event::Started(id));
            }
            Inbound::Request(conn, Request::Done { id, report, exit }) => {
                if self.conns.get(&conn).and_then(|c| c.job) != Some(id) {
                    return self.refuse(
                        conn,
                        format!("claim {id} does not belong to this connection"),
                    );
                }
                match &report {
                    Some(report) => {
                        info!(
                            "claim {id}: done, exit {:?} signal {:?}, took {}, peak {}",
                            report.code,
                            report.signal,
                            fmt_duration(report.took_ms),
                            report.peak.map_or("not measured".into(), fmt_size),
                        );
                        self.remember(id, report, exit);
                    }
                    None => {
                        // The shim died with the job. Give the client what
                        // the daemon saw, from now if the scope is still
                        // there, or else from its last look.
                        let kills = self.jobs.get(&id).and_then(|job| {
                            job.dir.as_deref().and_then(cgroup::kills).or(job.kills)
                        });
                        info!("claim {id}: done without a report, last reading {kills:?}");
                        self.send(conn, &Reply::Reading { id, kills });
                    }
                }
                if let Some(entry) = self.conns.get_mut(&conn) {
                    entry.job = None;
                }
                self.owner.remove(&id);
                self.release(id);
            }
            Inbound::Request(conn, Request::Status) => {
                // Bring the scopes and the queue up to date first, so the
                // figures shown are the ones the next grant would be decided on.
                self.watch();
                self.event(Event::Tick);
                let reading = self.reading();
                let snapshot = self.ledger.snapshot(&self.limits, &reading, self.now());
                self.send(conn, &Reply::Status(snapshot));
            }
        }
    }

    /// Adds a finished run to its repo's history. Only measured runs are
    /// kept: a job whose shim died has nothing to learn from.
    fn remember(&self, id: JobId, report: &proto::Report, exit: Option<u8>) {
        let (Some(claim), Some(dir)) = (self.ledger.claim_of(id), history::dir()) else {
            return;
        };
        let own_exit = match (report.code, report.signal) {
            (Some(code), _) => code as u8,
            (None, Some(signal)) => (128 + signal) as u8,
            (None, None) => 1,
        };
        let run = Run {
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            action: claim.action.clone(),
            mem: claim.mem,
            peak: report.peak,
            took_ms: report.took_ms,
            exit: exit.unwrap_or(own_exit),
            cwd: claim.cwd.clone(),
        };
        let repo = history::repo_of(Path::new(&claim.cwd));
        if let Err(e) = history::record(&dir, &repo, &run, self.history_keep) {
            warn!(
                "claim {id}: cannot write the history of {}: {e}",
                repo.display()
            );
        }
    }

    /// The owner of a claim is done or gone. A waiter simply leaves. A
    /// granted claim is freed only when its scope is empty: if processes are
    /// left in it, they are stopped first.
    fn release(&mut self, id: JobId) {
        let Some(job) = self.jobs.get_mut(&id) else {
            info!("claim {id}: left the queue");
            return self.event(Event::Gone(id));
        };
        match &job.dir {
            Some(dir) if cgroup::populated(dir) => {
                info!(
                    "claim {id}: its owner is gone but {} is not empty, stopping it",
                    job.unit
                );
                job.stopping = Some(Instant::now());
                stop_unit(&job.unit);
                self.event(Event::Stopping(id));
            }
            Some(_) => {
                self.jobs.remove(&id);
                info!("claim {id}: released");
                self.event(Event::Gone(id));
            }
            None => {
                // Granted, but no scope was reported. Stop it in case the
                // client died while systemd was creating it: now, and once
                // more when a scope that was on its way would be there.
                stop_unit(&job.unit);
                stop_unit_after(&job.unit, Duration::from_secs(1));
                self.jobs.remove(&id);
                info!("claim {id}: released before its scope was reported");
                self.event(Event::Gone(id));
            }
        }
    }

    /// Applies one event to the ledger and tells the clients what follows.
    fn event(&mut self, event: Event) {
        self.follow_config();
        let reading = self.reading();
        let now = self.now();
        let effects = self.ledger.apply(&self.limits, &reading, now, event);
        let margin = self.limits.margin;
        for effect in effects {
            match effect {
                Effect::Queued {
                    id,
                    position,
                    why,
                    available,
                } => {
                    info!("claim {id}: queued at {position}, {:?}", why.reason);
                    self.tell(
                        id,
                        Reply::Queued {
                            id,
                            position,
                            reason: why.reason,
                            blocked_by: why.blocked_by,
                            behind: why.behind,
                            available,
                            margin,
                        },
                    );
                }
                Effect::Granted { id, waited_ms, cap } => {
                    let unit = self.unit(id);
                    info!(
                        "claim {id}: granted after {}, cap {}, {} claimed in total",
                        fmt_duration(waited_ms),
                        cap.map_or("none".into(), fmt_size),
                        fmt_size(self.ledger.claimed()),
                    );
                    self.jobs.insert(
                        id,
                        Job {
                            unit: unit.clone(),
                            dir: None,
                            kills: None,
                            stopping: None,
                            killed: false,
                        },
                    );
                    self.tell(
                        id,
                        Reply::Granted {
                            id,
                            waited_ms,
                            unit,
                            cap,
                        },
                    );
                }
                Effect::Resumed { .. } => {}
                Effect::Rejected { id, max } => {
                    info!("claim {id}: rejected, above {}", fmt_size(max));
                    self.tell(
                        id,
                        Reply::Rejected {
                            id,
                            reason: "too_large".into(),
                            max,
                        },
                    );
                    self.finish(id);
                }
                Effect::TimedOut { id, waited_ms } => {
                    info!(
                        "claim {id}: timed out in the queue after {}",
                        fmt_duration(waited_ms)
                    );
                    let available = self.ledger.available(&reading);
                    self.tell(
                        id,
                        Reply::TimedOut {
                            id,
                            waited_ms,
                            available,
                            margin,
                        },
                    );
                    self.finish(id);
                }
                Effect::Revoked { id } => {
                    warn!("claim {id}: granted but never started, freed");
                    self.tell(id, Reply::Revoked { id });
                    self.finish(id);
                    if let Some(job) = self.jobs.remove(&id) {
                        stop_unit(&job.unit);
                    }
                }
            }
        }
        self.save();
    }

    fn send(&self, conn: ConnId, reply: &Reply) {
        if let Some(entry) = self.conns.get(&conn) {
            let _ = entry.out.send(proto::encode(reply));
        }
    }

    fn tell(&self, id: JobId, reply: Reply) {
        if let Some(&conn) = self.owner.get(&id) {
            self.send(conn, &reply);
        }
    }

    /// The claim has left the ledger: forget its connection, which flushes
    /// the last message and closes it.
    fn finish(&mut self, id: JobId) {
        if let Some(conn) = self.owner.remove(&id) {
            self.conns.remove(&conn);
        }
    }

    /// The connection closed. If it still owned a claim, its client died.
    fn hang_up(&mut self, conn: ConnId) {
        if let Some(entry) = self.conns.remove(&conn)
            && let Some(id) = entry.job
        {
            self.owner.remove(&id);
            self.release(id);
        }
    }

    fn refuse(&mut self, conn: ConnId, message: String) {
        debug!("connection {conn}: {message}");
        self.send(conn, &Reply::Error { message });
        self.hang_up(conn);
    }
}

/// Used by `ramq status` and `ramq run` to describe an unreachable daemon.
pub fn socket_hint(path: &Path) -> &'static str {
    if path.exists() {
        "the socket exists but nothing answers"
    } else {
        "the socket does not exist; ramq's systemd units may not be installed or started"
    }
}
