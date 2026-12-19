//! Pre-action shell checks (`[tools] preflight = true`): cheap static checks
//! on a model-issued bash command, run before the command does. A command
//! that cannot work is refused with a one-line reason instead of costing a
//! turn on a failed run ("Look Before You Leap", arXiv 2609.11957: syntax and
//! binary checks have no false positives).
//!
//! The checks, in order:
//! 1. syntax: `sh -n -c <command>` (the shell the bash tool uses) rejects it;
//! 2. the first word of a command is not a shell builtin or keyword, a
//!    function defined in the same command, an existing path, or a program on
//!    `PATH`;
//! 3. a `cd` into a directory that does not exist;
//! 4. a redirect (`>`, `>>`) into a directory that does not exist.
//!
//! Zero false positives beat coverage. Anything this module cannot judge
//! passes: command substitutions are skipped as words, a lexing surprise
//! skips the check, and the checks that depend on the file system stand down
//! once an earlier part of the same command could have changed it (`mkdir`,
//! a build tool, an interpreter) or changed `PATH`. A fallback (`a || b`),
//! a probe (`command -v x && x`) and a condition (`if x; then`) are never
//! refused. Pure over its inputs (`PATH` lookup is injectable).

use std::path::{Path, PathBuf};

/// Run every check against the real `PATH` and `cwd`. `Some(reason)` is a
/// one-line refusal.
pub fn preflight(command: &str, cwd: &Path) -> Option<String> {
    preflight_with(command, cwd, &on_path)
}

/// [`preflight`] with an injectable `PATH` lookup (for tests).
pub fn preflight_with(
    command: &str,
    cwd: &Path,
    program_exists: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    if let Some(reason) = syntax_error(command) {
        return Some(reason);
    }
    let tokens = lex(command)?;
    analyze(&tokens, cwd, program_exists)
}

/// Whether `name` is an executable file in a `PATH` directory.
pub fn on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        // No PATH to judge against: never refuse.
        return true;
    };
    std::env::split_paths(&path).any(|dir| {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        is_executable(&dir.join(name))
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// `sh -n -c`: parse only. A non-zero exit with a syntax complaint is the one
/// signal trusted; anything else (no `sh`, odd stderr) passes.
#[cfg(unix)]
fn syntax_error(command: &str) -> Option<String> {
    use std::process::{Command, Stdio};
    let output = Command::new("sh")
        .args(["-n", "-c", command])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if output.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().find(|l| !l.trim().is_empty())?.trim();
    let lower = line.to_ascii_lowercase();
    let is_syntax = ["syntax error", "unexpected", "unterminated", "unmatched"]
        .iter()
        .any(|m| lower.contains(m));
    is_syntax.then(|| format!("shell syntax error: {}", strip_shell_prefix(line)))
}

#[cfg(not(unix))]
fn syntax_error(_command: &str) -> Option<String> {
    None
}

/// `sh: 1: Syntax error: ...` / `bash: -c: line 2: syntax error ...` -> the
/// message after the location.
fn strip_shell_prefix(line: &str) -> String {
    let mut rest = line;
    for _ in 0..3 {
        match rest.split_once(": ") {
            Some((head, tail))
                if head.len() <= 8
                    || head.starts_with("line ")
                    || head.chars().all(|c| c.is_ascii_digit()) =>
            {
                rest = tail;
            }
            _ => break,
        }
    }
    rest.to_string()
}

// ---- lexer ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word {
        text: String,
        /// Any part was quoted (so it is never a keyword).
        quoted: bool,
        /// Contains an expansion, glob, brace list or a leading `~`: its
        /// value is not known statically.
        dynamic: bool,
    },
    /// `;` `;;` `&&` `||` `|` `&` newline `(` `)` and redirects.
    Op(String),
}

fn word(text: String, quoted: bool, dynamic: bool) -> Tok {
    Tok::Word {
        text,
        quoted,
        dynamic,
    }
}

