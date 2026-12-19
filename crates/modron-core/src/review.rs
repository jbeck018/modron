//! Independent reviewer pass (H4a), pure half: the reviewer prompt, the
//! model-facing review request, a tolerant verdict parser and the feedback
//! text fed back to the main model. No I/O here; the engine owns the
//! provider call and the git diff.

use modron_types::{Finding, ReviewVerdict, Severity};
use std::fmt::Write as _;

/// System prompt for the reviewer call. Kept short on purpose: the reviewer
/// is an independent second opinion, not a style checker.
pub const REVIEWER_SYSTEM: &str = "You are an independent code reviewer. You did not write \
this change. Given the task and the diff, report only real defects the diff introduces: \
correctness bugs, security problems, or a missed requirement of the task. Do not report \
style, naming, speculation, or refactoring ideas. Output format, exactly: the first line is \
`VERDICT: PASS` or `VERDICT: NEEDS_FIX`. Then zero or more finding lines, each \
`P<0-3> <path>:<line> - <text>` (path and line optional; P0 is most severe). No other prose.";

/// The user message for the reviewer call: the task and the diff, nothing else.
pub fn build_review_prompt(task: &str, diff: &str) -> String {
    format!(
        "TASK:\n{task}\n\nDIFF:\n{diff}\n\nReview the diff against the task. \
         Reply in the required format."
    )
}

// ---- Independent (tool-using, fresh-context) review ----------------------

/// System prompt for the independent reviewer: a fresh context that sees only
/// the task, the diff and the spec files, and may read, search and run tests.
pub const INDEPENDENT_REVIEWER_SYSTEM: &str = "You are an independent code reviewer in a fresh \
context. You did not write this change and you have not seen the author's reasoning. You get \
the original task, the full diff, and the text of any spec or contract files they reference. \
Check the diff against the task and those specs: missed requirements, spec edge cases, \
correctness bugs, security problems. You have read-only tools (read, grep, glob) and a \
restricted bash that runs only test, build and read-only commands: use them to confirm a \
suspicion (read the surrounding code, run the tests) before you report it. Do not edit files. \
Do not report style, naming, speculation or refactoring ideas. Be brief: stop as soon as you \
can judge. Output format, exactly: the first line is `VERDICT: PASS` or `VERDICT: NEEDS_FIX`. \
Then zero or more finding lines, each `P<0-3> <path>:<line> - <text>` (path and line \
optional; P0 is most severe). With no findings, the whole reply is `VERDICT: PASS` and the \
words `no findings`. No other prose.";

/// The tools an independent reviewer may use.
pub const INDEPENDENT_REVIEWER_TOOLS: [&str; 4] = ["read", "grep", "glob", "bash"];

/// Bytes of one spec file kept for the reviewer.
pub const SPEC_DOC_MAX_BYTES: usize = 6_000;
/// Bytes of all spec text together.
pub const SPEC_TOTAL_MAX_BYTES: usize = 16_000;
/// Spec files looked up per review.
pub const SPEC_MAX_FILES: usize = 8;

/// One spec or contract text handed to the reviewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecDoc {
    pub path: String,
    pub text: String,
}

/// Doc files the task or the diff names (`SPEC.md`, `docs/MIGRATION.md`).
/// A token counts when it ends in `.md` or `.rst`, has no URL scheme and no
/// parent-directory step. Order of first mention, deduplicated, capped at
/// [`SPEC_MAX_FILES`].
pub fn referenced_spec_paths(task: &str, diff: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for text in [task, diff] {
        for raw in text.split(|c: char| c.is_whitespace() || "\"'`()[]{}<>,;:".contains(c)) {
            let token = raw.trim_end_matches('.');
            let token = token
                .strip_prefix("a/")
                .or_else(|| token.strip_prefix("b/"))
                .or_else(|| token.strip_prefix("./"))
                .unwrap_or(token);
            let lower = token.to_ascii_lowercase();
            if !(lower.ends_with(".md") || lower.ends_with(".rst"))
                || lower.len() <= 3
                || token.contains("://")
                || token.starts_with('/')
                || token.starts_with('~')
                || token.starts_with('-')
                || token.split('/').any(|part| part == "..")
                || token.contains('*')
            {
                continue;
            }
            if !out.iter().any(|seen| seen == token) {
                out.push(token.to_string());
            }
            if out.len() >= SPEC_MAX_FILES {
                return out;
            }
        }
    }
    out
}

/// Paths a unified diff changes, in order, without `/dev/null`.
pub fn changed_paths(diff: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in diff.lines() {
        let path = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("+++ "))
            .filter(|p| *p != "/dev/null" && !p.is_empty());
        if let Some(path) = path {
            let path = path.split('\t').next().unwrap_or(path).to_string();
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// The leading doc comment of a source file (`//!`, `///`, `//`, `#`, a
/// `/** */` block or a triple-quoted docstring), at most `max` bytes. Empty
/// when the file does not open with one.
pub fn top_doc_comment(content: &str, max: usize) -> String {
    let mut out = String::new();
    let mut lines = content.lines().peekable();
    // A shebang and blank lines can precede the comment.
    while let Some(line) = lines.peek() {
        if line.trim().is_empty() || line.starts_with("#!") && !line.starts_with("#![") {
            lines.next();
        } else {
            break;
        }
    }
    let Some(first) = lines.peek().map(|l| l.trim_start()) else {
        return out;
    };
    if first.starts_with("/*") || first.starts_with("\"\"\"") || first.starts_with("'''") {
        let closer = if first.starts_with("/*") {
            "*/"
        } else if first.starts_with("\"\"\"") {
            "\"\"\""
        } else {
            "'''"
        };
        let mut first_line = true;
        for line in lines {
            out.push_str(line);
            out.push('\n');
            let probe = if first_line {
                &line.trim_start()[3.min(line.trim_start().len())..]
            } else {
                line
            };
            first_line = false;
            if probe.contains(closer) {
                break;
            }
            if out.len() > max {
                break;
            }
        }
    } else {
        for line in lines {
            let t = line.trim_start();
            let is_comment = t.starts_with("//")
                || (t.starts_with('#') && !t.starts_with("#[") && !t.starts_with("#!["));
            if !is_comment {
                break;
            }
            out.push_str(line);
            out.push('\n');
            if out.len() > max {
                break;
            }
        }
    }
    cap_bytes(out.trim_end(), max)
}

fn cap_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}\n[... cut]", &text[..cut])
}

/// The spec section of the reviewer prompt: each doc under its path, every
/// doc cut to [`SPEC_DOC_MAX_BYTES`], all together to [`SPEC_TOTAL_MAX_BYTES`].
/// Empty input gives an empty string.
pub fn render_spec_context(docs: &[SpecDoc]) -> String {
    let mut out = String::new();
    for doc in docs {
        if doc.text.trim().is_empty() {
            continue;
        }
        let room = SPEC_TOTAL_MAX_BYTES.saturating_sub(out.len());
        if room < 200 {
            out.push_str("[more spec files left out: size cap]\n");
            break;
        }
        let body = cap_bytes(&doc.text, SPEC_DOC_MAX_BYTES.min(room));
        let _ = write!(out, "--- {} ---\n{}\n\n", doc.path, body);
    }
    out
}

