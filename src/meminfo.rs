//! `MemTotal` and `MemAvailable` from `/proc/meminfo`.

use crate::admission::Reading;
use std::io;
use std::path::Path;

pub const PROC_MEMINFO: &str = "/proc/meminfo";

pub fn read(path: &Path) -> io::Result<Reading> {
    let text = std::fs::read_to_string(path)?;
    parse(&text).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has no MemTotal and MemAvailable", path.display()),
        )
    })
}

fn parse(text: &str) -> Option<Reading> {
    let field = |name: &str| {
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))?;
        let mut words = line.split_whitespace();
        let value: u64 = words.next()?.parse().ok()?;
        match words.next() {
            Some("kB") => value.checked_mul(1024),
            _ => None,
        }
    };
    Some(Reading::new(field("MemTotal")?, field("MemAvailable")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_two_fields() {
        let text = "MemTotal:        7992952 kB\nMemFree:  100 kB\nMemAvailable:    6666340 kB\n";
        let mem = parse(text).unwrap();
        assert_eq!((mem.total, mem.available), (7992952 * 1024, 6666340 * 1024));
        assert!(parse("MemTotal: 1 kB\n").is_none());
        assert!(parse("MemTotal: 1\nMemAvailable: 1\n").is_none());
    }

    #[test]
    fn reads_this_machine() {
        let mem = read(Path::new(PROC_MEMINFO)).unwrap();
        assert!(mem.total > 0 && mem.available <= mem.total);
    }
}