/// Split into words and operators. `None` = something this lexer will not
/// judge (unbalanced quotes or substitutions): the caller skips its checks.
/// Heredoc bodies are skipped, quotes removed, `$(...)` and `` `...` `` kept
/// inside their word.
fn lex(src: &str) -> Option<Vec<Tok>> {
    let chars: Vec<char> = src.chars().collect();
    let mut toks: Vec<Tok> = Vec::new();
    let mut i = 0;
    // Heredoc delimiters waiting for the next newline: (delimiter, strip tabs).
    let mut pending: Vec<(String, bool)> = Vec::new();
    let mut expect_delim = None::<bool>;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\r' => i += 1,
            '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
            '\n' => {
                toks.push(Tok::Op("\n".into()));
                i += 1;
                for (delim, strip) in pending.drain(..) {
                    loop {
                        if i >= chars.len() {
                            break;
                        }
                        let end = chars[i..]
                            .iter()
                            .position(|&ch| ch == '\n')
                            .map_or(chars.len(), |p| i + p);
                        let line: String = chars[i..end].iter().collect();
                        i = (end + 1).min(chars.len());
                        let probe = if strip {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if probe == delim {
                            break;
                        }
                    }
                }
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ';' | '&' | '|' | '(' | ')' | '<' | '>' => {
                let (op, len) = read_op(&chars, i);
                i += len;
                if op == "<<" || op == "<<-" {
                    expect_delim = Some(op == "<<-");
                }
                toks.push(Tok::Op(op));
            }
            d if d.is_ascii_digit() && fd_redirect_len(&chars, i).is_some() => {
                let digits = fd_redirect_len(&chars, i)?;
                let (op, len) = read_op(&chars, i + digits);
                i += digits + len;
                if op == "<<" || op == "<<-" {
                    expect_delim = Some(op == "<<-");
                }
                toks.push(Tok::Op(op));
            }
            _ => {
                let (tok, next) = read_word(&chars, i)?;
                i = next;
                if let (Some(strip), Tok::Word { text, .. }) = (expect_delim.take(), &tok) {
                    pending.push((text.clone(), strip));
                }
                toks.push(tok);
            }
        }
    }
    Some(toks)
}

/// Digits directly followed by `<` or `>`: how many digit chars.
fn fd_redirect_len(chars: &[char], at: usize) -> Option<usize> {
    let mut n = 0;
    while chars.get(at + n).is_some_and(|c| c.is_ascii_digit()) {
        n += 1;
    }
    matches!(chars.get(at + n), Some('<' | '>')).then_some(n)
}

fn read_op(chars: &[char], i: usize) -> (String, usize) {
    let rest: String = chars[i..].iter().take(4).collect();
    for op in [
        "<<<", "<<-", "&>>", ";;&", "&&", "||", ";;", ">>", "<<", "&>", ">&", "<&", ">|", "<>",
    ] {
        if rest.starts_with(op) {
            return (op.to_string(), op.chars().count());
        }
    }
    (chars[i].to_string(), 1)
}

fn read_word(chars: &[char], start: usize) -> Option<(Tok, usize)> {
    let mut text = String::new();
    let (mut quoted, mut dynamic) = (false, false);
    let mut i = start;
    if chars[i] == '~' {
        dynamic = true;
    }
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
            '\\' => {
                quoted = true;
                text.push(*chars.get(i + 1)?);
                i += 2;
            }
            '\'' => {
                quoted = true;
                i += 1;
                loop {
                    let ch = *chars.get(i)?;
                    i += 1;
                    if ch == '\'' {
                        break;
                    }
                    text.push(ch);
                }
            }
            '"' => {
                quoted = true;
                i += 1;
                loop {
                    let ch = *chars.get(i)?;
                    match ch {
                        '"' => {
                            i += 1;
                            break;
                        }
                        '\\' => {
                            text.push(*chars.get(i + 1)?);
                            i += 2;
                        }
                        '$' | '`' => {
                            dynamic = true;
                            let (chunk, next) = read_expansion(chars, i)?;
                            text.push_str(&chunk);
                            i = next;
                        }
                        _ => {
                            text.push(ch);
                            i += 1;
                        }
                    }
                }
            }
            '$' | '`' => {
                dynamic = true;
                let (chunk, next) = read_expansion(chars, i)?;
                text.push_str(&chunk);
                i = next;
            }
            '*' | '?' | '[' | '{' => {
                dynamic = true;
                text.push(c);
                i += 1;
            }
            _ => {
                text.push(c);
                i += 1;
            }
        }
    }
    Some((word(text, quoted, dynamic), i))
}

