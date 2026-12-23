//! Run history: what each action cost in each repo, so agents start from
//! real figures instead of guesses.
//!
//! Each repo has one JSON Lines file in `~/.local/state/ramq/history/`, one
//! line per run, with the last `runs_per_action` runs kept for each action.
//! Only the daemon writes these files, so they need no locking. Anyone may
//! read them: `ramq history` does, without the daemon.

use crate::admission::Millis;
use crate::units::{fmt_duration, fmt_size, fmt_size_up};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// One finished run, as one line of a history file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// When it ended, in seconds since 1970.
    pub at: u64,
    pub action: String,
    /// What it claimed.
    pub mem: u64,
    /// The most it really used. Missing if that could not be measured.
    pub peak: Option<u64>,
    pub took_ms: Millis,
    /// What `ramq run` exited with: the command's own code, or one of
    /// ramq's, such as 76 for a kill at the memory cap or 124 for a timeout.
    pub exit: u8,
    /// The folder it ran in: any worktree of the repo, or a folder inside one.
    pub cwd: String,
}

/// What `ramq history` shows for one action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub action: String,
    pub runs: usize,
    /// Runs that exited 0. Only these count towards the averages: a compile
    /// error after five seconds would drag them down.
    pub ok_runs: usize,
    pub avg_mem: Option<u64>,
    /// Over every run. This, not the average, is what to claim from.
    pub max_mem: Option<u64>,
    pub avg_ms: Option<Millis>,
    /// Over every run.
    pub max_ms: Millis,
    pub last_at: u64,
    pub last_exit: u8,
}

#[derive(Serialize)]
struct Listing {
    repo: String,
    actions: Vec<Stats>,
}

/// What identifies the repo a folder belongs to: its shared git directory,
/// so that all worktrees of a repo build one history. Outside git, the
/// folder itself.
///
/// Found by reading `.git` the way git does, without running git.
pub fn repo_of(cwd: &Path) -> PathBuf {
    let resolve = |path: PathBuf| path.canonicalize().unwrap_or(path);
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return resolve(dot_git);
        }
        // A worktree or submodule: `.git` is a file naming the real directory.
        let Ok(text) = std::fs::read_to_string(&dot_git) else {
            continue;
        };
        let Some(git_dir) = text.lines().find_map(|line| line.strip_prefix("gitdir:")) else {
            continue;
        };
        let git_dir = dir.join(git_dir.trim());
        // A worktree's own directory points to the one all worktrees share.
        return match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(common) => resolve(git_dir.join(common.trim())),
            Err(_) => resolve(git_dir),
        };
    }
    resolve(cwd.to_path_buf())
}

/// The folder to show for a repo: the main working tree, or the folder itself.
fn root_of(repo: &Path) -> &Path {
    match repo.file_name() {
        Some(name) if name == ".git" => repo.parent().unwrap_or(repo),
        _ => repo,
    }
}

pub fn dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".local/state/ramq/history"))
}

/// The file of a repo: a readable name, made unique by a hash of the path.
fn file_in(dir: &Path, repo: &Path) -> PathBuf {
    let name: String = root_of(repo)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(60)
        .collect();
    // FNV-1a: fixed for good, unlike the standard library's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in repo.as_os_str().as_encoded_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    dir.join(format!("{name}-{hash:016x}.jsonl"))
}

/// Every run in the text that can be read. A line cut short by a crash, or
/// damaged in any other way, is skipped.
fn parse(text: &str) -> Vec<Run> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The last `keep` runs of each action, in their original order.
fn last_per_action(runs: Vec<Run>, keep: usize) -> Vec<Run> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut wanted = vec![false; runs.len()];
    for (index, run) in runs.iter().enumerate().rev() {
        let count = seen.entry(run.action.as_str()).or_default();
        *count += 1;
        wanted[index] = *count <= keep;
    }
    let mut wanted = wanted.into_iter();
    runs.into_iter()
        .filter(|_| wanted.next().unwrap_or(false))
        .collect()
}

