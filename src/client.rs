//! The command-line side: `ramq run` and `ramq status`.

use crate::admission::{Blocker, JobId, JobState, Millis, Reason, Snapshot};
use crate::cgroup::{self, Kills};
use crate::proto::{self, Reply, Report, Request, Running};
use crate::units::{fmt_arg, fmt_duration, fmt_size};
use crate::{config, daemon, exit, shim};
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::signal::unix::{SignalKind, signal};

/// After SIGTERM, a job gets this long before SIGKILL. Scopes are created
/// with the same value as their `TimeoutStopSec`.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// If the daemon says nothing for this long past `--wait`, give up, so that
/// `ramq run` always exits on its own.
const DAEMON_SLACK: Duration = Duration::from_secs(5);

/// How long a waiting client tries to reach a daemon that went away.
const RECONNECT_FOR: Duration = Duration::from_secs(10);

/// The environment variable that tells a nested `ramq run` which scope, and
/// so which claim, it is already running under.
const LEASE: &str = "RAMQ_LEASE";

pub struct RunArgs {
    pub mem: u64,
    pub wait_ms: Option<Millis>,
    pub timeout_ms: Millis,
    pub action: Option<String>,
    pub command: Vec<OsString>,
}

pub fn run(args: RunArgs) -> u8 {
    let config = match config::load() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("ramq: {e}. Ask the user to fix the file.");
            return exit::UNAVAILABLE;
        }
    };
    let shown = args
        .command
        .iter()
        .map(|word| word.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    if !config.allows(&args.command) {
        eprintln!(
            "ramq: `{shown}` is not a command ramq may run, so it did not start. If it is a build, test, lint or type check, add its first words (such as `go vet`) to [commands] heavy in ~/.config/ramq/config.toml and retry. That list replaces the built-in one, so keep every existing entry. Change no other setting, and tell the user what you added. Do not run it without ramq."
        );
        return exit::USAGE;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("ramq: cannot start: {e}");
            return exit::UNAVAILABLE;
        }
    };
    // Inside a job already: run at once under the outer claim. The variable
    // counts only if this process really is in that scope.
    let lease = std::env::var(LEASE)
        .ok()
        .filter(|unit| !unit.is_empty() && cgroup::inside(unit));
    match lease {
        Some(unit) => runtime.block_on(run_nested(args, unit)),
        None => {
            let wait_ms = args.wait_ms.unwrap_or(config.default_wait_ms);
            runtime.block_on(run_job(args, wait_ms, shown, config.oom_score_adj))
        }
    }
}

struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> std::io::Result<Self> {
        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    /// The number of the next signal sent to ramq itself.
    async fn next(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => 2,
            _ = self.terminate.recv() => 15,
            _ = self.hangup.recv() => 1,
        }
    }
}

/// One connection to the daemon.
struct Link {
    replies: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
}

impl Link {
    async fn open(path: &Path) -> std::io::Result<Link> {
        let (reader, writer) = UnixStream::connect(path).await?.into_split();
        Ok(Link {
            replies: BufReader::new(reader).lines(),
            writer,
        })
    }

    async fn send(&mut self, request: &Request) -> std::io::Result<()> {
        self.writer
            .write_all(proto::encode(request).as_bytes())
            .await
    }

    /// The next message, or `None` if the daemon is gone.
    async fn next(&mut self) -> Option<Reply> {
        let line = self.replies.next_line().await.ok()??;
        serde_json::from_str(&line).ok()
    }
}

fn unreachable(detail: impl std::fmt::Display) -> u8 {
    eprintln!(
        "ramq: daemon unreachable: {detail}. The command was not run. Ask the user to run `ramq doctor`."
    );
    exit::UNAVAILABLE
}

fn millis(since: Instant) -> Millis {
    since.elapsed().as_millis() as Millis
}