/// A `$name`, `${...}`, `$(...)`, `$((...))` or backtick expansion starting
/// at `i`; the raw text and the index after it. `None` when unbalanced.
fn read_expansion(chars: &[char], i: usize) -> Option<(String, usize)> {
    if chars[i] == '`' {
        let mut j = i + 1;
        while *chars.get(j)? != '`' {
            if chars[j] == '\\' {
                j += 1;
            }
            j += 1;
        }
        return Some((chars[i..=j].iter().collect(), j + 1));
    }
    match chars.get(i + 1) {
        Some('(') | Some('{') => {
            let (open, close) = if chars[i + 1] == '(' {
                ('(', ')')
            } else {
                ('{', '}')
            };
            let mut depth = 0usize;
            let mut j = i + 1;
            let mut quote: Option<char> = None;
            while j < chars.len() {
                let ch = chars[j];
                match quote {
                    Some(q) => {
                        if ch == '\\' && q == '"' {
                            j += 1;
                        } else if ch == q {
                            quote = None;
                        }
                    }
                    None => {
                        if ch == '\'' || ch == '"' {
                            quote = Some(ch);
                        } else if ch == '\\' {
                            j += 1;
                        } else if ch == open {
                            depth += 1;
                        } else if ch == close {
                            depth -= 1;
                            if depth == 0 {
                                return Some((chars[i..=j].iter().collect(), j + 1));
                            }
                        }
                    }
                }
                j += 1;
            }
            None
        }
        _ => {
            // `$name`, `$1`, `$?`, `$$`: the sigil plus the name chars.
            let mut j = i + 1;
            if let Some(&n) = chars.get(j) {
                if n.is_ascii_alphanumeric() || n == '_' {
                    while chars
                        .get(j)
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
                    {
                        j += 1;
                    }
                } else {
                    j += 1;
                }
            }
            Some((chars[i..j.min(chars.len())].iter().collect(), j))
        }
    }
}

// ---- analysis -------------------------------------------------------------

const BUILTINS: &[&str] = &[
    ".",
    ":",
    "[",
    "[[",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "cd",
    "command",
    "compgen",
    "complete",
    "continue",
    "declare",
    "dirs",
    "disown",
    "echo",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fc",
    "fg",
    "getopts",
    "hash",
    "help",
    "history",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "printf",
    "pushd",
    "pwd",
    "read",
    "readarray",
    "readonly",
    "return",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "times",
    "trap",
    "true",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "wait",
    "((",
    "{",
    "}",
];

/// Keywords after which the next word is a command (a condition or a body).
const OPENERS: &[&str] = &[
    "if", "then", "elif", "else", "while", "until", "do", "!", "time", "{",
];
/// Keywords after which the next word is a condition: probing is allowed.
const CONDITIONS: &[&str] = &["if", "elif", "while", "until", "!"];
const CLOSERS: &[&str] = &["fi", "done", "esac", "}", "]]"];
/// Keywords that start a construct this module does not follow.
const OPAQUE: &[&str] = &["for", "select", "case", "function", "coproc", "in"];

/// Words that wrap another command: the next word is not checked.
const WRAPPERS: &[&str] = &[
    "command", "builtin", "exec", "nohup", "env", "sudo", "xargs", "nice", "timeout", "time",
    "watch", "stdbuf", "ionice", "doas", "setsid", "unbuffer",
];

/// Programs that can create directories or files a later part of the same
/// command refers to. Once one has run (earlier in the command), the file
/// system checks stand down.
const CREATORS: &[&str] = &[
    "mkdir", "mktemp", "install", "git", "tar", "unzip", "gunzip", "cp", "mv", "rsync", "cargo",
    "npm", "npx", "pnpm", "yarn", "bun", "go", "python", "python3", "node", "deno", "make",
    "cmake", "sh", "bash", "zsh", "curl", "wget", "ln", "ruby", "perl", "pip", "pip3", "uv",
    "rustc", "gcc", "cc", "clang", "javac", "mvn", "gradle", "docker", "touch", "tee", "dd", "7z",
    "ditto", "eval", "source", ".", "ssh", "scp",
];

