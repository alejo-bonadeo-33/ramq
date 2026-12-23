//! `ramq hook`: a Claude Code `PreToolUse` hook for the Bash and Monitor tools.
//!
//! It reads the tool call as JSON on stdin. If the command would start a
//! heavy program without `ramq run`, it prints a `deny` decision that tells
//! the agent the right form. For everything else it prints nothing, so the
//! normal permission flow applies. It never returns `allow`, never waits for
//! memory and never contacts the daemon: it needs only the command and the
//! config file.

use crate::config::Config;
use serde_json::{Value, json};
use std::io::Read;

/// Shell words that can stand before a command without being one.
const RESERVED: &[&str] = &[
    "{", "}", "!", "if", "then", "else", "elif", "while", "until", "do",
];

/// A program that runs another program given as its arguments.
struct Wrapper {
    name: &'static str,
    /// Options that take their value as the next word.
    valued: &'static [&'static str],
    /// Arguments of its own before the wrapped command.
    positionals: usize,
    /// Whether `NAME=value` words may come before the command.
    assignments: bool,
}

const fn wrapper(
    name: &'static str,
    valued: &'static [&'static str],
    positionals: usize,
) -> Wrapper {
    Wrapper {
        name,
        valued,
        positionals,
        assignments: false,
    }
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        name: "env",
        valued: &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
        positionals: 0,
        assignments: true,
    },
    wrapper("time", &["-f", "--format", "-o", "--output"], 0),
    wrapper("nice", &["-n", "--adjustment"], 0),
    wrapper("timeout", &["-s", "--signal", "-k", "--kill-after"], 1),
    wrapper("nohup", &[], 0),
    wrapper("stdbuf", &["-i", "-o", "-e"], 0),
    wrapper("ionice", &["-c", "-n"], 0),
    wrapper("setsid", &[], 0),
];

pub fn hook() -> u8 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return 0;
    }
    // A broken config must not switch the guard off: fall back to the defaults.
    let config = crate::config::load().unwrap_or_else(|e| {
        eprintln!("ramq: {e}; the hook uses the default list of heavy commands");
        Config::default()
    });
    if let Some(decision) = decide(&input, &config) {
        println!("{decision}");
    }
    0
}

/// The decision to print for a tool call, if it must be denied.
fn decide(input: &str, config: &Config) -> Option<Value> {
    let call: Value = serde_json::from_str(input).ok()?;
    let command = call.get("tool_input")?.get("command")?.as_str()?;
    let heavy = find_heavy(command, &config.heavy)?;
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": format!(
                "Run heavy commands through ramq: ramq run --mem <peak> --timeout <limit> --action <name> -- {heavy}. \
                 See ramq history for past figures and action names; with none yet, overestimate but stay \
                 under what ramq status says can start now. \
                 Keep cd, pipes and other shell operators outside the ramq command. \
                 Use run_in_background if it may take over 2 minutes."
            ),
        }
    }))
}

struct Word {
    /// The word with its quoting removed.
    text: String,
    /// False if any of it was quoted or escaped. Such a word never matches.
    plain: bool,
    start: usize,
    end: usize,
}

/// One simple command: the words between shell operators.
struct Part {
    words: Vec<Word>,
    end: usize,
}

/// The first heavy command in a shell command line that is not already
/// behind `ramq run`, as written, for the message.
pub fn find_heavy<'a>(command: &'a str, heavy: &[String]) -> Option<&'a str> {
    let entries: Vec<Vec<&str>> = heavy
        .iter()
        .map(|e| e.split_whitespace().collect())
        .collect();
    split(command)
        .iter()
        .find_map(|part| heavy_in(part, command, &entries))
}

