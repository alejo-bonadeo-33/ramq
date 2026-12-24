//! Acceptance tests: the real binary, a real daemon on a socket in a scratch
//! directory, real client processes and real systemd scopes in the user
//! manager of whoever runs the tests. Scope names carry a prefix of their own,
//! so an installed ramq is not disturbed.
//!
//! Most tests stage the machine's memory figures: the daemon reads them from
//! a file the test controls. What jobs really use is always read from their
//! scopes.

use rustix::process::{Pid, Signal, kill_process};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_ramq");
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// `python3 -c HOG <megabytes> <seconds>`: really uses that much memory,
/// then holds it for that long.
const HOG: &str = "import sys, time\n\
chunks = [b'x' * (1 << 20) + bytes([i % 251]) for i in range(int(sys.argv[1]))]\n\
time.sleep(float(sys.argv[2]))\n";

struct Sandbox {
    dir: PathBuf,
    prefix: String,
    staged: bool,
    daemon: Option<Child>,
}

impl Sandbox {
    /// A scratch home and runtime directory with a daemon that believes the
    /// machine has `total` GB of memory, `available` of them free. The margin
    /// is the default 1 GB.
    fn new(name: &str, total: u64, available: u64) -> Sandbox {
        let mut sandbox = Sandbox::without_daemon(name, "");
        std::fs::write(sandbox.dir.join("meminfo"), meminfo(total, available)).unwrap();
        sandbox.staged = true;
        sandbox.start_daemon();
        sandbox
    }

    /// A daemon that reads this machine's real memory figures.
    fn real(name: &str, config: &str) -> Sandbox {
        let mut sandbox = Sandbox::without_daemon(name, config);
        sandbox.start_daemon();
        sandbox
    }

    fn without_daemon(name: &str, config: &str) -> Sandbox {
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home/.config/ramq")).unwrap();
        std::fs::create_dir_all(dir.join("run")).unwrap();
        // The scratch runtime directory has its own ramq socket, but jobs
        // need the real user manager to make their scopes.
        let real =
            std::env::var("XDG_RUNTIME_DIR").expect("these tests need a systemd user session");
        for name in ["bus", "systemd"] {
            std::os::unix::fs::symlink(Path::new(&real).join(name), dir.join("run").join(name))
                .unwrap();
        }
        std::fs::write(
            dir.join("home/.config/ramq/config.toml"),
            format!("[commands]\nheavy = [\"sleep\", \"sh\", \"true\", \"python3\", \"no-such-program\"]\n{config}"),
        )
        .unwrap();
        let prefix = format!("ramq-t{}-{name}-", std::process::id());
        Sandbox {
            dir,
            prefix,
            staged: false,
            daemon: None,
        }
    }

