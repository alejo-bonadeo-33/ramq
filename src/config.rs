//! `~/.config/ramq/config.toml`. Every setting has a default, so the file is optional.

use crate::admission::Millis;
use crate::units;
use serde::Deserialize;
use std::ffi::OsStr;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub margin: u64,
    pub max_bypass: u32,
    pub default_wait_ms: Millis,
    /// Whether a job is killed when it reaches `cap_factor` times its claim.
    /// Only the config file sets this, never the command line, so an agent
    /// cannot turn it off to get past a kill.
    pub kill_over_cap: bool,
    pub cap_factor: f64,
    /// Given to each job's command, so the kernel prefers to kill jobs over
    /// Claude Code or the daemon when the whole machine runs out.
    pub oom_score_adj: i32,
    /// How many runs the history keeps for each action in a repo.
    pub runs_per_action: usize,
    /// Drives what `ramq run` accepts (and, from step 3, the hook).
    pub heavy: Vec<String>,
}

const DEFAULT_HEAVY: &[&str] = &[
    "cargo build",
    "cargo test",
    "cargo check",
    "cargo clippy",
    "cargo run",
    "cargo nextest",
    "npm test",
    "npm run build",
    "pnpm test",
    "pnpm build",
    "npx vitest",
    "npx jest",
    "npx tsc",
    "pytest",
    "go build",
    "go test",
    "make",
    "ninja",
    "./gradlew",
    "mvn",
];

impl Default for Config {
    fn default() -> Self {
        Config {
            margin: units::GIB,
            max_bypass: 2,
            default_wait_ms: 20 * 60_000,
            kill_over_cap: true,
            cap_factor: 1.5,
            oom_score_adj: 500,
            runs_per_action: 50,
            heavy: DEFAULT_HEAVY.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct File {
    memory: Memory,
    queue: Queue,
    job: Job,
    history: History,
    commands: Commands,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Memory {
    margin: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Queue {
    max_bypass: Option<u32>,
    default_wait: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Job {
    kill_over_cap: Option<bool>,
    cap_factor: Option<f64>,
    oom_score_adj: Option<i32>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct History {
    runs_per_action: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Commands {
    heavy: Option<Vec<String>>,
}

pub fn path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".config/ramq/config.toml"))
}

/// Reads the config file, or returns the defaults when there is none.
pub fn load() -> Result<Config, String> {
    let Some(path) = path() else {
        return Ok(Config::default());
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map_err(|e| format!("bad config {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(format!("cannot read config {}: {e}", path.display())),
    }
}

pub fn parse(text: &str) -> Result<Config, String> {
    let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut config = Config::default();
    if let Some(margin) = file.memory.margin {
        config.margin = units::parse_size(&margin).map_err(|e| format!("memory.margin: {e}"))?;
    }
    if let Some(max_bypass) = file.queue.max_bypass {
        config.max_bypass = max_bypass;
    }
    if let Some(wait) = file.queue.default_wait {
        config.default_wait_ms =
            units::parse_duration(&wait).map_err(|e| format!("queue.default_wait: {e}"))?;
    }
    if let Some(kill_over_cap) = file.job.kill_over_cap {
        config.kill_over_cap = kill_over_cap;
    }
    if let Some(factor) = file.job.cap_factor {
        if !(factor.is_finite() && (1.0..=100.0).contains(&factor)) {
            return Err(format!("job.cap_factor: {factor} is not between 1 and 100"));
        }
        config.cap_factor = factor;
    }
    if let Some(adj) = file.job.oom_score_adj {
        if !(0..=1000).contains(&adj) {
            return Err(format!(
                "job.oom_score_adj: {adj} is not between 0 and 1000"
            ));
        }
        config.oom_score_adj = adj;
    }
    if let Some(runs) = file.history.runs_per_action {
        if runs == 0 {
            return Err("history.runs_per_action: must be at least 1".into());
        }
        config.runs_per_action = runs as usize;
    }
    if let Some(heavy) = file.commands.heavy {
        if let Some(blank) = heavy
            .iter()
            .find(|entry| entry.split_whitespace().next().is_none())
        {
            return Err(format!("commands.heavy: empty entry `{blank}`"));
        }
        config.heavy = heavy;
    }
    Ok(config)
}

impl Config {
    /// A command is accepted when its first words equal an entry of the list,
    /// word for word: `cargo test --all` matches `cargo test`, while
    /// `cargo +nightly test` and `/usr/bin/make` match nothing.
    pub fn allows<S: AsRef<OsStr>>(&self, command: &[S]) -> bool {
        self.heavy.iter().any(|entry| {
            let mut words = command.iter().map(|w| w.as_ref());
            entry
                .split_whitespace()
                .all(|want| words.next() == Some(OsStr::new(want)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_the_defaults() {
        assert_eq!(parse(""), Ok(Config::default()));
        let c = Config::default();
        assert_eq!(
            (c.margin, c.max_bypass, c.default_wait_ms),
            (units::GIB, 2, 1_200_000)
        );
    }

    #[test]
    fn the_file_from_the_spec_loads() {
        let c = parse(
            r#"
            [memory]
            margin = "2G"
            [queue]
            max_bypass = 3
            default_wait = "5m"
            [job]
            kill_over_cap = true
            cap_factor = 1.5
            oom_score_adj = 500
            [history]
            runs_per_action = 50
            [commands]
            heavy = ["cargo test", "make"]
            "#,
        )
        .unwrap();
        assert_eq!(
            (c.margin, c.max_bypass, c.default_wait_ms),
            (2 * units::GIB, 3, 300_000)
        );
        assert_eq!(c.heavy, ["cargo test", "make"]);
    }

    #[test]
    fn job_settings() {
        let c = Config::default();
        assert_eq!(
            (c.kill_over_cap, c.cap_factor, c.oom_score_adj),
            (true, 1.5, 500)
        );
        let c = parse("[job]\nkill_over_cap = false\ncap_factor = 2\noom_score_adj = 300").unwrap();
        assert_eq!(
            (c.kill_over_cap, c.cap_factor, c.oom_score_adj),
            (false, 2.0, 300)
        );
        assert!(parse("[job]\ncap_factor = 0.5").is_err());
        assert!(parse("[job]\noom_score_adj = -5").is_err());
    }

    #[test]
    fn mistakes_are_errors() {
        assert!(parse("[memory]\nmargn = \"1G\"").is_err());
        assert!(parse("[memory]\nmargin = \"lots\"").is_err());
        assert!(parse("[queue]\ndefault_wait = \"20\"").is_err());
        assert!(parse("[commands]\nheavy = [\" \"]").is_err());
    }

    #[test]
    fn commands_match_by_their_first_words() {
        let c = Config::default();
        assert!(c.allows(&["cargo", "test"]));
        assert!(c.allows(&["cargo", "test", "--all"]));
        assert!(c.allows(&["make", "-j4"]));
        assert!(c.allows(&["./gradlew", "build"]));
        assert!(!c.allows(&["cargo"]));
        assert!(!c.allows(&["cargo", "fmt"]));
        assert!(!c.allows(&["cargo", "+nightly", "test"]));
        assert!(!c.allows(&["/usr/bin/make"]));
        assert!(!c.allows(&["rm", "-rf", "x"]));
        assert!(!c.allows(&["sh", "-c", "cargo test"]));
        assert!(!c.allows::<&str>(&[]));
    }
}