/// The user message for the independent reviewer.
pub fn build_independent_prompt(task: &str, diff: &str, specs: &str) -> String {
    let specs = if specs.trim().is_empty() {
        String::new()
    } else {
        format!("SPEC / CONTRACT TEXT:\n{specs}\n")
    };
    format!(
        "TASK:\n{task}\n\nDIFF:\n{diff}\n\n{specs}Review the diff against the task and the \
         specs. Use your tools to confirm anything you doubt. Reply in the required format."
    )
}

/// Whether the independent reviewer's bash may run `command`. Allowed: test,
/// build and typecheck runs ([`is_verification_command`] kinds) and a short
/// list of read-only commands, joined by `&&`, `;`, `|`. Refused: anything
/// that redirects output into a file, reads a heredoc, substitutes a command,
/// or runs a program outside those two groups. `Err` carries the reason the
/// reviewer is shown.
pub fn reviewer_bash_allowed(command: &str) -> Result<(), String> {
    if command.contains('`') || command.contains("$(") || command.contains("<(") {
        return Err("command substitution is not allowed in review".into());
    }
    // Harmless redirections out of the way, then no redirect may remain.
    let mut cleaned = command.to_string();
    for harmless in [
        "2>&1",
        "1>&2",
        ">&2",
        "&>/dev/null",
        "2>/dev/null",
        ">/dev/null",
        "> /dev/null",
    ] {
        cleaned = cleaned.replace(harmless, " ");
    }
    if cleaned.contains('>') || cleaned.contains('<') {
        return Err("redirects and heredocs are not allowed in review".into());
    }
    let segments = command_segments(&cleaned);
    if segments.is_empty() {
        return Err("empty command".into());
    }
    for words in &segments {
        let Some(first) = words.first().map(|w| program(w)) else {
            continue;
        };
        if segment_runs_tests(words) || segment_runs_build(words) {
            continue;
        }
        let ok = match first {
            "cd" | "ls" | "cat" | "head" | "tail" | "wc" | "grep" | "rg" | "echo" | "pwd"
            | "which" | "diff" | "sort" | "uniq" | "true" | "stat" | "file" | "tree" | "test"
            | "[" | "printf" | "basename" | "dirname" | "realpath" | "date" => true,
            "find" => !words.iter().any(|w| {
                matches!(
                    *w,
                    "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-delete"
                        | "-fprint"
                        | "-fls"
                        | "-fprintf"
                )
            }),
            "sed" => !words
                .iter()
                .any(|w| w.starts_with("-i") || *w == "--in-place"),
            "git" => words
                .iter()
                .skip(1)
                .find(|w| !w.starts_with('-'))
                .is_some_and(|sub| {
                    matches!(
                        *sub,
                        "diff"
                            | "status"
                            | "log"
                            | "show"
                            | "ls-files"
                            | "rev-parse"
                            | "blame"
                            | "grep"
                            | "cat-file"
                            | "shortlog"
                    )
                }),
            _ => false,
        };
        if !ok {
            return Err(format!(
                "`{first}` is not allowed in review: only test, build and read-only commands run"
            ));
        }
    }
    Ok(())
}

/// Parse an independent reviewer's reply: [`parse_review`], plus "no findings"
/// without a verdict line reads as a pass.
pub fn parse_independent_review(output: &str) -> (ReviewVerdict, Vec<Finding>) {
    let (verdict, findings) = parse_review(output);
    if verdict == ReviewVerdict::Skipped && output.to_ascii_lowercase().contains("no findings") {
        return (ReviewVerdict::Pass, Vec::new());
    }
    (verdict, findings)
}

/// Parse the reviewer's output. Tolerant by design: the verdict is matched
/// case-insensitively, markdown bullets, numbering, bold markers and
/// backticks are ignored, and lines that are neither a verdict nor a
/// finding are skipped.
///
/// - No verdict line at all -> `Skipped` with no findings.
/// - `PASS` -> `Pass`; findings (if any) are kept as notes.
/// - `NEEDS_FIX` -> `NeedsFix`, even with zero parsable findings.
pub fn parse_review(output: &str) -> (ReviewVerdict, Vec<Finding>) {
    let mut verdict = None;
    let mut findings = Vec::new();
    for raw in output.lines() {
        let line = normalize(raw);
        if verdict.is_none() {
            if let Some(found) = parse_verdict(&line) {
                verdict = Some(found);
                continue;
            }
        }
        if let Some(finding) = parse_finding(&line) {
            findings.push(finding);
        }
    }
    match verdict {
        Some(verdict) => (verdict, findings),
        None => (ReviewVerdict::Skipped, Vec::new()),
    }
}

/// The feedback message for a `NeedsFix` round: the findings verbatim, as a
/// user message the main model must act on before finishing again.
pub fn feedback_message(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "An independent review judged the changes as needing fixes but listed no \
                details. Re-check the diff against the task, fix any real defect, then finish."
            .to_string();
    }
    let mut out = String::from(
        "An independent review of your changes found these issues. Fix them, then finish; \
         the review runs again:\n",
    );
    for finding in findings {
        let _ = write!(out, "- {} ", finding.severity.code());
        if let Some(path) = &finding.path {
            out.push_str(path);
            if let Some(line) = finding.line {
                let _ = write!(out, ":{line}");
            }
            out.push_str(" - ");
        }
        out.push_str(&finding.text);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// Strip backticks, list bullets / numbering and surrounding markdown
/// emphasis from one output line.
fn normalize(raw: &str) -> String {
    let stripped: String = raw.chars().filter(|c| *c != '`').collect();
    let mut s = stripped.trim();
    for bullet in ["- ", "* ", "+ ", "\u{2022} "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            s = rest.trim_start();
            break;
        }
    }
    let digits = s.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &s[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            s = rest.trim_start();
        }
    }
    s.trim_matches(|c: char| c == '*' || c.is_whitespace())
        .to_string()
}

/// `VERDICT: PASS` / `VERDICT: NEEDS_FIX` (case-insensitive; bold markers
/// and `NEEDS FIX` / `NEEDS-FIX` spellings tolerated).
fn parse_verdict(line: &str) -> Option<ReviewVerdict> {
    let cleaned: String = line.chars().filter(|c| *c != '*' && *c != '`').collect();
    let (key, value) = cleaned.split_once(':')?;
    if !key.trim().eq_ignore_ascii_case("VERDICT") {
        return None;
    }
    let value = value.trim().to_ascii_uppercase().replace([' ', '-'], "_");
    match value.as_str() {
        "PASS" => Some(ReviewVerdict::Pass),
        "NEEDS_FIX" => Some(ReviewVerdict::NeedsFix),
        _ => None,
    }
}

/// `P<0-3> [<path>:<line>] - <text>`; the location part is optional. Lines
/// with an unknown severity or empty text are not findings.
fn parse_finding(line: &str) -> Option<Finding> {
    let mut chars = line.chars();
    if !chars.next()?.eq_ignore_ascii_case(&'p') {
        return None;
    }
    let severity = match chars.next()?.to_digit(10)? {
        0 => Severity::P0,
        1 => Severity::P1,
        2 => Severity::P2,
        3 => Severity::P3,
        _ => return None,
    };
    let rest = chars.as_str();
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    let (location, text) = if let Some(text) = rest.strip_prefix("- ") {
        ("", text)
    } else if let Some((location, text)) = rest.split_once(" - ") {
        (location.trim(), text)
    } else {
        ("", rest)
    };
    // A location is a single token; anything with spaces is prose.
    let (location, text) = if location.contains(char::is_whitespace) {
        ("", rest)
    } else {
        (location, text)
    };
    let text = text.trim();
    if text.is_empty() || text == "-" {
        return None;
    }
    let (path, line) = parse_location(location);
    Some(Finding {
        severity,
        path,
        line,
        text: text.to_string(),
    })
}