async fn run_job(args: RunArgs, wait_ms: Millis, shown: String, oom_score_adj: i32) -> u8 {
    let mut signals = match Signals::new() {
        Ok(signals) => signals,
        Err(e) => return unreachable(format!("cannot watch signals: {e}")),
    };
    let path = match proto::socket_path() {
        Ok(path) => path,
        Err(e) => return unreachable(e),
    };
    let mut link = match Link::open(&path).await {
        Ok(link) => link,
        Err(e) => {
            return unreachable(format!(
                "{} ({e}); {}",
                path.display(),
                daemon::socket_hint(&path)
            ));
        }
    };
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let action = args.action.clone().unwrap_or(shown);
    let asked = Instant::now();
    let claim = |wait_ms| Request::Claim {
        mem: args.mem,
        wait_ms,
        timeout_ms: args.timeout_ms,
        cwd: cwd.clone(),
        action: action.clone(),
    };
    let resume = |id, since: Instant, running| Request::Resume {
        id,
        mem: args.mem,
        wait_ms,
        timeout_ms: args.timeout_ms,
        cwd: cwd.clone(),
        action: action.clone(),
        elapsed_ms: millis(since),
        running,
    };
    if let Err(e) = link.send(&claim(wait_ms)).await {
        return unreachable(format!("cannot send the claim ({e})"));
    }

    // Wait in the queue. The daemon owns the --wait timer.
    let patience = |from_now: Millis| {
        tokio::time::Instant::now() + Duration::from_millis(from_now).saturating_add(DAEMON_SLACK)
    };
    let silence = tokio::time::sleep_until(patience(wait_ms));
    tokio::pin!(silence);
    let mut queued_as: Option<JobId> = None;
    let (id, unit, cap) = loop {
        let reply = tokio::select! {
            reply = link.next() => reply,
            number = signals.next() => {
                eprintln!("ramq: stopped by {} while waiting for memory; the command never ran", signal_name(number));
                return 128 + number as u8;
            }
            _ = &mut silence => return unreachable("it did not answer the claim in time"),
        };
        match reply {
            Some(Reply::Queued {
                id,
                position,
                reason,
                blocked_by,
                behind,
                available,
                margin,
            }) => {
                queued_as = Some(id);
                let mem = fmt_size(args.mem);
                let available = fmt_size(available);
                let detail = match (reason, blocked_by, behind) {
                    (Reason::Recovering, ..) => {
                        "; the daemon just restarted and grants again in a few seconds".into()
                    }
                    (Reason::QueueOrder, _, Some(job)) => {
                        format!(", behind job {job}, which goes first")
                    }
                    (Reason::NoMemory, Blocker::Outside, _) => {
                        format!(
                            " ({} kept as margin); programs outside ramq hold the rest",
                            fmt_size(margin)
                        )
                    }
                    _ => format!(" ({} kept as margin)", fmt_size(margin)),
                };
                eprintln!(
                    "ramq: queued, position {position}, needs {mem}, {available} available{detail}"
                );
            }
            Some(Reply::Resumed { .. }) => {
                eprintln!("ramq: the daemon restarted; this claim kept its place in the queue");
            }
            Some(Reply::Granted {
                id,
                waited_ms,
                unit,
                cap,
            }) => {
                if queued_as.is_some() {
                    eprintln!("ramq: granted after {}", fmt_duration(waited_ms));
                }
                break (id, unit, cap);
            }
            Some(Reply::Rejected { max, .. }) => {
                eprintln!(
                    "ramq: --mem {} can never fit: the most this machine can give one job is {}. The command was not run. Lower --mem or use fewer parallel jobs.",
                    fmt_size(args.mem),
                    fmt_size(max),
                );
                return exit::USAGE;
            }
            Some(Reply::TimedOut {
                waited_ms,
                available,
                margin,
                ..
            }) => {
                eprintln!(
                    "ramq: timed out after {} in the queue; the command never ran. It needs {}, and {} is available ({} kept as margin). Do other work, then retry, or use fewer parallel jobs.",
                    fmt_duration(waited_ms),
                    fmt_size(args.mem),
                    fmt_size(available),
                    fmt_size(margin),
                );
                return exit::QUEUE_TIMEOUT;
            }
            Some(Reply::Error { message }) => {
                return unreachable(format!("it refused the claim ({message})"));
            }
            Some(Reply::Revoked { .. } | Reply::Reading { .. } | Reply::Status(_)) => {
                return unreachable("unexpected reply to the claim");
            }
            None => {
                // The daemon went away. systemd restarts it: come back with
                // the same claim, so the place in the queue is kept.
                let left = wait_ms.saturating_sub(millis(asked));
                let again = async {
                    let give_up = Instant::now() + RECONNECT_FOR;
                    loop {
                        let request = match queued_as {
                            Some(id) => resume(id, asked, None),
                            None => claim(left),
                        };
                        if let Ok(mut link) = Link::open(&path).await
                            && link.send(&request).await.is_ok()
                        {
                            return Some(link);
                        }
                        if Instant::now() >= give_up {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                let reconnected = tokio::select! {
                    link = again => link,
                    number = signals.next() => {
                        eprintln!("ramq: stopped by {} while waiting for memory; the command never ran", signal_name(number));
                        return 128 + number as u8;
                    }
                };
                match reconnected {
                    Some(new) => link = new,
                    None => {
                        return unreachable(
                            "it closed the connection while the claim was waiting, and did not come back",
                        );
                    }
                }
                silence.as_mut().reset(patience(
                    left.saturating_add(DAEMON_SLACK.as_millis() as Millis),
                ));
            }
        }
    };

    // Granted. Run the command in its own scope, with the shim beside it.
    let report_file = match proto::state_dir() {
        Ok(dir) => dir.join(format!("{unit}.report")),
        Err(e) => return unreachable(e),
    };
    let _ = std::fs::remove_file(&report_file);
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return unreachable(format!("cannot find the ramq binary ({e})")),
    };
    let stop_sec = format!("TimeoutStopSec={}s", STOP_GRACE.as_secs());
    let mut command = tokio::process::Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        // Without this, systemd-run rewrites `$VAR` and `$$` in the command.
        .arg("--expand-environment=no")
        .arg(format!("--unit={unit}"))
        // The default would stop the whole scope after any memory kill,
        // shim included, before it could report.
        .args(["-p", "OOMPolicy=continue", "-p", &stop_sec]);
    if let Some(cap) = cap {
        command.args(["-p", &format!("MemoryMax={cap}"), "-p", "MemorySwapMax=0"]);
    }
    command
        .arg("--")
        .arg(exe)
        .arg("shim")
        .arg("--report")
        .arg(&report_file)
        .arg("--oom-score-adj")
        .arg(oom_score_adj.to_string())
        .arg("--")
        .args(&args.command)
        .env(LEASE, &unit);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!(
                "ramq: cannot run systemd-run ({e}), so the job has no scope. The command was not run. Ask the user to run `ramq doctor`."
            );
            return exit::UNAVAILABLE;
        }
    };
    let pid = child.id();
    let began = Instant::now();

    enum End {
        Exited(Option<ExitStatus>),
        TimedOut,
        Signalled(i32),
        Revoked,
    }
    let deadline = tokio::time::sleep(Duration::from_millis(args.timeout_ms));
    tokio::pin!(deadline);
    let mut look = tokio::time::interval(Duration::from_millis(5));
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut scope: Option<String> = None;
    let mut link = Some(link);
    let mut retry_at = tokio::time::Instant::now();
    let mut retry_every = Duration::from_millis(100);
    let mut retrying = true;
    let end = loop {
        tokio::select! {
            status = child.wait() => break End::Exited(status.ok()),
            _ = &mut deadline => break End::TimedOut,
            number = signals.next() => break End::Signalled(number),
            // systemd-run moves itself into the scope and then becomes the
            // shim. Once it is there, the scope exists.
            _ = look.tick(), if scope.is_none() => {
                if let Some(path) = cgroup::of_process(pid).filter(|path| cgroup::is_scope_path(path, &unit)) {
                    if let Some(link) = link.as_mut() {
                        let _ = link.send(&Request::Started { id, unit: unit.clone(), cgroup: path.clone() }).await;
                    }
                    scope = Some(path);
                }
            }
            reply = async { link.as_mut().expect("guarded").next().await }, if link.is_some() => match reply {
                Some(Reply::Revoked { .. }) => break End::Revoked,
                Some(Reply::Error { message }) => {
                    eprintln!("ramq: warning: the daemon does not know this claim any more ({message}); the command keeps running");
                    link = None;
                    retrying = false;
                }
                Some(_) => {}
                None => {
                    eprintln!("ramq: warning: lost the daemon; the command keeps running, reconnecting");
                    link = None;
                    retry_at = tokio::time::Instant::now();
                }
            },
            _ = tokio::time::sleep_until(retry_at), if link.is_none() && retrying => {
                let running = Running { cgroup: scope.clone(), cap };
                let opened = match Link::open(&path).await {
                    Ok(mut new) => new.send(&resume(id, began, Some(running))).await.map(|()| new),
                    Err(e) => Err(e),
                };
                match opened {
                    Ok(new) => {
                        eprintln!("ramq: reconnected to the daemon; the claim is registered again");
                        link = Some(new);
                        retry_every = Duration::from_millis(100);
                    }
                    Err(_) => {
                        retry_at = tokio::time::Instant::now() + retry_every;
                        retry_every = (retry_every * 2).min(Duration::from_secs(2));
                    }
                }
            }
        }
    };

    // Timed out, interrupted or disowned: end everything in the scope.
    if !matches!(end, End::Exited(_)) {
        stop_scope(&unit, &mut child).await;
    }
    let report = shim::take_report(&report_file);

    let job = JobFacts {
        claim: args.mem,
        cap,
        timeout_ms: args.timeout_ms,
        ran_ms: millis(began),
    };
    // Every ending can be judged now, except a job whose shim died with it:
    // that one needs what the daemon last saw.
    let judged = match &end {
        End::TimedOut => Some(job.timed_out(report.as_ref())),
        End::Signalled(number) => Some(job.signalled(*number, report.as_ref())),
        End::Revoked => Some(Outcome {
            code: exit::UNAVAILABLE,
            lines: vec![
                "ramq: the daemon took the claim back because the job's scope did not start in time; the command was stopped. Ask the user to run `ramq doctor`.".into(),
            ],
        }),
        End::Exited(_) if scope.is_none() && report.is_none() => Some(Outcome {
            code: exit::UNAVAILABLE,
            lines: vec![
                "ramq: systemd-run could not start the job's scope; the command was not run. Ask the user to run `ramq doctor`.".into(),
            ],
        }),
        End::Exited(_) => report.as_ref().map(|report| job.finished(report)),
    };

    // Tell the daemon. It records the run in the repo's history, and frees
    // the claim when the scope is empty, after stopping any processes the
    // command left behind.
    let mut last_reading = None;
    let done = Request::Done {
        id,
        report: report.clone(),
        exit: judged.as_ref().map(|outcome| outcome.code),
    };
    if let Some(link) = link.as_mut()
        && link.send(&done).await.is_ok()
        && judged.is_none()
    {
        let reading = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match link.next().await {
                    Some(Reply::Reading { kills, .. }) => return kills,
                    Some(_) => {}
                    None => return None,
                }
            }
        });
        last_reading = reading.await.ok().flatten();
    }
    let outcome = judged.unwrap_or_else(|| {
        let status = match end {
            End::Exited(status) => status,
            _ => None,
        };
        job.unreported(status, last_reading)
    });
    for line in &outcome.lines {
        eprintln!("{line}");
    }
    outcome.code
}