fn is_assignment(text: &str, quoted: bool) -> bool {
    if quoted {
        return false;
    }
    match text.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// Whether the command moves `PATH`, loads an environment, evals, or probes
/// for programs itself: the command-existence check then stands down.
fn changes_environment(tokens: &[Tok]) -> bool {
    let words: Vec<&str> = tokens
        .iter()
        .filter_map(|t| match t {
            Tok::Word { text, .. } => Some(text.as_str()),
            Tok::Op(_) => None,
        })
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        matches!(
            *w,
            "source"
                | ".:"
                | "."
                | "eval"
                | "which"
                | "type"
                | "hash"
                | "alias"
                | "trap"
                | "nvm"
                | "module"
                | "activate"
        ) || w.starts_with("PATH=")
            || w.ends_with("/activate")
            || (*w == "-v" && i > 0 && words[i - 1] == "command")
            || (*w == "-x" && i > 0 && matches!(words[i - 1], "[" | "[[" | "test"))
            || (*w == "export" && words.get(i + 1).is_some_and(|n| n.starts_with("PATH")))
    })
}

fn analyze(tokens: &[Tok], cwd: &Path, program_exists: &dyn Fn(&str) -> bool) -> Option<String> {
    let env_changed = changes_environment(tokens);

    let functions = defined_functions(tokens);
    let mut dir: Option<PathBuf> = Some(cwd.to_path_buf());
    let mut creators_seen = false;
    // The current command is a creator; it counts once its command ends (its
    // own redirects are opened by the shell before it runs).
    let mut creator_pending = false;
    // True where a command word starts.
    let mut expect_cmd = true;
    // True while the command word would run for real (not a condition, a
    // fallback or a subshell).
    let mut plain = true;
    let mut prev_op_or = false;
    let mut first_command = true;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Tok::Op(op) => {
                if matches!(op.as_str(), ";" | "\n" | "&&" | "||" | "&" | "|" | ")") {
                    creators_seen |= std::mem::take(&mut creator_pending);
                }
                match op.as_str() {
                    ";" | "\n" | "&&" | "&" | "|" => {
                        expect_cmd = true;
                        plain = true;
                    }
                    "||" => {
                        expect_cmd = true;
                        plain = false;
                    }
                    "(" => {
                        expect_cmd = true;
                        plain = false;
                        dir = None;
                    }
                    ")" | ";;" | ";;&" => {
                        expect_cmd = false;
                    }
                    ">" | ">>" | "&>" | "&>>" | ">|" => {
                        if let Some(Tok::Word {
                            text,
                            dynamic: false,
                            ..
                        }) = tokens.get(i + 1)
                        {
                            if !creators_seen {
                                if let Some(reason) = redirect_problem(text, dir.as_deref()) {
                                    return Some(reason);
                                }
                            }
                        }
                        i += 1; // the target is not a command
                    }
                    "<" | "<<" | "<<-" | "<<<" | ">&" | "<&" | "<>" => {
                        i += 1;
                    }
                    _ => {}
                }
                prev_op_or = op == "||";
                i += 1;
            }
            Tok::Word {
                text,
                quoted,
                dynamic,
            } => {
                if !expect_cmd {
                    i += 1;
                    continue;
                }
                let kw = (!*quoted).then_some(text.as_str());
                if let Some(kw) = kw {
                    if OPAQUE.contains(&kw) {
                        // `for x in ...; do`, `case`, `function f`: not followed.
                        expect_cmd = false;
                        i += 1;
                        continue;
                    }
                    if OPENERS.contains(&kw) {
                        if CONDITIONS.contains(&kw) {
                            plain = false;
                        } else if matches!(kw, "then" | "else" | "do" | "{" | "time") {
                            plain = true;
                        }
                        i += 1;
                        continue;
                    }
                    if CLOSERS.contains(&kw) {
                        expect_cmd = false;
                        i += 1;
                        continue;
                    }
                }
                if is_assignment(text, *quoted) {
                    i += 1;
                    continue;
                }
                // A function definition `name () {` : not a command.
                if matches!(tokens.get(i + 1), Some(Tok::Op(o)) if o == "(")
                    && matches!(tokens.get(i + 2), Some(Tok::Op(o)) if o == ")")
                {
                    expect_cmd = false;
                    i += 1;
                    continue;
                }
                expect_cmd = false;
                let command = text.as_str();
                let followed_by_or = matches!(next_op(tokens, i), Some(op) if op == "||");
                let guarded = !plain || prev_op_or || followed_by_or;

                if command == "cd" && !guarded && !creators_seen {
                    if let Some(reason) = cd_problem(tokens, i, dir.as_deref()) {
                        return Some(reason);
                    }
                }
                if command == "cd" {
                    dir = next_dir(tokens, i, dir.as_deref());
                }
                if !*dynamic && !guarded && !env_changed && !WRAPPERS.contains(&command) {
                    if let Some(reason) = missing_program(
                        command,
                        &functions,
                        dir.as_deref(),
                        first_command,
                        creators_seen,
                        program_exists,
                    ) {
                        return Some(reason);
                    }
                }
                if CREATORS.contains(&command) {
                    creator_pending = true;
                }
                first_command = false;
                i += 1;
            }
        }
    }
    None
}