fn parse_location(location: &str) -> (Option<String>, Option<u32>) {
    if location.is_empty() {
        return (None, None);
    }
    if let Some((path, line)) = location.rsplit_once(':') {
        if let Ok(line) = line.trim().parse::<u32>() {
            let path = path.trim();
            let path = (!path.is_empty()).then(|| path.to_string());
            return (path, Some(line));
        }
    }
    (Some(location.to_string()), None)
}

/// Untracked files shown in full: at most this many, in path order.
pub const NEW_FILE_LIMIT: usize = 40;

/// Untracked files larger than this are listed as not shown.
pub const NEW_FILE_MAX_BYTES: u64 = 20 * 1024;

/// An untracked file as the engine found it on disk (H4b). `bytes` is the
/// on-disk size; `content` is `None` when the engine did not read it (not a
/// regular file, outside the working dir, or over the size limit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrackedFile {
    pub path: String,
    pub bytes: u64,
    pub content: Option<Vec<u8>>,
}

/// Sort the untracked paths and split off the ones the reviewer may see:
/// the first [`NEW_FILE_LIMIT`] in path order, plus how many were left out.
pub fn select_untracked(mut paths: Vec<String>) -> (Vec<String>, usize) {
    paths.sort();
    let left_out = paths.len().saturating_sub(NEW_FILE_LIMIT);
    paths.truncate(NEW_FILE_LIMIT);
    (paths, left_out)
}

/// Render untracked files as unified new-file diffs, in the order given.
/// A file is shown only when it is at most [`NEW_FILE_MAX_BYTES`], was read,
/// is valid UTF-8 and has no NUL byte; every other file gets one
/// `new file (not shown): <path> (<bytes> bytes)` line.
pub fn render_new_files(files: &[UntrackedFile], left_out: usize) -> String {
    let mut out = String::new();
    for file in files {
        match shown_text(file) {
            Some(text) => out.push_str(&new_file_diff(&file.path, text)),
            None => {
                let _ = writeln!(
                    out,
                    "new file (not shown): {} ({} bytes)",
                    file.path, file.bytes
                );
            }
        }
    }
    if left_out > 0 {
        let _ = writeln!(out, "[{left_out} more untracked files not shown]");
    }
    out
}

fn shown_text(file: &UntrackedFile) -> Option<&str> {
    if file.bytes > NEW_FILE_MAX_BYTES {
        return None;
    }
    let content = file.content.as_deref()?;
    if content.contains(&0) {
        return None;
    }
    std::str::from_utf8(content).ok()
}

/// One standard unified new-file diff: header, `/dev/null` source and a
/// single `@@ -0,0 +1,N @@` hunk with every line prefixed `+`.
fn new_file_diff(path: &str, text: &str) -> String {
    let mut out = format!(
        "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n"
    );
    if text.is_empty() {
        return out;
    }
    let lines: Vec<&str> = text.lines().collect();
    let _ = writeln!(out, "@@ -0,0 +1,{} @@", lines.len());
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}

/// What the engine saw during one run, for the claim checks (H4b). Gathered
/// from tool calls the engine already dispatches; never persisted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFacts {
    /// Bash command strings that actually executed this run.
    pub commands: Vec<String>,
    /// Whether a `verify` run happened (model-issued or the finish gate's).
    pub verify_ran: bool,
    /// Outcome of the last verify run; `None` when none ran.
    pub verify_passed: Option<bool>,
}

/// Command substrings that count as a test run.
const TEST_COMMAND_MARKERS: [&str; 11] = [
    "cargo test",
    "cargo nextest",
    "pytest",
    "npm test",
    "pnpm test",
    "yarn test",
    "go test",
    "jest",
    "vitest",
    "make test",
    "ctest",
];

/// Command substrings that count as a build or lint run.
const BUILD_COMMAND_MARKERS: [&str; 6] = ["build", "check", "clippy", "tsc", "lint", "compile"];

/// Words that, within the four words before a claim, make it a condition, a
/// plan or a request rather than a statement of fact ("if the tests pass",
/// "I will make sure all tests pass"). Conservative: a claim near one of
/// these is not reported.
const CLAIM_GUARDS: [&str; 15] = [
    "if", "whether", "when", "once", "until", "unless", "to", "should", "will", "must", "may",
    "might", "would", "could", "need",
];