/// `systemctl --user stop`: SIGTERM to every process in the scope, then
/// SIGKILL after `STOP_GRACE` to whatever is left.
async fn stop_scope(unit: &str, child: &mut tokio::process::Child) {
    let _ = tokio::process::Command::new("systemctl")
        .args(["--user", "stop", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    // The shim is in the scope, so it has ended too, unless the scope was
    // not there yet.
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

struct JobFacts {
    claim: u64,
    cap: Option<u64>,
    timeout_ms: Millis,
    ran_ms: Millis,
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    code: u8,
    /// For stderr. The last line carries the cause and the measurement.
    lines: Vec<String>,
}

impl JobFacts {
    fn measure(&self, report: Option<&Report>) -> String {
        match report.and_then(|r| r.peak) {
            Some(peak) => format!(
                "peak {} of {} claimed",
                fmt_size(peak),
                fmt_size(self.claim)
            ),
            None => format!("{} claimed, peak not measured", fmt_size(self.claim)),
        }
    }

    fn retry_hint(&self) -> String {
        format!(
            "Retry with --mem {} or fewer parallel jobs.",
            fmt_arg(self.claim.saturating_mul(2))
        )
    }

    /// The command ended and the shim measured it. The kernel's counters,
    /// not the exit code, say whether memory was the cause.
    fn finished(&self, report: &Report) -> Outcome {
        let (code, how) = match (report.code, report.signal) {
            (Some(code), _) => (code as u8, String::new()),
            (None, Some(number)) => (
                (128 + number) as u8,
                format!(" (ended by {})", signal_name(number)),
            ),
            (None, None) => (1, String::new()),
        };
        let took = fmt_duration(report.took_ms);
        let measure = self.measure(Some(report));
        let kills = report.kills.unwrap_or_default();
        let line = |text: String| Outcome {
            code,
            lines: vec![text],
        };
        if kills.oom_kill == 0 {
            return if code == 0 {
                line(format!("ramq: exit 0, took {took}, {measure}"))
            } else {
                line(format!(
                    "ramq: exit {code}{how}, not a memory kill, took {took}, {measure}"
                ))
            };
        }
        if code == 0 {
            return Outcome {
                code,
                lines: vec![
                    format!(
                        "ramq: warning: the kernel killed {} process(es) of this job for memory, but the command recovered",
                        kills.oom_kill
                    ),
                    format!("ramq: exit 0, took {took}, {measure}"),
                ],
            };
        }
        if kills.oom > 0 {
            let limit = match self.cap {
                Some(cap) => format!("hit the {} cap", fmt_size(cap)),
                None => "hit its memory limit".into(),
            };
            Outcome {
                code: exit::MEMORY_CAP,
                lines: vec![format!(
                    "ramq: KILLED FOR MEMORY: {limit} (claimed {}). Not a code failure. {}",
                    fmt_size(self.claim),
                    self.retry_hint()
                )],
            }
        } else {
            Outcome {
                code: exit::MEMORY_VM,
                lines: vec![format!(
                    "ramq: KILLED FOR MEMORY: the whole machine ran out, not this job's cap ({measure}). Not a code failure. Retry later with the same --mem."
                )],
            }
        }
    }

    /// The shim died with the command, so nothing was measured at the end.
    /// All there is to go on is what the daemon last read.
    fn unreported(&self, status: Option<ExitStatus>, last_reading: Option<Kills>) -> Outcome {
        let (code, how) = status.map_or((1, String::new()), exit_code);
        let claimed = fmt_size(self.claim);
        match last_reading {
            Some(kills) if kills.oom_kill > 0 => Outcome {
                code: if kills.oom > 0 {
                    exit::MEMORY_CAP
                } else {
                    exit::MEMORY_VM
                },
                lines: vec![format!(
                    "ramq: likely KILLED FOR MEMORY: the job's reporter died with it, and the daemon's last reading showed {} memory kill(s) ({claimed} claimed). {}",
                    kills.oom_kill,
                    if kills.oom > 0 {
                        self.retry_hint()
                    } else {
                        "Retry later with the same --mem.".into()
                    },
                )],
            },
            _ => Outcome {
                code,
                lines: vec![format!(
                    "ramq: exit {code}{how}, cause unknown: the job's reporter was killed before it could measure, and the daemon had seen no memory kill ({claimed} claimed)"
                )],
            },
        }
    }

    fn timed_out(&self, report: Option<&Report>) -> Outcome {
        Outcome {
            code: exit::RUN_TIMEOUT,
            lines: vec![format!(
                "ramq: stopped at --timeout after {}; the command and its children were ended. Check for a hang or watch mode before raising --timeout. {}",
                fmt_duration(self.timeout_ms),
                capitalised(&self.measure(report)),
            )],
        }
    }

    fn signalled(&self, number: i32, report: Option<&Report>) -> Outcome {
        Outcome {
            code: 128 + number as u8,
            lines: vec![format!(
                "ramq: stopped by {} after {}; the command and its children were ended, {}",
                signal_name(number),
                fmt_duration(self.ran_ms),
                self.measure(report),
            )],
        }
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect::<String>() + ".",
        None => String::new(),
    }
}

/// A `ramq run` inside a job: no second claim and no queue. The command runs
/// at once in the outer job's scope, under its claim and its cap.
async fn run_nested(args: RunArgs, unit: String) -> u8 {
    let mut signals = match Signals::new() {
        Ok(signals) => signals,
        Err(e) => {
            eprintln!("ramq: cannot watch signals: {e}");
            return exit::UNAVAILABLE;
        }
    };
    let program = &args.command[0];
    let mut command = tokio::process::Command::new(program);
    // Its own process group, so the inner --timeout can end this command's
    // tree without touching the rest of the outer job.
    command.args(&args.command[1..]).process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            eprintln!("ramq: cannot start `{}`: {e}", program.to_string_lossy());
            return if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
        }
    };
    let group = child.id().and_then(|pid| Pid::from_raw(pid as i32));
    let began = Instant::now();
    let under = format!("ran under the claim of {unit}");
    tokio::select! {
        status = child.wait() => {
            let took = fmt_duration(millis(began));
            match status {
                Ok(status) => {
                    let (code, how) = exit_code(status);
                    eprintln!("ramq: exit {code}{how}, took {took}, {under}");
                    code
                }
                Err(e) => {
                    eprintln!("ramq: lost track of the command ({e}), took {took}, {under}");
                    1
                }
            }
        }
        _ = tokio::time::sleep(Duration::from_millis(args.timeout_ms)) => {
            stop_group(&mut child, group).await;
            eprintln!(
                "ramq: stopped at --timeout after {}; the command and its children were ended. Check for a hang or watch mode before raising --timeout. It {under}.",
                fmt_duration(args.timeout_ms),
            );
            exit::RUN_TIMEOUT
        }
        number = signals.next() => {
            stop_group(&mut child, group).await;
            eprintln!("ramq: stopped by {} after {}; the command and its children were ended", signal_name(number), fmt_duration(millis(began)));
            128 + number as u8
        }
    }
}

/// SIGTERM to the whole process group, then SIGKILL after the grace period
/// to whatever is left. Returns once the group is empty.
async fn stop_group(child: &mut tokio::process::Child, group: Option<Pid>) {
    let Some(group) = group else {
        let _ = child.kill().await;
        return;
    };
    let alive = || !matches!(test_kill_process_group(group), Err(rustix::io::Errno::SRCH));
    let _ = kill_process_group(group, Signal::TERM);
    let give_up = tokio::time::Instant::now() + STOP_GRACE;
    let mut reaped = false;
    loop {
        if !reaped {
            tokio::select! {
                _ = child.wait() => reaped = true,
                _ = tokio::time::sleep_until(give_up) => break,
            }
        } else if !alive() {
            return;
        } else if tokio::time::Instant::now() >= give_up {
            break;
        } else {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let _ = kill_process_group(group, Signal::KILL);
    if !reaped {
        let _ = child.wait().await;
    }
    for _ in 0..100 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The command's own code, or 128 plus the signal that ended it.
fn exit_code(status: ExitStatus) -> (u8, String) {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => (code as u8, String::new()),
        (None, Some(number)) => (
            (128 + number) as u8,
            format!(" (ended by {})", signal_name(number)),
        ),
        (None, None) => (1, String::new()),
    }
}

fn signal_name(number: i32) -> String {
    let name = match number {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        6 => "SIGABRT",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return format!("signal {number}"),
    };
    name.into()
}

pub fn status(json: bool) -> u8 {
    match fetch_status() {
        Ok(line) if json => {
            println!("{line}");
            0
        }
        Ok(line) => match serde_json::from_str::<Reply>(&line) {
            Ok(Reply::Status(snapshot)) => {
                print!(
                    "{}",
                    render(&snapshot, std::env::var("HOME").ok().as_deref())
                );
                0
            }
            _ => unreachable("unexpected reply to the status request"),
        },
        Err(e) => unreachable(e),
    }
}

fn fetch_status() -> Result<String, String> {
    let path = proto::socket_path()?;
    let stream = std::os::unix::net::UnixStream::connect(&path)
        .map_err(|e| format!("{} ({e}); {}", path.display(), daemon::socket_hint(&path)))?;
    let lost = |e: std::io::Error| format!("connection lost ({e})");
    stream.set_read_timeout(Some(DAEMON_SLACK)).map_err(lost)?;
    (&stream)
        .write_all(proto::encode(&Request::Status).as_bytes())
        .map_err(lost)?;
    let mut line = String::new();
    std::io::BufReader::new(&stream)
        .read_line(&mut line)
        .map_err(lost)?;
    if line.is_empty() {
        return Err("it closed the connection without answering".into());
    }
    Ok(line.trim_end().to_string())
}

/// The text form of `ramq status`.
pub fn render(s: &Snapshot, home: Option<&str>) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "memory: {} total, {} used outside ramq, {} claimed by {} job{} ({} in use)",
        fmt_size(s.total),
        fmt_size(s.outside),
        fmt_size(s.claimed),
        s.running.len(),
        if s.running.len() == 1 { "" } else { "s" },
        fmt_size(s.used),
    );
    let _ = writeln!(
        out,
        "available: {} ({} kept as margin, so a claim of up to {} can start now; the largest ever accepted is {})",
        fmt_size(s.available),
        fmt_size(s.margin),
        fmt_size(s.can_start),
        fmt_size(s.max_claim),
    );
    if s.recovering_ms > 0 {
        let _ = writeln!(
            out,
            "the daemon restarted: it grants nothing for another {} while its clients reconnect",
            fmt_duration(s.recovering_ms),
        );
    }
    // Actions default to the whole command line: keep the table readable.
    let brief = |action: &str| {
        let flat: String = action
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        match flat.char_indices().nth(40) {
            Some((cut, _)) => format!("{}...", &flat[..cut]),
            None => flat,
        }
    };
    let short = |cwd: &str| match home
        .filter(|h| !h.is_empty())
        .and_then(|h| cwd.strip_prefix(h))
    {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => cwd.to_string(),
    };

    let _ = writeln!(out, "\nRUNNING");
    if s.running.is_empty() {
        let _ = writeln!(out, "  nothing");
    } else {
        let mut rows = vec![
            [
                "ID", "CLAIM", "USED", "CAP", "FOR", "LIMIT", "ACTION", "DIR",
            ]
            .map(String::from),
        ];
        for job in &s.running {
            let held = match job.state {
                JobState::Running => fmt_duration(job.held_ms),
                JobState::Granted => "starting".into(),
                JobState::Stopping => "stopping".into(),
            };
            rows.push([
                job.id.to_string(),
                fmt_size(job.mem),
                fmt_size(job.used),
                job.cap.map_or("none".into(), fmt_size),
                held,
                fmt_duration(job.timeout_ms),
                brief(&job.action),
                short(&job.cwd),
            ]);
        }
        table(&mut out, &rows);
    }

    let _ = writeln!(out, "\nQUEUE");
    if s.queue.is_empty() {
        let _ = writeln!(out, "  nobody is waiting");
    } else {
        let mut rows = vec![
            [
                "POS",
                "ID",
                "MEM",
                "WAITED",
                "GIVES UP IN",
                "PASSED",
                "ACTION",
                "WHY",
            ]
            .map(String::from),
        ];
        for job in &s.queue {
            let why = match (job.reason, job.blocked_by, job.behind) {
                (Reason::Recovering, ..) => {
                    "the daemon restarted and is waiting for its clients".into()
                }
                (Reason::QueueOrder, _, Some(ahead)) => {
                    format!(
                        "would fit, but job {ahead} has been passed {} times and goes first",
                        s.max_bypass
                    )
                }
                (Reason::QueueOrder, ..) => "would fit, but an earlier job goes first".into(),
                (Reason::NoMemory, Blocker::Outside, _) => format!(
                    "not enough memory: programs outside ramq use {}; it would not fit even with no jobs running",
                    fmt_size(s.outside)
                ),
                (Reason::NoMemory, ..) => format!(
                    "not enough memory: running jobs hold {}; only {} can start now",
                    fmt_size(s.claimed.max(s.used)),
                    fmt_size(s.can_start)
                ),
            };
            rows.push([
                job.position.to_string(),
                job.id.to_string(),
                fmt_size(job.mem),
                fmt_duration(job.waited_ms),
                fmt_duration(job.gives_up_in_ms),
                format!("{}/{}", job.passed, s.max_bypass),
                brief(&job.action),
                why,
            ]);
        }
        table(&mut out, &rows);
    }
    out
}

fn table<const N: usize>(out: &mut String, rows: &[[String; N]]) {
    let mut widths = [0; N];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let mut line = String::from(" ");
        for (n, (cell, width)) in row.iter().zip(widths).enumerate() {
            if n + 1 == N {
                let _ = write!(line, " {cell}");
            } else {
                let _ = write!(line, " {cell:<width$}");
            }
        }
        let _ = writeln!(out, "{}", line.trim_end());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const JOB: JobFacts = JobFacts {
        claim: 4 * GIB,
        cap: Some(6 * GIB),
        timeout_ms: 1_200_000,
        ran_ms: 552_000,
    };

    fn report(code: i32, oom: u64, oom_kill: u64) -> Report {
        Report {
            code: Some(code),
            signal: None,
            took_ms: 552_000,
            peak: Some(GIB * 31 / 10 + (1 << 20)),
            kills: Some(Kills { oom, oom_kill }),
        }
    }

    /// The table "Telling memory kills from other failures".
    #[test]
    fn the_counters_decide_not_the_exit_code() {
        // oom_kill and oom above 0, command failed: the job hit its own cap.
        let out = JOB.finished(&report(101, 1, 1));
        assert_eq!(out.code, 76);
        assert_eq!(
            out.lines,
            [
                "ramq: KILLED FOR MEMORY: hit the 6.0G cap (claimed 4.0G). Not a code failure. Retry with --mem 8G or fewer parallel jobs."
            ]
        );
        // oom_kill above 0, oom is 0, command failed: the whole VM ran out.
        let out = JOB.finished(&report(137, 0, 2));
        assert_eq!(out.code, 77);
        assert!(
            out.lines[0].starts_with("ramq: KILLED FOR MEMORY: the whole machine ran out"),
            "{out:?}"
        );
        assert!(
            out.lines[0].ends_with("Retry later with the same --mem."),
            "{out:?}"
        );
        // oom_kill above 0, command exited 0: recovered; 0 with a warning.
        let out = JOB.finished(&report(0, 1, 1));
        assert_eq!(out.code, 0);
        assert!(
            out.lines[0].starts_with("ramq: warning: the kernel killed 1 process"),
            "{out:?}"
        );
        assert_eq!(
            out.lines[1],
            "ramq: exit 0, took 9m12s, peak 3.1G of 4.0G claimed"
        );
        // oom_kill is 0: not a memory kill, the command's own code.
        let out = JOB.finished(&report(101, 0, 0));
        assert_eq!(out.code, 101);
        assert_eq!(
            out.lines,
            ["ramq: exit 101, not a memory kill, took 9m12s, peak 3.1G of 4.0G claimed"]
        );
        let out = JOB.finished(&report(0, 0, 0));
        assert_eq!(
            (out.code, out.lines[0].as_str()),
            (0, "ramq: exit 0, took 9m12s, peak 3.1G of 4.0G claimed")
        );
    }

    #[test]
    fn a_signal_from_outside_is_not_a_memory_kill() {
        let killed = Report {
            code: None,
            signal: Some(9),
            ..report(0, 0, 0)
        };
        let out = JOB.finished(&killed);
        assert_eq!(out.code, 137);
        assert_eq!(
            out.lines,
            [
                "ramq: exit 137 (ended by SIGKILL), not a memory kill, took 9m12s, peak 3.1G of 4.0G claimed"
            ]
        );
    }

    #[test]
    fn without_a_memory_cgroup_nothing_is_claimed_about_memory_use() {
        let unmeasured = Report {
            peak: None,
            kills: None,
            ..report(0, 0, 0)
        };
        let out = JOB.finished(&unmeasured);
        assert_eq!(
            out.lines,
            ["ramq: exit 0, took 9m12s, 4.0G claimed, peak not measured"]
        );
    }

    #[test]
    fn if_the_shim_died_too_the_cause_is_likely_not_certain() {
        use std::os::unix::process::ExitStatusExt;
        let killed = Some(ExitStatus::from_raw(9));
        let out = JOB.unreported(
            killed,
            Some(Kills {
                oom: 1,
                oom_kill: 3,
            }),
        );
        assert_eq!(out.code, 76);
        assert!(
            out.lines[0].starts_with("ramq: likely KILLED FOR MEMORY"),
            "{out:?}"
        );
        assert!(
            out.lines[0].contains("last reading showed 3 memory kill(s)"),
            "{out:?}"
        );
        let out = JOB.unreported(
            killed,
            Some(Kills {
                oom: 0,
                oom_kill: 1,
            }),
        );
        assert_eq!(out.code, 77);
        let out = JOB.unreported(killed, Some(Kills::default()));
        assert_eq!(out.code, 137);
        assert!(
            out.lines[0].starts_with("ramq: exit 137 (ended by SIGKILL), cause unknown"),
            "{out:?}"
        );
        assert_eq!(JOB.unreported(killed, None).code, 137);
    }

    #[test]
    fn stops_carry_the_measurement_when_there_is_one() {
        let out = JOB.timed_out(Some(&report(143, 0, 0)));
        assert_eq!(out.code, 124);
        assert!(
            out.lines[0].starts_with("ramq: stopped at --timeout after 20m;"),
            "{out:?}"
        );
        assert!(
            out.lines[0].ends_with("Peak 3.1G of 4.0G claimed."),
            "{out:?}"
        );
        let out = JOB.timed_out(None);
        assert!(
            out.lines[0].ends_with("4.0G claimed, peak not measured."),
            "{out:?}"
        );
        let out = JOB.signalled(15, None);
        assert_eq!(out.code, 143);
        assert!(
            out.lines[0].starts_with("ramq: stopped by SIGTERM after 9m12s"),
            "{out:?}"
        );
    }
}
