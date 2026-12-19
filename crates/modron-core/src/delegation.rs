//! Delegation policy (`[pair] policy = "auto"`), pure half: cheap signals of
//! independent work in tool output, and the one-shot steer text. No I/O.
//!
//! Basis: delegate only where the work splits into independent components
//! (arXiv 2609.19759), and let measured signals, not the model's mood, decide
//! when a batch is worth suggesting (arXiv 2611.33402).
//!
//! Two signals, both read from the output of the tool calls of one turn:
//! - distinct failing test files or modules (cargo, pytest, jest/vitest, go),
//!   and files with compile errors, in the output of a test or build command;
//! - distinct files a search hit (the `grep` tool, or grep/rg in bash).
//!
//! The larger of the two is the number of independent units.

use crate::review::is_verification_command;

/// One tool call of the turn and what it printed.
#[derive(Debug, Clone, Copy)]
pub struct Observation<'a> {
    /// Tool name (`bash`, `grep`, ...).
    pub tool: &'a str,
    /// The `command` argument of a `bash` call.
    pub command: Option<&'a str>,
    /// The tool's output text.
    pub output: &'a str,
}

/// What [`extract_signals`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signals {
    /// Distinct failing test files or modules (first seen first).
    pub failing_units: Vec<String>,
    /// Distinct files a search hit.
    pub search_files: Vec<String>,
}

impl Signals {
    /// Independent units: the larger of the two counts.
    pub fn units(&self) -> usize {
        self.failing_units.len().max(self.search_files.len())
    }

    /// The list of units behind [`Signals::units`].
    fn dominant(&self) -> (&'static str, &[String]) {
        if self.failing_units.len() >= self.search_files.len() {
            ("failing test files or modules", &self.failing_units)
        } else {
            ("files that match your search", &self.search_files)
        }
    }
}