/// A claim phrase as a sequence of word slots; each slot lists the words it
/// accepts. Matching is on whole words, so there is no substring leakage.
type Phrase = &'static [&'static [&'static str]];

/// Test-success claims: "all tests pass", "3 tests passed", "cargo test
/// passes", "test suite is green".
const TEST_CLAIMS: [Phrase; 5] = [
    &[&["tests", "test"], &["pass", "passes", "passed"]],
    &[
        &["cargo", "go", "npm", "pnpm", "yarn", "make"],
        &["test"],
        &["passes", "passed"],
    ],
    &[&["pytest"], &["passes", "passed"]],
    &[&["test"], &["suite"], &["green"]],
    &[&["test"], &["suite"], &["is"], &["green"]],
];

/// Clean build or lint claims: "builds cleanly", "compiles", "clippy clean",
/// "no lint errors", "typechecks".
const BUILD_CLAIMS: [Phrase; 6] = [
    &[&["build", "builds"], &["cleanly"]],
    &[&["compiles"]],
    &[&["clippy"], &["clean"]],
    &[&["no"], &["lint"], &["errors", "warnings", "issues"]],
    &[&["typechecks"]],
    &[&["type"], &["checks"], &["cleanly"]],
];

/// Lowercase word tokens: maximal runs of ASCII alphanumerics.
fn tokenize(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether `phrases` matches somewhere in `tokens` outside a guard context.
fn claims(tokens: &[String], phrases: &[Phrase]) -> bool {
    phrases.iter().any(|phrase| {
        (0..tokens.len()).any(|start| {
            let fits = start + phrase.len() <= tokens.len()
                && phrase
                    .iter()
                    .enumerate()
                    .all(|(i, slot)| slot.contains(&tokens[start + i].as_str()));
            let guarded = tokens[start.saturating_sub(4)..start]
                .iter()
                .any(|word| CLAIM_GUARDS.contains(&word.as_str()));
            fits && !guarded
        })
    })
}

/// The shell segments of a command line, each as its words with leading
/// environment assignments and wrappers (`time`, `sudo`, `env`) removed.
/// Segments split on `&&`, `||`, `;`, `|` and newlines; quoting is not
/// parsed, which is fine for the leading words this module inspects.
fn command_segments(command: &str) -> Vec<Vec<&str>> {
    command
        .split(['\n', ';', '|', '&'])
        .map(|segment| {
            let mut words = segment.split_whitespace().peekable();
            while let Some(word) = words.peek() {
                let is_assignment = word.contains('=')
                    && !word.starts_with('-')
                    && word.split('=').next().is_some_and(|k| {
                        !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    });
                if is_assignment || matches!(*word, "time" | "sudo" | "env" | "exec") {
                    words.next();
                } else {
                    break;
                }
            }
            words.collect::<Vec<_>>()
        })
        .filter(|words| !words.is_empty())
        .collect()
}

/// The program name of a word: `./node_modules/.bin/jest` -> `jest`.
fn program(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether one segment runs a test suite.
fn segment_runs_tests(words: &[&str]) -> bool {
    let Some(first) = words.first().map(|w| program(w)) else {
        return false;
    };
    let rest = &words[1..];
    let has = |name: &str| rest.contains(&name);
    let second = rest.first().copied().unwrap_or("");
    match first {
        "npm" | "pnpm" | "yarn" | "bun" => {
            matches!(second, "test" | "t" | "tst")
                || (matches!(second, "run" | "run-script" | "exec")
                    && rest.get(1).is_some_and(|s| s.starts_with("test")))
        }
        "npx" | "bunx" | "pnpx" => {
            matches!(second, "jest" | "vitest" | "mocha" | "ava" | "playwright")
        }
        "cargo" => {
            matches!(second, "test" | "t" | "nextest" | "miri")
                || (second.starts_with('+')
                    && rest
                        .get(1)
                        .is_some_and(|s| matches!(*s, "test" | "nextest")))
        }
        "pytest" | "py.test" | "tox" | "nox" | "jest" | "vitest" | "mocha" | "ctest" | "rspec"
        | "phpunit" => true,
        "python" | "python3" => has("-m") && (has("pytest") || has("unittest") || has("nose2")),
        "go" => second == "test",
        "node" => rest
            .iter()
            .any(|w| *w == "--test" || w.starts_with("--test-")),
        "deno" | "swift" | "dotnet" | "mix" | "zig" | "flutter" | "dart" => second == "test",
        "make" | "gmake" | "just" | "task" => rest
            .iter()
            .any(|w| matches!(*w, "test" | "tests" | "check" | "ci")),
        "mvn" | "mvnw" | "gradle" | "gradlew" => rest
            .iter()
            .any(|w| matches!(*w, "test" | "verify" | "check" | "integration-test")),
        "bundle" => has("rspec") || (has("rake") && has("test")),
        "rake" => second == "test" || second == "spec",
        _ => false,
    }
}

/// Whether one segment runs a build, typecheck or lint (a check short of
/// tests).
fn segment_runs_build(words: &[&str]) -> bool {
    let Some(first) = words.first().map(|w| program(w)) else {
        return false;
    };
    let rest = &words[1..];
    let second = rest.first().copied().unwrap_or("");
    match first {
        "npm" | "pnpm" | "yarn" | "bun" => {
            let script = if matches!(second, "run" | "run-script") {
                rest.get(1).copied().unwrap_or("")
            } else {
                second
            };
            matches!(
                script,
                "build" | "check" | "lint" | "typecheck" | "type-check" | "tsc"
            )
        }
        "cargo" => matches!(second, "build" | "b" | "check" | "c" | "clippy" | "doc"),
        "go" => matches!(second, "build" | "vet"),
        "tsc" | "eslint" | "ruff" | "mypy" | "pyright" | "biome" | "flake8" | "pylint" => true,
        "npx" => matches!(second, "tsc" | "eslint" | "biome"),
        "make" | "gmake" => rest.iter().any(|w| matches!(*w, "build" | "lint" | "all")),
        "node" => rest.iter().any(|w| *w == "--check" || *w == "-c"),
        _ => false,
    }
}

/// Whether a bash command line runs a test suite: npm/pnpm/yarn test, cargo
/// test / nextest, pytest, go test, `node --test`, make test, jest, vitest
/// and kin. Matches whole words of each shell segment, so `ls tests` and
/// `echo "run cargo test"` do not count.
pub fn is_test_command(command: &str) -> bool {
    command_segments(command)
        .iter()
        .any(|words| segment_runs_tests(words))
}

/// Whether a bash command line is a verification-like command: a test run
/// (see [`is_test_command`]) or a build, typecheck or lint. The engine's
/// finish gate treats a passing one after the last file change as the
/// model's own evidence.
pub fn is_verification_command(command: &str) -> bool {
    command_segments(command)
        .iter()
        .any(|words| segment_runs_tests(words) || segment_runs_build(words))
}

/// Whether a verification-like bash command passed, judged from the
/// runner's own summary in `output` when one is recognised, else from the
/// exit status (`is_error`). A compound line such as
/// `cargo test 2>&1 | tail -30; grep -rn foo src` exits with the LAST
/// segment's status, so a clean test run followed by a grep that found
/// nothing used to read as a failed check.
///
/// Conservative: any recognised failure marker (cargo `test result: FAILED`,
/// node `fail N`, go `FAIL`, pytest/jest `N failed`, `error TS1234`, a cargo
/// compile error) means failing, even when the exit status was clean. A
/// recognised pass summary with no failure marker means passing, even when
/// the exit status was not. tsc prints nothing on success, so a tsc segment
/// with no `error TS` counts as passing. Otherwise the exit status decides.
pub fn verification_passed(command: &str, output: &str, is_error: bool) -> bool {
    let mut failed = false;
    let mut passed = false;
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("test result: ") {
            if rest.starts_with("FAILED") {
                failed = true;
            } else if rest.starts_with("ok.") {
                passed = true;
            }
            continue;
        }
        if (line.starts_with("test ") && line.ends_with(" FAILED"))
            || line.starts_with("error: could not compile")
            || line.starts_with("error: test failed")
            || line.starts_with("error[E")
            || line.contains("error TS")
        {
            failed = true;
            continue;
        }
        // node --test (TAP `# fail 0`, spec reporter `ℹ fail 0`).
        if let Some(count) = line
            .strip_prefix("ℹ fail ")
            .or_else(|| line.strip_prefix("# fail "))
        {
            match count.trim().parse::<u64>() {
                Ok(0) => passed = true,
                Ok(_) => failed = true,
                Err(_) => {}
            }
            continue;
        }
        // go test: `ok  \tpkg\t0.1s` and `FAIL\tpkg` / `--- FAIL: TestX`.
        if line.starts_with("ok ") && line.contains('\t') {
            passed = true;
            continue;
        }
        if line.starts_with("--- FAIL")
            || line.starts_with("FAILED ")
            || line
                .strip_prefix("FAIL")
                .is_some_and(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric()))
        {
            failed = true;
            continue;
        }
        // pytest / jest / vitest summary lines: `N passed`, `N failed`.
        let summary_line = line.starts_with('=')
            || line.starts_with("Test")
            || (line.contains(" in ") && line.ends_with('s'));
        if summary_line {
            let tokens: Vec<&str> = line
                .split(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | '|' | '(' | ')' | '=')
                })
                .filter(|t| !t.is_empty())
                .collect();
            for pair in tokens.windows(2) {
                let Ok(n) = pair[0].parse::<u64>() else {
                    continue;
                };
                match pair[1] {
                    "failed" | "error" | "errors" if n > 0 => failed = true,
                    "passed" if n > 0 => passed = true,
                    _ => {}
                }
            }
        }
    }
    if failed {
        return false;
    }
    if passed {
        return true;
    }
    let tsc_check = command_segments(command).iter().any(|words| {
        let first = words.first().map(|w| program(w)).unwrap_or("");
        first == "tsc" || (first == "npx" && words.get(1) == Some(&"tsc"))
    });
    if tsc_check && !output.contains("not found") && !output.contains("ERR!") {
        return true;
    }
    !is_error
}

