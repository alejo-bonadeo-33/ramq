# ramq: a RAM scheduler for coding agents on WSL

Dec 18, 2026 · @Alejo

## Summary

Agents run heavy commands as `ramq run --mem 4G --timeout 20m -- cargo test`. The wrapper waits its turn, runs the command, and gives the memory back when the process exits.

- **Notification:** `ramq run` blocks until memory is granted. Claude Code already tells the agent when a background command exits, so no callback into the agent is needed.
- **Race conditions:** one daemon with one event loop makes every grant, so two agents can never be promised the same memory.
- **Release:** tied to the job’s processes, not to the agent remembering. Manual `claim` and `release` exist for the cases `run` cannot cover.
- **Estimates:** the agent claims a little more than it expects, guided by the figures ramq keeps for each repo. One setting decides whether jobs that overuse memory are killed.
- **Hook:** it rejects unwrapped heavy commands and tells the agent the right form. It never waits for memory.

### Trust surface

ramq is written in-house and needs no root, setuid bit or kernel module. systemd does the privileged-looking work: ramq calls `systemd-run --user` to start a capped job and `systemctl --user stop` to end one. Everything else is a user-only socket, small files in the user’s own folders, and reads of `/proc/meminfo` and the job’s cgroup files.

- The crate sets `#![forbid(unsafe_code)]`.
- Dependencies stay limited to the crates listed under Architecture, with `Cargo.lock` committed and `cargo audit` in CI.
- ramq makes no network connections.

### Until ramq works