/// The first operator after token `i` (the end of its command).
fn next_op(tokens: &[Tok], i: usize) -> Option<&str> {
    tokens[i + 1..].iter().find_map(|t| match t {
        Tok::Op(op) if !matches!(op.as_str(), ">" | ">>" | "<" | "&>" | "&>>" | ">&" | "<&") => {
            Some(op.as_str())
        }
        _ => None,
    })
}

/// Names defined as functions anywhere in the command (`name() {`,
/// `function name`).
fn defined_functions(tokens: &[Tok]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if let Tok::Word { text, quoted, .. } = tok {
            if matches!(tokens.get(i + 1), Some(Tok::Op(o)) if o == "(")
                && matches!(tokens.get(i + 2), Some(Tok::Op(o)) if o == ")")
            {
                out.push(text.clone());
            }
            if text == "function" && !*quoted {
                if let Some(Tok::Word { text: name, .. }) = tokens.get(i + 1) {
                    out.push(name.clone());
                }
            }
        }
    }
    out
}

fn missing_program(
    command: &str,
    functions: &[String],
    dir: Option<&Path>,
    first_command: bool,
    creators_seen: bool,
    program_exists: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if command.is_empty() || BUILTINS.contains(&command) || functions.iter().any(|f| f == command) {
        return None;
    }
    if command.contains('/') {
        // A path: judged only where nothing earlier could have created it.
        let path = Path::new(command);
        if path.is_absolute() {
            return (!path.exists() && !creators_seen)
                .then(|| format!("command not found: {command} (no such file)"));
        }
        let base = dir?;
        return (first_command && !creators_seen && !base.join(path).exists())
            .then(|| format!("command not found: {command} (no such file)"));
    }
    if program_exists(command) {
        return None;
    }
    Some(format!(
        "command not found: {command} (not a shell builtin, a function defined in this command, or a program on PATH)"
    ))
}

/// The directory a `cd` at token `i` goes to, when it is a literal path.
fn cd_target(tokens: &[Tok], i: usize) -> Option<&str> {
    match tokens.get(i + 1)? {
        Tok::Word {
            text,
            dynamic: false,
            ..
        } if !text.starts_with('-') && !text.is_empty() => Some(text.as_str()),
        _ => None,
    }
}

fn cd_problem(tokens: &[Tok], i: usize, dir: Option<&Path>) -> Option<String> {
    // CDPATH can resolve names the file system check cannot see.
    if std::env::var_os("CDPATH").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let target = cd_target(tokens, i)?;
    // Only the end of a plain `cd x` is judged: `cd x y` is a different error.
    if matches!(tokens.get(i + 2), Some(Tok::Word { .. })) {
        return None;
    }
    let resolved = resolve(target, dir?)?;
    (!resolved.is_dir()).then(|| format!("cd: no such directory: {target}"))
}

fn next_dir(tokens: &[Tok], i: usize, dir: Option<&Path>) -> Option<PathBuf> {
    let dir = dir?;
    let target = cd_target(tokens, i)?;
    resolve(target, dir).filter(|p| p.is_dir())
}