/// Whether a bash command line may change files. `false` only when every
/// shell segment is a plain reader (`ls`, `cat`, `grep`, read-only `git`
/// ...), a shell no-op (`cd`, `export`), or a test/build/lint run, and no
/// redirect writes anywhere but `/dev/null`. The engine arms the finish
/// gate on this (plus a changed-files section in the output), so a run
/// that only read files and ran tests never owes a verification pass.
pub fn bash_may_mutate(command: &str) -> bool {
    const READERS: &[&str] = &[
        "ls",
        "cat",
        "head",
        "tail",
        "grep",
        "egrep",
        "fgrep",
        "rg",
        "wc",
        "pwd",
        "which",
        "file",
        "stat",
        "du",
        "df",
        "tree",
        "echo",
        "printf",
        "true",
        "false",
        "test",
        "[",
        "date",
        "env",
        "whoami",
        "uname",
        "sort",
        "uniq",
        "cut",
        "diff",
        "less",
        "more",
        "nl",
        "basename",
        "dirname",
        "realpath",
        "readlink",
        "cd",
        "export",
        "set",
        "type",
        "id",
        "hostname",
        "sleep",
        "ps",
        "lsof",
        "nproc",
        "cmp",
        "md5sum",
        "sha256sum",
        "shasum",
    ];
    const GIT_READERS: &[&str] = &[
        "status",
        "log",
        "diff",
        "show",
        "rev-parse",
        "ls-files",
        "blame",
        "grep",
        "branch",
        "remote",
        "describe",
        "shortlog",
    ];
    let stripped = command
        .replace("2>&1", "")
        .replace("2>/dev/null", "")
        .replace("&>/dev/null", "")
        .replace(">/dev/null", "")
        .replace("> /dev/null", "")
        .replace("1>&2", "")
        .replace(">&2", "");
    if stripped.contains('>') || stripped.contains("<<") || stripped.contains("tee ") {
        return true;
    }
    let segments = command_segments(&stripped);
    if segments.is_empty() {
        return false;
    }
    !segments.iter().all(|words| {
        let first = program(words[0]);
        if segment_runs_tests(words) || segment_runs_build(words) {
            return true;
        }
        if first == "git" {
            let sub = words[1..].iter().find(|w| !w.starts_with('-')).copied();
            return sub.is_some_and(|s| GIT_READERS.contains(&s));
        }
        if first == "find" {
            return !words
                .iter()
                .any(|w| matches!(*w, "-delete" | "-exec" | "-execdir"));
        }
        if first == "sed" || first == "awk" {
            return !words
                .iter()
                .any(|w| w.starts_with("-i") || *w == "--in-place");
        }
        READERS.contains(&first)
    })
}

fn ran_command_with(commands: &[String], markers: &[&str]) -> bool {
    commands.iter().any(|command| {
        let lower = command.to_ascii_lowercase();
        markers.iter().any(|marker| lower.contains(marker))
    })
}

/// Cheap, non-LLM checks on the final answer against what the run did (H4b).
/// Every finding is P2, except P1 when verify ran and failed while the answer
/// claims success. Advisory: the engine never extends a run on these.
///
/// - tests claimed, no test command ran and verify did not pass -> P2
/// - clean build or lint claimed, no build/lint command ran and verify did
///   not pass -> P2
/// - verify failed and the answer claims either success -> P1 (one finding)
pub fn claim_findings(final_answer: &str, ran: &RunFacts) -> Vec<Finding> {
    let tokens = tokenize(final_answer);
    let claims_tests = claims(&tokens, &TEST_CLAIMS);
    let claims_build = claims(&tokens, &BUILD_CLAIMS);
    let verify_failed = ran.verify_ran && ran.verify_passed == Some(false);
    let verify_ok = ran.verify_passed == Some(true);
    let finding = |severity, text: &str| Finding {
        severity,
        path: None,
        line: None,
        text: text.to_string(),
    };
    if verify_failed && (claims_tests || claims_build) {
        return vec![finding(
            Severity::P1,
            "claims success, but the verify command failed",
        )];
    }
    let mut out = Vec::new();
    if claims_tests
        && !verify_ok
        && !ran_command_with(&ran.commands, &TEST_COMMAND_MARKERS)
        && !ran.commands.iter().any(|c| is_test_command(c))
    {
        out.push(finding(
            Severity::P2,
            "claims tests pass, but no test command ran in this run",
        ));
    }
    if claims_build && !verify_ok && !ran_command_with(&ran.commands, &BUILD_COMMAND_MARKERS) {
        out.push(finding(
            Severity::P2,
            "claims a clean build or lint, but no such command ran",
        ));
    }
    out
}

/// Fold claim findings into a review result (H4b). Claims are appended to
/// the findings; a `Pass` with any P1 claim becomes `NeedsFix`. Other
/// verdicts are left as they are.
pub fn merge_claims(
    verdict: ReviewVerdict,
    mut findings: Vec<Finding>,
    claims: Vec<Finding>,
) -> (ReviewVerdict, Vec<Finding>) {
    let p1 = claims.iter().any(|f| f.severity == Severity::P1);
    findings.extend(claims);
    let verdict = match verdict {
        ReviewVerdict::Pass if p1 => ReviewVerdict::NeedsFix,
        other => other,
    };
    (verdict, findings)
}

#[cfg(test)]
mod tests {
    #[test]
    fn bash_may_mutate_is_false_for_readers_and_checks() {
        for command in [
            "ls -la",
            "cat a.go | head -20",
            "cd sub && go test ./... 2>&1 | tail -30",
            "go test ./... 2>&1",
            "npm test",
            "cargo clippy --all-targets -- -D warnings",
            "grep -rn foo src; git status",
            "git diff HEAD~1",
            "find . -name '*.go'",
            "FOO=1 pytest -x",
            "cat a 2>/dev/null",
        ] {
            assert!(!bash_may_mutate(command), "should not mutate: {command}");
        }
    }

    #[test]
    fn bash_may_mutate_is_true_for_anything_else() {
        for command in [
            "echo hi > a.txt",
            "cat a >> b",
            "sed -i s/a/b/ f",
            "rm -rf build",
            "python gen.py",
            "git checkout main",
            "go test ./... && touch done",
            "find . -name '*.o' -delete",
            "cat <<EOF\nx\nEOF",
            "ls | tee out.txt",
            "npm install",
            "mkdir out",
        ] {
            assert!(bash_may_mutate(command), "should mutate: {command}");
        }
    }

    use super::*;

    #[test]
    fn pass_with_no_findings() {
        let (verdict, findings) = parse_review("VERDICT: PASS");
        assert_eq!(verdict, ReviewVerdict::Pass);
        assert!(findings.is_empty());
    }

