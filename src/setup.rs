//! `ramq setup`: installs the systemd units for this binary, starts the
//! socket, and prints what to add to Claude Code.

use std::path::{Path, PathBuf};
use std::process::Command;

const SOCKET_UNIT: &str = include_str!("../systemd/ramq.socket");
const SERVICE_UNIT: &str = include_str!("../systemd/ramq.service");

/// What `~/.claude/CLAUDE.md` should tell agents.
pub const INSTRUCTIONS: &str = "\
This machine shares RAM between several agents.
Run builds, test suites, type checks and bundlers as:
  ramq run --mem <peak> --timeout <limit> --action <name> -- <command>
- Run ramq history first. Reuse an existing action name and claim about 20% above its MAX MEM.
- No history yet: overestimate, but stay under what ramq status says can start now, then correct
  from the peak ramq prints.
- --timeout has no upper limit, so choose it with care. A hung command blocks the other agents
  until it expires. Use about twice the longest past run.
- Use run_in_background: true if the command may take over 2 minutes. Do not poll; you will be
  told when it exits.
- Put cd and shell operators outside: cd api && ramq run --mem 4G --timeout 20m -- cargo test
- Exit 64, command not on the list: if it is a build, test, lint or type check, you may add its
  first words to `heavy` in ~/.config/ramq/config.toml and retry. Keep every existing entry, change
  nothing else there, and tell me what you added. Do not run it without ramq.
- Exit 75: never ran, memory was busy. Do other work and retry.
- Exit 124: ran out of time. Check for a hang before raising --timeout.
- Exit 76: hit the memory cap. Retry with a higher --mem or fewer parallel jobs. Exit 77: the whole
  machine ran out; retry later. The last ramq: line gives the cause.
- ramq status shows what is running, what waits and why.
";

pub fn setup() -> u8 {
    let exe = match std::env::current_exe().and_then(|exe| exe.canonicalize()) {
        Ok(exe) => exe,
        Err(e) => return fail(format!("cannot find the ramq binary: {e}")),
    };
    let Some(dir) = unit_dir() else {
        return fail("HOME is not set, so there is nowhere to install the units".into());
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return fail(format!("cannot create {}: {e}", dir.display()));
    }
    for (name, text) in [
        ("ramq.socket", SOCKET_UNIT.to_string()),
        ("ramq.service", service_unit(&exe)),
    ] {
        if let Err(e) = std::fs::write(dir.join(name), text) {
            return fail(format!("cannot write {}: {e}", dir.join(name).display()));
        }
    }
    println!(
        "Installed {0}/ramq.socket and {0}/ramq.service",
        dir.display()
    );
    println!("The daemon is {} daemon", exe.display());

    // Load the units and listen. A daemon from an older binary is replaced;
    // its clients reconnect to the new one.
    for args in [
        &["daemon-reload"][..],
        &["enable", "--now", "ramq.socket"],
        &["try-restart", "ramq.service"],
    ] {
        match Command::new("systemctl").arg("--user").args(args).status() {
            Ok(status) if status.success() => {}
            Ok(_) => {
                return fail(format!(
                    "`systemctl --user {}` failed. ramq needs systemd with a user session; on WSL, /etc/wsl.conf must have `systemd=true` under [boot]",
                    args.join(" ")
                ));
            }
            Err(e) => return fail(format!("cannot run systemctl: {e}")),
        }
    }
    println!(
        "The socket is listening; systemd starts the daemon on the first `ramq run` or `ramq status`."
    );

    let hook = hook_command(&exe);
    if hook != "ramq hook" {
        println!(
            "\nNote: `ramq` on PATH is not this binary, so the hook below uses the full path."
        );
    }
    println!("\nAdd the hook to ~/.claude/settings.json, next to any hooks already there:\n");
    println!("{}", hook_settings(&hook));
    println!("\nAdd to ~/.claude/CLAUDE.md:\n");
    print!("{INSTRUCTIONS}");
    0
}

fn fail(message: String) -> u8 {
    eprintln!("ramq: setup: {message}");
    crate::exit::UNAVAILABLE
}

/// Where systemd looks for a user's own units.
fn unit_dir() -> Option<PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            PathBuf::from(std::env::var_os("HOME").filter(|home| !home.is_empty())?).join(".config")
        }
    };
    Some(config.join("systemd/user"))
}

/// The service unit with this binary as its `ExecStart`.
fn service_unit(exe: &Path) -> String {
    // Quoted for systemd: `%` and `$` would otherwise be expanded.
    let path = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    SERVICE_UNIT
        .lines()
        .filter(|line| !line.starts_with("# `ramq setup`"))
        .map(|line| match line.starts_with("ExecStart=") {
            true => format!("ExecStart=\"{path}\" daemon\n"),
            false => format!("{line}\n"),
        })
        .collect()
}

/// `ramq hook` if that finds this binary, or else its full path.
fn hook_command(exe: &Path) -> String {
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("ramq"))
            .find(|candidate| candidate.is_file())
            .and_then(|found| found.canonicalize().ok())
            .is_some_and(|found| found == exe)
    });
    match on_path {
        true => "ramq hook".into(),
        false => format!("{} hook", exe.display()),
    }
}

/// The settings block from the spec, written out by hand to keep its order.
pub fn hook_settings(command: &str) -> String {
    let command = serde_json::Value::from(command);
    format!(
        r#"{{
  "hooks": {{
    "PreToolUse": [
      {{
        "matcher": "Bash|Monitor",
        "hooks": [{{ "type": "command", "command": {command}, "timeout": 5 }}]
      }}
    ]
  }}
}}"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_runs_this_binary() {
        let unit = service_unit(Path::new("/home/me/.cargo/bin/ramq"));
        assert!(
            unit.contains("\nExecStart=\"/home/me/.cargo/bin/ramq\" daemon\n"),
            "{unit}"
        );
        assert_eq!(unit.matches("ExecStart=").count(), 1);
        // The socket arrives as stdin, and a crashed daemon comes back.
        assert!(unit.contains("\nStandardInput=socket\n"));
        assert!(unit.contains("\nRestart=on-failure\n"));
        assert!(!unit.contains("%h"));
        let odd = service_unit(Path::new("/opt/my tools/100%/ramq"));
        assert!(
            odd.contains("ExecStart=\"/opt/my tools/100%%/ramq\" daemon"),
            "{odd}"
        );
    }

    #[test]
    fn the_socket_is_for_the_user_only() {
        assert!(SOCKET_UNIT.contains("ListenStream=%t/ramq.sock"));
        assert!(SOCKET_UNIT.contains("SocketMode=0600"));
    }

    #[test]
    fn the_hook_settings_are_the_ones_from_the_spec() {
        let settings: serde_json::Value =
            serde_json::from_str(&hook_settings("ramq hook")).unwrap();
        let entry = &settings["hooks"]["PreToolUse"][0];
        assert_eq!(entry["matcher"], "Bash|Monitor");
        assert_eq!(
            entry["hooks"][0],
            serde_json::json!({ "type": "command", "command": "ramq hook", "timeout": 5 })
        );
    }

    #[test]
    fn the_instructions_name_only_what_exists() {
        assert!(
            INSTRUCTIONS
                .contains("ramq run --mem <peak> --timeout <limit> --action <name> -- <command>")
        );
        for code in ["Exit 64", "Exit 75", "Exit 124", "Exit 76", "Exit 77"] {
            assert!(INSTRUCTIONS.contains(code), "{code}");
        }
        assert!(INSTRUCTIONS.contains("Run ramq history first"));
        // Not built yet: step 6.
        assert!(!INSTRUCTIONS.contains("ramq claim"));
    }
}