    fn start_daemon(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("daemon.log"))
            .unwrap();
        let mut daemon = self.ramq(&["daemon", "--unit-prefix", &self.prefix]);
        if self.staged {
            daemon.arg("--meminfo").arg(self.dir.join("meminfo"));
        }
        self.daemon = Some(daemon.stdin(Stdio::null()).stderr(log).spawn().unwrap());
        let socket = self.dir.join("run/ramq.sock");
        wait_until("the daemon's socket", || {
            UnixStream::connect(&socket).is_ok()
        });
    }

    fn kill_daemon(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }

    /// Changes what the daemon reads as `MemAvailable`, as an outside program
    /// taking or freeing memory would.
    fn set_available(&self, total: u64, available: u64) {
        let staged = self.dir.join("meminfo.new");
        std::fs::write(&staged, meminfo(total, available)).unwrap();
        std::fs::rename(staged, self.dir.join("meminfo")).unwrap();
    }

    fn ramq(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("RAMQ_LEASE")
            .current_dir(&self.dir);
        command
    }

    /// `ramq run <flags> -- <command>`, with output captured.
    fn run(&self, flags: &[&str], command: &[&str]) -> Command {
        let mut run = self.ramq(&["run"]);
        run.args(flags).arg("--").args(command);
        run.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run
    }

    fn status(&self) -> Value {
        let out = self.ramq(&["status", "--json"]).output().unwrap();
        assert!(out.status.success(), "status failed: {}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn wait_for(&self, what: &str, mut done: impl FnMut(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let status = self.status();
            if done(&status) {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out waiting for {what}: {status}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_ledger_is_zero(&self) {
        let status = self.wait_for("the ledger to be empty", |s| running(s) == 0);
        assert_eq!(status["claimed"], 0, "{status}");
        assert_eq!(status["used"], 0, "{status}");
        assert_eq!(queued(&status), 0, "{status}");
        // systemd removes an emptied scope a moment after its last process.
        wait_until("every scope to be gone", || self.scopes() == 0);
    }

    /// How many of this sandbox's scopes the user manager still has.
    fn scopes(&self) -> usize {
        let pattern = format!("{}*.scope", self.prefix);
        let out = Command::new("systemctl")
            .args([
                "--user",
                "list-units",
                "--type=scope",
                "--plain",
                "--no-legend",
                &pattern,
            ])
            .output()
            .unwrap();
        text(&out.stdout).lines().count()
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(self.dir.join("run/ramq.sock")).unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        let pattern = format!("{}*.scope", self.prefix);
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &pattern])
            .stderr(Stdio::null())
            .status();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn meminfo(total: u64, available: u64) -> String {
    format!(
        "MemTotal: {} kB\nMemFree: 0 kB\nMemAvailable: {} kB\n",
        total * 1024 * 1024,
        available * 1024 * 1024
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn running(status: &Value) -> usize {
    status["running"].as_array().unwrap().len()
}

fn queued(status: &Value) -> usize {
    status["queue"].as_array().unwrap().len()
}

fn bytes(value: &Value) -> u64 {
    value
        .as_u64()
        .unwrap_or_else(|| panic!("not a number: {value}"))
}

/// Staged figures are exact; what small jobs really use adds a little.
fn near(value: &Value, expected: u64) -> bool {
    bytes(value).abs_diff(expected) < 64 * MIB
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn signal(child: &Child, signal: Signal) {
    kill_process(Pid::from_raw(child.id() as i32).unwrap(), signal).unwrap();
}

fn alive(pid: i32) -> bool {
    // A process that was killed but not yet reaped still has a /proc entry.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

fn pids(file: &Path) -> Vec<i32> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    if !text.ends_with('\n') {
        return Vec::new();
    }
    text.split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect()
}

fn finish(child: Child) -> (Option<i32>, String) {
    let Output { status, stderr, .. } = child.wait_with_output().unwrap();
    (status.code(), text(&stderr))
}

fn last(stderr: &str) -> String {
    stderr.lines().last().unwrap_or("").to_string()
}

/// The peak in megabytes from a final line such as `... peak 204M of 1.0G claimed`.
fn peak_mb(line: &str) -> f64 {
    let figure = line
        .split("peak ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("no peak in: {line}"));
    let (number, unit) = figure.split_at(figure.len() - 1);
    let number: f64 = number
        .parse()
        .unwrap_or_else(|_| panic!("no peak in: {line}"));
    match unit {
        "G" => number * 1024.0,
        "M" => number,
        "K" => number / 1024.0,
        _ => panic!("no peak in: {line}"),
    }
}

/// Fifty clients claim at once: together, the granted claims never exceed the
/// memory that was available. Afterwards the ledger is back at zero.
#[test]
fn fifty_clients_claim_at_once() {
    let sandbox = Sandbox::new("fifty", 32, 20);
    let budget = 19 * GIB; // 20 GB available, 1 GB kept as margin

    // Grant now or give up: exactly the nineteen that fit may start.
    let clients: Vec<Child> = (0..50)
        .map(|_| {
            sandbox
                .run(
                    &["--mem", "1G", "--wait", "0", "--timeout", "1m"],
                    &["sleep", "60"],
                )
                .spawn()
                .unwrap()
        })
        .collect();
    let (mut holding, mut refused) = (Vec::new(), 0);
    let mut pending = clients;
    wait_until("31 clients to be refused", || {
        let mut still = Vec::new();
        for mut client in pending.drain(..) {
            match client.try_wait().unwrap() {
                Some(status) => {
                    assert_eq!(status.code(), Some(75), "a refused client exits 75");
                    refused += 1;
                }
                None => still.push(client),
            }
        }
        pending = still;
        refused >= 31
    });
    holding.append(&mut pending);
    let all_started = |s: &Value| {
        s["running"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|j| j["state"] == "running")
            .count()
            == 19
    };
    let status = sandbox.wait_for("19 running jobs", all_started);
    assert_eq!(holding.len(), 19);
    assert_eq!(status["claimed"], budget);
    assert!(near(&status["available"], GIB), "{status}");
    assert!(bytes(&status["can_start"]) < 64 * MIB, "{status}");
    assert_eq!(sandbox.scopes(), 19, "each job has its own scope");
    for client in &holding {
        signal(client, Signal::TERM);
    }
    for client in holding {
        assert_eq!(finish(client).0, Some(143));
    }
    sandbox.assert_ledger_is_zero();

    // Now with a queue: all fifty run in the end, never more than fit at once.
    let clients: Vec<Child> = (0..50)
        .map(|_| {
            sandbox
                .run(
                    &["--mem", "1G", "--wait", "1m", "--timeout", "1m"],
                    &["sleep", "0.4"],
                )
                .spawn()
                .unwrap()
        })
        .collect();
    let mut most = 0;
    let mut saw_queue = false;
    let status = sandbox.wait_for("the fifty queued jobs to finish", |s| {
        most = most.max(bytes(&s["claimed"]));
        saw_queue |= queued(s) > 0;
        assert!(bytes(&s["claimed"]) <= budget, "over-granted: {s}");
        running(s) == 0 && queued(s) == 0
    });
    assert!(saw_queue, "some of the fifty had to wait");
    assert_eq!(most, budget, "the daemon used all the memory it could");
    assert_eq!(status["claimed"], 0);
    for client in clients {
        let (code, stderr) = finish(client);
        assert_eq!(code, Some(0), "{stderr}");
    }
    sandbox.assert_ledger_is_zero();
}

/// A waiting client gets `kill -9`: it leaves the queue within 1 second.
#[test]
fn killed_waiting_client_leaves_the_queue() {
    let sandbox = Sandbox::new("waiting-kill", 16, 6);
    let holder = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["sleep", "30"])
        .spawn()
        .unwrap();
    sandbox.wait_for("the holder to run", |s| running(s) == 1);
    let mut waiter = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["sleep", "30"])
        .spawn()
        .unwrap();
    sandbox.wait_for("the waiter to queue", |s| queued(s) == 1);

    let killed = Instant::now();
    signal(&waiter, Signal::KILL);
    sandbox.wait_for("the waiter to leave the queue", |s| queued(s) == 0);
    assert!(
        killed.elapsed() < Duration::from_secs(1),
        "took {:?}",
        killed.elapsed()
    );
    assert_eq!(waiter.wait().unwrap().signal(), Some(9));

    signal(&holder, Signal::TERM);
    assert_eq!(finish(holder).0, Some(143));
    sandbox.assert_ledger_is_zero();
}

/// A running client gets `kill -9`: its job stops, and the claim is freed
/// only once the scope is empty.
#[test]
fn killed_running_client_stops_its_job() {
    let sandbox = Sandbox::new("running-kill", 16, 6);
    let pidfile = sandbox.file("pid");

    // An ordinary job ends at the first signal.
    let script = format!("echo $$ > {}; exec sleep 60", pidfile.display());
    let mut client = sandbox
        .run(&["--mem", "4G", "--timeout", "5m"], &["sh", "-c", &script])
        .spawn()
        .unwrap();
    sandbox.wait_for("the job to run", |s| s["running"][0]["state"] == "running");
    wait_until("the job's pid", || !pids(&pidfile).is_empty());
    let job = pids(&pidfile)[0];
    let killed = Instant::now();
    signal(&client, Signal::KILL);
    client.wait().unwrap();
    wait_until("the job to stop", || !alive(job));
    sandbox.wait_for("the claim to be freed", |s| s["claimed"] == 0);
    assert!(
        killed.elapsed() < Duration::from_secs(2),
        "took {:?}",
        killed.elapsed()
    );
    sandbox.assert_ledger_is_zero();

    // A job that ignores SIGTERM lives for five more seconds. Its claim is
    // held for exactly as long: the waiter behind it does not start early.
    std::fs::remove_file(&pidfile).unwrap();
    let script = format!(
        "trap '' TERM; echo $$ > {}; while :; do sleep 1; done",
        pidfile.display()
    );
    let mut client = sandbox
        .run(&["--mem", "4G", "--timeout", "5m"], &["sh", "-c", &script])
        .spawn()
        .unwrap();
    sandbox.wait_for("the job to run", |s| s["running"][0]["state"] == "running");
    wait_until("the job's pid", || !pids(&pidfile).is_empty());
    let job = pids(&pidfile)[0];
    let waiter = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["true"])
        .spawn()
        .unwrap();
    sandbox.wait_for("the waiter to queue", |s| queued(s) == 1);

    let killed = Instant::now();
    signal(&client, Signal::KILL);
    client.wait().unwrap();
    let status = sandbox.wait_for("the stop to begin", |s| {
        s["running"][0]["state"] == "stopping"
    });
    assert_eq!(
        status["claimed"],
        4 * GIB,
        "the claim is still charged: {status}"
    );
    std::thread::sleep(Duration::from_secs(2));
    let status = sandbox.status();
    assert!(alive(job), "the job ignores SIGTERM");
    assert_eq!(
        (status["claimed"].clone(), queued(&status)),
        (Value::from(4 * GIB), 1),
        "{status}"
    );

    let (code, stderr) = finish(waiter);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        !alive(job),
        "the job was gone before its memory was given to the waiter"
    );
    assert!(
        (4500..8000).contains(&killed.elapsed().as_millis()),
        "{:?}",
        killed.elapsed()
    );
    sandbox.assert_ledger_is_zero();
}

/// The daemon gets `kill -9` with two jobs running and three waiting: no job
/// is lost and queue order is kept.
#[test]
fn daemon_restart_loses_no_job_and_keeps_the_order() {
    let mut sandbox = Sandbox::new("restart", 16, 6); // 5 GB can be claimed
    fn job(sandbox: &Sandbox, mem: &str, name: &str, seconds: &str) -> Child {
        let script = format!(
            "date +%s%N > {0}.start; sleep {seconds}; echo done > {0}.end",
            sandbox.file(name).display()
        );
        sandbox
            .run(
                &["--mem", mem, "--timeout", "1m", "--action", name],
                &["sh", "-c", &script],
            )
            .spawn()
            .unwrap()
    }
    let runners = [
        job(&sandbox, "2G", "run-1", "6"),
        job(&sandbox, "2G", "run-2", "6"),
    ];
    sandbox.wait_for("two jobs to run", |s| {
        running(s) == 2 && s["running"][1]["state"] == "running"
    });
    let mut waiters = Vec::new();
    for (n, name) in ["wait-1", "wait-2", "wait-3"].into_iter().enumerate() {
        waiters.push(job(&sandbox, "4G", name, "0.5"));
        sandbox.wait_for("the next waiter to queue", |s| queued(s) == n + 1);
    }
    let before = sandbox.status();
    let ids = |s: &Value, list: &str| -> Vec<(u64, String)> {
        (s[list].as_array().unwrap().iter())
            .map(|j| (bytes(&j["id"]), j["action"].as_str().unwrap().to_string()))
            .collect()
    };
    assert_eq!(
        ids(&before, "queue")
            .iter()
            .map(|(_, a)| a.as_str())
            .collect::<Vec<_>>(),
        ["wait-1", "wait-2", "wait-3"]
    );

    // The daemon dies. systemd would restart it; here the test does.
    sandbox.kill_daemon();
    std::thread::sleep(Duration::from_millis(300));
    sandbox.start_daemon();

    // Every client comes back as it was, with the id it had.
    let after = sandbox.wait_for("the five clients to reconnect", |s| {
        running(s) == 2 && queued(s) == 3
    });
    assert_eq!(ids(&after, "running"), ids(&before, "running"));
    assert_eq!(
        ids(&after, "queue"),
        ids(&before, "queue"),
        "queue order is kept"
    );
    assert!(
        bytes(&after["recovering_ms"]) > 0,
        "nothing is granted while clients reconnect: {after}"
    );
    assert_eq!(after["queue"][0]["reason"], "recovering");
    assert_eq!(after["claimed"], 4 * GIB);
    assert!(
        bytes(&after["queue"][0]["waited_ms"]) >= 300,
        "time in the queue carries over: {after}"
    );
    for runner in ["run-1.start", "run-2.start"] {
        assert!(sandbox.file(runner).exists());
    }

    // A claim made after the restart gets a new id and goes to the back.
    let late = job(&sandbox, "4G", "late", "0.1");
    let status = sandbox.wait_for("the late job to queue", |s| queued(s) == 4);
    assert_eq!(status["queue"][3]["action"], "late");
    assert!(bytes(&status["queue"][3]["id"]) > bytes(&status["queue"][2]["id"]));

    // No job is lost: both running jobs finish their work, and the waiters
    // run one after another in the order they arrived.
    for runner in runners {
        let (code, stderr) = finish(runner);
        assert_eq!(code, Some(0), "{stderr}");
        assert!(
            stderr.contains("ramq: reconnected to the daemon"),
            "{stderr}"
        );
        assert!(
            last(&stderr).starts_with("ramq: exit 0, took 6s, peak "),
            "{stderr}"
        );
    }
    for waiter in waiters.into_iter().chain([late]) {
        let (code, stderr) = finish(waiter);
        assert_eq!(code, Some(0), "{stderr}");
        assert!(
            stderr.contains("ramq: the daemon restarted; this claim kept its place in the queue")
                || stderr.contains("grants again"),
            "{stderr}"
        );
    }
    let started = |name: &str| -> u128 {
        std::fs::read_to_string(sandbox.file(&format!("{name}.start")))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    for name in ["run-1", "run-2", "wait-1", "wait-2", "wait-3", "late"] {
        assert!(
            sandbox.file(&format!("{name}.end")).exists(),
            "{name} finished its work"
        );
    }
    assert!(started("wait-1") < started("wait-2"));
    assert!(started("wait-2") < started("wait-3"));
    assert!(started("wait-3") < started("late"));
    sandbox.assert_ledger_is_zero();
}

/// After a restart, a scope whose client never comes back is stopped once
/// the three seconds for reconnecting are over.
#[test]
fn restart_stops_scopes_nobody_reclaims() {
    let mut sandbox = Sandbox::new("orphan", 16, 6);
    let pidfile = sandbox.file("pid");
    let script = format!("echo $$ > {}; exec sleep 60", pidfile.display());
    let mut client = sandbox
        .run(&["--mem", "4G", "--timeout", "5m"], &["sh", "-c", &script])
        .spawn()
        .unwrap();
    sandbox.wait_for("the job to run", |s| s["running"][0]["state"] == "running");
    wait_until("the job's pid", || !pids(&pidfile).is_empty());
    let job = pids(&pidfile)[0];

    // Daemon and client both die; the job runs on with nobody watching.
    sandbox.kill_daemon();
    signal(&client, Signal::KILL);
    client.wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(alive(job));
    assert_eq!(sandbox.scopes(), 1);

    sandbox.start_daemon();
    let restarted = Instant::now();
    let status = sandbox.status();
    assert!(bytes(&status["recovering_ms"]) > 2000, "{status}");
    std::thread::sleep(Duration::from_millis(2000));
    assert!(alive(job), "its client has three seconds to come back");
    wait_until("the unclaimed job to be stopped", || !alive(job));
    assert!(
        (2900..5000).contains(&restarted.elapsed().as_millis()),
        "{:?}",
        restarted.elapsed()
    );
    sandbox.assert_ledger_is_zero();

    // The next claim does not reuse the dead job's id or scope name.
    let out = sandbox
        .run(
            &["--mem", "1G", "--timeout", "1m"],
            &["sh", "-c", "echo $RAMQ_LEASE"],
        )
        .output()
        .unwrap();
    assert_eq!(
        text(&out.stdout).trim(),
        format!("{}2.scope", sandbox.prefix)
    );

    // A daemon that starts with nothing left behind does not pause.
    sandbox.assert_ledger_is_zero();
    sandbox.kill_daemon();
    sandbox.start_daemon();
    assert_eq!(sandbox.status()["recovering_ms"], 0);
}

/// With the kill setting on, a job claims 1 GB and allocates 3 GB: it is
/// killed at 1.5 GB, exits 76, and other jobs are untouched. (Scaled to
/// 100 MB, 300 MB and 150 MB here.)
#[test]
fn kill_setting_on_stops_a_job_at_its_cap() {
    let sandbox = Sandbox::new("cap", 16, 6);
    let bystander = sandbox
        .run(
            &["--mem", "1G", "--timeout", "1m"],
            &["sh", "-c", "sleep 3; echo untouched"],
        )
        .spawn()
        .unwrap();
    sandbox.wait_for("the other job to run", |s| {
        s["running"][0]["state"] == "running"
    });

    let out = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["python3", "-c", HOG, "300", "5"],
        )
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(76), "{stderr}");
    assert_eq!(
        last(&stderr),
        "ramq: KILLED FOR MEMORY: hit the 150M cap (claimed 100M). Not a code failure. Retry with --mem 200M or fewer parallel jobs."
    );

    // A job inside its cap is not touched, however close it gets.
    let out = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["python3", "-c", HOG, "120", "0.5"],
        )
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        (115.0..150.0).contains(&peak_mb(&last(&stderr))),
        "{stderr}"
    );

    let out = bystander.wait_with_output().unwrap();
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(0), "untouched\n")
    );
    assert!(last(&text(&out.stderr)).starts_with("ramq: exit 0, took 3s, peak "));
    sandbox.assert_ledger_is_zero();
}

