# ramq

A RAM scheduler for coding agents that share one machine.

Several Claude Code sessions on the same WSL VM will happily start `cargo test` at the same moment and run the machine out of memory. With ramq, an agent runs heavy commands as:

```sh
ramq run --mem 4G --timeout 20m -- cargo test
```

The wrapper waits until the memory is free, runs the command in its own memory-capped systemd scope, and gives the memory back when the last process of the job is gone. A Claude Code hook rejects heavy commands that skip the wrapper.

ramq needs no root, makes no network connections, and is one Rust binary with `#![forbid(unsafe_code)]`. The design and its reasoning are in [SPEC.md](SPEC.md).

## Requirements

- Linux with systemd as process 1 and a working user session (`systemctl --user`). On WSL 2, `/etc/wsl.conf` needs:

  ```ini
  [boot]
  systemd=true
  ```

- cgroup v2 with the memory controller, which is what caps and measures each job.
- Rust 1.88 or later to build (developed on 1.99).

ramq is built for and tested on WSL 2 Ubuntu. See [Limitations](#limitations) for everything else.

## Installation

From a clone of this repository:

```sh
cargo install --path .    # installs ~/.cargo/bin/ramq
ramq setup
```

`ramq setup` writes `ramq.socket` and `ramq.service` to `~/.config/systemd/user/`, starts the socket, and prints two blocks of text. It does not edit any Claude Code file itself, so add them by hand:

1. **The hook**, in `~/.claude/settings.json`, next to any hooks already there:

   ```json
   {
     "hooks": {
       "PreToolUse": [
         {
           "matcher": "Bash|Monitor",
           "hooks": [{ "type": "command", "command": "ramq hook", "timeout": 5 }]
         }
       ]
     }
   }
   ```

2. **The agent instructions**, in `~/.claude/CLAUDE.md`. Copy the text `ramq setup` prints; it tells agents the command form, how to pick `--mem` and `--timeout`, and what each exit code means.

Check that it works:

```sh
ramq status
```

systemd starts the daemon on the first connection to the socket, so there is nothing to keep running. After rebuilding, run `ramq setup` again: it points the service at the new binary and restarts the daemon, and waiting clients reconnect.

## Usage

### Run a command

```sh
ramq run --mem 4G --timeout 20m --action test-full -- cargo test
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--mem` | required | Expected peak for the whole process tree: `800M`, `4G`, `1.5G` |
| `--timeout` | required | Longest time the command may run: `90s`, `20m`, `2h`, `1m30s` |
| `--wait` | `20m` | Longest time in the queue; `0` means grant now or give up |
| `--action` | the command | Name the run is recorded under in the history |

Keep `cd`, pipes and other shell operators outside the ramq command:

```sh
cd api && ramq run --mem 4G --timeout 20m -- cargo test 2>&1 | tail -20
```

ramq reports on stderr, in lines that start with `ramq:`. The last one carries the measurement:

```text
ramq: queued, position 2, needs 4.0G, 1.8G available
ramq: granted after 1m40s
ramq: exit 0, took 9m12s, peak 3.1G of 4.0G claimed
```

In Claude Code, an agent should start anything that may take over 2 minutes with `run_in_background: true`. It is told when the command exits, so it never needs to poll.

### Exit codes

The command's own exit code passes through. ramq uses these for its own outcomes:

| Code | Meaning | What to do |
| --- | --- | --- |
| 64 | Bad arguments, command not on the allowed list, or a claim larger than the machine can ever give | Fix the call or lower parallelism |
| 69 | Daemon unreachable, or the config file is broken | Check `systemctl --user status ramq.socket ramq.service` |
| 75 | Timed out in the queue; the command never ran | Do other work, then retry |
| 76 | Killed at the job's memory cap | Retry with the `--mem` the message suggests, or fewer parallel jobs |
| 77 | Killed because the whole machine ran out of memory | Retry later with the same claim |
| 124 | Stopped at `--timeout` | Check for a hang or watch mode before raising it |

A memory kill is named in words, so it is not mistaken for a failing build:

```text
ramq: KILLED FOR MEMORY: hit the 6.0G cap (claimed 4.0G). Not a code failure. Retry with --mem 8G or fewer parallel jobs.
```

### See what is going on

```text
$ ramq status
memory: 7.6G total, 2.9G used outside ramq, 0B claimed by 0 jobs (0B in use)
available: 4.6G (1.0G kept as margin, so a claim of up to 3.6G can start now; the largest ever accepted is 6.6G)

RUNNING
  nothing

QUEUE
  nobody is waiting
```

`ramq status --json` prints the same as one line of JSON. The figure is information only: the decision is always made inside `ramq run`, so two agents reading the same number cannot both act on it.

### Pick a claim from past runs

```text
$ ramq history
repo: ~/code/api

ACTION         RUNS  AVG MEM  MAX MEM  AVG TIME  MAX TIME
test-full        14     2.0G     2.6G       10m       14m
test-affected    31     300M     480M        2m        5m
lint             22     650M     700M       40s       55s
```

Claim about 20% above `MAX MEM`, set `--timeout` to about twice the longest past run, and reuse the action names already listed. History is kept per repo, shared by all its git worktrees, in `~/.local/state/ramq/history/`. `ramq history --json` is also available.

### How memory is granted

A job starts when its claim fits in what is available, minus a 1 GB margin. Memory used by anything ramq did not start (editors, language servers, Claude Code itself) counts at its actual use, and each running job counts at its claim or its actual use, whichever is larger.

The queue is first in, first out. A later job that fits may pass a blocked one at the front, but only twice; after that nothing starts until the front job does.

By default a job is capped at 1.5 times its claim with swap disabled. Below the cap it keeps running and its real use delays new jobs; at the cap the kernel kills it and ramq exits 76.

A `ramq run` inside another `ramq run` (for example `make` calling `cargo build`) runs at once under the outer claim, with no second charge.

## Configuration

Every setting has a default, so `~/.config/ramq/config.toml` is optional. Unknown keys are errors.

```toml
[memory]
margin = "1G"

[queue]
max_bypass = 2
default_wait = "20m"

[job]
kill_over_cap = true
cap_factor = 1.5       # times the claim; used only when kill_over_cap is true
oom_score_adj = 500    # the kernel prefers to kill jobs over Claude Code or the daemon

[history]
runs_per_action = 50

[commands]
heavy = [
  "cargo build", "cargo test", "cargo check", "cargo clippy", "cargo run", "cargo nextest",
  "npm test", "npm run build", "pnpm test", "pnpm build", "npx vitest", "npx jest", "npx tsc",
  "pytest", "go build", "go test", "make", "ninja", "./gradlew", "mvn"
]
```

The `heavy` list drives both sides: the hook denies these commands when they are not behind `ramq run`, and `ramq run` accepts only these commands. Setting `heavy` replaces the default list, so include the defaults you still want.

`kill_over_cap` is deliberately not a command-line option, so an agent cannot turn it off to get past a kill.

## Limitations

**Platform and scope**

- One user on one Linux machine with systemd and cgroup v2. Native Windows, macOS, WSL 1 and machines without a systemd user session are not supported.
- RAM only. There is no CPU, GPU or disk scheduling, and there are no priorities, job dependencies or remote machines.
- A running job is never paused or evicted to make room. A large claim waits.
- Other WSL distros share the same VM memory. ramq sees their use as outside memory but cannot schedule them.

**Not built yet**

- `ramq claim`, `ramq release` and `ramq doctor` are described in SPEC.md but do not exist in this version. Some error messages still tell you to run `ramq doctor`; use `systemctl --user status ramq.socket ramq.service` and `journalctl --user -u ramq` instead.

**The allowed list**

- `ramq run` matches the first words of the command against `heavy` word for word. `cargo test --all` matches `cargo test`; `cargo +nightly test`, `/usr/bin/make` and `sh -c "cargo test"` match nothing and exit 64. Add an entry to `heavy` for each form you need.

**The hook is a guard, not a sandbox**

- It only reads the command line of a Bash or Monitor tool call. It cannot see a build started inside a script such as `./ci.sh`, inside `bash -c '...'`, or by anything outside Claude Code.
- Such a build is not capped and not queued. Its memory counts as outside use, so new ramq jobs wait for it, but nothing stops it from running the machine out of memory.

**Estimates and measurement**

- The claim is the agent's estimate. A claim that is too low gets the job killed at the cap; one that is too high makes other jobs wait for memory nobody uses.
- The largest claim ever accepted is total memory minus the margin. Anything above that is rejected at once with exit 64.
- Peak memory is sampled every 100 ms from the job's anonymous and shared memory, so a very short spike can be missed. Page cache is not counted.
- Jobs run with swap disabled when the cap is on, so a job cannot swap its way past the cap.
- With `kill_over_cap = false` jobs have no limit. ramq still holds back new jobs while memory is short, but the VM can run out.
- Docker container memory is outside the job's scope: it is not capped by the claim and counts as outside use.

**Side effects of running under ramq**

- Processes left behind when the command exits are stopped (SIGTERM, then SIGKILL after 5 seconds) before the claim is freed. Gradle daemons, `sccache` and watch-mode servers do not survive, so the next build starts them again.
- If the daemon is unreachable, `ramq run` refuses with exit 69 and does not run the command unqueued.
- The queue lives in the daemon's memory. It survives a daemon restart, because clients reconnect and keep their place, but not a WSL shutdown.
- Two agents can still slow each other down without any memory problem: `--timeout` has no upper limit, and a hung command holds its claim until the timeout expires.

## Development

```sh
cargo test
```

The acceptance tests in `tests/acceptance.rs` start real daemons and systemd scopes, so they need the same systemd user session and cgroup v2 setup as ramq itself, plus `python3`. Their scopes use a prefix of their own, so an installed ramq is not disturbed. On a machine where the ramq hook is installed, agents run this as `ramq run --mem <peak> --timeout <limit> --action test -- cargo test`.