/// `target` against `dir`, lexically cleaned of `.`; `None` for forms this
/// module will not judge (`~`, `$VAR`, `-`).
fn resolve(target: &str, dir: &Path) -> Option<PathBuf> {
    if target == "-" || target.starts_with('~') || target.contains('$') {
        return None;
    }
    let path = Path::new(target);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    })
}

fn redirect_problem(target: &str, dir: Option<&Path>) -> Option<String> {
    if target.is_empty() || target.starts_with("/dev/") || target.starts_with('&') {
        return None;
    }
    let path = Path::new(target);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
    let resolved = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        dir?.join(parent)
    };
    (!resolved.is_dir()).then(|| {
        format!(
            "cannot redirect into {target}: directory {} does not exist",
            parent.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_exist(_: &str) -> bool {
        true
    }
    fn none_exist(_: &str) -> bool {
        false
    }

    fn check(command: &str, dir: &Path) -> Option<String> {
        preflight_with(command, dir, &all_exist)
    }

    #[test]
    fn usual_commands_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        for command in [
            "npm install && npm test",
            "cargo build --release 2>&1 | tail -20",
            "go test ./... -run TestX",
            "git status --short && git diff --stat",
            "grep -rn 'foo(' src | head -20",
            "sed -n '1,20p' README.md",
            "node -e \"console.log(1)\"",
            "FOO=1 BAR=2 cargo test -q",
            "python3 - <<'EOF'\nimport os\nprint(os.getcwd())\nif True:\n    print('x')\nEOF",
            "cat <<'EOF' > out/x.txt\nhello (world)\n; rm -rf /\nEOF\nls out",
            "set -e\nlog() { echo \"$@\"; }\nlog hi\nfor f in a b; do echo $f; done\nif [ -f x ]; then echo y; fi",
            "function build { make -j4; }\nbuild",
            "cd \"$(git rev-parse --show-toplevel)\" && make",
            "mkdir -p newdir && echo hi > newdir/x.txt",
            "echo hi > /dev/null 2>&1",
            "ls missing_dir 2>/dev/null || true",
            "command -v foo >/dev/null && foo --version",
            "cd missing || exit 1",
            "time cargo test",
            "exec ls",
            "! grep -q x y",
            "{ echo a; echo b; } > out/o.txt",
            "(cd out && ls)",
            "case $x in a) echo a;; b) echo b;; esac",
            "while read -r l; do echo \"$l\"; done < out/list",
            "echo $((1 + 2)) && x=$(ls) && echo \"$x\"",
            "cmd=ls; $cmd",
            "~/bin/tool run",
            "./gradlew test || gradle test",
            "echo done # trailing comment with (parens",
            "cd out && ls && cd .. && ls out",
            "VAR=1 command ls",
            "xargs -n1 echo < /dev/null",
            "tee out/log.txt < /dev/null",
        ] {
            assert_eq!(check(command, dir.path()), None, "{command}");
        }
    }

    #[test]
    fn a_syntax_error_is_refused_with_one_line() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "if true; then echo x",
            "echo 'unterminated",
            "ls | | wc",
            "fi",
            "echo $(ls",
        ] {
            let reason = check(bad, dir.path()).unwrap_or_default();
            assert!(reason.starts_with("shell syntax error"), "{bad}: {reason}");
            assert!(!reason.contains('\n'));
        }
    }

    #[test]
    fn a_missing_program_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let only_that_is_missing = |w: &str| w != "nosuchprog";
        let run = |c: &str| preflight_with(c, dir.path(), &only_that_is_missing);
        assert!(run("nosuchprog --flag && echo ok")
            .unwrap()
            .starts_with("command not found: nosuchprog"));
        assert!(run("ls | nosuchprog").unwrap().contains("nosuchprog"));
        assert!(run("FOO=1 nosuchprog").unwrap().contains("nosuchprog"));
        assert!(run("echo a\nnosuchprog").unwrap().contains("nosuchprog"));
        assert!(
            run("true; (nosuchprog)").is_none(),
            "subshells are not judged"
        );
    }

    #[test]
    fn a_missing_program_that_is_defined_or_guarded_passes() {
        let dir = tempfile::tempdir().unwrap();
        for ok in [
            "nosuchprog() { echo hi; }\nnosuchprog",
            "function nosuchprog { echo hi; }; nosuchprog",
            "nosuchprog || echo fallback",
            "echo x || nosuchprog",
            "if nosuchprog; then echo y; fi",
            "export PATH=$PWD/bin:$PATH && nosuchprog",
            "source env.sh && nosuchprog",
            "which nosuchprog && nosuchprog",
            "echo hi | sudo nosuchprog",
            "command nosuchprog",
            "$HOME/bin/nosuchprog",
            "echo \"nosuchprog\" 'nosuchprog'",
        ] {
            assert_eq!(preflight_with(ok, dir.path(), &none_exist), None, "{ok}");
        }
    }

    #[test]
    fn a_path_word_is_judged_by_the_file_system() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("run.sh"), "#!/bin/sh\n").unwrap();
        assert_eq!(check("./run.sh --x", dir.path()), None);
        let reason = check("./missing.sh", dir.path()).unwrap();
        assert!(reason.starts_with("command not found: ./missing.sh"));
        assert!(check("/definitely/not/here/tool", dir.path()).is_some());
        // Something earlier may have created it.
        assert_eq!(check("make build && ./missing.sh", dir.path()), None);
        assert_eq!(check("echo a; ./missing.sh", dir.path()), None);
    }

    #[test]
    fn cd_into_a_missing_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let reason = check("cd nope && ls", dir.path()).unwrap();
        assert_eq!(reason, "cd: no such directory: nope");
        assert!(check("cd /no/such/abs/dir; ls", dir.path()).is_some());
        assert!(check("cd sub && cd deeper && ls", dir.path())
            .unwrap()
            .contains("deeper"));
        assert_eq!(check("cd sub && ls", dir.path()), None);
        // Fallbacks, probes and conditions are the author's business.
        assert_eq!(check("cd nope || cd sub", dir.path()), None);
        assert_eq!(check("cd nope 2>/dev/null || true", dir.path()), None);
        assert_eq!(check("if cd nope; then ls; fi", dir.path()), None);
        assert_eq!(check("mkdir -p nope && cd nope", dir.path()), None);
        assert_eq!(check("cd \"$DIR\" && ls", dir.path()), None);
        assert_eq!(check("cd ~/x && ls", dir.path()), None);
        assert_eq!(check("cd - && ls", dir.path()), None);
    }

    #[test]
    fn redirect_into_a_missing_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        let reason = check("echo hi > nope/x.txt", dir.path()).unwrap();
        assert!(reason.contains("directory nope does not exist"), "{reason}");
        assert!(check("cargo test >> logs/t.log 2>&1", dir.path()).is_some());
        assert!(check("echo hi > /no/such/dir/x", dir.path()).is_some());
        assert_eq!(check("echo hi > out/x.txt", dir.path()), None);
        assert_eq!(check("echo hi > x.txt", dir.path()), None);
        assert_eq!(check("echo hi > /dev/stderr", dir.path()), None);
        assert_eq!(check("echo hi > \"$OUT/x\"", dir.path()), None);
        assert_eq!(check("mkdir -p nope && echo hi > nope/x", dir.path()), None);
        assert_eq!(check("cd out && echo hi > x.txt", dir.path()), None);
        assert!(check("cd out && echo hi > nope/x.txt", dir.path()).is_some());
    }

    #[test]
    fn heredoc_bodies_are_never_judged() {
        let dir = tempfile::tempdir().unwrap();
        let known = |w: &str| matches!(w, "cat" | "echo");
        let script = "cat > out.txt <<EOF\ncd nowhere\nnosuchprog | | x\n> /no/dir/f\nEOF\necho ok";
        assert_eq!(preflight_with(script, dir.path(), &known), None);
        let tabbed = "cat <<-EOF\n\tnosuchprog\n\tEOF\necho ok";
        assert_eq!(preflight_with(tabbed, dir.path(), &known), None);
    }

    #[test]
    fn the_real_path_lookup_finds_sh_and_not_nonsense() {
        assert!(on_path("sh"));
        assert!(!on_path("definitely-not-a-program-xyz"));
    }

    #[test]
    fn empty_and_blank_commands_pass() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(check("", dir.path()), None);
        assert_eq!(check("  \n ", dir.path()), None);
    }
}