/// A child process hits the cap and its parent exits 101: ramq exits 76 and
/// names memory as the cause.
#[test]
fn child_killed_at_the_cap_is_reported_as_memory() {
    let sandbox = Sandbox::new("child-cap", 16, 6);
    let script = format!("python3 -c \"{HOG}\" 300 5; echo \"child ended with $?\"; exit 101");
    let out = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["sh", "-c", &script],
        )
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(
        text(&out.stdout),
        "child ended with 137\n",
        "the kernel killed the child, the parent carried on"
    );
    assert_eq!(out.status.code(), Some(76), "{stderr}");
    assert!(
        last(&stderr).starts_with(
            "ramq: KILLED FOR MEMORY: hit the 150M cap (claimed 100M). Not a code failure."
        ),
        "{stderr}"
    );

    // The same failure without a memory kill keeps its own code.
    let out = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["sh", "-c", "exit 101"],
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(101));
    assert!(last(&text(&out.stderr)).starts_with("ramq: exit 101, not a memory kill, took "));

    // A command that loses a child to the cap but still succeeds: 0, with a warning.
    let script = format!("python3 -c \"{HOG}\" 300 5; exit 0");
    let out = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["sh", "-c", &script],
        )
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("ramq: warning: the kernel killed 1 process(es) of this job for memory"),
        "{stderr}"
    );
    assert!(last(&stderr).starts_with("ramq: exit 0, took "), "{stderr}");
    sandbox.assert_ledger_is_zero();
}