Claude Code has a built-in stopgap: [`CLAUDE_CODE_TOOL_MEMORY_LIMIT=4G`](https://code.claude.com/docs/en/tools-reference.md) caps all shell commands of one session together on Linux and WSL. It does not coordinate sessions or queue anything, but it stops one session from taking the whole machine.

## Gaps in the original idea

The largest gap is that claim-then-free depends on the agent always freeing. Agents get interrupted, compacted and killed, so a separate free step will leak memory.

| Gap | What goes wrong | Answer in this spec |
| --- | --- | --- |
| Forgotten release | Claims pile up until nothing can start | `run` ties the claim to the process; the agent sets one limit for waiting and one for running, with no ceiling on either |
| Wrong estimates | A 2 GB claim uses 9 GB and the machine still dies | The agent overestimates a little, guided by past runs in that repo; killing on overuse is a setting |
| Memory outside the tool | Editors, language servers and Claude itself use RAM no one claimed | Outside memory counts at its actual use, read live |
| Granted but not yet used | A job granted a second ago still looks like free memory | Count each job at its claim or its actual use, whichever is larger |
| Nested claims | `make` holds a claim, its child asks for another, both wait forever | A nested `ramq run` reuses the parent’s claim |
| Two different timeouts | “Timeout” could mean waiting or holding | `--wait` limits the queue; `--timeout` and `--ttl` limit the hold |
| Impossible claims | 20 GB requested on a 16 GB machine waits forever | Rejected at once, with the maximum in the message |
| Large jobs starve | Small jobs keep slipping past a big one | A blocked job can be passed only twice |
| Leftover daemons | Gradle or watch-mode processes outlive the command | Leftovers are stopped before the claim is freed |
| Parallelism is the real lever | Queueing only serialises; `-j16` still needs 16 compilers of RAM | Messages suggest fewer jobs when a claim does not fit |

## Scope

The MVP serves one user on one WSL 2 Ubuntu distro with systemd, and schedules RAM only.

**In scope**

- A per-user daemon that owns a RAM ledger and a queue
- A CLI to run a command under a claim, or to claim and release by hand
- A Claude Code hook that stops heavy commands from bypassing the queue
- Memory caps and peak measurement per job, through cgroup v2
- A history of memory and time per action in each repo, which agents can query

**Out of scope**

- Native Windows, macOS, other distros, WSL 1 and several distros sharing one VM
- CPU, GPU or disk scheduling
- Priorities, job dependencies, a web UI and remote machines
- Pausing or evicting a running job to make room

## Architecture

ramq is one Rust binary with two roles: a small per-user daemon (`ramqd`) and a command-line client.

*Diagram: One daemon decides every grant and follows each job until it is gone (ramq components and the path of one claim)*

systemd starts the daemon on the first connection to its socket, so clients never race to start it. It also keeps the daemon outside any Claude session's process tree, so closing a session cannot kill it.

- **Transport:** newline-delimited JSON over `$XDG_RUNTIME_DIR/ramq.sock`, readable only by the user.
- **State:** held in memory by one single-threaded task. Manual claims are also written to `$XDG_RUNTIME_DIR/ramq/claims.json`.
- **History:** one append-only JSON Lines file per repo, written only by the daemon.
- **Job container:** each job runs in its own transient scope, created with `systemd-run --user --scope`. A small `ramq` shim stays inside to report peak use and memory kills before the scope disappears.
- **Crates:** `tokio` (current-thread runtime), `clap`, `serde`, `serde_json`, `toml`, `rustix`, `tracing`.

A claim moves through four states: queued, granted, running, released. The exits are timed out, cancelled and rejected.

```json
{"op":"claim","mem":4294967296,"wait_ms":1200000,"timeout_ms":1200000,"cwd":"/home/me/api","action":"test-full"}
{"ev":"queued","id":42,"position":2,"reason":"no_memory"}
{"ev":"granted","id":42,"cap":6442450944}
{"op":"started","id":42,"unit":"ramq-42.scope"}
```

## CLI contract

`ramq run` is the command agents should use. The rest supports it.

| Command | What it does |
| --- | --- |
| `ramq run --mem 4G --timeout 20m -- <cmd>` | Waits, runs the command, releases on exit |
| `ramq claim --mem 4G --ttl 30m` | Waits, then prints a claim id; the claim expires after the TTL |
| `ramq release <id>` | Frees a manual claim; safe to call twice |
| `ramq status [--json]` | Shows available memory, running jobs, the queue and why each job waits |
| `ramq history [--json]` | Lists past actions in this repo with their memory and time |
| `ramq hook` | Claude Code hook: reads JSON on stdin, prints a decision |
| `ramq setup` | Installs the systemd units and prints the hook settings to add |
| `ramq doctor` | Checks systemd, cgroups, the socket and WSL limits |

**Options for `run`**

| Option | Default | Meaning |
| --- | --- | --- |
| `--mem` | required | Expected peak for the whole process tree, such as `800M` or `4G` |
| `--wait` | 20m | Longest time in the queue, with no upper limit; `0` means grant now or give up |
| `--timeout` | required | Longest time the command may run, with no upper limit |
| `--action` | the command | Name the run is recorded under, such as `test-full` or `lint` |

**Exit codes**

The command’s own exit code passes through. ramq uses these for its own outcomes, each with a `ramq:` line on stderr, so an agent can tell them apart.

| Code | Meaning | What the agent should do |
| --- | --- | --- |
| 64 | Bad arguments, program not allowed, or claim larger than the machine can ever give | Fix the call or lower parallelism |
| 69 | Daemon unreachable | Ask the user to run `ramq doctor` |
| 75 | Timed out in the queue; the command never ran | Do other work, then retry |
| 124 | Stopped at `--timeout` | Check for a hang or watch mode before raising it |
| 76 | Killed at the memory cap | Retry with the suggested `--mem` |
| 77 | Killed because the whole VM ran out of memory | Retry later with the same claim |

The last stderr line carries the measurement, which is also saved to the history:

```text
ramq: queued, position 2, needs 4.0G, 1.8G available
ramq: granted after 1m40s
ramq: exit 0, took 9m12s, peak 3.1G of 4.0G claimed
```

### Telling memory kills from other failures

The exit code alone cannot prove a memory kill. The kernel may kill one `rustc` process, and `cargo` then reports an ordinary build failure. ramq reads the kernel’s own counters for the job, in `memory.events`, before the scope disappears.

| What the counters show | Meaning | ramq exits with |
| --- | --- | --- |
| `oom_kill` and `oom` above 0, command failed | The job hit its own cap | 76 |
| `oom_kill` above 0, `oom` is 0, command failed | The whole VM ran out | 77 |
| `oom_kill` above 0, command exited 0 | The command recovered from losing a process | 0, with a warning |
| `oom_kill` is 0 | Not a memory kill: a bug, a failed test or another signal | The command’s own code |

The last line names the cause in words, so the agent never has to interpret a number:

```text
ramq: KILLED FOR MEMORY: hit the 6.0G cap (claimed 4.0G). Not a code failure. Retry with --mem 8G or fewer parallel jobs.
ramq: exit 101, not a memory kill, peak 3.1G of 4.0G claimed
```

The shim keeps a lower `oom_score_adj` than the command, so the kernel picks the command first and the shim survives to report. If the shim dies too, the daemon reports the kill from its last reading and says the cause is likely rather than certain.

## Run history

ramq records what each action cost in each repo, so agents start from real figures instead of guesses. The numbers below are examples.

```text
$ ramq history
repo: ~/code/api

ACTION         RUNS  AVG MEM  MAX MEM  AVG TIME  MAX TIME
test-full        14     2.0G     2.6G       10m       14m
test-affected    31     300M     480M        2m        5m
lint             22     650M     700M       40s       55s
```

- **Claim from the maximum, not the average.** An average hides the one run that needed far more. Agents claim about 20% above `MAX MEM`.
- **Action names:** set with `--action`. Agents reuse the names already in `ramq history`, so one action does not end up under three names.
- **Repo identity:** the shared git directory, so all worktrees of a repo build one history. Outside git, it is the current folder.
- **Which runs count:** averages use only runs that exited 0, because a compile error after five seconds would drag them down. Maximums use every run.

### Storage

Each repo has one JSON Lines file in `~/.local/state/ramq/history/`, with one line per run and the last 50 runs kept per action. This is lighter than SQLite, which would add a C library to handle a few hundred short lines.

Only the daemon writes these files, so they need no locking. If a crash cuts the last line short, the reader skips it.

## Admission and queueing

A job starts when the memory available to agents covers its claim.

```text
outside   = total - MemAvailable - sum(actual(j))
available = total - outside - sum(max(actual(j), claimed(j)))

start the job when:  claim <= available - margin
```

- `outside` is everything ramq did not start: editors, language servers, Claude Code itself and commands that bypassed the hook. It counts at actual use.
- `actual` is the non-reclaimable memory of a job’s scope: `anon` plus `shmem` from `memory.stat`. Page cache is left out because `MemAvailable` already counts it as available.
- `margin` defaults to 1 GB, so growth outside ramq does not fill the machine right after a grant.

Taking the larger of actual and claimed covers two cases at once: a job that has not used its memory yet, and a job that uses more than it claimed.

Example on a 16 GB VM: 3 GB is in use outside ramq. One job claimed 4 GB and uses 2 GB; another claimed 2 GB and uses 3 GB. Available is 16 - 3 - 4 - 3 = 6 GB, so a claim of up to 5 GB can start.

`ramq status` shows the same figure, as information only. The decision always happens inside `ramq run`, so two agents reading the same number cannot both act on it.

A claim above `total - margin` can never fit and is rejected at once. Any other claim waits for up to `--wait`.

Manual claims have no scope, so the memory behind them also shows up as outside use and is counted twice. That delays jobs but never over-grants.

### Queue order

The queue is first in, first out. If the front job does not fit, a later job that does may start, at most twice (`max_bypass = 2`). After that nothing starts until the front job does.

The daemon re-checks the queue whenever a claim is freed, a waiter leaves or a new claim arrives. While anyone is waiting it also re-checks every second, because memory freed by an outside program sends no event.

### Jobs that exceed their claim

The `kill_over_cap` setting decides what happens. It is on by default.

- **On:** the scope gets `MemoryMax` at 1.5 times the claim and `MemorySwapMax=0`. Below the cap the job keeps running, and its actual use delays new jobs. At the cap the kernel kills it inside its own scope and ramq exits 76.
- **Off:** the job has no limit. Nothing new starts while memory is short, but the VM can still run out. `oom_score_adj` then steers the kernel towards ramq jobs rather than Claude Code.

The switch is in the config file and not on the command line, so an agent cannot turn it off to get past a kill. It applies to jobs started after the change.

## Waiting and notification

The agent is never called back. It starts one command that finishes when the work is done, and Claude Code reports that the command finished.

1. The agent runs `ramq run --mem 4G --timeout 20m -- cargo test` with `run_in_background: true`.
2. The client sends its claim and sleeps on the socket, using no CPU and no agent tokens.
3. Memory is freed, and the daemon writes `granted` to the first job that fits.
4. The client starts the command in the same process tree, with the same output and working directory.
5. The command exits, ramq exits with its code, and Claude Code notifies the agent.

Because waiting and running are one command, no second agent can take the memory between “you can go” and “I am going”.

| Alternative | Why not |
| --- | --- |
| Agent polls `ramq status` | Spends tokens on every check and reintroduces a race between check and start |
| Hook waits for memory | A hook that times out [does not block the call](https://code.claude.com/docs/en/hooks.md), so the command would run anyway |
| Background hook wakes the agent (`asyncRewake`) | Works, but needs a second step to start the job and adds nothing over a blocking command |

### Claude Code time limits to design around

Time in the queue counts against these limits, which are in the [tools reference](https://code.claude.com/docs/en/tools-reference.md):

- A foreground command gets 2 minutes by default and 10 at most. At the limit, Claude Code can move it to the background, or stop it if background tasks are disabled.
- In a local interactive session, background commands have no time limit.
- In a `claude -p` run with a text prompt, background commands stop after 10 minutes unless the call sets a longer `timeout`, up to 2 hours.
- A command started by a foreground subagent stops when that subagent finishes.

ramq must always exit on its own. [A background command that never exits never notifies the agent](https://claudeissues.com/issue/88702-bash-run-in-background-ignores-timeout-and-a-never-exiting-background-task-produ), which is why `--wait` and `--timeout` always have a value. Neither has an upper limit.

## Race conditions and crash recovery

One rule removes most races: only the daemon’s event loop changes the ledger, and it handles one event at a time. What remains is processes dying at awkward moments.

| Situation | Required behaviour |
| --- | --- |
| Two claims arrive together | Handled in arrival order; the second sees the first one’s charge |
| Grant and queue timeout at the same moment | The daemon owns the timer, so one of them happens first and the other is dropped |
| Waiting client dies | The kernel closes its socket; the daemon removes it from the queue |
| Client dies just after the grant | No `started` message within 5 s, or a closed socket with no scope, frees the claim |
| Client is killed but the job lives on | The daemon stops the scope: SIGTERM, then SIGKILL after 5 s |
| Command exits but children remain | Same stop sequence; the claim is held until the scope is empty |
| Process id is reused | Never an issue: jobs are tracked by scope, not by process id |
| `release` called twice, or after expiry | Succeeds and changes nothing |
| Nested `ramq run` | `RAMQ_LEASE` is set in the job’s environment, so the inner call runs at once under the parent’s claim |
| WSL shuts down | The runtime directory is cleared and everything starts empty |

Memory is freed in the ledger only when `cgroup.events` reports `populated 0`. Freeing it when the client disconnects would hand out memory that is still in use.

### Daemon restart

Jobs keep running if the daemon crashes, because each lives in its own scope. Recovery rebuilds the ledger instead of trusting a saved copy:

1. systemd restarts the daemon, which lists the surviving `ramq-*.scope` units.
2. Clients reconnect and resend their claim id, size and original queue time.
3. For 3 seconds the daemon accepts reconnections and grants nothing.
4. It restores unexpired manual claims from `claims.json`, stops scopes nobody reclaimed, and resumes granting.

### Deadlock

An agent holding a manual claim could queue for a second one while another agent does the same. The MVP does not detect this. It ends by itself, because every wait and every manual claim has a time limit.

## Claude Code integration

The hook blocks heavy commands that skip ramq and replies with the correct form. The agent then supplies its own memory estimate, which a hook could not guess.

User settings, in `~/.claude/settings.json`:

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

Reply when the agent runs a bare `cargo test`:

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PreToolUse",
    "permissionDecision": "deny",
    "permissionDecisionReason": "Run heavy commands through ramq: ramq run --mem <peak> --timeout <limit> --action <name> -- cargo test. See ramq history for past figures. Use run_in_background if it may take over 2 minutes."
  }
}
```

### Hook rules

- Split the command on `&&`, `||`, `;`, pipes and newlines, then check the first words of each part against the configured list.
- Skip leading variable assignments and wrappers such as `env`, `time`, `nice` and `timeout`.
- Ignore matches inside quoted text and heredocs.
- Print nothing for everything else, so the normal permission flow applies. Never return `allow`.
- Never contact the daemon. The check needs only the command and the config file.

The hook also runs inside subagents, so they are covered. It cannot see a build started inside a script such as `./ci.sh`; its memory still counts as outside use, so new jobs wait for it.

### Why deny and not rewrite

A hook can silently rewrite the command through `updatedInput`, but it would have to invent the estimate and edit shell syntax safely. Claude Code also [checks permission rules against the rewritten command](https://code.claude.com/docs/en/hooks.md), so an existing `Bash(cargo test *)` allow rule would stop matching.

### Permissions

Allowing `Bash(ramq run *)` without limits would let an agent run anything through ramq, and a deny rule such as `Bash(rm *)` should not be assumed to see inside it. For that reason `ramq run` accepts only programs on its configured list and exits 64 for the rest.

### Instructions for the agent

Add to `~/.claude/CLAUDE.md`:

```text
This machine shares RAM between several agents.
Run builds, test suites, type checks and bundlers as:
  ramq run --mem <peak> --timeout <limit> --action <name> -- <command>
- Run ramq history first. Reuse an existing action name and claim about 20% above its MAX MEM.
- No history yet: overestimate, then correct from the peak ramq prints.
- --timeout has no upper limit, so choose it with care. A hung command blocks the other agents
  until it expires. Use about twice the longest past run.
- Use run_in_background: true if the command may take over 2 minutes. Do not poll; you will be
  told when it exits.
- Put cd and shell operators outside: cd api && ramq run --mem 4G --timeout 20m -- cargo test
- Use ramq claim only when one command cannot cover the work, and release it as soon as you finish.
- Exit 75: never ran, memory was busy. Do other work and retry.
- Exit 124: ran out of time. Check for a hang before raising --timeout.
- Exit 76: hit the memory cap. Retry with a higher --mem or fewer parallel jobs. Exit 77: the whole machine ran out; retry later. The last ramq: line gives the cause.
```

## Configuration and WSL setup

Every setting has a default, so the file `~/.config/ramq/config.toml` is optional.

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

The `heavy` list drives both the hook and what `ramq run` accepts.

### WSL checks in `ramq doctor`

- **Memory limit:** WSL 2 gets [half of Windows memory by default](https://learn.microsoft.com/windows/wsl/wsl-config), plus swap worth 25% of it. Report `MemTotal`, and point to `memory=` in `.wslconfig` if it looks low.
- **systemd:** must be process 1, with a working user session. If not, print the `/etc/wsl.conf` lines to add.
- **cgroup v2:** `memory.max`, `memory.peak` and `memory.swap.max` must exist and be writable in a test scope.
- **Sandbox:** if Claude Code’s Bash sandbox is on, confirm that a sandboxed command can reach the socket.
- **Other distros:** they share the same VM memory. ramq counts their use as outside memory.

Without memory cgroups, ramq still queues but cannot cap or measure jobs. `doctor` and the daemon log must say so clearly.

Jobs run in their own scope, so they are expected to leave the cgroup behind `CLAUDE_CODE_TOOL_MEMORY_LIMIT`. Keeping that variable set still protects against commands that bypass ramq.

## Build plan and acceptance tests

The tool is usable after step 3; the later steps make it trustworthy.

1. **Prove the assumptions.** On the target WSL machine, confirm three things by hand: a background command’s exit wakes an idle Claude session, `systemd-run --user --scope -p MemoryMax=` kills an oversized job (confirmed on the target machine on 18 December 2026), and a job’s peak memory can be read before its scope disappears.

   Confirmed on the target machine on 18 December 2026: the cap kills an oversized job, `memory.peak` reads about 214 million bytes for a 200 MB allocation, and a finished background command wakes Claude. Still to confirm: `memory.events` reports `oom` and `oom_kill` after a kill.
2. **Daemon, `run` and `status`.** Queue, socket activation, both timeouts and exit codes. Until step 4, treat each job’s actual use as zero. Running jobs are then counted twice, so new ones wait longer than needed.
3. **Hook.** `ramq hook`, `setup` and the agent instructions.
4. **Scopes.** Actual use per job, the kill setting, peak measurement, leftover cleanup and daemon restart recovery.
5. **History.** Per-repo records, action names and the history command.
6. **Manual claims and `doctor`.**

Keep the admission logic a pure function of ledger, queue and clock. It can then be tested with random event sequences, with no real processes involved.

### Acceptance tests

- [ ] Fifty clients claim at once: together, the granted claims never exceed the memory that was available.
- [ ] Random claim, grant, timeout and disconnect sequences: the ledger always returns to zero.
- [ ] A waiting client gets `kill -9`: it leaves the queue within 1 second.
- [ ] A running client gets `kill -9`: its job stops, and the claim is freed only once the scope is empty.
- [ ] The daemon gets `kill -9` with two jobs running and three waiting: no job is lost and queue order is kept.
- [ ] With the kill setting on, a job claims 1 GB and allocates 3 GB: it is killed at 1.5 GB, exits 76, and other jobs are untouched.
- [ ] With the kill setting off, the same job finishes, and available memory drops by its actual 3 GB, not the 1 GB it claimed.
- [ ] The same action runs in two worktrees of one repo: both runs appear in one history.
- [ ] A child process hits the cap and its parent exits 101: ramq exits 76 and names memory as the cause.
- [ ] A command is stopped with kill -9 from outside: ramq passes 137 through and says it was not a memory kill.
- [ ] A large job waits behind a stream of small ones: it starts after at most two pass it.
- [ ] A program outside ramq takes most of the RAM: new jobs wait, and `status` says why.
- [ ] `ramq run -- make` calls `ramq run -- cargo build` inside: no deadlock and no second charge.
- [ ] Three Claude Code sessions are told to run the full test suite at once: all finish and the VM does not swap heavily.

## Decisions

- **Memory kills:** on by default at 1.5 times the claim, with one config setting to turn them off.
- **Timeouts:** the agent sets both, and ramq puts no ceiling on either.
- **Daemon down:** `ramq run` refuses with exit 69 rather than running the command unqueued.
- **Leftover processes:** stopped when the command ends. Gradle and `sccache` daemons start again on the next build, which makes it slower.
- **Docker:** container memory is not in the job’s scope, so it counts as outside use on top of the claim. Jobs wait longer than needed but are never over-granted.
- **History:** JSON Lines files, not SQLite.

## Sources

- [Claude Code hooks reference](https://code.claude.com/docs/en/hooks.md)
- [Claude Code tools reference](https://code.claude.com/docs/en/tools-reference.md)
- [Claude Code interactive mode: background commands](https://code.claude.com/docs/en/interactive-mode.md)
- [Microsoft: WSL configuration](https://learn.microsoft.com/windows/wsl/wsl-config)