fn heavy_in<'a>(part: &Part, source: &'a str, heavy: &[Vec<&str>]) -> Option<&'a str> {
    let raw = |word: &Word| &source[word.start..word.end];
    let mut words = &part.words[..];
    while let [first, rest @ ..] = words
        && first.plain
        && RESERVED.contains(&first.text.as_str())
    {
        words = rest;
    }
    loop {
        while let [first, rest @ ..] = words
            && is_assignment(raw(first))
        {
            words = rest;
        }
        let [first, rest @ ..] = words else {
            return None;
        };
        let name = first.text.rsplit('/').next().unwrap_or("");
        let Some(wrapper) = WRAPPERS.iter().find(|w| first.plain && w.name == name) else {
            break;
        };
        words = rest;
        let mut positionals = wrapper.positionals;
        loop {
            match words {
                [option, rest @ ..] if option.text.len() > 1 && option.text.starts_with('-') => {
                    words = rest;
                    if wrapper.valued.contains(&option.text.as_str())
                        && let [_, rest @ ..] = words
                    {
                        words = rest;
                    }
                }
                [word, rest @ ..] if wrapper.assignments && is_assignment(raw(word)) => {
                    words = rest
                }
                [_, rest @ ..] if positionals > 0 => {
                    positionals -= 1;
                    words = rest;
                }
                _ => break,
            }
        }
    }
    let matches = |entry: &Vec<&str>| {
        !entry.is_empty()
            && entry.len() <= words.len()
            && entry
                .iter()
                .zip(words)
                .all(|(want, got)| got.plain && got.text == *want)
    };
    heavy
        .iter()
        .any(matches)
        .then(|| source[words[0].start..part.end].trim())
}