/// Adds one run to a repo's history. Called by the daemon only.
///
/// Normally this appends one line. When an action has more than `keep` runs,
/// or the file has a damaged line, the file is written anew without them.
pub fn record(dir: &Path, repo: &Path, run: &Run, keep: usize) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let path = file_in(dir, repo);
    let before = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut runs = parse(&before);
    let intact =
        runs.len() == before.lines().count() && (before.is_empty() || before.ends_with('\n'));
    let had = runs.len();
    runs.push(run.clone());
    let runs = last_per_action(runs, keep.max(1));

    let line = |run: &Run| {
        serde_json::to_string(run)
            .map(|json| json + "\n")
            .map_err(io::Error::other)
    };
    if intact && runs.len() == had + 1 {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        return file.write_all(line(run)?.as_bytes());
    }
    let mut text = String::new();
    for run in &runs {
        text.push_str(&line(run)?);
    }
    let staged = path.with_extension("tmp");
    std::fs::write(&staged, text)?;
    std::fs::rename(staged, path)
}

/// The runs recorded for a repo, oldest first.
pub fn load(dir: &Path, repo: &Path) -> Vec<Run> {
    std::fs::read_to_string(file_in(dir, repo))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// One row per action, the most recently run first.
pub fn summarize(runs: Vec<Run>, keep: usize) -> Vec<Stats> {
    let mean = |values: &[u64]| match values.len() {
        0 => None,
        n => Some((values.iter().map(|&v| u128::from(v)).sum::<u128>() / n as u128) as u64),
    };
    // Later lines are later runs. Timestamps are in whole seconds, so the
    // position in the file, not the time, says which action ran last.
    let mut order: Vec<String> = Vec::new();
    let mut by_action: HashMap<String, Vec<Run>> = HashMap::new();
    for run in last_per_action(runs, keep.max(1)) {
        order.retain(|action| *action != run.action);
        order.push(run.action.clone());
        by_action.entry(run.action.clone()).or_default().push(run);
    }
    order
        .into_iter()
        .rev()
        .filter_map(|action| {
            let runs = by_action.remove(&action)?;
            let last = runs.last()?;
            let ok: Vec<&Run> = runs.iter().filter(|run| run.exit == 0).collect();
            let ok_mem: Vec<u64> = ok.iter().filter_map(|run| run.peak).collect();
            let ok_ms: Vec<u64> = ok.iter().map(|run| run.took_ms).collect();
            Some(Stats {
                runs: runs.len(),
                ok_runs: ok.len(),
                avg_mem: mean(&ok_mem),
                max_mem: runs.iter().filter_map(|run| run.peak).max(),
                avg_ms: mean(&ok_ms),
                max_ms: runs.iter().map(|run| run.took_ms).max().unwrap_or(0),
                last_at: last.at,
                last_exit: last.exit,
                action,
            })
        })
        .collect()
}

fn shown(path: &Path, home: Option<&str>) -> String {
    let path = path.to_string_lossy();
    match home
        .filter(|home| !home.is_empty())
        .and_then(|home| path.strip_prefix(home))
    {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => path.into_owned(),
    }
}

/// The text form of `ramq history`.
pub fn render(repo: &Path, stats: &[Stats], home: Option<&str>) -> String {
    let mut out = format!("repo: {}\n\n", shown(root_of(repo), home));
    if stats.is_empty() {
        out.push_str("No runs recorded for this repo yet. The last line of each `ramq run` gives its peak.\n");
        return out;
    }
    let none = || "-".to_string();
    let mut rows = vec![
        [
            "ACTION", "RUNS", "AVG MEM", "MAX MEM", "AVG TIME", "MAX TIME",
        ]
        .map(String::from),
    ];
    for row in stats {
        // Actions default to the whole command line: keep the table readable.
        let flat: String = row
            .action
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let action = match flat.char_indices().nth(48) {
            Some((cut, _)) => format!("{}...", &flat[..cut]),
            None => flat,
        };
        rows.push([
            action,
            row.runs.to_string(),
            row.avg_mem.map_or_else(none, fmt_size),
            // Rounded up: this is the figure to claim from.
            row.max_mem.map_or_else(none, fmt_size_up),
            row.avg_ms.map_or_else(none, fmt_duration),
            fmt_duration(row.max_ms),
        ]);
    }
    let mut widths = [0; 6];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in &rows {
        let _ = write!(out, "{:<1$}", row[0], widths[0]);
        for (cell, width) in row.iter().zip(widths).skip(1) {
            let _ = write!(out, "  {cell:>width$}");
        }
        out.push('\n');
    }
    out
}

/// `ramq history [--json]`: past actions in this repo with their memory and time.
pub fn command(json: bool) -> u8 {
    let Some(dir) = dir() else {
        eprintln!("ramq: HOME is not set, so there is no history to read");
        return crate::exit::UNAVAILABLE;
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("ramq: cannot tell which folder this is: {e}");
            return crate::exit::UNAVAILABLE;
        }
    };
    // A broken config must not hide the history: read with the default.
    let keep = crate::config::load().map_or(50, |config| config.runs_per_action);
    let repo = repo_of(&cwd);
    let stats = summarize(load(&dir, &repo), keep);
    if json {
        let listing = Listing {
            repo: root_of(&repo).to_string_lossy().into_owned(),
            actions: stats,
        };
        println!(
            "{}",
            serde_json::to_string(&listing).expect("history always serializes")
        );
    } else {
        print!(
            "{}",
            render(&repo, &stats, std::env::var("HOME").ok().as_deref())
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(format!("history-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn run(action: &str, at: u64, peak_mib: u64, took_s: u64, exit: u8) -> Run {
        Run {
            at,
            action: action.into(),
            mem: 4 * GIB,
            peak: Some(peak_mib * MIB),
            took_ms: took_s * 1000,
            exit,
            cwd: "/repo".into(),
        }
    }

    #[test]
    fn all_worktrees_of_a_repo_are_one_repo() {
        let root = scratch("worktrees");
        // A main checkout, laid out as git does.
        let main = root.join("api");
        std::fs::create_dir_all(main.join(".git/worktrees/fix")).unwrap();
        std::fs::create_dir_all(main.join("src/deep")).unwrap();
        std::fs::write(main.join(".git/worktrees/fix/commondir"), "../..\n").unwrap();
        // A second worktree of it, somewhere else.
        let other = root.join("api-fix");
        std::fs::create_dir_all(other.join("pkg")).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/fix").display()),
        )
        .unwrap();

        let repo = main.join(".git");
        assert_eq!(repo_of(&main), repo);
        assert_eq!(repo_of(&main.join("src/deep")), repo);
        assert_eq!(
            repo_of(&other),
            repo,
            "a worktree belongs to the repo it was made from"
        );
        assert_eq!(repo_of(&other.join("pkg")), repo);
        assert_eq!(root_of(&repo), main);

        // Outside git, the folder itself.
        let plain = root.join("notes");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(repo_of(&plain), plain);
        assert_eq!(root_of(&plain), plain);

        // Different repos never share a file, even with the same name.
        let dir = root.join("history");
        let twin = root.join("elsewhere/api/.git");
        assert_ne!(file_in(&dir, &repo), file_in(&dir, &twin));
        let name = file_in(&dir, &repo);
        let name = name.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("api-") && name.ends_with(".jsonl"),
            "{name}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn averages_use_runs_that_exited_0_and_maximums_use_every_run() {
        let stats = summarize(
            vec![
                run("test-full", 100, 2000, 600, 0),
                run("test-full", 200, 2200, 660, 0),
                // A compile error after five seconds, and a run killed at its cap.
                run("test-full", 300, 300, 5, 101),
                run("test-full", 400, 2600, 840, 76),
            ],
            50,
        );
        assert_eq!(stats.len(), 1);
        let row = &stats[0];
        assert_eq!((row.runs, row.ok_runs), (4, 2));
        assert_eq!(row.avg_mem, Some(2100 * MIB));
        assert_eq!(row.max_mem, Some(2600 * MIB));
        assert_eq!(row.avg_ms, Some(630_000));
        assert_eq!(row.max_ms, 840_000);
        assert_eq!((row.last_at, row.last_exit), (400, 76));

        // No run exited 0: there is a maximum but no average.
        let failed = summarize(vec![run("lint", 1, 700, 55, 1)], 50);
        assert_eq!(
            (failed[0].avg_mem, failed[0].max_mem, failed[0].avg_ms),
            (None, Some(700 * MIB), None)
        );
        // A run that could not be measured still counts as a run.
        let unmeasured = Run {
            peak: None,
            ..run("build", 1, 0, 10, 0)
        };
        let stats = summarize(vec![unmeasured], 50);
        assert_eq!(
            (stats[0].runs, stats[0].avg_mem, stats[0].max_mem),
            (1, None, None)
        );
    }

    #[test]
    fn the_table_is_the_one_from_the_spec() {
        // (peak in MB, seconds) for each run of the three actions in the spec.
        let full = [(2048, 600); 12]
            .into_iter()
            .chain([(2048, 360), (2662, 840)]);
        let affected = [(294, 114); 30].into_iter().chain([(480, 300)]);
        let lint = [(648, 39); 20].into_iter().chain([(640, 45), (700, 55)]);
        let mut runs = Vec::new();
        runs.extend(
            lint.enumerate()
                .map(|(n, (mb, s))| run("lint", 1000 + n as u64, mb, s, 0)),
        );
        runs.extend(
            affected
                .enumerate()
                .map(|(n, (mb, s))| run("test-affected", 2000 + n as u64, mb, s, 0)),
        );
        runs.extend(
            full.enumerate()
                .map(|(n, (mb, s))| run("test-full", 3000 + n as u64, mb, s, 0)),
        );
        let text = render(
            Path::new("/home/me/code/api/.git"),
            &summarize(runs, 50),
            Some("/home/me"),
        );
        let expected = "\
repo: ~/code/api

ACTION         RUNS  AVG MEM  MAX MEM  AVG TIME  MAX TIME
test-full        14     2.0G     2.6G       10m       14m
test-affected    31     300M     480M        2m        5m
lint             22     650M     700M       40s       55s
";
        assert_eq!(text, expected);
        let empty = render(Path::new("/srv/notes"), &[], Some("/home/me"));
        assert!(
            empty.starts_with("repo: /srv/notes\n\nNo runs recorded"),
            "{empty}"
        );
    }

    #[test]
    fn only_the_last_runs_of_each_action_are_kept() {
        let root = scratch("keep");
        let (dir, repo) = (root.join("history"), root.join("repo"));
        for n in 0..7 {
            record(&dir, &repo, &run("test", n, 100 + n, 10, 0), 3).unwrap();
            record(&dir, &repo, &run("lint", 100 + n, 50, 5, 0), 3).unwrap();
        }
        record(&dir, &repo, &run("build", 500, 900, 30, 0), 3).unwrap();
        let runs = load(&dir, &repo);
        let of = |action: &str| {
            runs.iter()
                .filter(|r| r.action == action)
                .map(|r| r.at)
                .collect::<Vec<_>>()
        };
        assert_eq!(of("test"), [4, 5, 6]);
        assert_eq!(of("lint"), [104, 105, 106]);
        assert_eq!(of("build"), [500]);
        let text = std::fs::read_to_string(file_in(&dir, &repo)).unwrap();
        assert_eq!(text.lines().count(), 7, "one line per run, nothing else");
        // A file written with a larger limit reads as the smaller one says.
        assert_eq!(
            summarize(runs, 2)
                .iter()
                .map(|s| s.runs)
                .collect::<Vec<_>>(),
            [1, 2, 2]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_line_cut_short_by_a_crash_is_skipped() {
        let root = scratch("crash");
        let (dir, repo) = (root.join("history"), root.join("repo"));
        record(&dir, &repo, &run("test", 1, 100, 10, 0), 50).unwrap();
        record(&dir, &repo, &run("test", 2, 110, 10, 0), 50).unwrap();
        let path = file_in(&dir, &repo);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"at\":3,\"action\":\"test\",\"mem\":42");
        std::fs::write(&path, &text).unwrap();

        assert_eq!(
            load(&dir, &repo).iter().map(|r| r.at).collect::<Vec<_>>(),
            [1, 2]
        );
        // The next run is not glued onto the broken line, and the line is gone.
        record(&dir, &repo, &run("test", 4, 120, 10, 0), 50).unwrap();
        assert_eq!(
            load(&dir, &repo).iter().map(|r| r.at).collect::<Vec<_>>(),
            [1, 2, 4]
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(text.ends_with('\n'));
        std::fs::remove_dir_all(root).unwrap();
    }
}