/// With the kill setting off, the same job finishes, and available memory
/// drops by its actual use, not by the smaller amount it claimed. This one
/// reads the machine's real memory figures.
#[test]
fn kill_setting_off_counts_actual_use() {
    let sandbox = Sandbox::real("no-cap", "[job]\nkill_over_cap = false\n");
    let client = sandbox
        .run(
            &["--mem", "100M", "--timeout", "1m"],
            &["python3", "-c", HOG, "300", "3"],
        )
        .spawn()
        .unwrap();
    let status = sandbox.wait_for("the job to use its memory", |s| {
        running(s) == 1 && bytes(&s["running"][0]["used"]) > 290 * MIB
    });
    let job = &status["running"][0];
    assert_eq!(job["mem"], 100 * MIB);
    assert!(job["cap"].is_null(), "no limit: {status}");
    let (total, outside, available, used) = (
        bytes(&status["total"]),
        bytes(&status["outside"]),
        bytes(&status["available"]),
        bytes(&job["used"]),
    );
    // The job is charged the 300 MB it uses, not the 100 MB it claimed, and
    // its memory is not also counted as outside use.
    assert_eq!(available, total - outside - used, "{status}");
    assert_eq!(status["claimed"], 100 * MIB);

    let (code, stderr) = finish(client);
    assert_eq!(code, Some(0), "the job finishes: {stderr}");
    assert!(
        (295.0..340.0).contains(&peak_mb(&last(&stderr))),
        "{stderr}"
    );
    assert!(last(&stderr).ends_with("of 100M claimed"), "{stderr}");
    sandbox.assert_ledger_is_zero();
}

/// The kill setting applies to jobs started after a change to the config
/// file, without a daemon restart.
#[test]
fn kill_setting_follows_the_config_file() {
    let sandbox = Sandbox::new("config", 16, 6);
    let hog = ["python3", "-c", HOG, "300", "0.5"];
    let out = sandbox
        .run(&["--mem", "100M", "--timeout", "1m"], &hog)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(76));

    let config = sandbox.file("home/.config/ramq/config.toml");
    let mut text_now = std::fs::read_to_string(&config).unwrap();
    text_now.push_str("[job]\nkill_over_cap = false\n");
    std::fs::write(&config, text_now).unwrap();
    let out = sandbox
        .run(&["--mem", "100M", "--timeout", "1m"], &hog)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    sandbox.assert_ledger_is_zero();
}

/// A large job waits behind a stream of small ones: it starts after at most
/// two pass it.
#[test]
fn large_job_is_passed_at_most_twice() {
    let sandbox = Sandbox::new("bypass", 16, 6); // 5 GB can be claimed
    let small = |action: &str| {
        sandbox
            .run(
                &["--mem", "1G", "--timeout", "1m", "--action", action],
                &["sleep", "30"],
            )
            .spawn()
            .unwrap()
    };
    let first = [small("first-a"), small("first-b")];
    sandbox.wait_for("two small jobs to run", |s| running(s) == 2);
    let large = sandbox
        .run(
            &["--mem", "4G", "--timeout", "1m", "--action", "large"],
            &["sleep", "1"],
        )
        .spawn()
        .unwrap();
    sandbox.wait_for("the large job to queue", |s| queued(s) == 1);

    // Two more small jobs fit and pass it; the third fits too but must wait.
    let passers = [small("pass-1"), small("pass-2")];
    let status = sandbox.wait_for("two small jobs to pass", |s| running(s) == 4);
    assert_eq!(status["queue"][0]["action"], "large");
    assert_eq!(status["queue"][0]["passed"], 2);
    assert_eq!(status["queue"][0]["reason"], "no_memory");
    let held_back = small("held-back");
    let status = sandbox.wait_for("the third small job to queue", |s| queued(s) == 2);
    assert!(
        near(&status["can_start"], GIB),
        "the third small job would fit: {status}"
    );
    assert_eq!(status["queue"][1]["action"], "held-back");
    assert_eq!(status["queue"][1]["reason"], "queue_order");
    assert_eq!(status["queue"][1]["behind"], status["queue"][0]["id"]);
    std::thread::sleep(Duration::from_millis(1500)); // several re-checks later, still held back
    assert_eq!(queued(&sandbox.status()), 2);

    // Memory comes back: the large job starts first, the held-back one after it.
    for client in first.iter().chain(&passers) {
        signal(client, Signal::TERM);
    }
    let status = sandbox.wait_for("the large job to start", |s| queued(s) == 0);
    let actions: Vec<&str> = status["running"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"large"), "{status}");
    let (code, stderr) = finish(large);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.contains("ramq: queued, position 1, needs 4.0G"),
        "{stderr}"
    );
    assert!(stderr.contains("ramq: granted after"), "{stderr}");

    signal(&held_back, Signal::TERM);
    let (code, stderr) = finish(held_back);
    assert_eq!(code, Some(143));
    assert!(
        stderr.contains("ramq: queued, position 2, needs 1.0G, 2.0G available, behind job"),
        "{stderr}"
    );
    for client in first.into_iter().chain(passers) {
        assert_eq!(finish(client).0, Some(143));
    }
    sandbox.assert_ledger_is_zero();
}

/// A claim that only an outside program can make room for does not hold up
/// the jobs behind it, however many of them start. (On 18 December such a
/// claim left the machine idle for four minutes with five jobs waiting.)
#[test]
fn claim_blocked_by_outside_memory_does_not_hold_the_queue() {
    let sandbox = Sandbox::new("outside-wall", 16, 6); // 5 GB can be claimed
    let big = sandbox
        .run(
            &[
                "--mem",
                "5500M",
                "--timeout",
                "1m",
                "--action",
                "too-big-for-now",
            ],
            &["true"],
        )
        .spawn()
        .unwrap();
    let status = sandbox.wait_for("the big claim to queue", |s| queued(s) == 1);
    assert_eq!(status["queue"][0]["blocked_by"], "outside");

    // Four jobs in a row start behind it, twice as many as max_bypass.
    for n in 0..4 {
        let started = Instant::now();
        let out = sandbox
            .run(&["--mem", "3G", "--timeout", "1m"], &["sleep", "0.3"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "job {n}: {}", text(&out.stderr));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "job {n} waited: {:?}",
            started.elapsed()
        );
    }
    let status = sandbox.status();
    assert_eq!(queued(&status), 1, "{status}");
    assert_eq!(
        status["queue"][0]["passed"], 0,
        "none of them was in its way: {status}"
    );
    assert_eq!(status["queue"][0]["action"], "too-big-for-now");

    // The outside program ends, and the big claim starts.
    sandbox.set_available(16, 12);
    let (code, stderr) = finish(big);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.contains("programs outside ramq hold the rest"),
        "{stderr}"
    );
    sandbox.assert_ledger_is_zero();
}

/// A program outside ramq takes most of the RAM: new jobs wait, and `status`
/// says why. When the memory comes back, the job starts without any event.
#[test]
fn outside_memory_use_makes_jobs_wait() {
    let sandbox = Sandbox::new("outside", 16, 12);
    sandbox.set_available(16, 2); // an editor, a browser, a build that bypassed ramq
    let job = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["true"])
        .spawn()
        .unwrap();
    let status = sandbox.wait_for("the job to queue", |s| queued(s) == 1);
    assert_eq!(status["outside"], 14 * GIB);
    assert_eq!(status["claimed"], 0);
    assert_eq!(status["queue"][0]["reason"], "no_memory");
    assert_eq!(status["queue"][0]["blocked_by"], "outside");

    let shown = text(&sandbox.ramq(&["status"]).output().unwrap().stdout);
    assert!(shown.contains("14.0G used outside ramq"), "{shown}");
    assert!(
        shown.contains("not enough memory: programs outside ramq use 14.0G"),
        "{shown}"
    );

    sandbox.set_available(16, 12);
    let freed = Instant::now();
    let (code, stderr) = finish(job);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        freed.elapsed() < Duration::from_secs(3),
        "the queue is re-checked every second"
    );
    assert!(
        stderr.contains("programs outside ramq hold the rest"),
        "{stderr}"
    );
    sandbox.assert_ledger_is_zero();
}