/// `NAME=value` or `NAME+=value`, with the name unquoted.
fn is_assignment(raw: &str) -> bool {
    let Some((name, _)) = raw.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Splits a shell command line into simple commands at `&&`, `||`, `;`, `&`,
/// pipes, newlines, parentheses and command substitutions. Quoted text,
/// comments and heredoc bodies are never split and never start a command.
fn split(source: &str) -> Vec<Part> {
    struct Lexer {
        parts: Vec<Part>,
        words: Vec<Word>,
        word: Option<Word>,
    }
    impl Lexer {
        fn word(&mut self, at: usize) -> &mut Word {
            self.word.get_or_insert(Word {
                text: String::new(),
                plain: true,
                start: at,
                end: at,
            })
        }
        fn end_word(&mut self, at: usize) {
            if let Some(mut word) = self.word.take() {
                word.end = at;
                self.words.push(word);
            }
        }
        fn end_part(&mut self, at: usize) {
            self.end_word(at);
            let words = std::mem::take(&mut self.words);
            if !words.is_empty() {
                self.parts.push(Part { words, end: at });
            }
        }
    }

    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let pos = |i: usize| chars.get(i).map_or(source.len(), |&(p, _)| p);
    let mut lexer = Lexer {
        parts: Vec::new(),
        words: Vec::new(),
        word: None,
    };
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut i = 0;
    while let Some(c) = at(i) {
        let here = pos(i);
        match c {
            '\\' => {
                if at(i + 1) == Some('\n') {
                    i += 2; // line continuation
                    continue;
                }
                let word = lexer.word(here);
                word.plain = false;
                if let Some(next) = at(i + 1) {
                    word.text.push(next);
                }
                i += 2;
            }
            '\'' => {
                let word = lexer.word(here);
                word.plain = false;
                i += 1;
                while let Some(c) = at(i).filter(|&c| c != '\'') {
                    word.text.push(c);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                let word = lexer.word(here);
                word.plain = false;
                i += 1;
                while let Some(c) = at(i).filter(|&c| c != '"') {
                    if c == '\\' && at(i + 1).is_some() {
                        i += 1;
                    }
                    word.text.extend(at(i));
                    i += 1;
                }
                i += 1;
            }
            ' ' | '\t' | '\r' => {
                lexer.end_word(here);
                i += 1;
            }
            '\n' => {
                lexer.end_part(here);
                i += 1;
                // The bodies of heredocs opened on this line follow it.
                for (delimiter, strip_tabs) in heredocs.drain(..) {
                    while i < chars.len() {
                        let start = pos(i);
                        while at(i).is_some_and(|c| c != '\n') {
                            i += 1;
                        }
                        let line = &source[start..pos(i)];
                        i += 1;
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line
                        };
                        if line == delimiter {
                            break;
                        }
                    }
                }
            }
            '#' if lexer.word.is_none() => {
                while at(i).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            ';' | '|' | '(' | ')' | '`' => {
                lexer.end_part(here);
                i += 1;
            }
            '&' => {
                // `2>&1`, `>&2` and `&>file` are redirections, not operators.
                let redirect =
                    (i > 0 && matches!(at(i - 1), Some('>' | '<'))) || at(i + 1) == Some('>');
                if redirect {
                    lexer.word(here).text.push('&');
                } else {
                    lexer.end_part(here);
                }
                i += 1;
            }
            '$' if at(i + 1) == Some('(') => {
                lexer.end_part(here);
                i += 2;
            }
            '<' if at(i + 1) == Some('<') && at(i + 2) == Some('<') => {
                // A here-string: its word follows on the same line.
                lexer.end_word(here);
                i += 3;
            }
            '<' if at(i + 1) == Some('<') => {
                lexer.end_word(here);
                i += 2;
                let strip_tabs = at(i) == Some('-');
                if strip_tabs {
                    i += 1;
                }
                while matches!(at(i), Some(' ' | '\t')) {
                    i += 1;
                }
                let mut delimiter = String::new();
                while let Some(c) = at(i).filter(|c| !c.is_whitespace() && !";&|()<>".contains(*c))
                {
                    if !matches!(c, '\'' | '"' | '\\') {
                        delimiter.push(c);
                    }
                    i += 1;
                }
                if !delimiter.is_empty() {
                    heredocs.push((delimiter, strip_tabs));
                }
            }
            _ => {
                lexer.word(here).text.push(c);
                i += 1;
            }
        }
    }
    lexer.end_part(source.len());
    lexer.parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heavy(command: &str) -> Option<&str> {
        find_heavy(command, &Config::default().heavy)
    }

    #[test]
    fn bare_heavy_commands_are_caught() {
        for (command, found) in [
            ("cargo test", "cargo test"),
            ("cargo  test --all", "cargo  test --all"),
            ("make", "make"),
            ("npm run build", "npm run build"),
            ("./gradlew build", "./gradlew build"),
            // Split on &&, ||, ;, pipes and newlines.
            ("cd api && cargo test", "cargo test"),
            (
                "cargo fmt && cargo clippy -- -D warnings",
                "cargo clippy -- -D warnings",
            ),
            ("test -d x || make", "make"),
            ("cargo build; echo done", "cargo build"),
            ("echo start | pytest -x", "pytest -x"),
            ("echo one\ncargo test\necho two", "cargo test"),
            ("cargo test 2>&1 | tail -20", "cargo test 2>&1"),
            ("cargo build &\nwait", "cargo build"),
            // Leading assignments and wrappers are skipped.
            ("RUST_BACKTRACE=1 cargo test", "cargo test"),
            ("A=1 B=\"two words\" cargo test", "cargo test"),
            ("env FOO=1 cargo test", "cargo test"),
            ("/usr/bin/env -u HOME cargo test", "cargo test"),
            ("time cargo build", "cargo build"),
            ("nice -n 10 make -j4", "make -j4"),
            ("timeout 60 cargo test", "cargo test"),
            ("timeout -k 5 --signal=TERM 10m pytest -x", "pytest -x"),
            ("nohup ./gradlew build &", "./gradlew build"),
            (
                "nice timeout 60 env A=1 stdbuf -oL cargo test",
                "cargo test",
            ),
            // Inside the shell's own grouping and control words.
            ("(cd api && cargo test)", "cargo test"),
            ("{ cargo build; }", "cargo build"),
            ("if true; then cargo test; fi", "cargo test"),
            ("for d in a b; do make -C $d; done", "make -C $d"),
            ("OUT=$(cargo test 2>&1); echo \"$OUT\"", "cargo test 2>&1"),
            ("echo `go build ./...`", "go build ./..."),
            // Text before it that only looks like a separator.
            ("git commit -m 'wip; not done' && cargo test", "cargo test"),
            ("cat <<EOF\nnotes\nEOF\ncargo test", "cargo test"),
        ] {
            assert_eq!(heavy(command), Some(found), "{command}");
        }
    }

    #[test]
    fn everything_else_passes_in_silence() {
        for command in [
            // Already in the right form.
            "ramq run --mem 4G --timeout 20m -- cargo test",
            "cd api && ramq run --mem 4G --timeout 20m --action test-full -- cargo test",
            "FOO=1 ramq run --mem 800M --timeout 5m -- make -j2 2>&1 | tail",
            "ramq status",
            // Not heavy, or heavy words that are not the command.
            "cargo fmt",
            "cargo --version",
            "ls",
            "echo cargo test",
            "grep -rn make .",
            "which make",
            "git log --oneline | head",
            "npm run lint",
            "echo done 2>&1",
            "echo out &> make",
            "cat make",
            "",
            "   ",
            // Matches inside quoted text are ignored.
            "echo \"cargo test\"",
            "echo 'run make first'",
            "git commit -m \"fix; make it work && cargo test\"",
            "git commit -m 'one\nmake\ntwo'",
            "bash -c 'cargo test'",
            "rg \"cargo build\" docs",
            "'cargo' test",
            "cargo\\ test",
            "echo \"$(cargo test)\"",
            // Matches inside heredocs are ignored.
            "cat <<EOF\ncargo test\nmake\nEOF",
            "cat <<'EOF' > notes.md\nmake\ncargo test && cargo build\nEOF\necho written",
            "cat <<-END\n\tmake\n\tEND\nls",
            "python3 - <<\"PY\"\nimport os\nos.system('x'); make = 1\nPY",
            // Comments.
            "ls # cargo test",
            "# make\nls",
            // Word for word, as `ramq run` matches: these are not on the list.
            "cargo +nightly test",
            "/usr/bin/make",
            "cargo",
        ] {
            assert_eq!(heavy(command), None, "{command}");
        }
    }

    #[test]
    fn here_strings_are_not_heredocs() {
        assert_eq!(heavy("cat <<< hello\ncargo test"), Some("cargo test"));
        assert_eq!(heavy("cat <<EOF\nmake\nEOF\nmake"), Some("make"));
    }

    #[test]
    fn the_decision_denies_and_names_the_right_form() {
        let config = Config::default();
        let call = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": "cd api && cargo test -p core", "run_in_background": false },
        });
        let decision = decide(&call.to_string(), &config).unwrap();
        let output = &decision["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PreToolUse");
        assert_eq!(output["permissionDecision"], "deny");
        let reason = output["permissionDecisionReason"].as_str().unwrap();
        assert!(
            reason.starts_with(
                "Run heavy commands through ramq: ramq run --mem <peak> --timeout <limit> --action <name> -- cargo test -p core. "
            ),
            "{reason}"
        );
        assert!(
            reason.ends_with("Use run_in_background if it may take over 2 minutes."),
            "{reason}"
        );

        // The Monitor tool carries its command the same way.
        let monitor = json!({ "tool_name": "Monitor", "tool_input": { "command": "make watch" } });
        assert!(decide(&monitor.to_string(), &config).is_some());
    }

    #[test]
    fn nothing_is_printed_for_anything_else() {
        let config = Config::default();
        for input in [
            json!({ "tool_name": "Bash", "tool_input": { "command": "ramq run --mem 4G --timeout 20m -- cargo test" } }).to_string(),
            json!({ "tool_name": "Bash", "tool_input": { "command": "ls -la" } }).to_string(),
            json!({ "tool_name": "Read", "tool_input": { "file_path": "/tmp/make" } }).to_string(),
            json!({ "tool_name": "Bash", "tool_input": {} }).to_string(),
            json!({ "tool_name": "Bash" }).to_string(),
            "not json".to_string(),
            String::new(),
        ] {
            assert_eq!(decide(&input, &config), None, "{input}");
        }
    }

    #[test]
    fn the_list_comes_from_the_config() {
        let config = crate::config::parse("[commands]\nheavy = [\"bazel build\"]").unwrap();
        assert_eq!(
            find_heavy("bazel build //...", &config.heavy),
            Some("bazel build //...")
        );
        assert_eq!(find_heavy("cargo test", &config.heavy), None);
    }
}
