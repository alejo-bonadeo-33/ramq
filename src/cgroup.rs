//! Reads of a job's cgroup v2 files. ramq only reads here; systemd creates,
//! limits and stops the scopes.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

const ROOT: &str = "/sys/fs/cgroup";

/// The kernel's memory-kill counters for a cgroup, from `memory.events`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kills {
    /// Times the cgroup reached its own limit with nothing left to reclaim.
    pub oom: u64,
    /// Processes of the cgroup killed by any out-of-memory killer.
    pub oom_kill: u64,
}

/// The cgroup of a process as `/proc/<pid>/cgroup` gives it, such as
/// `/user.slice/.../app.slice/ramq-42.scope`. `None` asks about this process.
pub fn of_process(pid: Option<u32>) -> Option<String> {
    let file = match pid {
        Some(pid) => format!("/proc/{pid}/cgroup"),
        None => "/proc/self/cgroup".into(),
    };
    let text = std::fs::read_to_string(file).ok()?;
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(path.to_string())
}

/// True if `path` is the cgroup of the scope `unit` and nothing else: an
/// absolute path without `..` whose last part is the unit's name.
pub fn is_scope_path(path: &str, unit: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && path.file_name().is_some_and(|name| name == unit)
}

/// True if this process runs inside the scope `unit`, at any depth.
pub fn inside(unit: &str) -> bool {
    of_process(None).is_some_and(|path| path.split('/').any(|part| part == unit))
}

/// Where the files of a cgroup are.
pub fn dir(path: &str) -> PathBuf {
    Path::new(ROOT).join(path.trim_start_matches('/'))
}

/// Non-reclaimable memory in use: `anon` plus `shmem` from `memory.stat`.
/// Page cache is left out because `MemAvailable` already counts it as available.
pub fn used(dir: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
    Some(field(&text, "anon")?.saturating_add(field(&text, "shmem")?))
}

pub fn kills(dir: &Path) -> Option<Kills> {
    let text = std::fs::read_to_string(dir.join("memory.events")).ok()?;
    Some(Kills {
        oom: field(&text, "oom")?,
        oom_kill: field(&text, "oom_kill")?,
    })
}

/// True while any process is left in the cgroup. A cgroup that no longer
/// exists is empty.
pub fn populated(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("cgroup.events"))
        .ok()
        .and_then(|text| field(&text, "populated"))
        .is_some_and(|n| n != 0)
}

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == name).then(|| value.trim().parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_matched_by_their_whole_name() {
        let events = "low 0\nhigh 0\nmax 38\noom 1\noom_kill 3\noom_group_kill 0\n";
        assert_eq!(field(events, "oom"), Some(1));
        assert_eq!(field(events, "oom_kill"), Some(3));
        assert_eq!(field(events, "kill"), None);
        let stat = "anon 1282048\nfile 310300672\nkernel 99\nshmem 4096\nanon_thp 0\n";
        assert_eq!(field(stat, "anon"), Some(1282048));
        assert_eq!(field(stat, "shmem"), Some(4096));
    }

    #[test]
    fn only_the_scope_itself_is_accepted() {
        let path = "/user.slice/user-1000.slice/user@1000.service/app.slice/ramq-42.scope";
        assert!(is_scope_path(path, "ramq-42.scope"));
        assert!(!is_scope_path(path, "ramq-4.scope"));
        assert!(!is_scope_path("ramq-42.scope", "ramq-42.scope"));
        assert!(!is_scope_path(
            "/a/../../etc/ramq-42.scope",
            "ramq-42.scope"
        ));
        assert!(!is_scope_path("/a/ramq-42.scope/sub", "ramq-42.scope"));
        assert_eq!(dir(path), Path::new("/sys/fs/cgroup").join(&path[1..]));
    }

    #[test]
    fn this_process_has_a_cgroup() {
        let path = of_process(None).unwrap();
        assert!(path.starts_with('/'));
        assert_eq!(of_process(Some(std::process::id())), Some(path));
        assert!(!inside("ramq-0.scope"));
        assert!(!populated(Path::new("/sys/fs/cgroup/no-such-cgroup")));
    }
}