/// `ramq run -- make` calls `ramq run -- cargo build` inside: no deadlock and
/// no second charge.
#[test]
fn nested_run_uses_the_outer_claim() {
    let sandbox = Sandbox::new("nested", 16, 6); // 5 GB can be claimed
    // The outer job takes 4 GB. The inner call asks for 4 GB more, which
    // could never be granted beside it, and refuses to wait.
    let inner = format!(
        "{BIN} run --mem 4G --wait 0 --timeout 1m -- sh -c 'echo inner in $(basename $(cut -d: -f3 /proc/self/cgroup))'; echo \"inner exit $?\""
    );
    let mut outer = sandbox
        .run(
            &["--mem", "4G", "--timeout", "1m"],
            &["sh", "-c", &format!("{inner}; sleep 1")],
        )
        .spawn()
        .unwrap();
    let status = sandbox.wait_for("the outer job to run", |s| {
        running(s) == 1 && s["running"][0]["state"] == "running"
    });
    std::thread::sleep(Duration::from_millis(500));
    let during = sandbox.status();
    assert_eq!(
        (running(&during), queued(&during)),
        (1, 0),
        "one job, nobody waiting: {during}"
    );
    assert_eq!(during["claimed"], 4 * GIB, "no second charge: {during}");
    let out = {
        outer.wait().unwrap();
        outer.wait_with_output().unwrap()
    };
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    let unit = format!("{}{}.scope", sandbox.prefix, status["running"][0]["id"]);
    assert_eq!(
        stdout,
        format!("inner in {unit}\ninner exit 0\n"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "ramq: exit 0, took 0.1s, ran under the claim of {unit}"
        )) || stderr.contains("ran under the claim of"),
        "{stderr}"
    );
    assert!(
        last(&stderr).starts_with("ramq: exit 0, took 1s, peak "),
        "{stderr}"
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(sandbox.file("run/ramq/state.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved["last_id"], status["running"][0]["id"],
        "the inner call never asked the daemon for a claim"
    );

    // The inner --timeout still ends the inner command, and only that.
    let inner = format!("{BIN} run --mem 1G --timeout 1s -- sleep 30; echo \"inner exit $?\"");
    let out = sandbox
        .run(&["--mem", "1G", "--timeout", "1m"], &["sh", "-c", &inner])
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout), "inner exit 124\n");
    assert_eq!(out.status.code(), Some(0));

    // The inner call is held to the same list of allowed programs.
    let inner =
        format!("{BIN} run --mem 1G --timeout 1m -- rm -rf /nonexistent; echo \"inner exit $?\"");
    let out = sandbox
        .run(&["--mem", "1G", "--timeout", "1m"], &["sh", "-c", &inner])
        .output()
        .unwrap();
    assert_eq!(text(&out.stdout), "inner exit 64\n");

    // Outside a job, a stray RAMQ_LEASE is not a way around the queue.
    let out = sandbox
        .run(
            &["--mem", "20G", "--timeout", "1m"],
            &["sh", "-c", "echo ran"],
        )
        .env("RAMQ_LEASE", &unit)
        .output()
        .unwrap();
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(64), ""),
        "{}",
        text(&out.stderr)
    );
    sandbox.assert_ledger_is_zero();
}

/// Command exits but children remain: they are stopped, and the claim is
/// held until the scope is empty.
#[test]
fn leftover_processes_are_stopped() {
    let sandbox = Sandbox::new("leftover", 16, 6);
    let pidfile = sandbox.file("pids");

    // A background process and one that left the session, as a build daemon would.
    let script = format!(
        "sleep 300 & echo $! >> {0}; setsid sleep 300 & echo $! >> {0}; echo built",
        pidfile.display()
    );
    let out = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(0), "built\n")
    );
    assert!(
        last(&text(&out.stderr)).starts_with("ramq: exit 0, took "),
        "the command's own result is reported"
    );
    let left = pids(&pidfile);
    assert_eq!(left.len(), 2);
    wait_until("the leftovers to be stopped", || {
        left.iter().all(|&pid| !alive(pid))
    });
    sandbox.assert_ledger_is_zero();

    // A leftover that ignores SIGTERM: the claim stays charged until it is gone.
    std::fs::remove_file(&pidfile).unwrap();
    // It keeps none of the command's output open, as a daemon would not.
    let script = format!(
        "(trap '' TERM; exec sleep 300) > /dev/null 2>&1 & echo $! >> {}; echo built",
        pidfile.display()
    );
    let ended = Instant::now();
    let out = sandbox
        .run(&["--mem", "4G", "--timeout", "1m"], &["sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        ended.elapsed() < Duration::from_secs(2),
        "ramq itself does not wait for the leftovers"
    );
    let leftover = pids(&pidfile)[0];
    let status = sandbox.wait_for("the stop to begin", |s| {
        s["running"][0]["state"] == "stopping"
    });
    assert_eq!(status["claimed"], 4 * GIB);
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(leftover));
    assert_eq!(
        sandbox.status()["claimed"],
        4 * GIB,
        "still charged while it lives"
    );
    sandbox.wait_for("the claim to be freed", |s| s["claimed"] == 0);
    assert!(!alive(leftover), "freed only once the scope was empty");
    assert!(
        (4500..8000).contains(&ended.elapsed().as_millis()),
        "{:?}",
        ended.elapsed()
    );
    sandbox.assert_ledger_is_zero();
}

