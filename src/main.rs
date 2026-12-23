//! ramq: a RAM scheduler for coding agents. One binary, two roles: the
//! per-user daemon (`ramq daemon`, started by systemd) and the client.

#![forbid(unsafe_code)]

mod admission;
mod cgroup;
mod client;
mod config;
mod daemon;
mod history;
mod hook;
mod logging;
mod meminfo;
mod proto;
mod setup;
mod shim;
mod units;

use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

/// ramq's own exit codes. Any other code is the command's own.
pub mod exit {
    /// Bad arguments, program not allowed, or a claim the machine can never give.
    pub const USAGE: u8 = 64;
    /// Daemon unreachable.
    pub const UNAVAILABLE: u8 = 69;
    /// Timed out in the queue; the command never ran.
    pub const QUEUE_TIMEOUT: u8 = 75;
    /// Killed at the memory cap.
    pub const MEMORY_CAP: u8 = 76;
    /// Killed because the whole VM ran out of memory.
    pub const MEMORY_VM: u8 = 77;
    /// Stopped at `--timeout`.
    pub const RUN_TIMEOUT: u8 = 124;
}

#[derive(Parser)]
#[command(
    name = "ramq",
    version,
    about = "Share this machine's RAM between coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Wait for memory, run a command, release the memory when it exits
    Run {
        /// Expected peak for the whole process tree, such as 800M or 4G
        #[arg(long, value_parser = parse_mem)]
        mem: u64,
        /// Longest time in the queue; 0 means grant now or give up [default: 20m]
        #[arg(long, value_parser = units::parse_duration)]
        wait: Option<u64>,
        /// Longest time the command may run, such as 20m
        #[arg(long, value_parser = parse_timeout)]
        timeout: u64,
        /// Name the run is recorded under, such as test-full [default: the command]
        #[arg(long)]
        action: Option<String>,
        /// The command to run, after `--`
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<OsString>,
    },
    /// Show available memory, running jobs, the queue and why each job waits
    Status {
        /// Print the daemon's answer as one line of JSON
        #[arg(long)]
        json: bool,
    },
    /// List past actions in this repo with their memory and time
    History {
        /// Print the figures as one line of JSON
        #[arg(long)]
        json: bool,
    },
    /// Claude Code hook: reads a tool call as JSON on stdin, prints a decision
    Hook,
    /// Install the systemd units and print the hook settings to add
    Setup,
    /// Run the daemon in the foreground (systemd starts it on demand)
    Daemon {
        #[arg(long, hide = true, default_value = meminfo::PROC_MEMINFO)]
        meminfo: PathBuf,
        #[arg(long, hide = true, default_value = "ramq-")]
        unit_prefix: String,
    },
    /// Inside a job's scope: watch the command and report on it
    #[command(hide = true)]
    Shim {
        #[arg(long)]
        report: PathBuf,
        #[arg(long)]
        oom_score_adj: i32,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Inside a job's scope: become the command
    #[command(hide = true)]
    ExecJob {
        #[arg(long)]
        oom_score_adj: i32,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
}

fn parse_mem(text: &str) -> Result<u64, String> {
    match units::parse_size(text)? {
        0 => Err("must be above zero".into()),
        bytes => Ok(bytes),
    }
}

fn parse_timeout(text: &str) -> Result<u64, String> {
    match units::parse_duration(text)? {
        0 => Err("must be above zero".into()),
        ms => Ok(ms),
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            if !e.use_stderr() {
                return ExitCode::SUCCESS; // --help and --version
            }
            eprintln!("ramq: bad arguments; nothing was run");
            return ExitCode::from(exit::USAGE);
        }
    };
    let code = match cli.command {
        Command::Run {
            mem,
            wait,
            timeout,
            action,
            command,
        } => client::run(client::RunArgs {
            mem,
            wait_ms: wait,
            timeout_ms: timeout,
            action,
            command,
        }),
        Command::Status { json } => client::status(json),
        Command::History { json } => history::command(json),
        Command::Hook => hook::hook(),
        Command::Setup => setup::setup(),
        Command::Daemon {
            meminfo,
            unit_prefix,
        } => daemon::main(daemon::Options {
            meminfo,
            unit_prefix,
        }),
        Command::Shim {
            report,
            oom_score_adj,
            command,
        } => shim::shim(shim::ShimArgs {
            report,
            oom_score_adj,
            command,
        }),
        Command::ExecJob {
            oom_score_adj,
            command,
        } => shim::exec_job(oom_score_adj, command),
    };
    ExitCode::from(code)
}