    #[test]
    fn needs_fix_with_located_findings() {
        let out = "VERDICT: NEEDS_FIX\nP1 src/lib.rs:42 - off by one in the loop bound\n\
                   P0 src/auth.rs:7 - token compared with ==";
        let (verdict, findings) = parse_review(out);
        assert_eq!(verdict, ReviewVerdict::NeedsFix);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].severity, Severity::P1);
        assert_eq!(findings[0].path.as_deref(), Some("src/lib.rs"));
        assert_eq!(findings[0].line, Some(42));
        assert_eq!(findings[0].text, "off by one in the loop bound");
        assert_eq!(findings[1].severity, Severity::P0);
    }

    #[test]
    fn verdict_is_case_insensitive() {
        assert_eq!(parse_review("verdict: pass").0, ReviewVerdict::Pass);
        assert_eq!(
            parse_review("Verdict: needs_fix").0,
            ReviewVerdict::NeedsFix
        );
    }

    #[test]
    fn markdown_bullets_bold_and_backticks_are_ignored() {
        let out = "**VERDICT: NEEDS_FIX**\n- `P2` `src/x.rs:3` - unchecked `unwrap`\n\
                   * P3 - nit about naming";
        let (verdict, findings) = parse_review(out);
        assert_eq!(verdict, ReviewVerdict::NeedsFix);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert_eq!(findings[0].severity, Severity::P2);
        assert_eq!(findings[0].path.as_deref(), Some("src/x.rs"));
        assert_eq!(findings[0].line, Some(3));
        assert_eq!(findings[0].text, "unchecked unwrap");
        assert_eq!(findings[1].severity, Severity::P3);
        assert_eq!(findings[1].text, "nit about naming");
    }

    #[test]
    fn missing_verdict_is_skipped_even_with_findings() {
        let (verdict, findings) = parse_review("P1 a.rs:1 - looks broken");
        assert_eq!(verdict, ReviewVerdict::Skipped);
        assert!(findings.is_empty());
    }

    #[test]
    fn empty_output_is_skipped() {
        assert_eq!(parse_review("").0, ReviewVerdict::Skipped);
        assert_eq!(parse_review("   \n\n").0, ReviewVerdict::Skipped);
    }

    #[test]
    fn needs_fix_with_zero_findings_stays_needs_fix() {
        let (verdict, findings) = parse_review("VERDICT: NEEDS_FIX\nSome prose only.");
        assert_eq!(verdict, ReviewVerdict::NeedsFix);
        assert!(findings.is_empty());
    }

    #[test]
    fn pass_keeps_findings_as_notes() {
        let (verdict, findings) = parse_review("VERDICT: PASS\nP3 b.rs:9 - minor note");
        assert_eq!(verdict, ReviewVerdict::Pass);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::P3);
    }

    #[test]
    fn unknown_lines_and_severities_are_skipped() {
        let out = "VERDICT: NEEDS_FIX\nP4 a.rs:1 - too severe a level\nP10 x\n\
                   Here is my review.\nP2 - no location here\nP1 - \n";
        let (_, findings) = parse_review(out);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].severity, Severity::P2);
        assert_eq!(findings[0].path, None);
        assert_eq!(findings[0].line, None);
        assert_eq!(findings[0].text, "no location here");
    }

    #[test]
    fn first_verdict_line_wins() {
        let (verdict, _) = parse_review("VERDICT: PASS\nVERDICT: NEEDS_FIX");
        assert_eq!(verdict, ReviewVerdict::Pass);
    }

    #[test]
    fn unknown_verdict_value_is_not_a_verdict() {
        let (verdict, _) = parse_review("VERDICT: MAYBE");
        assert_eq!(verdict, ReviewVerdict::Skipped);
    }

    #[test]
    fn feedback_lists_each_finding() {
        let findings = vec![
            Finding {
                severity: Severity::P1,
                path: Some("a.rs".into()),
                line: Some(5),
                text: "wrong default".into(),
            },
            Finding {
                severity: Severity::P2,
                path: None,
                line: None,
                text: "missing test".into(),
            },
        ];
        let msg = feedback_message(&findings);
        assert!(msg.contains("- P1 a.rs:5 - wrong default"), "{msg}");
        assert!(msg.contains("- P2 missing test"), "{msg}");
    }

    #[test]
    fn review_prompt_carries_task_and_diff() {
        let prompt = build_review_prompt("add a flag", "+fn x() {}");
        assert!(prompt.contains("add a flag"));
        assert!(prompt.contains("+fn x() {}"));
    }

    fn file(path: &str, content: &[u8]) -> UntrackedFile {
        UntrackedFile {
            path: path.into(),
            bytes: content.len() as u64,
            content: Some(content.to_vec()),
        }
    }

    #[test]
    fn new_file_renders_as_a_unified_new_file_diff() {
        let out = render_new_files(&[file("src/new.rs", b"fn a() {}\nfn b() {}\n")], 0);
        assert_eq!(
            out,
            "diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n\
             +++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn a() {}\n+fn b() {}\n"
        );
    }

    #[test]
    fn new_file_without_trailing_newline_gets_the_marker() {
        let out = render_new_files(&[file("a.txt", b"one\ntwo")], 0);
        assert!(out.contains("@@ -0,0 +1,2 @@\n+one\n+two\n\\ No newline at end of file\n"));
    }

    #[test]
    fn empty_new_file_has_header_and_no_hunk() {
        let out = render_new_files(&[file("empty.txt", b"")], 0);
        assert!(out.ends_with("+++ b/empty.txt\n"), "{out}");
        assert!(!out.contains("@@"));
    }

    #[test]
    fn selection_is_path_ordered_and_capped_at_forty() {
        let paths: Vec<String> = (0..45).rev().map(|i| format!("f{i:02}.rs")).collect();
        let (selected, left_out) = select_untracked(paths);
        assert_eq!(selected.len(), NEW_FILE_LIMIT);
        assert_eq!(left_out, 5);
        assert_eq!(selected[0], "f00.rs");
        assert_eq!(selected[39], "f39.rs");
        let files: Vec<UntrackedFile> = selected.iter().map(|p| file(p, b"x\n")).collect();
        let out = render_new_files(&files, left_out);
        assert!(out.contains("[5 more untracked files not shown]"), "{out}");
        assert!(!out.contains("f40.rs"));
    }

    #[test]
    fn files_over_twenty_kb_are_listed_not_shown() {
        let big = UntrackedFile {
            path: "big.bin".into(),
            bytes: NEW_FILE_MAX_BYTES + 1,
            content: Some(vec![b'a'; NEW_FILE_MAX_BYTES as usize + 1]),
        };
        let exact = UntrackedFile {
            path: "edge.txt".into(),
            bytes: NEW_FILE_MAX_BYTES,
            content: Some(vec![b'a'; NEW_FILE_MAX_BYTES as usize]),
        };
        let out = render_new_files(&[big, exact], 0);
        assert!(
            out.contains("new file (not shown): big.bin (20481 bytes)\n"),
            "{out}"
        );
        assert!(out.contains("+++ b/edge.txt\n"), "exactly 20 KB is shown");
    }

    #[test]
    fn binary_and_non_utf8_files_are_listed_not_shown() {
        let nul = file("a.dat", b"ab\0cd");
        let bad_utf8 = file("b.dat", &[0xff, 0xfe, b'x']);
        let unread = UntrackedFile {
            path: "link".into(),
            bytes: 9,
            content: None,
        };
        let out = render_new_files(&[nul, bad_utf8, unread], 0);
        assert!(
            out.contains("new file (not shown): a.dat (5 bytes)\n"),
            "{out}"
        );
        assert!(
            out.contains("new file (not shown): b.dat (3 bytes)\n"),
            "{out}"
        );
        assert!(
            out.contains("new file (not shown): link (9 bytes)\n"),
            "{out}"
        );
        assert!(!out.contains("diff --git"));
    }

    fn facts(commands: &[&str], verify: Option<bool>) -> RunFacts {
        RunFacts {
            commands: commands.iter().map(|c| c.to_string()).collect(),
            verify_ran: verify.is_some(),
            verify_passed: verify,
        }
    }

    fn texts(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(|f| f.text.as_str()).collect()
    }

    const NO_TEST: &str = "claims tests pass, but no test command ran in this run";
    const NO_BUILD: &str = "claims a clean build or lint, but no such command ran";
    const VERIFY_FAILED: &str = "claims success, but the verify command failed";

    #[test]
    fn tests_claimed_without_a_test_command_is_p2() {
        for answer in [
            "All tests pass.",
            "3 tests passed.",
            "The test suite is green.",
            "cargo test passes now",
        ] {
            let f = claim_findings(answer, &facts(&["cargo build"], None));
            assert_eq!(texts(&f), vec![NO_TEST], "answer: {answer}");
            assert_eq!(f[0].severity, Severity::P2);
            assert_eq!(f[0].path, None);
        }
    }

    #[test]
    fn test_command_family_is_recognised() {
        for command in [
            "node --test test/duration.test.js",
            "cd app && node --test",
            "node --test | grep ok",
            "npm test",
            "npm run test:unit",
            "pnpm test -- --watch=false",
            "yarn test",
            "bun test",
            "cargo test -p modron-core",
            "cargo +nightly test",
            "cargo nextest run",
            "RUST_LOG=debug cargo test",
            "python -m pytest -x",
            "python3 -m unittest discover",
            "pytest tests/",
            "go test ./...",
            "make test",
            "./node_modules/.bin/jest",
            "npx vitest run",
            "mvn test",
            "dotnet test",
            "time cargo test",
        ] {
            assert!(is_test_command(command), "should match: {command}");
            assert!(is_verification_command(command), "should match: {command}");
        }
        for command in [
            "ls tests",
            "cat test/duration.test.js",
            "echo run cargo test",
            "node src/index.js",
            "node --version",
            "npm install",
            "cargo build",
            "grep -rn pytest .",
            "git commit -m 'npm test'",
            "",
        ] {
            assert!(!is_test_command(command), "should not match: {command}");
        }
    }

    #[test]
    fn verification_family_adds_builds_and_lint() {
        for command in [
            "cargo build --release",
            "cargo clippy --all-targets",
            "cargo check",
            "npm run build",
            "npm run check",
            "pnpm lint",
            "tsc --noEmit",
            "go vet ./...",
            "node --check src/a.js",
        ] {
            assert!(is_verification_command(command), "should match: {command}");
            assert!(!is_test_command(command), "not a test run: {command}");
        }
        assert!(!is_verification_command("ls build"));
        assert!(!is_verification_command("npm install"));
    }

    #[test]
    fn node_test_run_silences_the_tests_claim() {
        let f = claim_findings(
            "All tests pass.",
            &facts(&["node --test test/duration.test.js"], None),
        );
        assert!(f.is_empty(), "{f:?}");
    }

    #[test]
    fn test_command_or_passing_verify_silences_the_tests_claim() {
        let ran_tests = claim_findings("All tests pass.", &facts(&["cargo nextest run"], None));
        assert!(ran_tests.is_empty());
        let verified = claim_findings("All tests pass.", &facts(&[], Some(true)));
        assert!(verified.is_empty());
    }

    #[test]
    fn build_claimed_without_a_build_command_is_p2() {
        for answer in [
            "It builds cleanly.",
            "The code compiles.",
            "clippy clean",
            "no lint errors",
            "it typechecks",
        ] {
            let f = claim_findings(answer, &facts(&["ls"], None));
            assert_eq!(texts(&f), vec![NO_BUILD], "answer: {answer}");
            assert_eq!(f[0].severity, Severity::P2);
        }
    }

    #[test]
    fn build_command_silences_the_build_claim() {
        let f = claim_findings(
            "It compiles.",
            &facts(&["cargo clippy --all-targets"], None),
        );
        assert!(f.is_empty());
    }

    #[test]
    fn failed_verify_with_a_success_claim_is_one_p1() {
        let f = claim_findings("All tests pass and it compiles.", &facts(&[], Some(false)));
        assert_eq!(texts(&f), vec![VERIFY_FAILED]);
        assert_eq!(f[0].severity, Severity::P1);
    }

    #[test]
    fn failed_verify_without_a_claim_is_silent() {
        let f = claim_findings("I changed the parser.", &facts(&["ls"], Some(false)));
        assert!(f.is_empty());
    }

    #[test]
    fn conditional_plans_and_requests_are_not_claims() {
        let answers = [
            "Tests should pass after this change.",
            "Please run the tests.",
            "If the tests pass, you can commit.",
            "I will make sure all tests pass before merging.",
            "The tests did not pass.",
            "I could not compile the crate.",
            "Run cargo build to compile.",
        ];
        for answer in answers {
            let f = claim_findings(answer, &facts(&[], Some(false)));
            assert!(
                f.is_empty(),
                "answer should make no claim: {answer} -> {:?}",
                texts(&f)
            );
        }
    }

    #[test]
    fn no_claim_means_no_findings() {
        let f = claim_findings("Updated the README.", &facts(&[], None));
        assert!(f.is_empty());
    }

    #[test]
    fn merge_appends_claims_and_flips_pass_only_on_p1() {
        let p2 = claim_findings("All tests pass.", &facts(&[], None));
        let (verdict, findings) = merge_claims(ReviewVerdict::Pass, Vec::new(), p2);
        assert_eq!(verdict, ReviewVerdict::Pass);
        assert_eq!(findings.len(), 1);
        let p1 = claim_findings("All tests pass.", &facts(&[], Some(false)));
        let (verdict, _) = merge_claims(ReviewVerdict::Pass, Vec::new(), p1.clone());
        assert_eq!(verdict, ReviewVerdict::NeedsFix);
        let (verdict, _) = merge_claims(ReviewVerdict::Skipped, Vec::new(), p1);
        assert_eq!(verdict, ReviewVerdict::Skipped);
    }
    #[test]
    fn verification_passed_reads_the_runner_summary_over_the_exit_code() {
        let cargo_ok = "running 3 tests\ntest a ... ok\n\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
        // The exact eval command: tests pass, the trailing grep exits 1.
        let compound = "cargo test 2>&1 | tail -30; grep -rn \"raw(\" src | grep -v foo";
        assert!(is_verification_command(compound));
        assert!(verification_passed(
            compound,
            &format!("{cargo_ok}exit code: 1"),
            true
        ));
        assert!(verification_passed("cargo test | tail -5", cargo_ok, true));
        assert!(verification_passed(
            "cargo test; echo rc=$?",
            &format!("{cargo_ok}rc=0\n"),
            false
        ));
        // Multi-crate: all ok.
        let two = format!("{cargo_ok}{cargo_ok}");
        assert!(verification_passed("cargo test --workspace", &two, true));
    }

    #[test]
    fn verification_passed_any_recognised_failure_wins() {
        let ok = "test result: ok. 3 passed; 0 failed; 0 ignored\n";
        let bad = "test b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n";
        // Mixed pass + fail outputs, clean exit code.
        assert!(!verification_passed(
            "cargo test --workspace; echo done",
            &format!("{ok}{bad}"),
            false
        ));
        assert!(!verification_passed("cargo test", bad, false));
        assert!(!verification_passed(
            "cargo test",
            "error[E0425]: cannot find value\nerror: could not compile `x`\n",
            false
        ));
        assert!(!verification_passed(
            "cargo test",
            &format!("{ok}error: test failed, to rerun pass `-p x`\n"),
            true
        ));
    }

    #[test]
    fn verification_passed_falls_back_to_the_exit_code() {
        assert!(verification_passed("npm run build", "built in 2s\n", false));
        assert!(!verification_passed("npm run build", "boom\n", true));
        // Truncated output with no summary line: exit code decides.
        assert!(!verification_passed(
            "cargo test | head -3",
            "running 3 tests\ntest a ... ok\n",
            true
        ));
        assert!(verification_passed(
            "cargo test | head -3",
            "running 3 tests\ntest a ... ok\n",
            false
        ));
        assert!(!verification_passed("make build", "", true));
    }

    #[test]
    fn verification_passed_recognises_other_runners() {
        // node --test
        assert!(verification_passed(
            "node --test | tail",
            "# pass 4\n# fail 0\n",
            true
        ));
        assert!(verification_passed(
            "node --test",
            "ℹ pass 4\nℹ fail 0\n",
            true
        ));
        assert!(!verification_passed(
            "node --test",
            "ℹ pass 3\nℹ fail 1\n",
            false
        ));
        assert!(!verification_passed(
            "node --test",
            "# pass 3\n# fail 2\n",
            false
        ));
        // go
        assert!(verification_passed(
            "go test ./...; grep x y",
            "ok  \texample.com/a\t0.01s\nok  \texample.com/b\t0.02s\n",
            true
        ));
        assert!(!verification_passed(
            "go test ./...",
            "ok  \texample.com/a\t0.01s\n--- FAIL: TestB (0.00s)\nFAIL\texample.com/b\t0.02s\n",
            false
        ));
        assert!(!verification_passed("go test ./...", "FAIL\n", false));
        // pytest
        assert!(verification_passed(
            "pytest -q; grep x y",
            "...\n3 passed in 0.02s\n",
            true
        ));
        assert!(verification_passed(
            "pytest",
            "=== 12 passed in 0.5s ===\n",
            true
        ));
        assert!(!verification_passed(
            "pytest",
            "=== 1 failed, 11 passed in 0.5s ===\n",
            false
        ));
        assert!(!verification_passed(
            "pytest",
            "=== 2 passed, 1 error in 0.5s ===\n",
            false
        ));
        assert!(!verification_passed(
            "pytest",
            "FAILED tests/t.py::test_x - assert\n2 passed in 1s\n",
            false
        ));
        // jest / vitest
        assert!(verification_passed(
            "npm test 2>&1 | tail -20; ls nope",
            "Tests:       5 passed, 5 total\n",
            true
        ));
        assert!(!verification_passed(
            "npx jest",
            "Tests:       1 failed, 4 passed, 5 total\n",
            false
        ));
        assert!(!verification_passed(
            "npx vitest run",
            "Test Files  1 failed | 2 passed (3)\n",
            false
        ));
        assert!(verification_passed(
            "npx vitest run",
            "Test Files  3 passed (3)\n      Tests  9 passed (9)\n",
            true
        ));
    }

    #[test]
    fn verification_passed_tsc_is_silent_on_success() {
        assert!(verification_passed(
            "npx tsc --noEmit; grep foo src",
            "exit code: 1",
            true
        ));
        assert!(verification_passed("tsc --noEmit", "", false));
        assert!(!verification_passed(
            "tsc --noEmit",
            "src/a.ts(3,1): error TS2304: Cannot find name 'x'.\n",
            false
        ));
        assert!(!verification_passed(
            "npx tsc",
            "sh: tsc: command not found\n",
            true
        ));
    }
}