/// The command's own exit code passes through; ramq's own outcomes use
/// 64, 69, 75 and 124, each with a `ramq:` line on stderr.
#[test]
fn exit_codes() {
    let sandbox = Sandbox::new("exit-codes", 16, 6);
    let run = |flags: &[&str], command: &[&str]| {
        let out = sandbox.run(flags, command).output().unwrap();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };

    // The command's own result, with the measurement in the last line.
    let (code, stdout, stderr) = run(
        &["--mem", "1G", "--timeout", "1m"],
        &["sh", "-c", "echo out; echo err >&2; exit 0"],
    );
    assert_eq!((code, stdout.as_str()), (Some(0), "out\n"));
    assert!(stderr.starts_with("err\n"), "{stderr}");
    assert!(last(&stderr).starts_with("ramq: exit 0, took "), "{stderr}");
    assert!(last(&stderr).ends_with(" of 1.0G claimed"), "{stderr}");
    assert!(peak_mb(&last(&stderr)) < 20.0, "{stderr}");
    let (code, _, stderr) = run(
        &["--mem", "1G", "--timeout", "1m"],
        &["sh", "-c", "exit 101"],
    );
    assert_eq!(code, Some(101));
    assert!(
        last(&stderr).starts_with("ramq: exit 101, not a memory kill, took "),
        "{stderr}"
    );

    // A command is stopped with kill -9 from outside: ramq passes 137
    // through and says it was not a memory kill.
    let (code, _, stderr) = run(
        &["--mem", "1G", "--timeout", "1m"],
        &["sh", "-c", "kill -9 $$"],
    );
    assert_eq!(code, Some(137));
    assert!(
        last(&stderr).starts_with("ramq: exit 137 (ended by SIGKILL), not a memory kill, took "),
        "{stderr}"
    );

    // The peak is what the job really used.
    let (code, _, stderr) = run(
        &["--mem", "1G", "--timeout", "1m"],
        &["python3", "-c", HOG, "200", "0.5"],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        (195.0..240.0).contains(&peak_mb(&last(&stderr))),
        "{stderr}"
    );

    // 64: bad arguments, program not allowed, claim larger than the machine.
    for flags in [
        &["--timeout", "1m"][..],
        &["--mem", "1G"],
        &["--mem", "lots", "--timeout", "1m"],
        &["--mem", "0", "--timeout", "1m"],
        &["--mem", "1G", "--timeout", "0"],
        &["--mem", "1G", "--timeout", "20"],
        &["--mem", "1G", "--timeout", "1m", "--wait", "soon"],
    ] {
        let (code, stdout, stderr) = run(flags, &["sh", "-c", "echo ran"]);
        assert_eq!((code, stdout.as_str()), (Some(64), ""), "{flags:?}");
        assert_eq!(
            last(&stderr),
            "ramq: bad arguments; nothing was run",
            "{flags:?}"
        );
    }
    let out = sandbox
        .ramq(&["run", "--mem", "1G", "--timeout", "1m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(64), "no command given");
    let (code, _, stderr) = run(&["--mem", "1G", "--timeout", "1m"], &["cargo", "test"]);
    assert_eq!(code, Some(64), "not on this sandbox's list");
    assert!(
        last(&stderr).starts_with("ramq: `cargo test` is not a command ramq may run"),
        "{stderr}"
    );
    assert!(
        last(&stderr).contains("heavy in ~/.config/ramq/config.toml"),
        "says where to add it: {stderr}"
    );
    let (code, stdout, stderr) = run(
        &["--mem", "20G", "--timeout", "1m"],
        &["sh", "-c", "echo ran"],
    );
    assert_eq!((code, stdout.as_str()), (Some(64), ""));
    assert!(
        last(&stderr).starts_with("ramq: --mem 20.0G can never fit"),
        "{stderr}"
    );
    assert!(
        last(&stderr).contains("is 15.0G"),
        "the message carries the maximum: {stderr}"
    );
    assert!(last(&stderr).contains("fewer parallel jobs"), "{stderr}");
    let (code, _, _) = run(
        &["--mem", "15G", "--timeout", "1m", "--wait", "0"],
        &["true"],
    );
    assert_eq!(
        code,
        Some(75),
        "exactly total - margin is not impossible, only busy"
    );

    // 75: timed out in the queue; the command never ran.
    let started = Instant::now();
    let (code, stdout, stderr) = run(
        &["--mem", "6G", "--timeout", "1m", "--wait", "0"],
        &["sh", "-c", "echo ran"],
    );
    assert_eq!((code, stdout.as_str()), (Some(75), ""));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        last(&stderr).starts_with("ramq: timed out after 0s in the queue; the command never ran"),
        "{stderr}"
    );
    let started = Instant::now();
    let (code, stdout, stderr) = run(
        &["--mem", "6G", "--timeout", "1m", "--wait", "1s"],
        &["sh", "-c", "echo ran"],
    );
    assert_eq!((code, stdout.as_str()), (Some(75), ""));
    assert!(
        (1000..2000).contains(&started.elapsed().as_millis()),
        "{:?}",
        started.elapsed()
    );
    assert!(
        stderr.starts_with(
            "ramq: queued, position 1, needs 6.0G, 6.0G available (1.0G kept as margin)"
        ),
        "{stderr}"
    );
    assert!(
        last(&stderr).starts_with("ramq: timed out after 1s in the queue"),
        "{stderr}"
    );

    // 124: stopped at --timeout.
    let started = Instant::now();
    let (code, _, stderr) = run(&["--mem", "1G", "--timeout", "1s"], &["sleep", "30"]);
    assert_eq!(code, Some(124));
    assert!(
        (1000..2500).contains(&started.elapsed().as_millis()),
        "{:?}",
        started.elapsed()
    );
    assert!(
        last(&stderr).starts_with("ramq: stopped at --timeout after 1s"),
        "{stderr}"
    );
    assert!(last(&stderr).ends_with(" of 1.0G claimed."), "{stderr}");

    // A program that does not exist fails as it would in a shell.
    let (code, _, stderr) = run(&["--mem", "1G", "--timeout", "1m"], &["no-such-program"]);
    assert_eq!(code, Some(127));
    assert!(
        stderr.starts_with("ramq: cannot start `no-such-program`"),
        "{stderr}"
    );

    sandbox.assert_ledger_is_zero();
}

/// 69: with no daemon, `ramq run` refuses instead of running the command
/// unqueued. A waiting client whose daemon never comes back gives up too.
#[test]
fn daemon_unreachable_is_69() {
    let mut sandbox = Sandbox::without_daemon("unreachable", "");
    let out = sandbox
        .run(
            &["--mem", "1G", "--timeout", "1m"],
            &["sh", "-c", "echo ran"],
        )
        .output()
        .unwrap();
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(69), "")
    );
    assert!(
        text(&out.stderr).starts_with("ramq: daemon unreachable"),
        "{}",
        text(&out.stderr)
    );
    assert!(text(&out.stderr).contains("ramq doctor"));
    let out = sandbox.ramq(&["status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(69));
    let out = sandbox
        .run(&["--mem", "1G", "--timeout", "1m"], &["true"])
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(69));

    std::fs::write(sandbox.file("meminfo"), meminfo(16, 6)).unwrap();
    sandbox.staged = true;
    sandbox.start_daemon();
    let waiter = sandbox
        .run(
            &["--mem", "6G", "--timeout", "1m"],
            &["sh", "-c", "echo ran"],
        )
        .spawn()
        .unwrap();
    sandbox.wait_for("the waiter to queue", |s| queued(s) == 1);
    let died = Instant::now();
    sandbox.kill_daemon();
    let out = waiter.wait_with_output().unwrap();
    assert_eq!(
        (out.status.code(), text(&out.stdout).as_str()),
        (Some(69), ""),
        "{}",
        text(&out.stderr)
    );
    assert!(
        (9000..13000).contains(&died.elapsed().as_millis()),
        "it keeps trying for ten seconds: {:?}",
        died.elapsed()
    );
}