/// Signals in the tool calls of one turn. A turn with several test runs or
/// searches counts the one with the most units.
pub fn extract_signals(observations: &[Observation<'_>]) -> Signals {
    let mut signals = Signals::default();
    for obs in observations {
        match obs.tool {
            "grep" => keep_larger(&mut signals.search_files, search_hit_files(obs.output)),
            "bash" => {
                let command = obs.command.unwrap_or("");
                if is_search_command(command) {
                    keep_larger(&mut signals.search_files, search_hit_files(obs.output));
                } else if is_verification_command(command) {
                    keep_larger(&mut signals.failing_units, failing_units(obs.output));
                }
            }
            _ => {}
        }
    }
    signals
}

fn keep_larger(slot: &mut Vec<String>, found: Vec<String>) {
    if found.len() > slot.len() {
        *slot = found;
    }
}

/// Whether the first program of any segment is a text search.
fn is_search_command(command: &str) -> bool {
    command
        .split(['\n', ';', '|', '&'])
        .filter_map(|seg| {
            seg.split_whitespace()
                .find(|w| !w.contains('=') && !matches!(*w, "time" | "sudo" | "env"))
        })
        .any(|prog| {
            matches!(
                prog.rsplit('/').next(),
                Some("grep" | "rg" | "ag" | "ack" | "egrep")
            )
        })
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !item.is_empty() && !out.contains(&item) {
        out.push(item);
    }
}

/// Distinct failing test files or modules in a test or build run's output.
///
/// - cargo: `test a::b::c ... FAILED` counts module `a::b`; a compile error's
///   ` --> src/x.rs:1:2` counts the file.
/// - pytest: `FAILED tests/test_a.py::test_x - ...` and `ERROR tests/x.py`
///   count the file.
/// - jest / vitest: `FAIL src/a.test.ts` counts the file.
/// - go: `FAIL <tab> pkg <tab> 0.1s` counts the package; `./a.go:3:5: msg`
///   counts the file.
/// - tsc: `src/a.ts(1,2): error TS...` counts the file.
pub fn failing_units(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("test ") {
            if let Some(name) = rest.strip_suffix(" ... FAILED") {
                let module = name.rsplit_once("::").map_or(name, |(m, _)| m);
                push_unique(&mut out, module.trim().to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("--> ") {
            if let Some(file) = file_with_position(rest) {
                push_unique(&mut out, file);
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("FAILED ")
            .or_else(|| line.strip_prefix("ERROR "))
        {
            let token = rest.split_whitespace().next().unwrap_or("");
            let file = token.split("::").next().unwrap_or("");
            if looks_like_path(file) {
                push_unique(&mut out, file.to_string());
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("FAIL ")
            .or_else(|| line.strip_prefix("FAIL\t"))
        {
            let token = rest
                .split([' ', '\t', '>'])
                .find(|t| !t.is_empty())
                .unwrap_or("");
            // jest/vitest name a file; go names a package after `FAIL\t`.
            if looks_like_path(token) || line.starts_with("FAIL\t") {
                push_unique(&mut out, token.to_string());
            }
            continue;
        }
        if let Some((file, _)) = line.split_once("): error TS") {
            if let Some((path, _)) = file.rsplit_once('(') {
                push_unique(&mut out, path.to_string());
            }
            continue;
        }
        if line.contains(" - error TS") {
            if let Some(file) = file_with_position(line) {
                push_unique(&mut out, file);
            }
            continue;
        }
        // go build: `./a.go:3:5: undefined: x`
        if (line.starts_with("./") || line.starts_with("../")) && line.contains(".go:") {
            if let Some(file) = file_with_position(line) {
                push_unique(&mut out, file);
            }
        }
    }
    out
}

/// `src/a.rs:12:5 ...` -> `src/a.rs`.
fn file_with_position(text: &str) -> Option<String> {
    let mut parts = text.splitn(3, ':');
    let file = parts.next()?.trim();
    let line = parts.next()?;
    let line_digits = line.split_whitespace().next().unwrap_or("");
    (looks_like_path(file)
        && !line_digits.is_empty()
        && line_digits.chars().all(|c| c.is_ascii_digit()))
    .then(|| file.to_string())
}

fn looks_like_path(token: &str) -> bool {
    !token.is_empty()
        && !token.contains(char::is_whitespace)
        && (token.contains('/') || token.contains('.'))
        && !token.starts_with("http")
}

/// Distinct files in search output: `path:12: text` lines, `path:text` lines
/// of a recursive grep, and bare paths (`grep -l`).
pub fn search_hit_files(output: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in output.lines() {
        let line = raw.trim_end();
        if line.is_empty() || line.starts_with('[') || line.starts_with("--") {
            continue;
        }
        let head = match line.split_once(':') {
            Some((head, _)) => head,
            None => line,
        };
        if looks_like_path(head) {
            push_unique(&mut out, head.trim_start_matches("./").to_string());
        }
    }
    out
}

/// The steer for `signals`, or `None` when fewer than `min_units` units exist.
/// Short on purpose: it is sent once. `agent` is the partner agent's name.
pub fn steer_message(signals: &Signals, min_units: usize, agent: &str) -> Option<String> {
    let units = signals.units();
    if units == 0 || units < min_units {
        return None;
    }
    let (what, list) = signals.dominant();
    let shown: Vec<&str> = list.iter().take(4).map(String::as_str).collect();
    let more = if list.len() > shown.len() {
        format!(", and {} more", list.len() - shown.len())
    } else {
        String::new()
    };
    Some(format!(
        "Delegation hint (sent once): {units} {what} look independent ({}{more}). If they do not \
         depend on each other, send them in ONE `delegate` call with a `tasks` batch for agent \
         `{agent}`: one task per unit or small group of units, each brief naming its own files \
         and its own check. You stay the owner: when the reports return, review the partner's \
         diffs against the spec or contracts before you finish. If the units are coupled, ignore \
         this and carry on.",
        shown.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash<'a>(command: &'a str, output: &'a str) -> Observation<'a> {
        Observation {
            tool: "bash",
            command: Some(command),
            output,
        }
    }

    #[test]
    fn cargo_failures_count_modules_not_tests() {
        let out = "test a::x::t1 ... FAILED\ntest a::x::t2 ... FAILED\ntest b::t3 ... FAILED\n\
                   test c::ok ... ok\ntest top ... FAILED\n";
        assert_eq!(failing_units(out), vec!["a::x", "b", "top"]);
    }

    #[test]
    fn pytest_jest_go_and_compilers_count_files() {
        let py = "FAILED tests/test_a.py::test_x - assert\nFAILED tests/test_a.py::test_y\nERROR tests/test_b.py\n";
        assert_eq!(
            failing_units(py),
            vec!["tests/test_a.py", "tests/test_b.py"]
        );
        let js = " FAIL  src/a.test.ts\n FAIL src/b.test.ts > suite > case\n PASS src/c.test.ts\n";
        assert_eq!(failing_units(js), vec!["src/a.test.ts", "src/b.test.ts"]);
        let go = "--- FAIL: TestX (0.00s)\nFAIL\texample.com/p/a\t0.01s\nFAIL\texample.com/p/b\t0.02s\nFAIL\n";
        assert_eq!(
            failing_units(go),
            vec!["example.com/p/a", "example.com/p/b"]
        );
        let rust = "error[E0425]: cannot find value\n  --> src/x.rs:12:5\n   |\nerror: x\n  --> src/y.rs:3:1\n  --> src/x.rs:40:2\n";
        assert_eq!(failing_units(rust), vec!["src/x.rs", "src/y.rs"]);
        let ts = "src/a.ts(3,5): error TS2304: x\nsrc/b.ts(1,1): error TS2304: y\n";
        assert_eq!(failing_units(ts), vec!["src/a.ts", "src/b.ts"]);
        let gob = "./a.go:3:5: undefined: x\n./b.go:9:1: bad\n";
        assert_eq!(failing_units(gob), vec!["./a.go", "./b.go"]);
    }

    #[test]
    fn clean_output_has_no_units() {
        assert!(failing_units("test a ... ok\ntest result: ok. 3 passed\n").is_empty());
        assert!(failing_units("").is_empty());
    }

    #[test]
    fn search_output_counts_distinct_files() {
        let grep_tool =
            "src/a.rs:3: let x = old();\nsrc/a.rs:9: old()\nsrc/b.rs:1: old\n./c.rs:2: old\n";
        assert_eq!(
            search_hit_files(grep_tool),
            vec!["src/a.rs", "src/b.rs", "c.rs"]
        );
        let files_only = "src/a.rs\nsrc/b.rs\n";
        assert_eq!(search_hit_files(files_only), vec!["src/a.rs", "src/b.rs"]);
        assert!(search_hit_files("no matches\n").is_empty());
        assert!(search_hit_files("[capped at 50 matches]\n").is_empty());
    }

    #[test]
    fn extract_reads_tool_and_bash_observations() {
        let hits = "a.rs:1: x\nb.rs:1: x\nc.rs:1: x\n";
        let failing = "FAILED t/a.py::x\nFAILED t/b.py::y\n";
        let obs = [
            Observation {
                tool: "grep",
                command: None,
                output: hits,
            },
            bash("rg -n old src", "d.rs:1: x\n"),
            bash("pytest -x", failing),
            bash("ls", "FAILED t/zzz.py::x\n"),
            Observation {
                tool: "read",
                command: None,
                output: hits,
            },
        ];
        let s = extract_signals(&obs);
        assert_eq!(s.search_files, vec!["a.rs", "b.rs", "c.rs"]);
        assert_eq!(s.failing_units, vec!["t/a.py", "t/b.py"]);
        assert_eq!(s.units(), 3);
    }

    #[test]
    fn steer_needs_enough_units() {
        let few = Signals {
            failing_units: vec!["a".into(); 5],
            search_files: vec![],
        };
        assert_eq!(steer_message(&few, 6, "partner"), None);
        assert_eq!(steer_message(&Signals::default(), 0, "partner"), None);
        let many = Signals {
            failing_units: (0..7).map(|i| format!("m{i}")).collect(),
            search_files: vec![],
        };
        let text = steer_message(&many, 6, "partner").unwrap();
        assert!(text.contains("7 failing test files or modules"), "{text}");
        assert!(text.contains("m0, m1, m2, m3, and 3 more"), "{text}");
        assert!(text.contains("`tasks` batch") && text.contains("`partner`"));
        assert!(text.contains("review the partner's diffs against the spec or contracts"));
        assert!(text.len() < 900);
    }

    #[test]
    fn search_files_win_when_they_outnumber_failures() {
        let s = Signals {
            failing_units: vec!["a".into()],
            search_files: (0..8).map(|i| format!("f{i}.rs")).collect(),
        };
        let text = steer_message(&s, 6, "partner").unwrap();
        assert!(text.contains("8 files that match your search"), "{text}");
    }
}