#[cfg(test)]
mod independent_tests {
    use super::*;

    #[test]
    fn spec_paths_come_from_the_task_and_the_diff() {
        let task = "Implement section 3 of SPEC.md and keep `docs/MIGRATION.md` true. See https://x.dev/a.md.";
        let diff = "diff --git a/src/a.rs b/src/a.rs\n+// see CONTRACT.md for rules\n";
        assert_eq!(
            referenced_spec_paths(task, diff),
            vec!["SPEC.md", "docs/MIGRATION.md", "CONTRACT.md"]
        );
    }

    #[test]
    fn spec_paths_refuse_escapes_and_dedupe() {
        let got = referenced_spec_paths("../secret.md /etc/x.md ~/y.md README.md README.md", "");
        assert_eq!(got, vec!["README.md"]);
    }

    #[test]
    fn changed_paths_read_the_plus_lines() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@\n+x\n--- /dev/null\n+++ b/new.py\n";
        assert_eq!(changed_paths(diff), vec!["a.rs", "new.py"]);
    }

    #[test]
    fn top_doc_comment_reads_rust_python_and_block_forms() {
        assert_eq!(
            top_doc_comment("//! One.\n//! Two.\nuse x;\n", 100),
            "//! One.\n//! Two."
        );
        assert_eq!(
            top_doc_comment(
                "#!/usr/bin/env python3\n\"\"\"Doc line\nmore\"\"\"\nimport os\n",
                100
            ),
            "\"\"\"Doc line\nmore\"\"\""
        );
        assert_eq!(
            top_doc_comment("/**\n * Spec here\n */\nfunction f() {}\n", 100),
            "/**\n * Spec here\n */"
        );
        assert_eq!(top_doc_comment("fn main() {}\n", 100), "");
        assert_eq!(
            top_doc_comment("#![forbid(unsafe_code)]\n//! no\n", 100),
            ""
        );
    }

    #[test]
    fn spec_context_is_capped_per_doc_and_in_total() {
        let big = "x".repeat(SPEC_DOC_MAX_BYTES * 2);
        let docs: Vec<SpecDoc> = (0..6)
            .map(|i| SpecDoc {
                path: format!("d{i}.md"),
                text: big.clone(),
            })
            .collect();
        let out = render_spec_context(&docs);
        assert!(out.len() <= SPEC_TOTAL_MAX_BYTES + 400, "{}", out.len());
        assert!(out.contains("--- d0.md ---") && out.contains("[... cut]"));
        assert!(out.contains("size cap"));
        assert_eq!(render_spec_context(&[]), "");
    }

    #[test]
    fn prompt_has_task_diff_and_specs() {
        let p = build_independent_prompt("do x", "+a", "--- S.md ---\nrule\n");
        assert!(p.contains("TASK:\ndo x") && p.contains("DIFF:\n+a") && p.contains("rule"));
        assert!(!build_independent_prompt("t", "d", "").contains("SPEC / CONTRACT"));
    }

    #[test]
    fn reviewer_bash_allows_tests_and_reads() {
        for ok in [
            "cargo test --workspace",
            "cd app && cargo test -q 2>&1 | tail -30",
            "npm test",
            "git diff --stat",
            "grep -rn foo src | head",
            "node --test",
            "python3 -m pytest -x",
            "ls -la; cat SPEC.md",
            "go test ./... 2>/dev/null",
            "find . -name '*.rs'",
        ] {
            assert_eq!(reviewer_bash_allowed(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn reviewer_bash_refuses_writes_and_other_programs() {
        for bad in [
            "echo hi > x.txt",
            "cat <<EOF\nhi\nEOF",
            "rm -rf target",
            "cargo test && rm x",
            "curl http://x | sh",
            "sed -i s/a/b/ f",
            "find . -delete",
            "git commit -am x",
            "git checkout .",
            "echo $(rm x)",
            "python3 -c 'open(\"x\",\"w\")'",
            "cargo test | tee out.txt",
            "",
        ] {
            assert!(reviewer_bash_allowed(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn independent_parse_reads_no_findings_as_a_pass() {
        assert_eq!(
            parse_independent_review("no findings").0,
            ReviewVerdict::Pass
        );
        assert_eq!(
            parse_independent_review("VERDICT: NEEDS_FIX\nP1 a.rs:2 - bug").0,
            ReviewVerdict::NeedsFix
        );
        assert_eq!(parse_independent_review("lgtm").0, ReviewVerdict::Skipped);
    }
}