/// `--timeout` stops everything in the job's scope: children that outlive
/// the command, processes that left its session, and processes that ignore
/// SIGTERM.
#[test]
fn timeout_stops_the_whole_tree() {
    let sandbox = Sandbox::new("tree", 16, 6);
    let pidfile = sandbox.file("pids");

    // A shell, a background child, a grandchild and one in a new session.
    let script = format!(
        "sleep 60 & echo $! >> {0}; sh -c 'sleep 60 & echo $! >> {0}; wait' & echo $! >> {0}; setsid sleep 60 & echo $! >> {0}; echo $$ >> {0}; wait",
        pidfile.display()
    );
    let started = Instant::now();
    let out = sandbox
        .run(&["--mem", "1G", "--timeout", "1s"], &["sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "SIGTERM was enough: {:?}",
        started.elapsed()
    );
    let tree = pids(&pidfile);
    assert_eq!(tree.len(), 5);
    for pid in tree {
        assert!(!alive(pid), "process {pid} outlived --timeout");
    }

    // A tree that ignores SIGTERM gets SIGKILL after 5 seconds.
    std::fs::remove_file(&pidfile).unwrap();
    let script = format!(
        "trap '' TERM; sleep 60 & echo $! >> {0}; echo $$ >> {0}; wait",
        pidfile.display()
    );
    let started = Instant::now();
    let out = sandbox
        .run(&["--mem", "1G", "--timeout", "1s"], &["sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert!(
        (6000..8500).contains(&started.elapsed().as_millis()),
        "{:?}",
        started.elapsed()
    );
    let tree = pids(&pidfile);
    assert_eq!(tree.len(), 2);
    for pid in tree {
        assert!(!alive(pid), "process {pid} outlived SIGKILL");
    }

    // The same stop sequence when ramq itself is told to stop.
    std::fs::remove_file(&pidfile).unwrap();
    let script = format!(
        "sleep 60 & echo $! >> {0}; echo $$ >> {0}; wait",
        pidfile.display()
    );
    let client = sandbox
        .run(&["--mem", "1G", "--timeout", "1m"], &["sh", "-c", &script])
        .spawn()
        .unwrap();
    wait_until("the tree to start", || pids(&pidfile).len() == 2);
    signal(&client, Signal::TERM);
    let (code, stderr) = finish(client);
    assert_eq!(code, Some(143));
    assert!(
        last(&stderr).starts_with("ramq: stopped by SIGTERM"),
        "{stderr}"
    );
    for pid in pids(&pidfile) {
        assert!(!alive(pid), "process {pid} outlived ramq");
    }
    sandbox.assert_ledger_is_zero();
}

/// If the shim dies too, nothing was measured at the end: ramq says the
/// cause is unknown instead of guessing, and the job is still cleaned up.
#[test]
fn a_killed_shim_is_reported_honestly() {
    let sandbox = Sandbox::new("shim-kill", 16, 6);
    let pidfile = sandbox.file("pid");
    let script = format!("echo $$ > {}; exec sleep 60", pidfile.display());
    let client = sandbox
        .run(&["--mem", "1G", "--timeout", "1m"], &["sh", "-c", &script])
        .spawn()
        .unwrap();
    sandbox.wait_for("the job to run", |s| s["running"][0]["state"] == "running");
    wait_until("the job's pid", || !pids(&pidfile).is_empty());
    let job = pids(&pidfile)[0];
    // systemd-run became the shim, so the shim is the client's own child.
    let children = Command::new("pgrep")
        .args(["-P", &client.id().to_string()])
        .output()
        .unwrap();
    let shim: i32 = text(&children.stdout)
        .trim()
        .parse()
        .expect("the client has one child, the shim");
    kill_process(Pid::from_raw(shim).unwrap(), Signal::KILL).unwrap();

    let (code, stderr) = finish(client);
    assert_eq!(code, Some(137), "{stderr}");
    assert!(
        last(&stderr).starts_with("ramq: exit 137 (ended by SIGKILL), cause unknown"),
        "{stderr}"
    );
    wait_until("the orphaned command to be stopped", || !alive(job));
    sandbox.assert_ledger_is_zero();
}

/// Client dies just after the grant: no `started` message within 5 s, or a
/// closed socket with no scope, frees the claim.
#[test]
fn grant_without_started_is_freed() {
    let sandbox = Sandbox::new("no-start", 16, 6);
    let claim = r#"{"op":"claim","mem":4294967296,"wait_ms":60000,"timeout_ms":60000,"cwd":"/","action":"raw"}"#;
    let read = |stream: &UnixStream| {
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        line
    };

    // Granted, then silent: freed after 5 seconds, and told so.
    let mut silent = sandbox.connect();
    writeln!(silent, "{claim}").unwrap();
    let granted: Value = serde_json::from_str(&read(&silent)).unwrap();
    assert_eq!(granted["ev"], "granted");
    assert_eq!(
        granted["cap"],
        6 * GIB,
        "the figures from the spec: 4 GB claimed, 6 GB cap"
    );
    assert_eq!(
        granted["unit"],
        format!("{}{}.scope", sandbox.prefix, granted["id"])
    );
    let at = Instant::now();
    let status = sandbox.status();
    assert_eq!(status["claimed"], 4 * GIB);
    assert_eq!(status["running"][0]["state"], "granted");
    let revoked: Value = serde_json::from_str(&read(&silent)).unwrap();
    assert_eq!(revoked["ev"], "revoked");
    assert!(
        (4900..6000).contains(&at.elapsed().as_millis()),
        "{:?}",
        at.elapsed()
    );
    assert_eq!(read(&silent), "", "the daemon closes the connection");
    sandbox.assert_ledger_is_zero();

    // Granted, then the socket closes: freed at once.
    let mut dying = sandbox.connect();
    writeln!(dying, "{claim}").unwrap();
    assert!(read(&dying).contains("granted"));
    drop(dying);
    sandbox.wait_for("the claim to be freed", |s| s["claimed"] == 0);

    // A started job must be in the scope it was given.
    let mut cheat = sandbox.connect();
    writeln!(cheat, "{claim}").unwrap();
    let granted: Value = serde_json::from_str(&read(&cheat)).unwrap();
    writeln!(
        cheat,
        r#"{{"op":"started","id":{},"unit":{},"cgroup":"/user.slice"}}"#,
        granted["id"], granted["unit"]
    )
    .unwrap();
    assert!(read(&cheat).starts_with(r#"{"ev":"error""#));
    sandbox.wait_for("the claim to be freed", |s| s["claimed"] == 0);

    // Requests the daemon cannot use are refused without touching the ledger.
    for bad in [
        "not json",
        r#"{"op":"claim","mem":0,"wait_ms":0,"timeout_ms":1,"cwd":"/","action":"x"}"#,
        r#"{"op":"started","id":1,"unit":"x.scope","cgroup":"/x.scope"}"#,
        r#"{"op":"done","id":1}"#,
        r#"{"op":"resume","id":0,"mem":1,"wait_ms":0,"timeout_ms":1,"cwd":"/","action":"x","elapsed_ms":0}"#,
    ] {
        let mut stream = sandbox.connect();
        writeln!(stream, "{bad}").unwrap();
        assert!(read(&stream).starts_with(r#"{"ev":"error""#), "{bad}");
    }
    sandbox.assert_ledger_is_zero();
}

/// `ramq status` shows available memory, running jobs with what they really
/// use, the queue and why each job waits. The socket is readable only by the user.
#[test]
fn status_shows_jobs_and_reasons() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("status", 16, 6);
    let mode = std::fs::metadata(sandbox.dir.join("run/ramq.sock"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let shown = text(&sandbox.ramq(&["status"]).output().unwrap().stdout);
    assert!(
        shown.starts_with(
            "memory: 16.0G total, 10.0G used outside ramq, 0B claimed by 0 jobs (0B in use)\n"
        ),
        "{shown}"
    );
    assert!(
        shown.contains(
            "available: 6.0G (1.0G kept as margin, so a claim of up to 5.0G can start now"
        ),
        "{shown}"
    );
    assert!(shown.contains("RUNNING\n  nothing\n"), "{shown}");
    assert!(shown.contains("QUEUE\n  nobody is waiting\n"), "{shown}");

    let holder = sandbox
        .run(
            &["--mem", "4G", "--timeout", "20m", "--action", "test-full"],
            &["python3", "-c", HOG, "150", "30"],
        )
        .spawn()
        .unwrap();
    sandbox.wait_for("the holder to use its memory", |s| {
        running(s) == 1 && bytes(&s["running"][0]["used"]) > 145 * MIB
    });
    let waiter = sandbox
        .run(
            &["--mem", "2G", "--timeout", "5m", "--wait", "10m"],
            &["sleep", "30"],
        )
        .spawn()
        .unwrap();
    let status = sandbox.wait_for("the waiter to queue", |s| queued(s) == 1);
    assert_eq!(status["total"], 16 * GIB);
    assert_eq!(status["claimed"], 4 * GIB);
    assert!(near(&status["used"], 150 * MIB), "{status}");
    assert_eq!(status["running"][0]["mem"], 4 * GIB);
    assert_eq!(status["running"][0]["cap"], 6 * GIB);
    assert_eq!(status["running"][0]["action"], "test-full");
    assert_eq!(status["running"][0]["timeout_ms"], 1_200_000);
    assert_eq!(
        status["queue"][0]["action"], "sleep 30",
        "the action defaults to the command"
    );
    assert_eq!(status["queue"][0]["position"], 1);
    assert_eq!(status["queue"][0]["blocked_by"], "jobs");

    let shown = text(&sandbox.ramq(&["status"]).output().unwrap().stdout);
    assert!(shown.contains("4.0G claimed by 1 job ("), "{shown}");
    assert!(shown.contains("CLAIM USED CAP"), "{shown}");
    assert!(shown.contains("test-full"), "{shown}");
    assert!(
        shown.contains("not enough memory: running jobs hold 4.0G"),
        "{shown}"
    );

    for client in [waiter, holder] {
        signal(&client, Signal::TERM);
        finish(client);
    }
    sandbox.assert_ledger_is_zero();
}

/// The hook denies a bare heavy command and names the right form, says
/// nothing about anything else, and needs no daemon and no runtime directory.
#[test]
fn hook_denies_bare_heavy_commands() {
    let sandbox = Sandbox::without_daemon("hook", "");
    let hook = |command: &str| {
        let call = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": command },
        });
        let mut child = sandbox
            .ramq(&["hook"])
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(call.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "the hook itself never fails: {}",
            text(&out.stderr)
        );
        text(&out.stdout)
    };

    // `sleep` is on this sandbox's list of heavy commands.
    let decision: Value = serde_json::from_str(&hook("cd build && sleep 30")).unwrap();
    let output = &decision["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], "PreToolUse");
    assert_eq!(output["permissionDecision"], "deny");
    let reason = output["permissionDecisionReason"].as_str().unwrap();
    assert!(
        reason.contains("ramq run --mem <peak> --timeout <limit> --action <name> -- sleep 30."),
        "{reason}"
    );

    for allowed in [
        "ramq run --mem 1G --timeout 5m -- sleep 30",
        "ls -la",
        "echo 'sleep 30'",
        "cargo test", // not on this sandbox's list
    ] {
        assert_eq!(hook(allowed), "", "{allowed}");
    }
}

fn history(sandbox: &Sandbox, cwd: &Path) -> Value {
    let out = sandbox
        .ramq(&["history", "--json"])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "history failed: {}",
        text(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The row of one action, once the daemon has recorded `runs` runs of it.
fn history_row(sandbox: &Sandbox, cwd: &Path, action: &str, runs: u64) -> Value {
    let mut row = Value::Null;
    wait_until(&format!("{runs} run(s) of {action} in the history"), || {
        let listing = history(sandbox, cwd);
        let found = listing["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == action)
            .cloned();
        row = found.unwrap_or(Value::Null);
        row["runs"] == runs
    });
    row
}

/// The same action runs in two worktrees of one repo: both runs appear in
/// one history.
#[test]
fn history_is_shared_by_the_worktrees_of_a_repo() {
    let sandbox = Sandbox::new("worktrees", 16, 6);
    let repo = sandbox.file("api");
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .env("HOME", sandbox.file("home"))
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "start"]);
    git(&repo, &["worktree", "add", "-q", "../api-fix", "-b", "fix"]);
    let worktree = sandbox.file("api-fix");
    let inside = worktree.join("pkg/deep");
    std::fs::create_dir_all(&inside).unwrap();
    let plain = sandbox.file("notes");
    std::fs::create_dir_all(&plain).unwrap();

    let run_in = |dir: &Path, action: &str| {
        let out = sandbox
            .run(
                &["--mem", "1G", "--timeout", "1m", "--action", action],
                &["true"],
            )
            .current_dir(dir)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    };
    assert_eq!(
        history(&sandbox, &repo)["actions"],
        serde_json::json!([]),
        "nothing yet"
    );
    run_in(&repo, "test-full");
    run_in(&inside, "test-full");
    // A folder outside git has a history of its own.
    run_in(&plain, "test-full");

    let row = history_row(&sandbox, &repo, "test-full", 2);
    assert_eq!(row["ok_runs"], 2);
    assert_eq!(
        history_row(&sandbox, &inside, "test-full", 2),
        row,
        "the worktree sees the same history"
    );
    assert_eq!(history_row(&sandbox, &plain, "test-full", 1)["runs"], 1);
    for dir in [&repo, &worktree, &inside] {
        assert_eq!(
            history(&sandbox, dir)["repo"],
            repo.to_str().unwrap(),
            "one repo, named after its main checkout"
        );
    }
    let files = std::fs::read_dir(sandbox.file("home/.local/state/ramq/history"))
        .unwrap()
        .count();
    assert_eq!(files, 2, "one file for the repo, one for the plain folder");

    let shown = text(
        &sandbox
            .ramq(&["history"])
            .current_dir(&inside)
            .output()
            .unwrap()
            .stdout,
    );
    let mut lines = shown.lines();
    assert_eq!(
        lines.next(),
        Some(format!("repo: {}", repo.display()).as_str())
    );
    assert_eq!(lines.next(), Some(""));
    assert_eq!(
        lines.next(),
        Some("ACTION     RUNS  AVG MEM  MAX MEM  AVG TIME  MAX TIME")
    );
    assert!(
        lines.next().unwrap().starts_with("test-full     2  "),
        "{shown}"
    );
    sandbox.assert_ledger_is_zero();
}

/// The history records what each run really cost. Averages use only runs
/// that exited 0, maximums use every run, and only the last runs are kept.
#[test]
fn history_records_what_runs_cost() {
    let mut sandbox = Sandbox::without_daemon("history", "[history]\nruns_per_action = 3\n");
    std::fs::write(sandbox.file("meminfo"), meminfo(16, 6)).unwrap();
    sandbox.staged = true;
    sandbox.start_daemon();
    let here = sandbox.dir.clone();
    let run = |flags: &[&str], command: &[&str]| {
        sandbox.run(flags, command).output().unwrap().status.code()
    };

    // One run that succeeds with 100 MB, one that fails after using 200 MB.
    let ok = ["python3", "-c", HOG, "100", "0.3"];
    assert_eq!(
        run(
            &["--mem", "1G", "--timeout", "1m", "--action", "suite"],
            &ok
        ),
        Some(0)
    );
    let failing = format!("python3 -c \"{HOG}\" 200 0.3; exit 3");
    assert_eq!(
        run(
            &["--mem", "1G", "--timeout", "1m", "--action", "suite"],
            &["sh", "-c", &failing]
        ),
        Some(3)
    );
    let row = history_row(&sandbox, &here, "suite", 2);
    assert_eq!(
        (row["ok_runs"].clone(), row["last_exit"].clone()),
        (Value::from(1), Value::from(3))
    );
    assert!(
        (95 * MIB..140 * MIB).contains(&bytes(&row["avg_mem"])),
        "only the run that exited 0: {row}"
    );
    assert!(
        (195 * MIB..250 * MIB).contains(&bytes(&row["max_mem"])),
        "every run: {row}"
    );
    assert!(
        bytes(&row["avg_ms"]) >= 300 && bytes(&row["max_ms"]) >= bytes(&row["avg_ms"]),
        "{row}"
    );

    // ramq's own endings are recorded as such: a kill at the cap, a timeout.
    let hog = ["python3", "-c", HOG, "300", "5"];
    assert_eq!(
        run(
            &["--mem", "100M", "--timeout", "1m", "--action", "too-big"],
            &hog
        ),
        Some(76)
    );
    let row = history_row(&sandbox, &here, "too-big", 1);
    assert_eq!(
        (row["last_exit"].clone(), row["ok_runs"].clone()),
        (Value::from(76), Value::from(0))
    );
    assert!(
        row["avg_mem"].is_null(),
        "no run exited 0, so no average: {row}"
    );
    assert_eq!(
        run(
            &["--mem", "100M", "--timeout", "1s", "--action", "hangs"],
            &["sleep", "30"]
        ),
        Some(124)
    );
    let row = history_row(&sandbox, &here, "hangs", 1);
    assert_eq!(row["last_exit"], 124);
    assert!(
        (900..3000).contains(&bytes(&row["max_ms"])),
        "about the second it was given: {row}"
    );

    // A command that never ran is not a run.
    assert_eq!(
        run(
            &["--mem", "20G", "--timeout", "1m", "--action", "never"],
            &["true"]
        ),
        Some(64)
    );
    assert_eq!(
        run(
            &[
                "--mem",
                "6G",
                "--timeout",
                "1m",
                "--wait",
                "0",
                "--action",
                "never"
            ],
            &["true"]
        ),
        Some(75)
    );

    // Only the last three runs of an action are kept, as this config says.
    for _ in 0..5 {
        assert_eq!(
            run(
                &["--mem", "100M", "--timeout", "1m", "--action", "quick"],
                &["true"]
            ),
            Some(0)
        );
    }
    sandbox.assert_ledger_is_zero();
    let listing = history(&sandbox, &here);
    let actions: Vec<(&str, u64)> = listing["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["action"].as_str().unwrap(), bytes(&a["runs"])))
        .collect();
    assert_eq!(
        actions,
        [("quick", 3), ("hangs", 1), ("too-big", 1), ("suite", 2)],
        "most recent first"
    );
    let dir = sandbox.file("home/.local/state/ramq/history");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lines = std::fs::read_to_string(&file).unwrap();
    assert_eq!(lines.lines().count(), 7, "one line per kept run:\n{lines}");

    // A crash that cuts the last line short costs that line and nothing else.
    std::fs::write(
        &file,
        format!("{lines}{{\"at\":1,\"action\":\"quick\",\"me"),
    )
    .unwrap();
    assert_eq!(history(&sandbox, &here), listing);
    assert_eq!(
        run(
            &[
                "--mem",
                "100M",
                "--timeout",
                "1m",
                "--action",
                "after-crash"
            ],
            &["true"]
        ),
        Some(0)
    );
    history_row(&sandbox, &here, "after-crash", 1);
    assert_eq!(history_row(&sandbox, &here, "quick", 3)["runs"], 3);

    let shown = text(
        &sandbox
            .ramq(&["history"])
            .current_dir(&here)
            .output()
            .unwrap()
            .stdout,
    );
    assert!(shown.contains("\nACTION "), "{shown}");
    assert!(
        shown
            .lines()
            .any(|l| l.starts_with("too-big ") && l.contains("  -  ")),
        "no average without a good run: {shown}"
    );
}
