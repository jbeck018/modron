//! Agent loop — LEDGER item C1.
//!
//! `Engine` (struct frozen in lib.rs) owns the loop: assemble context →
//! select model → `provider.turn` → dispatch tool calls → repeat until the
//! model stops calling tools, `max_turns` is reached, or the budget governor
//! trips. Every event is appended to the `SessionStore` as it happens, so a
//! crashed run still leaves a usable transcript.

use crate::bitmap_compact;
use crate::budget::BudgetGovernor;
use crate::compact;
use crate::context;
use crate::hooks;
use crate::permissions::{RuleEffect, RuleSet, Verdict};
use crate::review;
use crate::speculative;
use crate::{
    estimate_tokens, judge, ActionKind, ApprovalMode, CompactOutcome, ContextGauge, Engine, Error,
    JudgeMode, Message, ModelChoice, ModelProvider, Phase, Result, Role, RunSummary, SelectRequest,
    SessionEvent, SessionId, StopReason, StreamDelta, ToolActivity, ToolCall, ToolCtx, ToolOutcome,
    ToolSpec, TurnRequest, TurnResponse, Usage, UserShellOutcome,
};
use modron_types::ReviewVerdict;
use std::sync::Arc;

/// Output-token ask sent with every provider turn (`EngineConfig` has no
/// output cap; this is a sane non-streaming default).
const MAX_OUTPUT_TOKENS: u32 = 8192;

/// The approval-gated tool class (A1, decision D1): these change system state
/// or run model-supplied commands, so they need an explicit approval outside
/// `ApproveAll`. Every tool whose name starts with `mcp__` is gated too (see
/// [`is_gated`]). `remember` and the read-only tools stay ungated.
///
/// Every new tool needs an explicit gated/ungated decision here: a tool that
/// is not added to this list runs without approval.
const MUTATING_TOOLS: [&str; 10] = [
    "webfetch",
    "web_search",
    "bash",
    "write",
    "edit",
    "edit_lines",
    "verify",
    "diagnostics",
    "interact",
    "delegate",
];

/// The file-mutating subset of the approval-gated class. Finish-gate arming
/// and pre-mutation checkpoints key off this list, not [`MUTATING_TOOLS`]:
/// widening the approval gate must not change their behavior.
const FILE_MUTATING_TOOLS: [&str; 5] = ["bash", "write", "edit", "edit_lines", "verify"];

/// Whether an executed call changed (or may have changed) workspace files:
/// the write tools always; `bash` only when its result carries a
/// changed-files section, or it succeeded and its command may write
/// (`review::bash_may_mutate`). `verify` counts only when it failed.
fn call_mutates_files(call: &ToolCall, outcome: &ToolOutcome) -> bool {
    match call.name.as_str() {
        "write" | "edit" | "edit_lines" => true,
        // A failing verify leaves the run owing a passing one; a passing
        // verify (or none at all) changes nothing.
        "verify" => outcome.is_error,
        "bash" => {
            // A command that failed and left no changed-files section did
            // not get far enough to count (the model's own failing
            // ad-hoc script must not cancel a passing check).
            outcome.content.contains("files changed by this command:")
                || (!outcome.is_error
                    && call
                        .arguments
                        .get("command")
                        .and_then(|c| c.as_str())
                        .is_none_or(review::bash_may_mutate))
        }
        _ => false,
    }
}

/// What became of an intercepted bash command.
enum Served {
    /// The file tool ran in its place; this is the bash call's result.
    Done((ToolOutcome, bool)),
    /// Refuse with the redirect's message.
    Refuse,
    /// Let the command run and prefix its result with a hint line.
    RunWithHint(&'static str),
}

const READ_HINT: &str = "served by `read`; prefer the read tool";
const WRITE_HINT: &str = "served by `write`; prefer the write tool";
const EDIT_HINT: &str =
    "ran as written; prefer the `edit` tool for in-place edits (it shows a diff)";

/// Accumulate provider-reported usage into a run total. Counts come from
/// the provider (possibly hostile or buggy), so every field saturates
/// instead of wrapping (release) or panicking (debug).
fn add_usage(total: &mut Usage, delta: &Usage) {
    total.input_tokens = total.input_tokens.saturating_add(delta.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(delta.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(delta.cached_input_tokens);
}

/// True when `message` starts with the canonical HTTP-layer status prefix
/// `HTTP <code>` followed by a space or `:` (the shape
/// `modron-providers` produces as `HTTP <status>: <snippet>`). Anything else,
/// including a provider body that merely mentions the code, is not a match.
fn has_http_status_prefix(message: &str, code: &str) -> bool {
    message
        .strip_prefix("HTTP ")
        .and_then(|rest| rest.strip_prefix(code))
        .is_some_and(|tail| tail.starts_with(' ') || tail.starts_with(':'))
}

/// Whether a tool call needs approval before it runs (A1, D1): any name in
/// [`MUTATING_TOOLS`] or any `mcp__`-prefixed tool.
fn is_gated(name: &str) -> bool {
    MUTATING_TOOLS.contains(&name) || name.starts_with("mcp__")
}

/// The refusal a gated tool gets in [`Phase::Plan`] (H2a).
const PLAN_PHASE_REFUSAL: &str =
    "plan phase: read-only. Explore with read/grep/glob, then record the plan with the plan tool and stop.";

/// The transient per-turn plan message (H2a), built into the TurnRequest
/// only: `Current plan:` plus one `[status] text` line per item (with the
/// done criteria when present), then the phase line in Plan phase. `None`
/// when there is nothing to say (Build phase with no plan).
fn plan_tail_message(phase: Phase, plan: Option<&[modron_types::PlanItem]>) -> Option<Message> {
    let mut lines: Vec<String> = Vec::new();
    let has_plan = plan.is_some_and(|items| !items.is_empty());
    if let Some(items) = plan.filter(|items| !items.is_empty()) {
        lines.push("Current plan:".to_string());
        for item in items {
            let mut line = format!("[{}] {}", item.status, item.text);
            if !item.done_criteria.trim().is_empty() {
                line.push_str(&format!(" (done: {})", item.done_criteria.trim()));
            }
            lines.push(line);
        }
    }
    if phase == Phase::Plan {
        if has_plan {
            lines.push("Phase: plan (read-only).".to_string());
        } else {
            lines.push(
                "This session is in plan phase (read-only) and must end by recording a plan \
                 with the plan tool."
                    .to_string(),
            );
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(Message::user(lines.join("\n")))
    }
}

/// Byte cap for a user-issued command's output kept in the transcript. The
/// bash tool already caps its own output at the same size (modron-tools
/// MAX_BYTES); this bounds whatever reaches the log.
const USER_SHELL_MAX_BYTES: usize = 10 * 1024;

/// Keep the TAIL of a `!` output over the cap (errors land at the end),
/// head-marked, never splitting a UTF-8 character.
fn cap_user_shell_output(text: &str) -> String {
    if text.len() <= USER_SHELL_MAX_BYTES {
        return text.to_string();
    }
    let mut start = text.len() - USER_SHELL_MAX_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("... (output truncated)\n{}", &text[start..])
}

/// The transcript text a user-issued command leaves behind. It is a user
/// message on the next turn, labelled so the model can tell it was typed by
/// the user rather than issued as a tool call.
pub fn user_shell_transcript(command: &str, output: &str) -> String {
    format!(
        "Shell command run by the user with `!` (not a model tool call):\n$ {command}\n{output}"
    )
}

/// The approval policy's verdict on one tool name, before any prompt (A5).
/// Model-issued calls and harness-initiated calls (the finish gate's verify)
/// both go through [`Engine::admission`], so the rules live in one place.
enum Admission {
    /// Runs without asking: ungated, allow-listed, or ApproveAll.
    Run,
    /// Needs an interactive decision: Ask mode with an approver installed.
    Ask,
    /// Refused outright; the payload is the error the model (or the gate)
    /// sees.
    Refused(String),
}

/// The tool result for a call an interactive approver said no to. Unlike
/// [`approval_block_hint`] (no approver at all: a non-interactive run), a
/// person was asked here, so the message names what actually happened.
fn approver_denial_message(reason: Option<crate::ApprovalDenial>) -> String {
    match reason {
        Some(crate::ApprovalDenial::TimedOut) => {
            "approval request timed out (no answer from the user)".to_string()
        }
        _ => "denied by the user".to_string(),
    }
}

/// The block message for an approval mode that will not run a gated call.
fn approval_block_hint(mode: ApprovalMode) -> String {
    match mode {
        ApprovalMode::Deny => "blocked by approval mode: deny".to_string(),
        _ => "blocked by approval mode: ask (non-interactive run — rerun with \
              --approve-all to allow mutating tools)"
            .to_string(),
    }
}

/// Whether a reply to the finish gate's self-check is only an
/// acknowledgement: empty, or one short line. Such a reply must not replace
/// the run's real answer.
fn is_short_ack(text: &str) -> bool {
    let text = text.trim();
    text.lines().count() <= 1 && text.chars().count() <= 200
}

/// Largest file whose prior bytes a checkpoint captures (D8).
const SNAPSHOT_CAP: u64 = 256 * 1024;

/// The state of a file before a checkpointed mutation (D8).
#[derive(Debug, PartialEq, Eq)]
enum PriorState {
    /// The file did not exist: rewind deletes what the tool creates.
    Absent,
    /// The file's bytes, base64-encoded: rewind restores them.
    Captured(String),
    /// The file exists but cannot be captured (not a regular file, over the
    /// cap, or unreadable): rewind refuses and changes nothing.
    Uncaptured,
}

/// Decide a file's prior state. The file type and size are checked with
/// `symlink_metadata` BEFORE any read, so a FIFO, device or huge file is
/// never opened for content.
fn prior_state(path: &std::path::Path) -> PriorState {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PriorState::Absent,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot stat file for checkpoint");
            return PriorState::Uncaptured;
        }
    };
    if !meta.file_type().is_file() {
        tracing::warn!(path = %path.display(), "checkpoint skipped: not a regular file");
        return PriorState::Uncaptured;
    }
    if meta.len() > SNAPSHOT_CAP {
        tracing::warn!(
            path = %path.display(),
            bytes = meta.len(),
            "file exceeds 256KB checkpoint cap — rewind cannot restore it"
        );
        return PriorState::Uncaptured;
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= SNAPSHOT_CAP => {
            PriorState::Captured(crate::b64::encode(&bytes))
        }
        Ok(_) => PriorState::Uncaptured,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot read file for checkpoint");
            PriorState::Uncaptured
        }
    }
}

/// Resolve a tool's `path` argument to the real location it would touch,
/// following symlinks on the part that exists. Returns `None` unless that
/// location is inside `working_dir` (A3). The `..` components are resolved
/// by the kernel through the existing prefix, never folded lexically, so a
/// symlink followed by `..` cannot make a path look inside.
fn resolve_inside(working_dir: &std::path::Path, path: &str) -> Option<std::path::PathBuf> {
    use std::path::{Component, Path, PathBuf};
    let base = std::fs::canonicalize(working_dir).ok()?;
    let raw = Path::new(path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base.join(raw)
    };
    // Walk up to the longest existing ancestor. Components that do not
    // exist yet must be plain names: a `..` in that tail is refused.
    let mut existing: &Path = joined.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        match existing.components().next_back() {
            Some(Component::Normal(name)) => tail.push(name.to_os_string()),
            _ => return None,
        }
        existing = existing.parent()?;
    }
    let mut resolved: PathBuf = std::fs::canonicalize(existing).ok()?;
    for name in tail.iter().rev() {
        resolved.push(name);
    }
    resolved.starts_with(&base).then_some(resolved)
}

/// The events a resumed run may see after a rewind. No cut: everything.
/// Cut only: `events[..cut]`. Cut and end: `events[..cut]` followed by
/// `events[end..]`, i.e. only the abandoned range `[cut, end)` is skipped.
fn rewind_view<'a>(
    events: &'a [SessionEvent],
    cut: Option<u64>,
    end: Option<u64>,
    earlier: &[(u64, u64)],
) -> std::borrow::Cow<'a, [SessionEvent]> {
    use std::borrow::Cow;
    let len = events.len();
    let clamp = |v: u64| usize::try_from(v).unwrap_or(usize::MAX).min(len);
    // Every abandoned range as [start, end) in event indices. The current
    // marker without an end keeps the old meaning: drop to the log end.
    let mut ranges: Vec<(usize, usize)> = earlier
        .iter()
        .map(|&(start, end)| (clamp(start), clamp(end)))
        .collect();
    if let Some(cut) = cut {
        let start = clamp(cut);
        ranges.push((start, end.map_or(len, clamp).max(start)));
    }
    ranges.retain(|&(start, end)| start < end);
    match ranges.as_slice() {
        [] => Cow::Borrowed(events),
        // One range reaching the log end: a plain prefix, no copy.
        [(start, end)] if *end == len => Cow::Borrowed(&events[..*start]),
        _ => Cow::Owned(
            events
                .iter()
                .enumerate()
                .filter(|(idx, _)| !ranges.iter().any(|&(s, e)| (s..e).contains(idx)))
                .map(|(_, event)| event.clone())
                .collect(),
        ),
    }
}

/// A model id from a config string (`roles`, `review_model`,
/// `escalate_on_check_failure`): a bare model id, or `provider::model` naming
/// the provider explicitly. The double colon is the separator because single
/// colons and slashes occur inside real model ids (`llama3:8b`,
/// `anthropic/claude-x`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelRef<'a> {
    Bare(&'a str),
    Explicit { provider: &'a str, model: &'a str },
}

/// Parse a config model string. Empty parts are rejected, never guessed.
pub(crate) fn parse_model_ref(spec: &str) -> std::result::Result<ModelRef<'_>, String> {
    match spec.split_once("::") {
        None if spec.is_empty() => Err("the model id is empty".into()),
        None => Ok(ModelRef::Bare(spec)),
        Some((provider, model)) if provider.is_empty() || model.is_empty() => Err(format!(
            "`{spec}` needs both a provider and a model around `::`"
        )),
        Some((provider, model)) => Ok(ModelRef::Explicit { provider, model }),
    }
}

/// The model part of a config string: what is sent on the wire and recorded.
fn model_part(spec: &str) -> &str {
    match parse_model_ref(spec) {
        Ok(ModelRef::Explicit { model, .. }) => model,
        _ => spec,
    }
}

/// Log a configuration warning once per process: a role that cannot resolve
/// would otherwise warn on every turn.
fn warn_once(key: String, message: String) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.insert(key) {
        tracing::warn!("{message}");
    }
}

/// One reviewer outcome ready to record (H4b): the verdict and findings the
/// reviewer gave, or `Skipped` when the review could not run.
struct ReviewedDiff {
    verdict: ReviewVerdict,
    findings: Vec<modron_types::Finding>,
    model: String,
}

impl ReviewedDiff {
    fn skipped(model: String) -> Self {
        Self {
            verdict: ReviewVerdict::Skipped,
            findings: Vec::new(),
            model,
        }
    }
}

/// Reviewer diff cap (H4a): stdout beyond this many bytes is cut and a
/// truncation marker is appended before the diff reaches the reviewer.
const REVIEW_DIFF_MAX_BYTES: usize = 60 * 1024;

/// Wall-clock bound on the `git diff` call that feeds the reviewer (H4a).
const REVIEW_DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Cap a diff at [`REVIEW_DIFF_MAX_BYTES`] on a char boundary, with a marker.
/// Token ceiling for one independent review run, and the least that makes a
/// review worth starting.
const INDEPENDENT_REVIEW_MAX_TOKENS: u64 = 150_000;
const INDEPENDENT_REVIEW_MIN_TOKENS: u64 = 8_000;
/// Model turns an independent review may take.
const INDEPENDENT_REVIEW_MAX_TURNS: u32 = 12;
/// Changed files whose top doc comment goes to the reviewer.
const INDEPENDENT_REVIEW_DOC_FILES: usize = 12;

/// Read up to `max` bytes of a regular file under `dir`. Never follows a
/// symlink and refuses any path that leaves `dir`.
fn read_confined_text(dir: &std::path::Path, rel: &str, max: usize) -> Option<String> {
    use std::io::Read as _;
    if rel.is_empty() || rel.starts_with('/') || rel.split('/').any(|p| p == "..") {
        return None;
    }
    let path = dir.join(rel);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let inside = path
        .canonicalize()
        .ok()
        .zip(dir.canonicalize().ok())
        .is_some_and(|(p, d)| p.starts_with(d));
    if !inside {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(max as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn truncate_review_diff(mut text: String) -> String {
    if text.len() <= REVIEW_DIFF_MAX_BYTES {
        return text;
    }
    let mut end = REVIEW_DIFF_MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("\n[diff truncated at 60 KB]");
    text
}

/// Upper bound on the untracked-path listing read (a pathological repo must
/// not buffer an unbounded list). Over it, the new files are left out.
const REVIEW_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Run `git args` in `dir` and read its stdout. `None` when git cannot run
/// or exits non-zero. Output past `cap` bytes stops the producer and returns
/// `cap + 1` bytes, so the caller can tell the output was cut.
/// Stdout is read incrementally so a huge output is never buffered whole.
async fn git_stdout(dir: &std::path::Path, args: &[&str], cap: usize) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    stdout
        .take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .await
        .ok()?;
    if buf.len() > cap {
        let _ = child.kill().await;
    } else {
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
    }
    Some(buf)
}

/// Read one untracked path for the reviewer (H4b). Never follows a symlink:
/// the metadata is taken with `symlink_metadata`, content is read only for a
/// regular file whose canonical path is inside the working dir and that is
/// within the size limit. Anything else is returned unread.
fn read_untracked(dir: &std::path::Path, path: String) -> review::UntrackedFile {
    let full = dir.join(&path);
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return review::UntrackedFile {
            path,
            bytes: 0,
            content: None,
        };
    };
    let bytes = meta.len();
    let inside = match (std::fs::canonicalize(&full), std::fs::canonicalize(dir)) {
        (Ok(file), Ok(base)) => file.starts_with(base),
        _ => false,
    };
    let content = (meta.file_type().is_file() && inside && bytes <= review::NEW_FILE_MAX_BYTES)
        .then(|| std::fs::read(&full).ok())
        .flatten();
    review::UntrackedFile {
        path,
        bytes,
        content,
    }
}

/// The working-tree diff the reviewer sees (H4a, H4b): `git diff --no-color
/// HEAD` (plain `git diff` when HEAD does not exist) followed by unified
/// new-file diffs for untracked files. `None` when git cannot run or the
/// directory is not a repository, or when the 15 s budget runs out. The
/// combined text is capped at [`REVIEW_DIFF_MAX_BYTES`]; tracked changes come
/// first, so a cut always falls in the new-file section.
async fn git_diff_text(dir: &std::path::Path) -> Option<String> {
    let read = async {
        let tracked =
            match git_stdout(dir, &["diff", "--no-color", "HEAD"], REVIEW_DIFF_MAX_BYTES).await {
                Some(text) => text,
                // No HEAD yet (a repository without commits): plain diff.
                None => git_stdout(dir, &["diff", "--no-color"], REVIEW_DIFF_MAX_BYTES).await?,
            };
        let mut text = String::from_utf8_lossy(&tracked).into_owned();
        let listing = git_stdout(
            dir,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            REVIEW_LIST_MAX_BYTES,
        )
        .await
        .unwrap_or_default();
        if listing.len() <= REVIEW_LIST_MAX_BYTES {
            let paths: Vec<String> = listing
                .split(|byte| *byte == 0)
                .filter(|path| !path.is_empty())
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect();
            let (paths, left_out) = review::select_untracked(paths);
            let files: Vec<review::UntrackedFile> = paths
                .into_iter()
                .map(|path| read_untracked(dir, path))
                .collect();
            let section = review::render_new_files(&files, left_out);
            if !section.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&section);
            }
        }
        Some(text)
    };
    let text = tokio::time::timeout(REVIEW_DIFF_TIMEOUT, read)
        .await
        .ok()??;
    Some(truncate_review_diff(text))
}

/// Finish-gate bound: verification feedback rounds before the run may end
/// without passing verification (StaminaBench: gains plateau after 3-5
/// retries; 2 keeps the worst case tight).
const MAX_VERIFY_ROUNDS: u32 = 2;

/// System-prompt addendum for the escalation turn (verify-failure
/// escalation): one appended block, not a rebuilt prompt, so the escalated
/// model sees the same identity/tool contract the run used and only the
/// mission changes. Byte-stable: tests match on it, and its presence in a
/// captured request is what marks a turn as the escalation.
const ESCALATION_SYSTEM_ADDENDUM: &str = "\n\nVERIFICATION ESCALATION: the \
run's automated verification failed and the normal feedback rounds were \
exhausted. You are the escalation reviewer: re-read the ORIGINAL task and \
re-check EVERY concrete requirement it names (file paths, exact names, \
passwords, ports, config file locations and formats, expected content) \
against the evidence in this conversation. Your next message REPLACES the \
run's final answer — correct any mismatch you find and state plainly \
anything you cannot confirm.";

/// Output-token ask for the compaction (summarizer) call — small by design
/// (PLAN.md §4.10): a compact state is a few hundred tokens at most, and the
/// summary is byte-capped again before it is persisted.
const COMPACTION_MAX_OUTPUT_TOKENS: u32 = 512;

/// Characters of the task used as the session title.
const TITLE_MAX_CHARS: usize = 60;

// ---------------------------------------------------------------------------
// Run-loop phase types (2026-11-12 audit): the per-run mutable locals the
// turn loop and its helpers previously shared as ~15 loose locals plus five
// separate `&mut` parameters are gathered into [`RunLoopState`]; the loop
// body is split into route / execute / dispatch / finalize phases.
// ---------------------------------------------------------------------------

/// Routing decision for one turn — the output of the route/decide phase
/// ([`Engine::route_turn`]) and the input to the execute-turn phase.
struct TurnRoute {
    choice: ModelChoice,
    context_tokens: u64,
    action: ActionKind,
}

/// One completed provider turn plus the bookkeeping its caller needs:
/// accounting inputs (model, provider id, start instant) and the
/// speculative mid-stream results the dispatch reuses.
struct CompletedTurn {
    response: TurnResponse,
    model: String,
    provider_id: String,
    /// When this turn's provider call started (the TurnTrace latency).
    started: std::time::Instant,
    /// Speculative results computed during THIS turn's stream, keyed by
    /// (tool, exact wire args).
    speculative: std::collections::HashMap<String, ToolOutcome>,
}

/// Per-run mutable state for one [`Engine::run_loop`] execution.
struct RunLoopState {
    /// Conversation so far: rebuilt by compaction, extended by every
    /// assistant message and tool result.
    transcript: Vec<Message>,
    /// Cumulative reported-usage budget for the whole run.
    governor: BudgetGovernor,
    turns: u32,
    tool_calls_executed: u32,
    /// Provider-reported ground-truth usage totals for the run summary.
    total: Usage,
    models_used: Vec<String>,
    /// The run's final answer: annotated by the finish gate's give-up note,
    /// replaced by the escalation turn on success.
    answer: String,
    /// Main turns completed since the last compaction (the compaction call
    /// itself is not a turn).
    turns_since_compaction: u32,
    // Phase 13: memory ids this run surfaced via memory_search — folded
    // back into the usefulness ledger when the run completes.
    memory_hits: Vec<String>,
    spend_usd: f64,
    /// Finish-gate state: whether a mutating tool was dispatched this
    /// run, and how many verification rounds have been spent.
    mutated_this_run: bool,
    verify_rounds: u32,
    /// Whether the finish gate already injected its self-check turn. The
    /// self-check runs at most once per run.
    self_check_sent: bool,
    /// Set when the self-check message is injected, cleared by the next
    /// provider turn. Only that turn is non-fatal on a provider error (keep
    /// the answer); a provider error on any later turn propagates (A6).
    self_check_turn_pending: bool,
    /// Set when the self-check message is injected; the next assistant turn
    /// consumes it. A one-line reply to the check keeps the previous answer
    /// as the run's answer (the check is not a second answer).
    self_check_reply_open: bool,
    /// Tier fallback (remote-control hardening): once an auth failure
    /// promotes the run to a tier's fallback model, every later turn
    /// uses the fallback directly (the dead primary would 401 again
    /// each turn). `(primary model, fallback selection)`.
    run_tier_override: Option<(String, ModelChoice)>,
    /// Whether the most recent dispatch turn ENDED with a passing
    /// `verify` call — the model's own evidence satisfies the gate.
    last_dispatch_ended_with_passing_verify: bool,
    /// Whether a file-mutating tool actually ran this run. Unlike
    /// `mutated_this_run` (the finish gate's pending-verification flag) it
    /// is never cleared: the reviewer pass keys off it.
    ran_file_mutation: bool,
    /// A `delegate` call ran this run (pair mode partner work). Its edits
    /// land in the same working tree, so the end-of-run independent review
    /// sees them in the diff and counts them as changed files.
    delegated_work: bool,
    /// The one delegation steer (`[pair] policy = "auto"`) has been sent.
    delegation_steered: bool,
    /// Whether a passing test/check/build bash command ran after the last
    /// file mutation this run. The self-check turn is skipped then: the
    /// model already showed its evidence.
    passing_check_since_mutation: bool,
    /// Facts for the cheap claim checks on the final answer (H4b): bash
    /// commands that ran and the outcome of the last verify run.
    run_facts: review::RunFacts,
    /// Reviewer feedback rounds spent this run (NeedsFix findings fed back).
    review_feedback_rounds: u32,
    /// Why the loop ended (`end_turn` / `max_turns` / `spend_cap` /
    /// `budget_exhausted`) — the terminal TurnTrace's failure label.
    stop_label: &'static str,
    /// The run's current plan (H2a): the latest `Plan` event, loaded at run
    /// start and refreshed after any turn whose tools included `plan`. It
    /// feeds the transient per-turn tail message only, never the transcript.
    current_plan: Option<Vec<modron_types::PlanItem>>,
    /// The provider and request of the latest model turn: what the cache
    /// keep-warm replays while that turn's tools run.
    warm_request: Option<(Arc<dyn ModelProvider>, Arc<TurnRequest>)>,
}

/// Who serves the prompt cache a keep-warm replay refreshes.
const KEEP_WARM_PROVIDER: &str = "anthropic";

/// Replays of a turn's request while its tools run (see
/// [`EngineConfig::keep_warm`]). Dropping it stops the replays, so an
/// early return or a cancelled run never leaves one behind.
struct KeepWarm {
    task: tokio::task::JoinHandle<()>,
    spent: Arc<std::sync::Mutex<Vec<Usage>>>,
    model: String,
}

impl KeepWarm {
    /// Start replaying `request` every `every` on `provider`, from the
    /// first `every` on.
    fn start(
        provider: Arc<dyn ModelProvider>,
        request: &TurnRequest,
        every: std::time::Duration,
    ) -> Self {
        let replay = Arc::new(TurnRequest {
            max_tokens: 1,
            ..request.clone()
        });
        let spent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&spent);
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                match provider.turn(Arc::clone(&replay)).await {
                    Ok(response) => {
                        tracing::info!(
                            model = %replay.model,
                            cached = response.usage.cached_input_tokens,
                            "cache keep-warm replay"
                        );
                        if let Ok(mut spent) = sink.lock() {
                            spent.push(response.usage);
                        }
                    }
                    // A failed replay only costs the cache; stop trying.
                    Err(err) => {
                        tracing::info!(error = %err, "cache keep-warm replay failed; stopping");
                        return;
                    }
                }
            }
        });
        Self {
            task,
            spent,
            model: request.model.clone(),
        }
    }

    /// Stop replaying and hand back what each finished replay used.
    fn stop(self) -> (String, Vec<Usage>) {
        self.task.abort();
        let spent = self
            .spent
            .lock()
            .map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default();
        (self.model.clone(), spent)
    }
}

impl Drop for KeepWarm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RunLoopState {
    fn new(transcript: Vec<Message>, max_total_tokens: u64) -> Self {
        Self {
            transcript,
            governor: BudgetGovernor::new(max_total_tokens),
            turns: 0,
            tool_calls_executed: 0,
            total: Usage::default(),
            models_used: Vec::new(),
            answer: String::new(),
            turns_since_compaction: 0,
            memory_hits: Vec::new(),
            spend_usd: 0.0,
            mutated_this_run: false,
            verify_rounds: 0,
            self_check_sent: false,
            self_check_turn_pending: false,
            self_check_reply_open: false,
            run_tier_override: None,
            last_dispatch_ended_with_passing_verify: false,
            ran_file_mutation: false,
            delegated_work: false,
            delegation_steered: false,
            run_facts: review::RunFacts::default(),
            passing_check_since_mutation: false,
            review_feedback_rounds: 0,
            stop_label: "end_turn",
            current_plan: None,
            warm_request: None,
        }
    }
}

impl Engine {
    /// Run `task` to completion and return a summary.
    ///
    /// Per turn: assemble the system prompt (config override or the budgeted
    /// default, plus AGENTS.md/CLAUDE.md memory), pre-flight the context
    /// estimate against the per-turn input cap ([`crate::Error::Budget`] on
    /// violation), route via the selector (`ActionKind::Chat` on the first
    /// turn, then derived from the last tool call), call the provider, append
    /// `ModelSelected`/`Usage`/`Message`/`ToolResult` events to the store, and
    /// execute every tool call through the registry.
    ///
    /// Stops cleanly when the model stops requesting tools, when `max_turns`
    /// is reached, or when cumulative reported usage passes
    /// `max_total_tokens`. Tool failures (unknown tool, tool crash) become
    /// error `ToolOutcome`s the model can react to instead of aborting the run.
    pub async fn run_task(&self, task: &str) -> Result<RunSummary> {
        self.run_task_with_attachments(task, Vec::new()).await
    }

    /// Run a task with multimodal attachments (Phase 7): images and
    /// documents ride on the first user message.
    pub async fn run_task_with_attachments(
        &self,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        if task.trim().is_empty() {
            return Err(Error::Config(
                "empty task".into(),
                "pass a non-empty task string".into(),
            ));
        }

        // `/team [N] <task>` runs team mode (V3) instead of one turn.
        if let Some(team) = crate::team::parse_command(task) {
            let (opts, goal) = team.map_err(|message| {
                Error::Config(message, "usage: /team [N] <task>, N from 1 to 5".into())
            })?;
            return self.run_team_in(None, &goal, opts).await;
        }
        // A `/<name>` task naming `.claude/commands/<name>.md` is expanded
        // here, so every client that submits the line gets the template (V1).
        let expanded = context::expand_project_command(&self.config.working_dir, task);
        let task = expanded.as_deref().unwrap_or(task);
        let meta = self.store.create_session(&session_title(task)).await?;
        self.store
            .append(
                meta.id,
                &SessionEvent::Task {
                    text: task.to_string(),
                },
            )
            .await?;
        let transcript = vec![Message::user_with_attachments(task, attachments)];
        self.run_loop(meta.id, task, transcript, None).await
    }

    /// Continue an existing session in the SAME session id (LEDGER L1
    /// `--resume`): the transcript is reconstructed from the store's event
    /// log, `task` is appended as a new user message (and `Task` event), and
    /// the loop runs on. Events keep accumulating in one JSONL log, so the
    /// session stays resumable again afterwards.
    ///
    /// Transcript reconstruction: `Task` events become user messages,
    /// `Message` events are replayed as-is, `ToolResult` events become
    /// `Role::Tool` messages with their `call_id`; `ModelSelected`/`Usage`
    /// events carry no transcript content. Compaction-aware: everything
    /// before the LAST `Compaction` event collapses into that event's
    /// compact-state message (plus the verbatim tail that was never
    /// summarized — the same boundary rule the compaction step used), so a
    /// resumed session continues from the compacted context, not the full
    /// history (see [`reconstruct_transcript`]).
    pub async fn run_task_resuming(&self, session_id: SessionId, task: &str) -> Result<RunSummary> {
        self.run_task_resuming_with_attachments(session_id, task, Vec::new())
            .await
    }

    /// Continue a session with multimodal attachments (Phase 14 image
    /// paste): the attachments ride on the new user message.
    pub async fn run_task_resuming_with_attachments(
        &self,
        session_id: SessionId,
        task: &str,
        attachments: Vec<crate::Attachment>,
    ) -> Result<RunSummary> {
        if task.trim().is_empty() {
            return Err(Error::Config(
                "empty task".into(),
                "pass a non-empty task string".into(),
            ));
        }

        if let Some(team) = crate::team::parse_command(task) {
            let (opts, goal) = team.map_err(|message| {
                Error::Config(message, "usage: /team [N] <task>, N from 1 to 5".into())
            })?;
            return self.run_team_in(Some(session_id), &goal, opts).await;
        }
        let expanded = context::expand_project_command(&self.config.working_dir, task);
        let task = expanded.as_deref().unwrap_or(task);
        let events = self.store.load(session_id).await?;
        if events.is_empty() {
            return Err(Error::Session(format!(
                "session {session_id} has no events — nothing to resume; \
                 check the id against `modron --resume <id>` of a completed run"
            )));
        }
        if let Some(refusal) = crate::handoff::run_refusal(session_id, &events) {
            return Err(Error::Session(refusal));
        }
        // Rewind support (C2): when `resume_from_event` is set, events after
        // that index stay in the append-only log but never re-enter context.
        // With `resume_skip_end` only the abandoned range `[cut, end)` is
        // dropped, so work appended after the rewind survives later resumes.
        let kept = rewind_view(
            &events,
            self.config.resume_from_event,
            self.config.resume_skip_end,
            &self.config.resume_skip_ranges,
        );
        let sliced: &[SessionEvent] = &kept;
        // Every resume goes through the prune, not only rewind resumes: an
        // interrupt mid-tool leaves an assistant tool_use with no result in
        // the log, and both provider APIs reject that (cycle-2 audit H1).
        // The cut (if any) lands before abandoned results, so the same
        // rewrite also trims a rewind tail.
        let pruned = prune_unanswered_tool_calls(sliced);
        let mut transcript = reconstruct_transcript(&pruned, self.config.compaction.tail_messages);
        // The run's starting plan comes from the same (rewound) events the
        // transcript was rebuilt from.
        let initial_plan = latest_plan(&pruned).filter(|items| !items.is_empty());
        self.store
            .append(
                session_id,
                &SessionEvent::Task {
                    text: task.to_string(),
                },
            )
            .await?;
        transcript.push(Message::user_with_attachments(task, attachments));
        self.run_loop(session_id, task, transcript, initial_plan)
            .await
    }

    /// Shared turn loop for fresh and resumed runs. `task` is the current
    /// user instruction (used for routing heuristics); `transcript` starts
    /// with that instruction as its last message.
    ///
    /// Phase shape (2026-11-12 audit): each iteration routes/decides
    /// ([`Self::route_turn`]), executes one provider turn
    /// ([`Self::execute_provider_turn`]), then either dispatches tool calls
    /// ([`Self::dispatch_turn_tools`]) or runs the finish gate inline;
    /// [`Self::finalize_run`] closes the run. Per-run mutable state lives in
    /// [`RunLoopState`].
    async fn run_loop(
        &self,
        session_id: SessionId,
        task: &str,
        transcript: Vec<Message>,
        initial_plan: Option<Vec<modron_types::PlanItem>>,
    ) -> Result<RunSummary> {
        // H3c: the run is live until this guard drops, on every exit path.
        let _run = crate::run_scope().begin(session_id);
        let tool_specs = self.tools.specs_prompt();
        let system = self.assemble_system(&tool_specs);
        // Cache-discipline audit key: one hash over the exact wire prefix
        // (system + tool specs) — a change across turns means prefix
        // instability (cache busts), visible in TurnTrace records.
        let prompt_hash = prompt_wire_hash(&system, &tool_specs);
        let mut state = RunLoopState::new(transcript, self.config.max_total_tokens);
        state.current_plan = initial_plan;
        self.run_session_start_hook(session_id).await;

        loop {
            if state.turns >= self.config.max_turns {
                tracing::warn!(
                    turns = state.turns,
                    max = self.config.max_turns,
                    "stopping: max_turns reached"
                );
                state.stop_label = "max_turns";
                break;
            }

            // Steer inbox: messages typed while the run was active become
            // user messages between model turns, before the next route.
            self.drain_steer_inbox(session_id, &mut state).await?;

            // Route FIRST (Phase 5i): the selected model's context window
            // (from ModelChoice) is the compaction trigger — a 128k-window
            // free model must compact at 0.8×128k even when the global cap
            // is 180k.
            let route = self
                .route_turn(session_id, task, &system, &tool_specs, &mut state)
                .await?;

            // Loop-external turn state: `None` = self-check short-circuit
            // (the outer run loop ends with the preserved answer).
            let Some(turn) = self
                .execute_provider_turn(session_id, &system, &tool_specs, &route, &mut state)
                .await?
            else {
                break;
            };
            state.turns += 1;

            // Usage: provider-reported ground truth, never estimates.
            state.governor.feed_turn(turn.response.usage);
            add_usage(&mut state.total, &turn.response.usage);
            self.store
                .append(
                    session_id,
                    &SessionEvent::Usage {
                        model: turn.model.clone(),
                        usage: turn.response.usage,
                    },
                )
                .await?;
            if !state.models_used.contains(&turn.model) {
                state.models_used.push(turn.model.clone());
            }
            let turn_cost = self.turn_cost_usd(&turn.model, &turn.response.usage);
            state.spend_usd += turn_cost;
            self.store
                .append(
                    session_id,
                    &SessionEvent::TurnTrace {
                        turn: state.turns,
                        harness_version: env!("CARGO_PKG_VERSION").to_string(),
                        provider: turn.provider_id.clone(),
                        model: turn.model.clone(),
                        prompt_hash: Some(prompt_hash.clone()),
                        latency_ms: Some(turn.started.elapsed().as_millis() as u64),
                        cost_usd: Some(turn_cost),
                        usage: Some(turn.response.usage),
                        verifier: None,
                        failure_label: None,
                    },
                )
                .await?;

            // Record the assistant message (text and/or tool calls) before
            // any early exit: the turn is billed, so it must be in the log
            // even when the spend cap below stops the run. A dangling tool
            // call left by that stop is pruned on resume.
            let assistant = Message {
                role: Role::Assistant,
                content: turn.response.text.clone(),
                tool_calls: turn.response.tool_calls.clone(),
                tool_call_id: None,
                attachments: Vec::new(),
                provider_blocks: turn.response.provider_blocks.clone(),
            };
            self.store
                .append(
                    session_id,
                    &SessionEvent::Message {
                        parent_id: None,
                        message: assistant.clone(),
                    },
                )
                .await?;
            state.transcript.push(assistant);
            let check_reply = std::mem::take(&mut state.self_check_reply_open)
                && turn.response.tool_calls.is_empty()
                && is_short_ack(&turn.response.text);
            if !(check_reply && !state.answer.trim().is_empty()) {
                state.answer = turn.response.text.clone();
            }

            // USD spend cap (A3): computed from provider-reported usage and
            // the injected price lookup — an honest estimate, checked after
            // the turn so the turn's real usage is what trips it.
            if let Some(cap) = self.config.max_cost_usd {
                if state.spend_usd > cap {
                    tracing::error!(
                        spend = format!("${:.4}", state.spend_usd),
                        cap = format!("${cap:.4}"),
                        "stopping: USD spend cap exceeded"
                    );
                    // The capped turn's own text is the run's final answer;
                    // keep it (not the previous turn's) ahead of the note.
                    state.answer = format!(
                        "{}\n\n[stopped: USD spend cap exceeded — spent ~${:.4} of ${cap:.4} cap]",
                        state.answer, state.spend_usd
                    )
                    .trim()
                    .to_string();
                    state.stop_label = "spend_cap";
                    self.run_turn_end_hook(
                        session_id,
                        state.turns,
                        &turn.model,
                        turn.response.usage,
                        turn.response.tool_calls.len(),
                    )
                    .await;
                    break;
                }
            }

            if turn.response.stop_reason != StopReason::ToolUse
                || turn.response.tool_calls.is_empty()
            {
                self.run_turn_end_hook(
                    session_id,
                    state.turns,
                    &turn.model,
                    turn.response.usage,
                    turn.response.tool_calls.len(),
                )
                .await;
                // Finish gate (harness-enforced verification): a run that
                // dispatched mutating tools must show verify evidence
                // before it may end — outcome-only scoring hides unverified
                // work (AgentLens: 94.3% of lucky passes lack it). Arms
                // only when a `verify` tool is registered (i.e. [verify]
                // configured); failures feed the output back verbatim and
                // continue — StaminaBench's retry-with-test-feedback loop,
                // bounded to MAX_VERIFY_ROUNDS per run.
                if !self.run_finish_gate(session_id, &mut state).await? {
                    // Steer guard: a message typed during this run that is
                    // still waiting keeps the run going (the next iteration
                    // drains it and the model answers). Checked before the
                    // escalation so the escalation's one-shot bound holds.
                    if self.steer_pending() {
                        continue;
                    }
                    // Independent reviewer (H4a, opt-in): one tool-less
                    // review of the diff at normal completion. NeedsFix
                    // findings feed back and the loop continues; the
                    // escalation below always exits, so it stays one-shot.
                    if self.review_round(session_id, task, &mut state).await? {
                        continue;
                    }
                    // Escalation (ONE per run): the gate just exhausted its
                    // feedback rounds with verification still failing (the
                    // same two conditions its give-up note keys on) and the
                    // config names an escalation model. The escalated turn's
                    // answer replaces `answer` on success; any failure is
                    // swallowed inside (warn) and the give-up note survives.
                    // The bound needs no counter: this branch always exits
                    // the loop below, so the site — and thus the escalation
                    // — can fire at most once per run (a resume grants a
                    // fresh bound, like the gate rounds). Max-turns headroom
                    // is required: the persisted handoff message must not
                    // promise a re-check the loop can no longer service.
                    if state.mutated_this_run
                        && state.verify_rounds >= MAX_VERIFY_ROUNDS
                        && state.turns < self.config.max_turns
                        && self.config.escalate_on_check_failure.is_some()
                    {
                        if let Err(err) = self
                            .run_escalation_turn(session_id, task, &system, &mut state)
                            .await
                        {
                            // Store-level failures degrade too: a completed
                            // run with the old answer beats losing it to an
                            // escalation bookkeeping error.
                            tracing::warn!(
                                error = %err,
                                "escalation turn failed; keeping the pre-escalation answer"
                            );
                        }
                    }
                    break;
                }
                continue;
            }

            // Dispatch the tool calls (gate arming, hook pipeline, result
            // bookkeeping — see [`Self::dispatch_turn_tools`]). A long
            // hand-off keeps this turn's prompt cache warm meanwhile.
            let warm = self.start_keep_warm(&state);
            self.dispatch_turn_tools(
                session_id,
                &turn.response.tool_calls,
                &turn.model,
                &turn.speculative,
                &mut state,
            )
            .await?;
            if let Some(warm) = warm {
                self.charge_keep_warm(session_id, warm, &mut state).await?;
            }
            self.run_turn_end_hook(
                session_id,
                state.turns,
                &turn.model,
                turn.response.usage,
                turn.response.tool_calls.len(),
            )
            .await;
            // A `plan` write this turn replaces the current plan: re-read it
            // from the log so the next turn's tail shows the new value.
            if turn.response.tool_calls.iter().any(|c| c.name == "plan") {
                state.current_plan = self.load_current_plan(session_id).await?;
            }

            // A main turn completed: it counts toward the compaction
            // min-interval (the compaction call itself is not a turn).
            state.turns_since_compaction += 1;

            if state.governor.exceeded() {
                tracing::warn!(
                    cumulative = state.governor.cumulative(),
                    cap = self.config.max_total_tokens,
                    "stopping: cumulative token budget exceeded"
                );
                state.stop_label = "budget_exhausted";
                break;
            }
        }

        self.finalize_run(session_id, &mut state).await
    }

    /// The session's current plan: the latest `Plan` event, `None` when no
    /// non-empty plan has been recorded.
    async fn load_current_plan(
        &self,
        session_id: SessionId,
    ) -> Result<Option<Vec<modron_types::PlanItem>>> {
        let events = self.store.load(session_id).await?;
        Ok(latest_plan(&events).filter(|items| !items.is_empty()))
    }

    /// The messages for one model turn (H2a): the transcript plus, when
    /// there is a plan or the run is in Plan phase, the transient tail
    /// message. The tail lives only in the request; the transcript and the
    /// persisted log never see it.
    ///
    /// Returns the messages and how many of them at the end are
    /// request-only ([`TurnRequest::uncached_tail`]).
    fn turn_messages(&self, state: &RunLoopState) -> (Vec<Message>, usize) {
        let mut messages = state.transcript.clone();
        let mut transient = 0;
        if let Some(tail) = plan_tail_message(self.config.phase, state.current_plan.as_deref()) {
            messages.push(tail);
            transient = 1;
        }
        (messages, transient)
    }

    /// True when a steer message is queued for the active run.
    fn steer_pending(&self) -> bool {
        self.config
            .steer
            .as_ref()
            .is_some_and(|inbox| !inbox.is_empty())
    }

    /// Append every queued steer message, oldest first, as a `Task` event
    /// and a user message on the run's transcript (see [`SteerInbox`]).
    async fn drain_steer_inbox(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(inbox) = self.config.steer.as_ref() else {
            return Ok(());
        };
        for text in inbox.drain() {
            self.store
                .append(session_id, &SessionEvent::Task { text: text.clone() })
                .await?;
            state.transcript.push(Message::user(text));
        }
        Ok(())
    }

    /// Route/decide phase of one loop iteration (Phase 5i): estimate the
    /// context, select the model, maybe compact first — the selected
    /// model's context window is the compaction trigger — pre-flight the
    /// budget cap against that window, and consult the async decision
    /// model. No session events are emitted here (compaction's own
    /// excepted); the next provider turn appends `ModelSelected`.
    async fn route_turn(
        &self,
        session_id: SessionId,
        task: &str,
        system: &str,
        tool_specs: &[ToolSpec],
        state: &mut RunLoopState,
    ) -> Result<TurnRoute> {
        let mut context_tokens = estimate_context_tokens(system, tool_specs, &state.transcript);
        let action = if state.turns == 0 {
            ActionKind::Chat
        } else {
            derive_action(&state.transcript)
        };
        let mut choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        choice = self.with_role(choice, self.plan_role(), "plan");
        let effective_cap = choice
            .context_window
            .unwrap_or(self.config.max_input_tokens)
            .min(self.config.max_input_tokens);

        // Autocompaction (PLAN.md §4.10): before any turn after the
        // first, under context pressure and past the min-interval,
        // summarize the older transcript. Runs before the pre-flight
        // budget check so a compaction can rescue an over-cap context.
        // The current selection is the model taking the NEXT turn —
        // passed in so the bitmap attachment can be gated on its
        // vision capability.
        if self.should_compact_with_cap(
            state.turns,
            state.turns_since_compaction,
            context_tokens,
            effective_cap,
        ) {
            if let Some(outcome) = self.run_compaction(session_id, task, &choice.model).await? {
                state.governor.feed_turn(outcome.usage);
                state.spend_usd += self.turn_cost_usd(&outcome.model, &outcome.usage);
                add_usage(&mut state.total, &outcome.usage);
                if !state.models_used.contains(&outcome.model) {
                    state.models_used.push(outcome.model);
                }
                state.transcript = outcome.transcript;
                state.turns_since_compaction = 0;
                context_tokens = estimate_context_tokens(system, tool_specs, &state.transcript);
                // The context changed materially: re-route once.
                choice = self.selector.select(&SelectRequest {
                    task: task.to_string(),
                    action,
                    context_tokens,
                    budget_remaining_usd: self
                        .config
                        .max_cost_usd
                        .map(|cap| (cap - state.spend_usd).max(0.0)),
                });
                choice = self.with_role(choice, self.plan_role(), "plan");
            }
        }

        // Pre-flight budget check on the assembled context, against the
        // effective cap (the model's window when known).
        state
            .governor
            .check_input_with_cap(context_tokens, effective_cap)?;

        // Async decision model (Phase-3b M1): consulted per JudgeMode.
        // A verdict re-queries the sync selector with the mapped action —
        // tier config, overrides, and budget rules stay in one place.
        if let Some((router, mode)) = &self.config.async_router {
            let consult = match mode {
                JudgeMode::Always => true,
                JudgeMode::Ambiguous => !choice.confident,
            };
            if consult {
                if let Some(verdict) = router.route(task, action).await {
                    let synthetic = SelectRequest {
                        task: task.to_string(),
                        action: judge::verdict_action(verdict),
                        context_tokens,
                        budget_remaining_usd: self
                            .config
                            .max_cost_usd
                            .map(|cap| (cap - state.spend_usd).max(0.0)),
                    };
                    let mut re = self.selector.select(&synthetic);
                    re.reason = format!("async-router: {verdict:?} → {}", re.reason);
                    choice = self.with_role(re, self.plan_role(), "plan");
                }
            }
        }
        Ok(TurnRoute {
            choice,
            context_tokens,
            action,
        })
    }

    /// Execute-turn phase: resolve the provider per the route (with the
    /// tier-fallback retry ONCE on auth-class failures), drive the provider
    /// call — streaming, with the speculative driver armed when the config
    /// allows it — and classify the outcome:
    ///
    /// - `Ok(Some(turn))` — a completed turn with its accounting inputs and
    ///   the speculative mid-stream results for the dispatch,
    /// - `Ok(None)` — self-check short-circuit: the outer run loop ends
    ///   with the preserved answer,
    /// - `Err(e)` — the run fails (after the memory-ledger failure signal).
    async fn execute_provider_turn(
        &self,
        session_id: SessionId,
        system: &str,
        tool_specs: &[ToolSpec],
        route: &TurnRoute,
        state: &mut RunLoopState,
    ) -> Result<Option<CompletedTurn>> {
        // Tier fallback: a run-level override (an earlier turn's auth
        // failure promoted this model) applies immediately; otherwise
        // the selector's choice stands. The fallback flag mirrors the
        // override so a fresh primary failure can still be retried on
        // a candidate.
        let mut fallback: Option<ModelChoice> = match &state.run_tier_override {
            Some((primary, fb)) if *primary == route.choice.model => Some(fb.clone()),
            _ => None,
        };
        let mut attempted_fallback = fallback.is_some();
        // Consume the self-check marker: only THIS provider turn may swallow
        // a failure (A6). Set by the finish gate just before this turn.
        let self_check_turn = std::mem::take(&mut state.self_check_turn_pending);
        // Loop-external turn state: None = self-check short-circuit
        // (the outer run loop ends with the preserved answer).
        let mut turn_outcome: Option<(TurnResponse, String, String)> = None;
        #[allow(unused_assignments)]
        let mut turn_started = std::time::Instant::now();
        // Speculative results computed during THIS turn's stream.
        let mut speculative: std::collections::HashMap<String, ToolOutcome> =
            std::collections::HashMap::new();
        loop {
            let active = fallback.clone().unwrap_or_else(|| route.choice.clone());
            let (provider, model) = self.resolve_provider(&active)?;

            self.store
                .append(
                    session_id,
                    &SessionEvent::ModelSelected {
                        model: model.clone(),
                        reason: active.reason.clone(),
                        action: Some(format!("{:?}", route.action)),
                        context_tokens: Some(route.context_tokens),
                    },
                )
                .await?;

            // Shared by Arc: retries/escalation re-send it without
            // re-cloning the transcript.
            let (messages, uncached_tail) = self.turn_messages(state);
            let request = std::sync::Arc::new(TurnRequest {
                model: model.clone(),
                system: system.to_string(),
                messages,
                tools: tool_specs.to_vec(),
                max_tokens: MAX_OUTPUT_TOKENS,
                effort: self.config.effort,
                reasoning_summary: self.config.reasoning_summary,
                uncached_tail,
            });
            state.warm_request = Some((Arc::clone(&provider), Arc::clone(&request)));
            tracing::info!(
                turn = state.turns + 1,
                provider = provider.id(),
                model = %model,
                "turn start"
            );
            // Streaming dispatch (Phase-1c I1): when a delta sink is
            // configured, drive the provider through `turn_streaming` and
            // forward deltas as they arrive (providers without an SSE
            // implementation yield one Text delta via the trait default).
            turn_started = std::time::Instant::now();
            speculative.clear();
            let response = match self.config.on_delta.clone() {
                Some(sink) => {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
                    // Speculative driver: forwards deltas to the sink,
                    // and when the provider completes a tool-call item
                    // mid-stream, immediately executes idempotent reads
                    // so the dispatch below can reuse the result instead
                    // of re-running the tool. Gated OFF when any observer
                    // or gate would be bypassed: pre_tool/post_tool
                    // hooks, the on_tool_event sink, and the --deny list
                    // all must keep seeing every execution
                    // ([`speculative::allowed_for`]).
                    // The driver runs read-only tools before the gate sees
                    // them, so it is disarmed whenever any permission rule
                    // exists: a rule's `ask`/`deny` must never be bypassed by
                    // a speculative read.
                    if speculative::allowed_for(&self.config)
                        && self.config.approvals.rules == RuleSet::default()
                    {
                        let driver = speculative::SpeculativeDriver::spawn(
                            Arc::new(self.clone()),
                            session_id,
                            sink,
                            rx,
                        );
                        let result = provider.turn_streaming(request, tx).await;
                        speculative.extend(driver.shutdown().await);
                        result
                    } else {
                        // Plain forwarder: speculation disabled (hooks,
                        // event sink, or deny list present).
                        let forwarder = speculative::spawn_forwarder(sink, rx);
                        let result = provider.turn_streaming(request, tx).await;
                        let _ = forwarder.await;
                        result
                    }
                }
                None => provider.turn(request).await,
            };
            match response {
                Ok(r) => {
                    turn_outcome = Some((r, model, provider.id().to_string()));
                    break;
                }
                Err(e) => {
                    // The self-check turn is an ENHANCEMENT: if the
                    // provider fails on the turn right after the self-check
                    // message, keep the pre-check answer and end the run —
                    // never destroy completed work for the bonus turn. A
                    // failure on any later turn is a real error (A6).
                    if self_check_turn && !state.answer.is_empty() {
                        tracing::warn!(
                            error = %e,
                            "self-check turn failed; keeping the pre-check answer"
                        );
                        break;
                    }
                    // Auth-class failure on a tier's primary: retry ONCE
                    // on the tier's fallback candidate (a dead token on
                    // one provider must not take a tier another signed-in
                    // provider serves). Auth failures precede streaming,
                    // so nothing is re-emitted.
                    if !attempted_fallback {
                        if let Some(fb) =
                            self.tier_fallback_after_auth_failure(&model, provider.id(), &e)
                        {
                            tracing::warn!(
                                from = %model,
                                to = %fb.model,
                                to_provider = %fb.provider,
                                error = %e,
                                "auth failure — falling back to the tier fallback model"
                            );
                            attempted_fallback = true;
                            fallback = Some(fb.clone());
                            state.run_tier_override = Some((model, fb));
                            continue;
                        }
                    }
                    // Phase 13 completion (2026-11-11): a FAILED run
                    // is a failure signal for the memories it surfaced
                    // — the ledger learns from both outcomes, not just
                    // successes.
                    if !state.memory_hits.is_empty() {
                        if let Some(root) = &self.config.memory_root {
                            if let Ok(store) = crate::memory::MemoryStore::for_workspace(
                                root,
                                &self.config.working_dir,
                            ) {
                                store.record_outcome(&state.memory_hits, false);
                            }
                        }
                    }
                    return Err(e);
                }
            }
        }
        let Some((response, model, provider_id)) = turn_outcome else {
            // Self-check short-circuit: the outer run loop ends with
            // the preserved answer.
            return Ok(None);
        };
        Ok(Some(CompletedTurn {
            response,
            model,
            provider_id,
            started: turn_started,
            speculative,
        }))
    }

    /// Dispatch phase: arm the finish gate when a mutating call was
    /// requested, execute every tool call through the hook pipeline
    /// (concurrently when all read-only), and bookkeep each result —
    /// delegated spend, `ToolResult` events, transcript tool messages,
    /// memory hits, verify evidence.
    /// Start the cache keep-warm for the tools about to run, when it is on
    /// and the turn's provider keeps a prompt cache.
    fn start_keep_warm(&self, state: &RunLoopState) -> Option<KeepWarm> {
        let every = self.config.keep_warm.filter(|d| !d.is_zero())?;
        let (provider, request) = state.warm_request.as_ref()?;
        (provider.id() == KEEP_WARM_PROVIDER)
            .then(|| KeepWarm::start(Arc::clone(provider), request, every))
    }

    /// Stop the keep-warm and charge its replays to the run, at the
    /// replayed model's price, like any other turn of that model.
    async fn charge_keep_warm(
        &self,
        session_id: SessionId,
        warm: KeepWarm,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let (model, spent) = warm.stop();
        for usage in spent {
            state.governor.feed_turn(usage);
            add_usage(&mut state.total, &usage);
            state.spend_usd += self.turn_cost_usd(&model, &usage);
            self.store
                .append(
                    session_id,
                    &SessionEvent::Usage {
                        model: model.clone(),
                        usage,
                    },
                )
                .await?;
        }
        Ok(())
    }

    async fn dispatch_turn_tools(
        &self,
        session_id: SessionId,
        tool_calls: &[ToolCall],
        model: &str,
        speculative: &std::collections::HashMap<String, ToolOutcome>,
        state: &mut RunLoopState,
    ) -> Result<()> {
        // Dispatch tool calls; each result enters the transcript. Hooks
        // (H1) wrap execution: pre_tool may veto before the tool runs,
        // post_tool observes after. Hook-spawn errors fail closed.
        // Checkpoints (C1, A3) capture the prior content of files that
        // write/edit are about to mutate; they are recorded inside
        // `execute_tool` after the approval gate allows the call, in every
        // approval mode, so a refused call records nothing.
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.clone())),
            session_id: Some(session_id),
        };
        // Phase 4: when every call in the turn is read-only, they run
        // concurrently (order-preserving — the transcript is identical to
        // the sequential case, only faster). Mutating calls stay
        // sequential: checkpoints and approval gating are order-sensitive.
        // Gated calls (A1) also stay sequential: approval prompts must not
        // interleave.
        // A gated call only forces the sequential path when it would
        // actually prompt; under ApproveAll or an allow-list entry it keeps
        // the concurrency it had before the gate widened (parallel
        // delegates).
        // A rule verdict decides first: `ask` prompts even for an ungated
        // tool, `allow` never prompts. With no verdict, the gate rules apply.
        let prompts = |call: &ToolCall| {
            match self
                .config
                .approvals
                .rules
                .evaluate(&call.name, &call.arguments)
                .map(|v| v.effect)
            {
                Some(RuleEffect::Ask) => return true,
                Some(RuleEffect::Allow) => return false,
                Some(RuleEffect::Deny) | None => {}
            }
            // A delegate prompts only when admission says it must ask; the
            // Ask-mode un-throttle (H3b) lets several start concurrently.
            // Refused delegates keep the sequential path, as before.
            if call.name == "delegate" {
                return !matches!(
                    self.admission_for_call(&call.name, &call.arguments),
                    Admission::Run
                );
            }
            is_gated(&call.name)
                && self.config.approvals.mode != ApprovalMode::ApproveAll
                && !self.config.approvals.allow.iter().any(|a| a == &call.name)
        };
        let all_read_only = tool_calls
            .iter()
            .all(|c| !FILE_MUTATING_TOOLS.contains(&c.name.as_str()) && !prompts(c));
        // A speculative result was computed mid-stream, before this turn's
        // calls ran. It is only valid for a call when no file-mutating call
        // precedes it in this turn; otherwise `[edit X, read X]` would reuse
        // the pre-edit content of X.
        let mut mutated_earlier_in_turn = false;
        let speculation_ok: Vec<bool> = tool_calls
            .iter()
            .map(|call| {
                let ok = !mutated_earlier_in_turn;
                if FILE_MUTATING_TOOLS.contains(&call.name.as_str()) {
                    mutated_earlier_in_turn = true;
                }
                ok
            })
            .collect();
        let dispatched: Vec<(ToolOutcome, bool)> = if all_read_only && tool_calls.len() > 1 {
            let futures = tool_calls.iter().zip(&speculation_ok).map(|(call, ok)| {
                self.dispatch_tool_call(session_id, call, &ctx, speculative, *ok)
            });
            futures::future::join_all(futures).await
        } else {
            let mut dispatched = Vec::with_capacity(tool_calls.len());
            for (call, ok) in tool_calls.iter().zip(&speculation_ok) {
                let result = self
                    .dispatch_tool_call(session_id, call, &ctx, speculative, *ok)
                    .await;
                dispatched.push(result);
            }
            dispatched
        };
        // A mutating call arms the finish gate only once it actually ran
        // (A5): a call refused by deny/approval, vetoed by a hook, or
        // stopped at the checkpoint never touched the workspace, so it
        // must not make the run owe verification. A bash call mutates only
        // when it may write (see `call_mutates_files`); reads and test runs
        // never arm the gate.
        if tool_calls
            .iter()
            .zip(&dispatched)
            .any(|(c, (o, ran))| *ran && call_mutates_files(c, o))
        {
            state.mutated_this_run = true;
            state.ran_file_mutation = true;
        }
        // Claim-check facts (H4b): bash commands that actually ran, and the
        // outcome of each verify call that actually ran. The passing-check
        // flag follows the call order: a mutation clears it, a passing
        // check sets it, a failing check clears it; a failing ad-hoc
        // command changes nothing.
        for (call, (outcome, ran)) in tool_calls.iter().zip(&dispatched) {
            if !*ran {
                continue;
            }
            if call.name == "delegate" && !outcome.is_error {
                state.delegated_work = true;
            }
            if call_mutates_files(call, outcome) {
                state.passing_check_since_mutation = false;
            }
            match call.name.as_str() {
                "bash" => {
                    if let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) {
                        state.run_facts.commands.push(command.to_string());
                        if review::is_verification_command(command) {
                            state.passing_check_since_mutation = review::verification_passed(
                                command,
                                &outcome.content,
                                outcome.is_error,
                            );
                        }
                    }
                }
                "verify" => {
                    state.run_facts.verify_ran = true;
                    state.run_facts.verify_passed = Some(!outcome.is_error);
                }
                _ => {}
            }
        }
        let outcomes: Vec<ToolOutcome> =
            dispatched.into_iter().map(|(outcome, _)| outcome).collect();
        state.last_dispatch_ended_with_passing_verify = tool_calls
            .last()
            .map(|c| c.name == "verify")
            .unwrap_or(false)
            && outcomes.last().map(|o| !o.is_error).unwrap_or(false);

        for (call, outcome) in tool_calls.iter().zip(&outcomes) {
            tracing::info!(
                tool = %call.name,
                error = outcome.is_error,
                result_bytes = outcome.content.len(),
                "tool done"
            );
            if let Some(ids) = outcome
                .meta
                .as_ref()
                .and_then(|m| m.get("memory_hits"))
                .and_then(|v| v.as_array())
            {
                state
                    .memory_hits
                    .extend(ids.iter().filter_map(|i| i.as_str().map(String::from)));
            }
            // Delegated spend (Phase 5c A2): usage spent behind a tool's
            // interface joins the governor and the run totals — honest
            // accounting to the token.
            if let Some(usage) = outcome.usage {
                state.governor.feed_turn(usage);
                // The child priced its own turns at its own models; only a
                // tool that reports no spend is charged at this turn's model.
                let meta = outcome.meta.as_ref();
                let child_spend = meta
                    .and_then(|m| m.get("delegated_spend_usd"))
                    .and_then(|v| v.as_f64());
                let child_model = meta
                    .and_then(|m| m.get("delegated_model"))
                    .and_then(|v| v.as_str())
                    .filter(|m| !m.is_empty());
                state.spend_usd += match child_spend {
                    Some(usd) if usd.is_finite() && usd >= 0.0 => usd,
                    _ => self.turn_cost_usd(model, &usage),
                };
                add_usage(&mut state.total, &usage);
                self.store
                    .append(
                        session_id,
                        &SessionEvent::Usage {
                            model: match child_model {
                                Some(child) => format!("subagent ({}: {child})", call.name),
                                None => format!("subagent ({})", call.name),
                            },
                            usage,
                        },
                    )
                    .await?;
            }
            self.store
                .append(
                    session_id,
                    &SessionEvent::ToolResult {
                        call_id: call.id.clone(),
                        outcome: outcome.clone(),
                    },
                )
                .await?;
            state
                .transcript
                .push(Message::tool_result(call.id.clone(), outcome));
            state.tool_calls_executed += 1;
        }
        self.steer_toward_delegation(session_id, tool_calls, &outcomes, state)
            .await?;
        Ok(())
    }

    /// `[pair] policy = "auto"`: once per run, when this turn's tool output
    /// shows enough independent units, append one user message suggesting a
    /// parallel `delegate` batch. Silent outside pair mode (no policy, or no
    /// `delegate` tool), after the lead has already delegated, and after the
    /// first steer.
    async fn steer_toward_delegation(
        &self,
        session_id: SessionId,
        tool_calls: &[ToolCall],
        outcomes: &[ToolOutcome],
        state: &mut RunLoopState,
    ) -> Result<()> {
        let Some(policy) = self.config.delegation_policy.as_ref() else {
            return Ok(());
        };
        if state.delegation_steered || state.delegated_work || self.tools.get("delegate").is_none()
        {
            return Ok(());
        }
        let observations: Vec<crate::delegation::Observation<'_>> = tool_calls
            .iter()
            .zip(outcomes)
            .map(|(call, outcome)| crate::delegation::Observation {
                tool: call.name.as_str(),
                command: call.arguments.get("command").and_then(|c| c.as_str()),
                output: outcome.content.as_str(),
            })
            .collect();
        let signals = crate::delegation::extract_signals(&observations);
        let Some(text) =
            crate::delegation::steer_message(&signals, policy.min_units, &policy.agent)
        else {
            return Ok(());
        };
        state.delegation_steered = true;
        tracing::info!(
            units = signals.units(),
            "delegation policy: steering the lead toward a batch"
        );
        let message = Message::user(text);
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: message.clone(),
                },
            )
            .await?;
        state.transcript.push(message);
        Ok(())
    }

    /// Finalize phase (post-loop): the success signal for the memories this
    /// run surfaced, the terminal trace record with the stop label, and the
    /// run summary.
    async fn finalize_run(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<RunSummary> {
        // Phase 13 self-improving memory: a completed run is a success
        // signal for every memory it surfaced. (Failures currently go
        // unrecorded — an errored run returns Err before this point.)
        if !state.memory_hits.is_empty() {
            if let Some(root) = &self.config.memory_root {
                if let Ok(store) =
                    crate::memory::MemoryStore::for_workspace(root, &self.config.working_dir)
                {
                    store.record_outcome(&state.memory_hits, true);
                }
            }
        }

        // Terminal trace record: the run's stop label lands in the log
        // (replay/audit material — the minimal-trace-record contract).
        let _ = self
            .store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: String::new(),
                    model: String::new(),
                    prompt_hash: None,
                    latency_ms: None,
                    cost_usd: None,
                    usage: None,
                    verifier: None,
                    failure_label: Some(state.stop_label.to_string()),
                },
            )
            .await;
        Ok(RunSummary {
            session_id,
            answer: std::mem::take(&mut state.answer),
            turns: state.turns,
            tool_calls: state.tool_calls_executed,
            usage: std::mem::take(&mut state.total),
            models_used: std::mem::take(&mut state.models_used),
        })
    }

    /// Cost of one turn in USD from provider-reported usage and the injected
    /// [`PriceLookup`](crate::PriceLookup). No lookup or unknown model → $0
    /// (warned once per run from the caller's perspective is the CLI's job;
    /// here it is silent to avoid log spam).
    pub(crate) fn turn_cost_usd(&self, model: &str, usage: &Usage) -> f64 {
        let Some(lookup) = self.config.price_lookup.as_ref() else {
            return 0.0;
        };
        lookup(model).map_or(0.0, |price| crate::usage_cost_usd(price, usage))
    }

    /// System prompt for the whole run: `config.system` if the caller set one,
    /// otherwise the budgeted default from [`context::build_system_prompt`].
    /// AGENTS.md/CLAUDE.md memory from the working directory is appended in
    /// both cases, and — when `config.memory_root` is set (Phase-1a lead
    /// amendment) — the workspace's user-memory section on top of it
    /// ([`context::with_user_memory`]). Stable prefix: assembled once, reused
    /// across turns; an empty/missing memory contributes nothing, so the
    /// prompt is byte-identical to the memory-less assembly then.
    fn assemble_system(&self, tools: &[ToolSpec]) -> String {
        let memory = context::load_memory(&self.config.working_dir);
        let base = if self.config.system.is_empty() {
            context::build_system_prompt(tools, "")
        } else {
            self.config.system.clone()
        };
        let base = match self.config.role_prompt.trim() {
            "" => base,
            role => format!("{base}\n\n## Your role\n{role}"),
        };
        let memory_block = context::memory_section(&memory);
        let system = if memory_block.is_empty() {
            base
        } else {
            format!("{base}{memory_block}")
        };
        // Other agents' rule files (.cursor/rules, copilot, GEMINI.md,
        // .windsurfrules): text only, capped, empty when none exist (V1).
        let system = format!(
            "{system}{}",
            context::project_rules_section(&self.config.working_dir)
        );
        // Skills index (Phase 4): names + descriptions only; the model loads
        // a body via the `skill` tool when it wants the workflow.
        let system = match context::load_skills_index(&self.config.working_dir) {
            index if index.is_empty() => system,
            index => format!(
                "{system}\n\n## Skills\n{index}\nCall the `skill` tool to load full instructions before following one."
            ),
        };
        // Subagents (first-class delegation): the named agents `delegate`
        // can start, with their one-line descriptions, so the model can
        // pick one. Only when the tool is registered.
        let system = if self.tools.get("delegate").is_some() {
            match context::agents_section(&self.config.personas) {
                section if section.is_empty() => system,
                section => format!("{system}{section}"),
            }
        } else {
            system
        };
        let system = match &self.config.memory_root {
            Some(root) => context::with_user_memory(
                &system,
                &context::load_user_memory(root, &self.config.working_dir),
            ),
            None => system,
        };
        match &self.config.memory_root {
            Some(root) => context::with_global_memory(&system, &context::load_global_memory(root)),
            None => system,
        }
    }

    /// Resolve (provider, model) for a selector choice, falling back to the
    /// configured defaults when the selector names an unregistered provider.
    /// Auth-class provider failure: the request never reached the model
    /// (dead token, revoked grant, bad key), so retrying on another
    /// provider cannot duplicate streamed output. Message-shape based —
    /// providers format status + provider error bodies into `message`.
    fn is_auth_failure(error: &Error) -> bool {
        match error {
            Error::Provider { message, .. } => {
                if has_http_status_prefix(message, "401") || has_http_status_prefix(message, "403")
                {
                    return true;
                }
                let m = message.to_ascii_lowercase();
                [
                    "unauthorized",
                    "revoked",
                    "invalid_grant",
                    "authentication_error",
                    "invalid api key",
                    "invalid_api_key",
                ]
                .iter()
                .any(|needle| m.contains(needle))
            }
            _ => false,
        }
    }

    /// The first same-tier fallback candidate on a different, registered
    /// provider — only when `failed_model` is a tier's primary and the
    /// error is auth-class.
    fn tier_fallback_after_auth_failure(
        &self,
        failed_model: &str,
        failed_provider: &str,
        error: &Error,
    ) -> Option<ModelChoice> {
        if !Self::is_auth_failure(error) {
            return None;
        }
        let fallbacks = self.config.tier_fallbacks.as_ref()?;
        let tier_list = if fallbacks
            .cheap
            .first()
            .is_some_and(|(m, _)| m == failed_model)
        {
            ("cheap", &fallbacks.cheap)
        } else if fallbacks
            .strong
            .first()
            .is_some_and(|(m, _)| m == failed_model)
        {
            ("strong", &fallbacks.strong)
        } else {
            return None;
        };
        tier_list
            .1
            .iter()
            .skip(1)
            .find(|(_, provider)| {
                provider != failed_provider && self.providers.contains_key(provider)
            })
            .map(|(model, provider)| ModelChoice {
                model: model.clone(),
                provider: provider.clone(),
                reason: format!(
                    "tier fallback ({}): {failed_model} failed auth on {failed_provider}",
                    tier_list.0
                ),
                confident: true,
                context_window: None,
            })
    }

    /// Resolve a configured model role (H7c) onto `base` (a selector choice
    /// whose provider is kept): the role's model id swapped in, resolved
    /// through [`Self::resolve_provider`] exactly like the escalation and
    /// reviewer turns. `None` (with one warning) when the id does not resolve
    /// to itself, so the caller keeps today's routing.
    pub(crate) fn role_choice(
        &self,
        base: crate::ModelChoice,
        model: &str,
        role: &str,
    ) -> Option<crate::ModelChoice> {
        // The provider that serves the role's model (explicit `provider::`,
        // then the catalog lookup, then the router's provider).
        let (provider, wire_model) = self.resolve_model_ref(model, &base.provider)?;
        let mut choice = base;
        choice.provider = provider;
        choice.model = wire_model.clone();
        choice.reason = format!("role {role}: {model}");
        choice.confident = true;
        // The role's model has its own window, which the router's choice
        // does not know: leave it unset so the global cap applies.
        choice.context_window = None;
        match self.resolve_provider(&choice) {
            Ok((_, resolved)) if resolved == wire_model => Some(choice),
            _ => {
                tracing::warn!(
                    role,
                    model,
                    "model role did not resolve; falling back to default routing"
                );
                None
            }
        }
    }

    /// The provider serving a model id named by a config setting: the
    /// `provider_lookup` answer only when that provider is registered in
    /// `self.providers`, otherwise `fallback_provider` (the selector's
    /// provider for the turn, as before the lookup existed).
    fn resolve_model_provider(&self, model: &str, fallback_provider: &str) -> String {
        let looked_up = self
            .config
            .provider_lookup
            .as_ref()
            .and_then(|lookup| lookup(model));
        match looked_up {
            Some(provider) if self.providers.contains_key(&provider) => provider,
            Some(provider) => {
                tracing::debug!(
                    model,
                    provider = %provider,
                    "catalog provider is not registered; keeping the turn's provider"
                );
                fallback_provider.to_string()
            }
            None => fallback_provider.to_string(),
        }
    }

    /// Resolve a config model string to `(provider, wire model)`. An explicit
    /// `provider::model` wins when that provider is registered; an
    /// unregistered one is warned about once and the model part resolves as
    /// a bare id. `None` for an unparsable string (warned once): the caller
    /// treats the setting as unresolved.
    pub(crate) fn resolve_model_ref(
        &self,
        spec: &str,
        fallback_provider: &str,
    ) -> Option<(String, String)> {
        let model = match parse_model_ref(spec) {
            Ok(ModelRef::Explicit { provider, model }) if self.providers.contains_key(provider) => {
                return Some((provider.to_string(), model.to_string()));
            }
            Ok(ModelRef::Explicit { provider, model }) => {
                warn_once(
                    format!("unregistered:{spec}"),
                    format!(
                        "model `{spec}` names provider `{provider}`, which is not registered; using the routed provider"
                    ),
                );
                model
            }
            Ok(ModelRef::Bare(model)) => model,
            Err(why) => {
                warn_once(
                    format!("invalid:{spec}"),
                    format!("invalid model setting: {why}"),
                );
                return None;
            }
        };
        Some((
            self.resolve_model_provider(model, fallback_provider),
            model.to_string(),
        ))
    }

    /// Apply a role to a routed `choice` unless the selector is a pin (H7c
    /// precedence: pin > role > router). Returns `choice` unchanged when the
    /// role is unset or does not resolve.
    fn with_role(
        &self,
        choice: crate::ModelChoice,
        role_model: Option<&str>,
        role: &str,
    ) -> crate::ModelChoice {
        match role_model {
            Some(model) if !self.selector.pinned() => self
                .role_choice(choice.clone(), model, role)
                .unwrap_or(choice),
            _ => choice,
        }
    }

    /// The `plan` role, live only while the run phase is `plan`.
    fn plan_role(&self) -> Option<&str> {
        if self.config.phase == Phase::Plan {
            self.config.roles.plan.as_deref()
        } else {
            None
        }
    }

    /// The `critic` role as a reviewer (H7c): one review round on the role's
    /// model when no explicit `reviewer` is configured. Unresolvable = `None`
    /// (today's behaviour: no reviewer).
    pub(crate) fn critic_reviewer(&self, task: &str) -> Option<crate::ReviewerConfig> {
        let model = self.config.roles.critic.clone()?;
        let base = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens: estimate_tokens(task),
            budget_remaining_usd: None,
        });
        self.role_choice(base, &model, "critic")?;
        Some(crate::ReviewerConfig {
            model,
            max_rounds: 1,
        })
    }

    fn resolve_provider(&self, choice: &ModelChoice) -> Result<(Arc<dyn ModelProvider>, String)> {
        if let Some(provider) = self.providers.get(&choice.provider) {
            return Ok((provider.clone(), choice.model.clone()));
        }
        if let Some(provider) = self.providers.get(&self.config.default_provider) {
            tracing::debug!(
                requested = %choice.provider,
                fallback = %self.config.default_provider,
                "selector chose an unregistered provider; using default"
            );
            return Ok((provider.clone(), self.config.default_model.clone()));
        }
        // Reached from a `/model` (or persona) pick whose provider has no
        // key or sign-in on this machine: say so in the user's terms and
        // name the way out, not the engine's internals.
        Err(Error::Config(
            format!("{} is not set up (no API key or sign-in)", choice.provider),
            format!(
                "add one with /auth {}, or pick another model with /model",
                choice.provider
            ),
        ))
    }

    /// Execute one tool call through the registry, converting hard failures
    /// (unknown tool, tool crash) into error outcomes so the model can react
    /// instead of the run dying. Gated tools ([`is_gated`]) pass the
    /// approval gate first (A1): anything short of `ApproveAll` blocks the
    /// execution and hands the model an error outcome it can adapt to.
    /// Build the pre-mutation `Checkpoint` event for a tool call (C1): only
    /// `write`/`edit` are checkpointed in v1 (bash mutations are a documented
    /// limitation — use git). `event_index` is the log position the following
    /// `ToolResult` will occupy, computed from a fresh store load so the
    /// count stays correct across compactions and resumes.
    async fn checkpoint_for(
        &self,
        session_id: SessionId,
        call: &ToolCall,
    ) -> Result<Option<SessionEvent>> {
        if !matches!(call.name.as_str(), "write" | "edit" | "edit_lines") {
            return Ok(None);
        }
        let Some(path) = call.arguments.get("path").and_then(|v| v.as_str()) else {
            return Ok(None);
        };
        // Only paths that resolve inside the working dir are checkpointed
        // (A3): anything else records nothing.
        let Some(resolved) = resolve_inside(&self.config.working_dir, path) else {
            tracing::warn!(path = %path, "checkpoint skipped: path resolves outside the working dir");
            return Ok(None);
        };
        let (prior_content_b64, uncaptured) = match prior_state(&resolved) {
            PriorState::Absent => (None, false),
            PriorState::Captured(encoded) => (Some(encoded), false),
            PriorState::Uncaptured => (None, true),
        };
        // event_count, not load: this runs per mutating tool call, and a
        // full log parse per call compounds over a write-heavy run (2026-11-12
        // audit perf fix).
        let event_index = self.store.event_count(session_id).await? + 1;
        Ok(Some(SessionEvent::Checkpoint {
            path: path.to_string(),
            prior_content_b64,
            event_index,
            uncaptured,
        }))
    }

    /// Record the pre-mutation checkpoint for an allowed call (A3). Called
    /// from `execute_tool` only after the deny and approval gates pass, so a
    /// refused call records nothing.
    async fn record_checkpoint(&self, session_id: SessionId, call: &ToolCall) -> Result<()> {
        if let Some(checkpoint) = self.checkpoint_for(session_id, call).await? {
            self.store.append(session_id, &checkpoint).await?;
        }
        Ok(())
    }

    /// Observe-only `session_start` hook, run once per run before the first
    /// route. A no-op unless configured; never fails the run.
    async fn run_session_start_hook(&self, session_id: SessionId) {
        if let Some(cmd) = self.config.hooks.session_start.as_deref() {
            hooks::run_session_start_hook(
                cmd,
                &session_id.to_string(),
                &self.config.working_dir.display().to_string(),
            )
            .await;
        }
    }

    /// Observe-only `turn_end` hook, run once per model turn after its tools
    /// are dispatched (or after the provider turn when it requested none). A
    /// no-op unless configured; never fails the run and holds no lock.
    async fn run_turn_end_hook(
        &self,
        session_id: SessionId,
        turn: u32,
        model: &str,
        usage: Usage,
        tool_calls: usize,
    ) {
        if let Some(cmd) = self.config.hooks.turn_end.as_deref() {
            let session = session_id.to_string();
            let working = self.config.working_dir.display().to_string();
            hooks::run_turn_end_hook(
                cmd,
                hooks::TurnEndFacts {
                    session_id: &session,
                    working_dir: &working,
                    turn,
                    model,
                    tool_calls: u32::try_from(tool_calls).unwrap_or(u32::MAX),
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                },
            )
            .await;
        }
    }

    /// Dispatch one tool call through the hook pipeline (H1): a `pre_tool`
    /// hook may veto the call (its stderr tail becomes the model-visible
    /// error, fail-closed on hook infrastructure errors), then the tool
    /// executes (which includes the approval gate), then `post_tool`
    /// observes — its failures are logged, never blocking. Note: hooks run
    /// *before* the approval gate inside the tool execution; a vetoed call
    /// never reaches it.
    async fn execute_tool_with_hooks(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        user_typed: bool,
    ) -> Result<(ToolOutcome, bool)> {
        let hook_envs = |exit: Option<u8>| {
            let mut envs: Vec<(String, String)> = vec![
                ("MODRON_TOOL_NAME".to_string(), call.name.clone()),
                (
                    "MODRON_TOOL_ARGS".to_string(),
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string()),
                ),
                ("MODRON_SESSION_ID".to_string(), session_id.to_string()),
            ];
            if let Some(code) = exit {
                envs.push(("MODRON_TOOL_EXIT_CODE".to_string(), code.to_string()));
            }
            envs
        };

        if let Some(pre) = self.config.hooks.pre_tool.clone() {
            let outcome = hooks::run_hook(&pre, &hook_envs(None), hooks::HOOK_TIMEOUT).await?;
            if outcome.blocked {
                return Ok((
                    ToolOutcome::err(format!("blocked by pre_tool hook: {}", outcome.message)),
                    false,
                ));
            }
        }

        // An empty provider id cannot pair start and completion, so it is
        // reported as `None` and consumers fall back to name pairing.
        let call_id = (!call.id.is_empty()).then(|| call.id.clone());
        if let Some(sink) = self.config.on_tool_event.as_ref() {
            sink(ToolActivity::Start {
                name: call.name.clone(),
                call_id: call_id.clone(),
            });
        }
        let (executed, ran) = self.execute_tool(session_id, call, ctx, user_typed).await;
        if let Some(sink) = self.config.on_tool_event.as_ref() {
            sink(ToolActivity::Done {
                name: call.name.clone(),
                is_error: executed.is_error,
                bytes: executed.content.len(),
                call_id,
            });
        }

        if let Some(post) = self.config.hooks.post_tool.clone() {
            let code = u8::from(executed.is_error);
            if let Err(err) =
                hooks::run_hook(&post, &hook_envs(Some(code)), hooks::HOOK_TIMEOUT).await
            {
                tracing::warn!(tool = %call.name, error = %err, "post_tool hook failed (non-blocking)");
            }
        }
        Ok((executed, ran))
    }

    /// The approval policy's verdict for a tool name (A1, A5): the deny list
    /// first (any mode), then the ungated / allow-listed / ApproveAll fast
    /// path, then Ask-with-approver (a prompt), otherwise refused. Pure rules:
    /// model-issued calls and the finish gate both route through here.
    fn admission(&self, name: &str) -> Admission {
        self.admission_under(name, None)
    }

    /// [`Engine::admission`] for one concrete call: the permission rules are
    /// evaluated against its arguments (see `ApprovalPolicy::rules`).
    fn admission_for_call(&self, name: &str, args: &serde_json::Value) -> Admission {
        let verdict = self.config.approvals.rules.evaluate(name, args);
        self.admission_under(name, verdict)
    }

    /// The only gates a user-typed `!` / `!!` command passes (decision 2).
    /// The owner's own hard limits: the deny list and a DENY permission
    /// rule (checked against each `;` / `&&` / `|` segment too, via
    /// `RuleSet::evaluate`). Approval mode, ASK and ALLOW rules, the plan
    /// phase and the approver restrict the model, not the user, so they are
    /// not consulted here. Returns the refusal message, or `None` to run.
    fn user_shell_refusal(&self, name: &str, args: &serde_json::Value) -> Option<String> {
        if self.config.approvals.deny.iter().any(|entry| entry == name) {
            return Some(format!("tool `{name}` denied by configuration (--deny)"));
        }
        match self.config.approvals.rules.evaluate(name, args) {
            Some(verdict) if verdict.effect == RuleEffect::Deny => {
                Some(format!("tool `{name}` denied by rule `{}`", verdict.rule))
            }
            _ => None,
        }
    }

    fn admission_under(&self, name: &str, verdict: Option<Verdict>) -> Admission {
        // `edit_lines` is the same capability as `edit`: an allow or deny
        // entry for `edit` covers both, so an existing `--deny edit` is
        // not bypassed by the anchored variant.
        let listed = |list: &[String]| {
            list.iter()
                .any(|entry| entry == name || (name == "edit_lines" && entry == "edit"))
        };
        if listed(&self.config.approvals.deny) {
            return Admission::Refused(format!("tool `{name}` denied by configuration (--deny)"));
        }
        // Plan phase (H2a): read-only by construction. Checked before the
        // permission rules and the ApproveAll fast path, so no allow rule
        // or mode can lift it. Ungated tools fall through and still run.
        if self.config.phase == Phase::Plan && is_gated(name) {
            return Admission::Refused(PLAN_PHASE_REFUSAL.to_string());
        }
        // Permission rules come after the deny list and before the mode
        // fast path. No verdict, or an `allow` in Deny mode, falls through.
        if let Some(verdict) = verdict {
            match verdict.effect {
                RuleEffect::Deny => {
                    return Admission::Refused(format!(
                        "tool `{name}` denied by rule `{}`",
                        verdict.rule
                    ));
                }
                // Deny mode stays the ceiling: an ask rule never lets a
                // gated tool reach the approver there (falls through to
                // the mode's refusal).
                RuleEffect::Ask
                    if self.config.approvals.mode == ApprovalMode::Deny && is_gated(name) => {}
                RuleEffect::Ask => {
                    // Forced to the approver even when ungated, allow-listed
                    // or ApproveAll. Without an approver it cannot be asked.
                    if self.config.approver.is_some() {
                        return Admission::Ask;
                    }
                    return Admission::Refused(format!(
                        "tool `{name}` requires approval by rule `{}`",
                        verdict.rule
                    ));
                }
                RuleEffect::Allow if self.config.approvals.mode != ApprovalMode::Deny => {
                    return Admission::Run;
                }
                RuleEffect::Allow => {}
            }
        }
        let explicitly_allowed = listed(&self.config.approvals.allow);
        if !is_gated(name)
            || explicitly_allowed
            || self.config.approvals.mode == ApprovalMode::ApproveAll
        {
            return Admission::Run;
        }
        if self.config.approvals.mode == ApprovalMode::Ask && self.config.approver.is_some() {
            // `delegate` starts no prompt of its own (H3b): the child's
            // gated calls are what the approver sees, each tagged with the
            // child's label. Deny entries, deny rules and ask rules have
            // already decided above, so this only lifts the start prompt.
            if name == "delegate" {
                return Admission::Run;
            }
            return Admission::Ask;
        }
        let mode = self.config.approvals.mode;
        tracing::warn!(
            tool = %name,
            mode = ?mode,
            "tool blocked by approval mode — run with --approve-all to allow mutating tools"
        );
        Admission::Refused(approval_block_hint(mode))
    }

    /// Whether the finish gate may run `verify` right now (A5). Uses the
    /// same admission rules as a model-issued call: an Ask decision goes to
    /// the approver, and a refusal or a missing approver skips verification.
    pub(crate) fn finish_gate_may_verify(&self) -> bool {
        match self.admission("verify") {
            Admission::Run => true,
            Admission::Ask => {
                let call = ToolCall {
                    id: "finish-gate-verify".into(),
                    name: "verify".into(),
                    arguments: serde_json::json!({}),
                };
                self.config.approver.as_ref().is_some_and(|approver| {
                    approver(&crate::ApprovalAsk {
                        call: &call,
                        agent: None,
                    })
                })
            }
            Admission::Refused(_) => false,
        }
    }

    /// The interceptor's verdict on a model-issued bash call: `Some` when
    /// the command is plain file IO and the matching tool is registered
    /// (a missing tool, such as `write` in the plan phase, leaves the
    /// command alone).
    fn bash_interception(
        &self,
        args: &serde_json::Value,
    ) -> Option<crate::bash_intercept::Redirect> {
        if !self.config.bash_interceptor {
            return None;
        }
        let command = args.get("command")?.as_str()?;
        let redirect =
            crate::bash_intercept::bash_interception(command, Some(&self.config.working_dir))?;
        self.tools
            .get(redirect.tool())
            .is_some()
            .then_some(redirect)
    }

    /// Execute one call through the approval gate and the pre-mutation
    /// checkpoint. The flag is `true` only when the tool itself ran (A5), so
    /// a refused, unknown or checkpoint-blocked call never arms the finish gate.
    async fn execute_tool(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        user_typed: bool,
    ) -> (ToolOutcome, bool) {
        let Some(tool) = self.tools.get(&call.name).cloned() else {
            let available = self
                .tools
                .specs()
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return (
                ToolOutcome::err(format!(
                    "unknown tool `{}` — available tools: {available}",
                    call.name
                )),
                false,
            );
        };

        // Plain file IO through the shell is pointed at the file tools,
        // before any approval prompt: their diffs are what the user reviews.
        // A redirect costs no turn: plain reads and heredoc writes are
        // served through the file tool itself, and an in-place edit runs
        // (outside Ask mode) with a hint appended to its result.
        let mut hint: Option<&'static str> = None;
        if !user_typed && call.name == "bash" {
            if let Some(redirect) = self.bash_interception(&call.arguments) {
                match self.serve_redirect(session_id, call, ctx, redirect).await {
                    Served::Done(result) => return result,
                    Served::Refuse => return (ToolOutcome::err(redirect.message()), false),
                    Served::RunWithHint(line) => hint = Some(line),
                }
            }
        }

        // Pre-action shell checks (`[tools] preflight`): a command that
        // cannot work is refused before any approval prompt, with one line.
        if !user_typed && call.name == "bash" && self.config.shell_preflight {
            if let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) {
                if let Some(reason) =
                    crate::bash_preflight::preflight(command, &self.config.working_dir)
                {
                    return (
                        ToolOutcome::err(format!("refused before running (preflight): {reason}")),
                        false,
                    );
                }
            }
        }

        // A user-typed command is never prompted: it passes only the
        // owner's hard limits (see `user_shell_refusal`).
        let admission = if user_typed {
            match self.user_shell_refusal(&call.name, &call.arguments) {
                Some(message) => Admission::Refused(message),
                None => Admission::Run,
            }
        } else {
            self.admission_for_call(&call.name, &call.arguments)
        };
        match admission {
            Admission::Run => {}
            Admission::Ask => {
                // Ask mode with an interactive approver (Phase-1c I2): a
                // denial falls through to the block.
                let _ = crate::take_approval_denial();
                let approved =
                    self.config.approver.as_ref().is_some_and(|approver| {
                        approver(&crate::ApprovalAsk { call, agent: None })
                    });
                if !approved {
                    return (
                        ToolOutcome::err(approver_denial_message(crate::take_approval_denial())),
                        false,
                    );
                }
            }
            Admission::Refused(message) => return (ToolOutcome::err(message), false),
        }

        // Pre-mutation checkpoint (D8, A3): taken only now, after the gates
        // allowed the call, in every approval mode. If it cannot be recorded
        // the call fails closed: a write rewind cannot undo must not run.
        if let Err(err) = self.record_checkpoint(session_id, call).await {
            return (
                ToolOutcome::err(format!(
                    "checkpoint not recorded; `{}` did not run: {err}",
                    call.name
                )),
                false,
            );
        }

        // From here the tool runs, whatever it returns: a bash call that
        // wrote before failing has still mutated the workspace.
        let mut outcome = match tool.execute(call.arguments.clone(), ctx).await {
            Ok(outcome) => outcome,
            Err(err) => ToolOutcome::err(format!("tool `{}` failed to run: {err}", call.name)),
        };
        if let Some(line) = hint {
            outcome.content = format!("{line}\n{}", outcome.content);
        }
        (outcome, true)
    }

    /// Carry out an intercepted bash command through the file tool the
    /// model should have used, so the redirect costs no extra turn.
    async fn serve_redirect(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        redirect: crate::bash_intercept::Redirect,
    ) -> Served {
        use crate::bash_intercept::{read_requests, write_payload, Redirect};
        let Some(command) = call.arguments.get("command").and_then(|c| c.as_str()) else {
            return Served::Refuse;
        };
        let wd = Some(self.config.working_dir.as_path());
        let sub = |name: &str, arguments: serde_json::Value| ToolCall {
            id: format!("{}-{name}", call.id),
            name: name.to_string(),
            arguments,
        };
        match redirect {
            Redirect::Read => {
                let Some(requests) = read_requests(command, wd) else {
                    // `tail`, `head -c`: no exact `read` equivalent.
                    return Served::RunWithHint(READ_HINT);
                };
                let many = requests.len() > 1;
                let (mut parts, mut is_error, mut ran) = (Vec::new(), false, false);
                for request in &requests {
                    let mut args = serde_json::json!({ "path": request.path });
                    if let Some(limit) = request.limit {
                        args["limit"] = serde_json::json!(limit);
                    }
                    let (outcome, did_run) =
                        Box::pin(self.execute_tool(session_id, &sub("read", args), ctx, false))
                            .await;
                    is_error |= outcome.is_error;
                    ran |= did_run;
                    parts.push(if many {
                        format!("==> {} <==\n{}", request.path, outcome.content)
                    } else {
                        outcome.content
                    });
                }
                let content = format!("{READ_HINT}\n{}", parts.join("\n"));
                let outcome = if is_error {
                    ToolOutcome::err(content)
                } else {
                    ToolOutcome::ok(content)
                };
                Served::Done((outcome, ran))
            }
            Redirect::Write => {
                let Some((path, content)) = write_payload(command, wd) else {
                    return Served::Refuse;
                };
                let args = serde_json::json!({
                    "path": path, "content": content, "overwrite": true
                });
                let (mut outcome, ran) =
                    Box::pin(self.execute_tool(session_id, &sub("write", args), ctx, false)).await;
                // A refusal (read gate, approval) is returned as it is.
                if ran && !outcome.is_error {
                    outcome.content = format!("{WRITE_HINT}\n{}", outcome.content);
                }
                Served::Done((outcome, ran))
            }
            Redirect::Edit => {
                // Ask mode keeps the refusal: the user should see a diff in
                // the approval. Elsewhere bash reports the changed files.
                match self.admission_for_call(&call.name, &call.arguments) {
                    Admission::Run => Served::RunWithHint(EDIT_HINT),
                    _ => Served::Refuse,
                }
            }
        }
    }

    /// Run one user-issued `!command` (or private `!!command`) in the
    /// session's workspace (PARITY-C, decision 1 and 2 of PLAN.md 10.2a).
    ///
    /// The command is a `bash` call built from the user's text. It runs
    /// through the sandbox policy, the bash timeout, the output cap, the
    /// pre_tool and post_tool hooks and the pre-mutation checkpoint, like a
    /// model call. It does NOT go through the approval gate: no approval
    /// mode, approver, ASK rule or plan phase applies. It is refused only by
    /// the owner's hard limits (see [`Engine::user_shell_refusal`]), a
    /// vetoing pre_tool hook, a missing bash tool or an empty command. A
    /// refused command persists nothing. A command that ran is persisted as
    /// a `UserShell` event; `private` ones are never sent to the model.
    /// The finish gate is not armed: no model run is in progress.
    pub async fn run_user_shell(
        &self,
        session_id: SessionId,
        command: &str,
        private: bool,
    ) -> Result<UserShellOutcome> {
        let command = command.trim();
        if command.is_empty() {
            return Ok(UserShellOutcome::refused("usage: !<shell command>"));
        }
        // A handed-off session takes no `!` command either: the log would
        // diverge from the host that owns it now (C6c).
        if let Ok(stored) = self.store.load(session_id).await {
            if let Some(refusal) = crate::handoff::run_refusal(session_id, &stored) {
                return Err(Error::Session(refusal));
            }
        }
        if self.tools.get("bash").is_none() {
            return Ok(UserShellOutcome::refused(
                "no `bash` tool is registered; shell passthrough needs it",
            ));
        }
        let args = serde_json::json!({ "command": command });
        // Checked before any hook runs, so a refused command never reaches
        // the hook either. `execute_tool` repeats the same check.
        if let Some(reason) = self.user_shell_refusal("bash", &args) {
            return Ok(UserShellOutcome::refused(reason));
        }
        let call = ToolCall {
            id: format!("user-shell-{}", uuid::Uuid::new_v4()),
            name: "bash".into(),
            arguments: args,
        };
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.clone())),
            session_id: Some(session_id),
        };
        // `ran` is false for every refusal (a pre_tool veto, the gate, a
        // failed checkpoint), so only a command that really executed is
        // persisted.
        let (outcome, ran) = match self
            .execute_tool_with_hooks(session_id, &call, &ctx, true)
            .await
        {
            Ok(pair) => pair,
            Err(err) => (ToolOutcome::err(err.to_string()), false),
        };
        if !ran {
            return Ok(UserShellOutcome::refused(outcome.content));
        }
        let output = cap_user_shell_output(&outcome.content);
        self.store
            .append(
                session_id,
                &SessionEvent::UserShell {
                    command: command.to_string(),
                    output: output.clone(),
                    is_error: outcome.is_error,
                    private,
                },
            )
            .await?;
        Ok(UserShellOutcome {
            allowed: true,
            output,
            is_error: outcome.is_error,
            refused_reason: None,
        })
    }

    /// Whether the autocompaction trigger fires before this turn (X1): never
    /// on the first turn, only when the policy is enabled, under context
    /// pressure (estimate > `threshold_frac × max_input_tokens`), and past
    /// the min-interval since the last compaction.
    /// Compaction trigger against an effective cap (Phase 5i): the selected
    /// model's window, not the global config cap.
    fn should_compact_with_cap(
        &self,
        turns: u32,
        turns_since_compaction: u32,
        context_tokens: u64,
        effective_cap: u64,
    ) -> bool {
        let policy = &self.config.compaction;
        policy.enabled
            && turns > 0
            && turns_since_compaction >= policy.min_interval_turns
            && (context_tokens as f64) > policy.threshold_frac * (effective_cap as f64)
    }

    /// Pre-flight estimate of the tokens the next provider call will see:
    /// system prompt + tool schemas + full transcript (incl. tool-call JSON).
    /// Run one finish-gate check at a natural end-of-run.
    ///
    /// Returns `true` when the run must CONTINUE (verification failed and
    /// rounds remain — the failure output was appended to `transcript` as a
    /// user message and persisted), `false` when the run may end. The gate
    /// disarms (`mutated` cleared) on a passing verification, and is skipped
    /// when the previous turn already ended with a passing `verify` call (no
    /// duplicate suite runs). Harness-initiated: direct tool execution, no
    /// approval prompt or hook veto; round bound is per-run (resume grants a
    /// fresh bound).
    async fn run_finish_gate(
        &self,
        session_id: SessionId,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        // Plan phase (H2a) is read-only and ends with a recorded plan, not a
        // verified change: no verify, self-check or escalation runs.
        if self.config.phase == Phase::Plan {
            return Ok(false);
        }
        if !state.mutated_this_run {
            return Ok(false);
        }
        let Some(verify_tool) = self.tools.get("verify") else {
            // No verify tool: the self-check fallback (when enabled) forces
            // ONE requirements-checklist turn — the model re-reads the task
            // and verifies each concrete detail against the environment
            // before ending. Targets the lucky-pass class (config formats,
            // exact names/passwords/ports) without needing a test command.
            // At most one self-check per run (A6). No verification runs on
            // this path, so the gate disarms here: nothing can "still fail",
            // and the failure note and escalation (both verify-only) stay off.
            if !self.config.self_check_on_finish || state.self_check_sent {
                return Ok(false);
            }
            // An independent review replaces the same-context self-check
            // (one fresh reviewer beats the author re-reading its own work).
            if self.config.review_independent {
                return Ok(false);
            }
            // A passing test/check/build command ran after the last
            // mutation: the model already verified, so the forced
            // checklist turn would only repeat the work.
            if state.passing_check_since_mutation {
                state.mutated_this_run = false;
                return Ok(false);
            }
            state.self_check_sent = true;
            state.self_check_turn_pending = true;
            state.self_check_reply_open = true;
            state.mutated_this_run = false;
            let feedback = Message::user(
                "Before finishing: silently re-check the ORIGINAL task instruction against \
                 the work — file paths, exact names, passwords, ports, config locations \
                 and formats, expected content. Use tools only if something is unverified. \
                 If everything matches, reply with ONE short line (no table, no list, no \
                 recap). Fix any mismatch you find, then say only what you fixed.",
            );
            self.store
                .append(
                    session_id,
                    &SessionEvent::Message {
                        parent_id: None,
                        message: feedback.clone(),
                    },
                )
                .await?;
            state.transcript.push(feedback);
            return Ok(true);
        };
        if state.verify_rounds >= MAX_VERIFY_ROUNDS {
            // Bound exhausted: let the run end, but never silently.
            state.answer = format!(
                "{}\n\n[verification still failing after {MAX_VERIFY_ROUNDS} rounds — see transcript]",
                state.answer
            )
            .trim()
            .to_string();
            return Ok(false);
        }
        // Skip when the previous dispatch already ended with a passing
        // verify (the model showed its evidence — no duplicate suite run).
        if state.last_dispatch_ended_with_passing_verify {
            state.mutated_this_run = false;
            return Ok(false);
        }
        // A5: the harness runs verify only where the approval policy would
        // let the model run it (same admission rules as a model-issued call).
        // Otherwise the gate stands down, the skip is stated, and the run ends.
        if !self.finish_gate_may_verify() {
            tracing::warn!("finish gate skipped verification: verify is not permitted");
            state.mutated_this_run = false;
            state.answer = format!(
                "{}\n\n[verification skipped: verify is not permitted in this approval mode]",
                state.answer
            )
            .trim()
            .to_string();
            return Ok(false);
        }
        state.verify_rounds += 1;
        let ctx = ToolCtx {
            sandbox: self.config.sandbox,
            working_dir: self.config.working_dir.clone(),
            engine: Some(Arc::new(self.clone())),
            session_id: None,
        };
        let outcome = verify_tool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap_or_else(|err| ToolOutcome::err(err.to_string()));
        tracing::info!(
            round = state.verify_rounds,
            passed = !outcome.is_error,
            "finish gate verification"
        );
        let passed = !outcome.is_error;
        state.run_facts.verify_ran = true;
        state.run_facts.verify_passed = Some(passed);
        // Persisted as a user message (not an orphan ToolResult): resume and
        // compaction rebuild transcripts from the event log and an unpaired
        // Role::Tool breaks provider request building.
        let feedback = Message::user(if passed {
            format!("Verification passed:\n{}", outcome.content)
        } else {
            format!(
                "The verification command failed:\n{}\nFix the failures, then finish — the harness will re-run verification.",
                outcome.content
            )
        });
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: feedback.clone(),
                },
            )
            .await?;
        state.transcript.push(feedback);
        if passed {
            state.mutated_this_run = false;
            return Ok(false);
        }
        Ok(true)
    }

    /// Independent reviewer pass (H4a) and claim checks (H4b) at normal run
    /// completion. Returns `true` when NeedsFix findings were queued as a
    /// user message and the loop must continue; `false` ends the run
    /// normally. A reviewer error never fails the run: every such path
    /// records `Skipped`. Claim findings never extend the run: a claim-driven
    /// NeedsFix is recorded, but only the reviewer's own verdict queues a
    /// feedback round.
    async fn review_round(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
    ) -> Result<bool> {
        let claims = self.run_claim_findings(state);
        // An explicit reviewer wins over the `critic` role (H7c).
        let reviewer = self
            .config
            .reviewer
            .clone()
            .or_else(|| self.critic_reviewer(task))
            .or_else(|| {
                // `[review] independent` with no reviewer model: the lead
                // model reviews (empty model = the parent's routing).
                self.config
                    .review_independent
                    .then(crate::ReviewerConfig::default)
            })
            .map(|mut r| {
                if let Some(rounds) = self.config.review_max_rounds {
                    r.max_rounds = rounds;
                }
                r
            });
        let Some(reviewer) = reviewer else {
            self.record_claims_only(session_id, claims).await?;
            return Ok(false);
        };
        let Some(reviewed) = self
            .run_reviewer(session_id, task, state, &reviewer)
            .await?
        else {
            self.record_claims_only(session_id, claims).await?;
            return Ok(false);
        };
        let reviewer_verdict = reviewed.verdict;
        let (verdict, findings) = review::merge_claims(reviewer_verdict, reviewed.findings, claims);
        self.record_review(session_id, verdict, findings.clone(), &reviewed.model)
            .await?;

        // Feedback only while the round bound, the turn headroom and the
        // budgets all leave the loop able to service the fix.
        let can_feed_back = reviewer_verdict == ReviewVerdict::NeedsFix
            && state.review_feedback_rounds < reviewer.max_rounds
            && state.turns < self.config.max_turns
            && !state.governor.exceeded()
            && !self
                .config
                .max_cost_usd
                .is_some_and(|cap| state.spend_usd > cap);
        if !can_feed_back {
            return Ok(false);
        }
        state.review_feedback_rounds += 1;
        // Persisted as a user message, like the finish gate's feedback.
        let feedback = Message::user(review::feedback_message(&findings));
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: feedback.clone(),
                },
            )
            .await?;
        state.transcript.push(feedback);
        Ok(true)
    }

    /// Record the claim checks alone, under model `rules`, when no reviewer
    /// result is recorded. No claim findings records nothing.
    async fn record_claims_only(
        &self,
        session_id: SessionId,
        claims: Vec<modron_types::Finding>,
    ) -> Result<()> {
        if claims.is_empty() {
            return Ok(());
        }
        let (verdict, findings) = review::merge_claims(ReviewVerdict::Pass, Vec::new(), claims);
        self.record_review(session_id, verdict, findings, "rules")
            .await
    }

    /// Claim checks (H4b) on the final answer. Only runs once a file-mutating
    /// tool ran; a read-only answer makes no claim this check cares about.
    fn run_claim_findings(&self, state: &RunLoopState) -> Vec<modron_types::Finding> {
        if !state.ran_file_mutation {
            return Vec::new();
        }
        review::claim_findings(&state.answer, &state.run_facts)
    }

    /// One tool-less model turn for team mode (V3): the plan call and the
    /// reviewer pass on the merged diff. `role_model` (a configured model id)
    /// resolves through [`Self::role_choice`]; `None` routes by `action`. The
    /// result is the text, its usage and its model, or `None` when the model
    /// does not resolve or the provider fails (the caller records a skip).
    pub(crate) async fn team_turn(
        &self,
        task: &str,
        action: ActionKind,
        role: &str,
        role_model: Option<&str>,
        system: &str,
        prompt: String,
    ) -> Option<(String, Usage, String)> {
        let base = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action,
            context_tokens: estimate_tokens(system) + estimate_tokens(&prompt),
            budget_remaining_usd: None,
        });
        let choice = match role_model {
            Some(model) => self.role_choice(base, model, role)?,
            None => base,
        };
        let (provider, model) = self.resolve_provider(&choice).ok()?;
        let request = Arc::new(TurnRequest {
            model: model.clone(),
            system: system.to_string(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: MAX_OUTPUT_TOKENS,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        });
        match provider.turn(request).await {
            Ok(response) => Some((response.text, response.usage, model)),
            Err(err) => {
                tracing::warn!(error = %err, role, "team turn failed; stage skipped");
                None
            }
        }
    }

    /// The reviewer call (H4a). `None` when no review applies (wrong phase,
    /// nothing mutated, verification given up, budget exhausted). Otherwise
    /// the outcome to record; `Skipped` whenever the review could not run.
    async fn run_reviewer(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
        reviewer: &crate::ReviewerConfig,
    ) -> Result<Option<ReviewedDiff>> {
        // Build phase only, and only after a file-mutating tool actually ran.
        let changed_files =
            state.ran_file_mutation || (self.config.review_independent && state.delegated_work);
        if self.config.phase != Phase::Build || !changed_files {
            return Ok(None);
        }
        // The finish gate gave up with verification still failing: the
        // escalation owns that outcome, the reviewer does not run.
        if state.mutated_this_run && state.verify_rounds >= MAX_VERIFY_ROUNDS {
            return Ok(None);
        }
        // Abnormal stops never get a review: budget, spend cap, and no
        // turn headroom left to service a feedback round.
        if state.governor.exceeded()
            || state.turns >= self.config.max_turns
            || self
                .config
                .max_cost_usd
                .is_some_and(|cap| state.spend_usd > cap)
        {
            return Ok(None);
        }

        // Only the model part of `provider::model` reaches the wire and the
        // records; the provider is resolved below.
        let model = model_part(&reviewer.model).to_string();
        let Some(diff) = self.collect_review_diff().await else {
            return Ok(Some(ReviewedDiff::skipped(model)));
        };

        if self.config.review_independent {
            return self
                .run_independent_reviewer(session_id, task, state, reviewer, &diff)
                .await;
        }

        // Provider resolution mirrors the escalation turn: the reviewer model's
        // provider (explicit, catalog, else the selector's), the model swapped
        // in; a model that does not resolve to itself is not silently run
        // elsewhere (Skipped).
        let prompt = review::build_review_prompt(task, &diff);
        let context_tokens = estimate_tokens(review::REVIEWER_SYSTEM) + estimate_tokens(&prompt);
        let mut choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        let Some((provider_id, _)) = self.resolve_model_ref(&reviewer.model, &choice.provider)
        else {
            return Ok(Some(ReviewedDiff::skipped(model.clone())));
        };
        choice.provider = provider_id;
        choice.model = model.clone();
        choice.reason = format!("review: independent reviewer → {model}");
        choice.confident = true;
        let (provider, _) = match self.resolve_provider(&choice) {
            Ok(resolved) if resolved.1 == model => resolved,
            _ => {
                tracing::warn!(model = %model, "reviewer model did not resolve; review skipped");
                return Ok(Some(ReviewedDiff::skipped(model.clone())));
            }
        };

        // ONE tool-less call. Its usage is counted like any other turn.
        let request = Arc::new(TurnRequest {
            model: model.clone(),
            system: review::REVIEWER_SYSTEM.to_string(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            max_tokens: MAX_OUTPUT_TOKENS,
            // Reviewer stays on the provider default (H7a): an independent
            // check must not inherit the main run's thinking budget.
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        });
        tracing::info!(provider = provider.id(), model = %model, "review turn: independent reviewer");
        let turn_started = std::time::Instant::now();
        let response = match provider.turn(request).await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(error = %err, "review turn failed; review skipped");
                return Ok(Some(ReviewedDiff::skipped(model.clone())));
            }
        };

        state.turns += 1;
        state.governor.feed_turn(response.usage);
        add_usage(&mut state.total, &response.usage);
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let turn_cost = self.turn_cost_usd(&model, &response.usage);
        state.spend_usd += turn_cost;
        self.store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: provider.id().to_string(),
                    model: model.clone(),
                    prompt_hash: None,
                    latency_ms: Some(turn_started.elapsed().as_millis() as u64),
                    cost_usd: Some(turn_cost),
                    usage: Some(response.usage),
                    verifier: None,
                    failure_label: None,
                },
            )
            .await?;

        let (verdict, findings) = review::parse_review(&response.text);
        Ok(Some(ReviewedDiff {
            verdict,
            findings,
            model,
        }))
    }

    /// Independent review (`[review] independent`): one fresh-context child
    /// run that sees the task, the full diff and the spec files, with
    /// read-only tools and a test-only bash. Its usage joins the run totals
    /// under `review (model)`. Every failure records `Skipped`.
    async fn run_independent_reviewer(
        &self,
        session_id: SessionId,
        task: &str,
        state: &mut RunLoopState,
        reviewer: &crate::ReviewerConfig,
        diff: &str,
    ) -> Result<Option<ReviewedDiff>> {
        // Tokens left in the run's budget; a review must fit in what remains.
        let remaining = self
            .config
            .max_total_tokens
            .saturating_sub(state.total.total());
        let budget = remaining.min(INDEPENDENT_REVIEW_MAX_TOKENS);
        let label_model = if reviewer.model.is_empty() {
            self.selector
                .select(&SelectRequest {
                    task: task.to_string(),
                    action: ActionKind::Chat,
                    context_tokens: 1_000,
                    budget_remaining_usd: None,
                })
                .model
        } else {
            model_part(&reviewer.model).to_string()
        };
        if budget < INDEPENDENT_REVIEW_MIN_TOKENS {
            tracing::warn!(
                remaining,
                "independent review skipped: token budget nearly spent"
            );
            return Ok(Some(ReviewedDiff::skipped(label_model)));
        }

        // Persona: the reviewer's system prompt and, when a review model is
        // set, its provider and wire model.
        let mut persona = crate::PersonaSpec {
            system: Some(review::INDEPENDENT_REVIEWER_SYSTEM.to_string()),
            max_turns: Some(INDEPENDENT_REVIEW_MAX_TURNS),
            ..crate::PersonaSpec::default()
        };
        if !reviewer.model.is_empty() {
            let base = self.selector.select(&SelectRequest {
                task: task.to_string(),
                action: ActionKind::Chat,
                context_tokens: 1_000,
                budget_remaining_usd: None,
            });
            let Some((provider_id, wire)) = self.resolve_model_ref(&reviewer.model, &base.provider)
            else {
                return Ok(Some(ReviewedDiff::skipped(label_model)));
            };
            persona.model = Some(wire);
            persona.provider = Some(provider_id);
        }

        let specs = self.collect_spec_docs(task, diff);
        let prompt =
            review::build_independent_prompt(task, diff, &review::render_spec_context(&specs));
        tracing::info!(model = %label_model, "review turn: independent reviewer (fresh context)");
        // Boxed: the review child runs a whole engine loop (a recursive future).
        let child = Box::pin(crate::subagent::review_child(
            self, &prompt, &persona, budget,
        ));
        let report = match child.await {
            Ok(report) if !report.killed => report,
            Ok(_) | Err(_) => {
                tracing::warn!("independent review failed; review skipped");
                return Ok(Some(ReviewedDiff::skipped(label_model)));
            }
        };

        let model = if report.model.is_empty() {
            label_model
        } else {
            report.model.clone()
        };
        let usage = report.usage;
        state.turns += 1;
        state.governor.feed_turn(usage);
        add_usage(&mut state.total, &usage);
        state.spend_usd += report.spend_usd;
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: format!("review ({model})"),
                    usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let (verdict, findings) = review::parse_independent_review(&report.brief);
        Ok(Some(ReviewedDiff {
            verdict,
            findings,
            model,
        }))
    }

    /// Spec and contract texts for the independent reviewer: files the task
    /// or the diff names (`SPEC.md`, `MIGRATION.md`), then the doc comment at
    /// the top of each changed file. Paths are confined to the working
    /// directory, symlinks are not followed, and the total is capped.
    fn collect_spec_docs(&self, task: &str, diff: &str) -> Vec<review::SpecDoc> {
        let dir = &self.config.working_dir;
        let changed = review::changed_paths(diff);
        let mut docs = Vec::new();
        for path in review::referenced_spec_paths(task, diff) {
            // A changed doc is already in the diff.
            if changed.contains(&path) {
                continue;
            }
            if let Some(text) = read_confined_text(dir, &path, review::SPEC_DOC_MAX_BYTES) {
                docs.push(review::SpecDoc { path, text });
            }
        }
        for path in changed.iter().take(INDEPENDENT_REVIEW_DOC_FILES) {
            if let Some(text) = read_confined_text(dir, path, 8 * review::SPEC_DOC_MAX_BYTES) {
                let head = review::top_doc_comment(&text, 1_500);
                if !head.is_empty() {
                    docs.push(review::SpecDoc {
                        path: format!("{path} (top doc comment)"),
                        text: head,
                    });
                }
            }
        }
        docs
    }

    /// Append one `Review` event (H4a).
    async fn record_review(
        &self,
        session_id: SessionId,
        verdict: ReviewVerdict,
        findings: Vec<modron_types::Finding>,
        model: &str,
    ) -> Result<()> {
        self.store
            .append(
                session_id,
                &SessionEvent::Review {
                    verdict,
                    findings,
                    model: model.to_string(),
                },
            )
            .await
    }

    /// The diff the reviewer sees: the injected source when configured,
    /// else `git diff --no-color` in the working dir. Empty means no review.
    async fn collect_review_diff(&self) -> Option<String> {
        let diff = match &self.config.review_diff_source {
            Some(source) => (source.as_ref())().map(truncate_review_diff),
            None => git_diff_text(&self.config.working_dir).await,
        }?;
        (!diff.trim().is_empty()).then_some(diff)
    }

    /// ONE best-effort escalation turn after the finish gate exhausted its
    /// feedback rounds (`escalate_on_check_failure` set): the configured
    /// model re-checks every concrete requirement and its answer REPLACES
    /// the run answer on success. Every failure mode degrades to "keep the
    /// pre-escalation answer" (warned, `Ok` returned) — the gate's give-up
    /// note in `answer` is already an honest end state, so a failed
    /// escalation must never destroy it, let alone fail the run.
    ///
    /// Shape mirrors [`Self::run_compaction`]: a harness-initiated model
    /// call outside the main loop (plain `provider.turn`, full usage
    /// accounting by the caller's locals). Tool-less by design: a single
    /// turn cannot service tool calls it provokes, and a persisted
    /// assistant message with unanswered tool_calls would break provider
    /// request building on resume (the same orphan-record concern that
    /// keeps the gate's feedback a user message).
    ///
    /// Store errors propagate (infrastructure — the run is already broken);
    /// provider/resolution failures are swallowed here.
    async fn run_escalation_turn(
        &self,
        session_id: SessionId,
        task: &str,
        system: &str,
        state: &mut RunLoopState,
    ) -> Result<()> {
        let escalation_model = self
            .config
            .escalate_on_check_failure
            .clone()
            .ok_or_else(|| {
                Error::Config(
                    "escalation turn requested without `escalate_on_check_failure`".into(),
                    "set `escalate_on_check_failure` in the engine config".into(),
                )
            })?;

        // The escalation model's provider (explicit `provider::`, catalog,
        // else the selector's for a Chat action), then the usual
        // resolve_provider ladder. Unresolvable = keep the pre-escalation
        // answer, as every other escalation failure does.
        let context_tokens = estimate_context_tokens(system, &[], &state.transcript);
        let mut choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Chat,
            context_tokens,
            budget_remaining_usd: self
                .config
                .max_cost_usd
                .map(|cap| (cap - state.spend_usd).max(0.0)),
        });
        let Some((provider_id, escalation_wire)) =
            self.resolve_model_ref(&escalation_model, &choice.provider)
        else {
            return Ok(());
        };
        choice.provider = provider_id;
        choice.model = escalation_wire.clone();
        choice.reason = format!(
            "escalation: verification failed after {MAX_VERIFY_ROUNDS} rounds → {escalation_model}"
        );
        choice.confident = true;
        let (provider, model) = self.resolve_provider(&choice)?;
        // resolve_provider's fallback swaps the MODEL when the selector's
        // provider is unregistered — an escalation that silently runs on
        // default_model would lie about "the escalation model re-checked
        // this". Abort the escalation instead; the old answer survives.
        if model != escalation_wire {
            tracing::warn!(
                requested = %escalation_model,
                resolved = %model,
                "escalation model did not resolve; keeping the pre-escalation answer"
            );
            return Ok(());
        }

        self.store
            .append(
                session_id,
                &SessionEvent::ModelSelected {
                    model: model.clone(),
                    reason: choice.reason.clone(),
                    action: Some(format!("{:?}", ActionKind::Chat)),
                    context_tokens: Some(context_tokens),
                },
            )
            .await?;

        // Handoff to the escalated model, persisted as a user message (the
        // gate's feedback pattern): resume and compaction rebuild the
        // transcript from the event log, so the escalation's context must
        // live in a `Message` event, not in a transient.
        let handoff = Message::user(format!(
            "Verification failed after {MAX_VERIFY_ROUNDS} feedback rounds. This run is \
             escalated to `{model}` for one re-check: re-read the ORIGINAL task and verify \
             every concrete requirement against the evidence above, then give the corrected \
             final answer."
        ));
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: handoff.clone(),
                },
            )
            .await?;
        state.transcript.push(handoff);

        let (messages, uncached_tail) = self.turn_messages(state);
        let request = std::sync::Arc::new(TurnRequest {
            model: model.clone(),
            system: format!("{system}{ESCALATION_SYSTEM_ADDENDUM}"),
            messages,
            // No tools: see the doc comment — a tool call the harness
            // cannot service must not be provoked.
            tools: Vec::new(),
            max_tokens: MAX_OUTPUT_TOKENS,
            effort: self.config.effort,
            reasoning_summary: self.config.reasoning_summary,
            uncached_tail,
        });
        tracing::info!(
            provider = provider.id(),
            model = %model,
            "escalation turn: re-checking after verification failure"
        );
        let turn_started = std::time::Instant::now();
        // Best-effort by contract: a provider failure keeps the
        // pre-escalation answer (which already carries the gate's give-up
        // note) and ends the run — never a failed run for a bonus turn.
        let response = match provider.turn(request).await {
            Ok(response) => response,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "escalation turn failed; keeping the pre-escalation answer"
                );
                return Ok(());
            }
        };

        // Honest accounting to the token: the escalation's usage joins the
        // governor, the run totals, the event log and the USD spend exactly
        // like a main-loop turn (compaction precedent).
        state.turns += 1;
        state.governor.feed_turn(response.usage);
        add_usage(&mut state.total, &response.usage);
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;
        if !state.models_used.contains(&model) {
            state.models_used.push(model.clone());
        }
        let turn_cost = self.turn_cost_usd(&model, &response.usage);
        state.spend_usd += turn_cost;
        self.store
            .append(
                session_id,
                &SessionEvent::TurnTrace {
                    turn: state.turns,
                    harness_version: env!("CARGO_PKG_VERSION").to_string(),
                    provider: provider.id().to_string(),
                    model: model.clone(),
                    // No prompt hash: the one-off system addendum breaks the
                    // stable-prefix contract the hash audits — recording a
                    // divergent hash would read as a cache bug, not the
                    // exceptional turn it is.
                    prompt_hash: None,
                    latency_ms: Some(turn_started.elapsed().as_millis() as u64),
                    cost_usd: Some(turn_cost),
                    usage: Some(response.usage),
                    verifier: None,
                    failure_label: None,
                },
            )
            .await?;

        // Record the escalated answer as the assistant message it stands
        // for (transcript stays rebuildable from the log).
        let assistant = Message {
            role: Role::Assistant,
            content: response.text.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
            provider_blocks: response.provider_blocks.clone(),
        };
        self.store
            .append(
                session_id,
                &SessionEvent::Message {
                    parent_id: None,
                    message: assistant.clone(),
                },
            )
            .await?;
        state.transcript.push(assistant);

        // An empty escalation is no replacement: models that refuse or
        // truncate yield "" and the honest give-up note must survive it.
        if response.text.trim().is_empty() {
            tracing::warn!("escalation turn returned no text; keeping the pre-escalation answer");
            return Ok(());
        }
        state.answer = response.text;
        Ok(())
    }

    /// Execute one model tool call, reusing a speculative result computed
    /// mid-stream when (tool, args) match exactly. The deny list is
    /// re-checked here: a result speculated before the dispatch must never
    /// smuggle a denied tool's output into the transcript.
    async fn dispatch_tool_call(
        &self,
        session_id: SessionId,
        call: &ToolCall,
        ctx: &ToolCtx,
        speculative: &std::collections::HashMap<String, ToolOutcome>,
        speculation_ok: bool,
    ) -> (ToolOutcome, bool) {
        // `speculation_ok` is false when a file-mutating call precedes this
        // one in the same turn: the mid-stream result may be stale.
        if speculation_ok
            && speculative::SPECULATIVE_TOOLS.contains(&call.name.as_str())
            && !self.config.approvals.deny.iter().any(|d| d == &call.name)
        {
            if let Some(outcome) = speculative.get(&speculative::speculative_key(call)) {
                // The empty error is the driver's placeholder: a task that
                // panicked before overwriting it must NOT feed the model an
                // empty tool result - fall through and execute for real
                // (cycle-2 audit M6).
                if !(outcome.is_error && outcome.content.is_empty()) {
                    tracing::info!(tool = %call.name, "speculative hit: reuse mid-stream result");
                    // Speculation only covers read-only tools, so nothing
                    // mutated here.
                    return (outcome.clone(), false);
                }
                tracing::warn!(tool = %call.name, "speculative placeholder left by a panicked task - re-executing");
            }
        }
        self.execute_tool_with_hooks(session_id, call, ctx, false)
            .await
            .unwrap_or_else(|err| (ToolOutcome::err(err.to_string()), false))
    }

    /// One compaction pass (X1, PLAN.md §4.10): load the session's events,
    /// render everything older than the policy tail
    /// ([`compact::older_transcript_text`]), summarize it with a routed
    /// cheap-model call (`ActionKind::Summarize`, small output cap, no
    /// tools), cap the summary ([`compact::cap_summary`]), append the
    /// `Compaction` event plus its `Usage` event, and return the rebuilt
    /// transcript: `[compact state] + recent tail verbatim`.
    ///
    /// Bitmap compaction (additive): when the policy allows it and
    /// `next_model` — the model selected for the turn AFTER the compaction —
    /// is vision-capable, the same older-transcript text is also rendered as
    /// one pixel-font PNG and attached to the compact-state message, so the
    /// model reads the full pruned history from a single image instead of
    /// the lossy summary alone. The text summary is always kept.
    ///
    /// `Ok(None)` means there was nothing older than the tail to summarize —
    /// no provider call, no events, no interval reset. The caller feeds the
    /// returned usage into the budget governor and run totals.
    async fn run_compaction(
        &self,
        session_id: SessionId,
        task: &str,
        next_model: &str,
    ) -> Result<Option<CompactionOutcome>> {
        let events = self.rewound_events(session_id).await?;
        self.compact_events(session_id, task, &events, next_model)
            .await
    }

    /// The session's event log as a resume sees it: the rewind view applied,
    /// so a rewound range is never summarized back into context.
    async fn rewound_events(&self, session_id: SessionId) -> Result<Vec<SessionEvent>> {
        let events = self.store.load(session_id).await?;
        Ok(rewind_view(
            &events,
            self.config.resume_from_event,
            self.config.resume_skip_end,
            &self.config.resume_skip_ranges,
        )
        .into_owned())
    }

    /// The shared compaction routine (autocompaction and `compact_session`):
    /// summarize everything in `events` older than the kept tail, persist the
    /// `Compaction` and `Usage` events, and return the rebuilt transcript.
    /// `events` is the rewound log. `Ok(None)` writes nothing and calls no
    /// provider when there is nothing older than the tail.
    async fn compact_events(
        &self,
        session_id: SessionId,
        task: &str,
        events: &[SessionEvent],
        next_model: &str,
    ) -> Result<Option<CompactionOutcome>> {
        let (older, tail) = compact::split_older_tail(events, self.config.compaction.tail_messages);
        let summarized_count = older
            .iter()
            .filter(|event| is_transcript_item(event))
            .count();
        if summarized_count == 0 {
            tracing::debug!(session = %session_id, "compaction skipped: nothing older than the tail");
            return Ok(None);
        }
        let summarized_events = u32::try_from(summarized_count).unwrap_or(u32::MAX);
        // Only what the previous compaction did not already cover (A7),
        // capped so the summarizer request cannot outgrow its window.
        let older_text =
            compact::incremental_transcript_text(events, self.config.compaction.tail_messages);

        // Route the summarization (cheap model for Summarize per PLAN §4.3).
        let choice = self.selector.select(&SelectRequest {
            task: task.to_string(),
            action: ActionKind::Summarize,
            context_tokens: estimate_tokens(&older_text),
            budget_remaining_usd: None,
        });
        let choice = self.with_role(choice, self.config.roles.summary.as_deref(), "summary");
        let (provider, model) = self.resolve_provider(&choice)?;

        let request = std::sync::Arc::new(TurnRequest {
            model: model.clone(),
            system: compact::summarizer_prompt().to_string(),
            messages: vec![Message::user(older_text.as_str())],
            tools: Vec::new(),
            max_tokens: COMPACTION_MAX_OUTPUT_TOKENS,
            // Summarizer stays on the provider default (H7a).
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        });
        tracing::info!(
            provider = provider.id(),
            model = %model,
            summarized_events,
            "compaction turn: summarizing older transcript"
        );
        let response = provider.turn(request).await?;

        // Cap the summary before it is persisted (char boundary + marker).
        let summary =
            compact::cap_summary(&response.text, self.config.compaction.summary_max_bytes);

        self.store
            .append(
                session_id,
                &SessionEvent::Compaction {
                    summary: summary.clone(),
                    summarized_events,
                },
            )
            .await?;
        self.store
            .append(
                session_id,
                &SessionEvent::Usage {
                    model: model.clone(),
                    usage: response.usage,
                },
            )
            .await?;

        // Rebuild the in-memory transcript: one compact-state user message
        // replaces everything summarized, then the recent tail verbatim.
        // The bitmap (when gated in below) rides on that message only — the
        // persisted `Compaction` event stays text-shaped, so old logs and
        // non-vision resumes are unaffected.
        let mut compact_message = compact_state_message(&summary);
        if let Some(bitmap) = self.compaction_bitmap(&older_text, next_model) {
            compact_message.attachments.push(bitmap);
        }
        let mut transcript = Vec::with_capacity(tail.len() + 1);
        transcript.push(compact_message);
        transcript.extend(events_to_messages(tail));

        // Debug-level: the CLI surfaces the user-facing `compacted: …
        // (est. saved ~… tok)` line itself (X3); this is the verbose detail.
        tracing::debug!(session = %session_id, summarized_events, "compaction summarized the older transcript");

        Ok(Some(CompactionOutcome {
            transcript,
            usage: response.usage,
            model,
        }))
    }

    /// The compact-state bitmap attachment, or `None` when it does not
    /// apply: the policy kill-switch is off, the next-turn model is not
    /// vision-capable (an unreadable image is pure token spend), or the
    /// older transcript misses the bitmap's caps (empty/oversize). Every
    /// refusal degrades to the text-only compact state — never an error.
    fn compaction_bitmap(&self, older_text: &str, next_model: &str) -> Option<crate::Attachment> {
        if !self.config.compaction.bitmap_compaction || !bitmap_compact::vision_capable(next_model)
        {
            tracing::debug!(
                model = %next_model,
                "compaction bitmap skipped (policy off or non-vision model)"
            );
            return None;
        }
        bitmap_compact::render_text_bitmap(older_text, bitmap_compact::COMPACT_BITMAP_WIDTH_PX)
    }

    /// Manual compaction (H9b, the `Compact` command) for an IDLE session:
    /// the same routine autocompaction runs ([`Self::compact_events`]), with
    /// the threshold and min-interval rule ignored. The starting context is
    /// rebuilt exactly as a resume would rebuild it (rewind view, orphan
    /// prune, compaction-aware reconstruction), so `tokens_before` is the
    /// occupancy the next request would carry. Too little history (nothing
    /// older than the kept tail) is a no-op: nothing is written.
    ///
    /// The caller must ensure no run is active on the session; this method
    /// does not take a run lock.
    pub async fn compact_session(&self, session_id: SessionId) -> Result<CompactOutcome> {
        if let Ok(stored) = self.store.load(session_id).await {
            if let Some(refusal) = crate::handoff::run_refusal(session_id, &stored) {
                return Err(Error::Session(refusal));
            }
        }
        let events = self.rewound_events(session_id).await?;
        let tool_specs = self.tools.specs_prompt();
        let system = self.assemble_system(&tool_specs);
        let tokens_before = estimate_context_tokens(
            &system,
            &tool_specs,
            &resumed_transcript(&events, self.config.compaction.tail_messages),
        );
        // The next turn's model decides the bitmap gate; the default model
        // is the session's model when no run has selected another.
        let next_model = self.config.default_model.clone();
        match self
            .compact_events(session_id, "", &events, &next_model)
            .await?
        {
            None => Ok(CompactOutcome {
                compacted: false,
                tokens_before,
                tokens_after: tokens_before,
                usage: Usage::default(),
                note: "nothing to compact: history fits in the kept tail".into(),
            }),
            Some(done) => {
                let tokens_after = estimate_context_tokens(&system, &tool_specs, &done.transcript);
                Ok(CompactOutcome {
                    compacted: true,
                    tokens_before,
                    tokens_after,
                    usage: done.usage,
                    note: format!("compacted: {tokens_before} -> {tokens_after} tokens"),
                })
            }
        }
    }

    /// The session's context occupancy (H9b). `used` is the pre-flight
    /// estimate of the next request: system prompt, tool specs and the
    /// transcript a resume rebuilds. `window` is the cap the compaction
    /// trigger uses for the default model: the selector's `context_window`
    /// (falling back to `max_input_tokens`), never above `max_input_tokens`.
    /// Read-only: nothing is persisted.
    pub async fn context_gauge(&self, session_id: SessionId) -> Result<ContextGauge> {
        let events = self.rewound_events(session_id).await?;
        let tool_specs = self.tools.specs_prompt();
        let system = self.assemble_system(&tool_specs);
        let used = estimate_context_tokens(
            &system,
            &tool_specs,
            &resumed_transcript(&events, self.config.compaction.tail_messages),
        );
        let choice = self.selector.select(&SelectRequest {
            task: String::new(),
            action: ActionKind::Chat,
            context_tokens: used,
            budget_remaining_usd: None,
        });
        let window = choice
            .context_window
            .unwrap_or(self.config.max_input_tokens)
            .min(self.config.max_input_tokens);
        Ok(ContextGauge { used, window })
    }
}

/// The transcript a resume rebuilds from a (rewound) event log: orphaned
/// tool calls pruned, then the compaction-aware reconstruction. Shared by
/// [`Engine::compact_session`] and [`Engine::context_gauge`].
fn resumed_transcript(events: &[SessionEvent], tail_messages: usize) -> Vec<Message> {
    let pruned = prune_unanswered_tool_calls(events);
    reconstruct_transcript(&pruned, tail_messages)
}

/// Result of one compaction pass: the rebuilt in-memory transcript plus the
/// compaction call's provider-reported usage and model for accounting.
struct CompactionOutcome {
    transcript: Vec<Message>,
    usage: Usage,
    model: String,
}

/// The user-role message that replaces the summarized older transcript. The
/// label is byte-stable: resumed sessions and tests match on it.
fn compact_state_message(summary: &str) -> Message {
    Message::user(format!(
        "Conversation compacted; summary of earlier work:\n{summary}"
    ))
}

/// Whether the event carries transcript content (counts toward the tail).
fn is_transcript_item(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::Task { .. }
            | SessionEvent::Message { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::UserShell { private: false, .. }
    )
}

/// Convert session events to transcript messages. A `Compaction` event
/// becomes the compact-state user message it stands for (so a verbatim tail
/// that spans an older compaction keeps its state); accounting events are
/// dropped.
/// sha256 over the exact wire bytes of (system + tool specs): the
/// prefix-stability key for cache-discipline auditing.
fn prompt_wire_hash(system: &str, tools: &[ToolSpec]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(system.as_bytes());
    if let Ok(wire) = serde_json::to_string(tools) {
        hasher.update(wire.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Rewrite a rewind-cut slice so every kept assistant `tool_use` has its
/// `tool_result`. The cut lands before abandoned results, but a MULTI-call
/// turn interleaves them (`[assistant(c1,c2), ToolResult(c1),
/// Checkpoint(c2), ToolResult(c2)]`): a tail-only trim still leaves c2
/// unanswered, and both provider APIs reject tool_use without tool_result
/// (cycle-2 audit H1; the cycle-3 adversarial pass caught the multi-call
/// gap). Tool calls without a result in the slice are dropped from their
/// assistant message; a message left with no calls AND no text disappears.
fn prune_unanswered_tool_calls(events: &[SessionEvent]) -> std::borrow::Cow<'_, [SessionEvent]> {
    let answered: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    // Calls actually present in the slice; a result whose call is missing
    // is an orphan and would 400 the provider just like an unanswered call.
    let called: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Message { message, .. } if message.role == Role::Assistant => {
                Some(message.tool_calls.iter().map(|c| c.id.as_str()))
            }
            _ => None,
        })
        .flatten()
        .collect();
    let needs_rewrite = events.iter().any(|e| match e {
        SessionEvent::Message { message, .. } => {
            message.role == Role::Assistant
                && message
                    .tool_calls
                    .iter()
                    .any(|c| !answered.contains(c.id.as_str()))
        }
        SessionEvent::ToolResult { call_id, .. } => !called.contains(call_id.as_str()),
        _ => false,
    });
    if !needs_rewrite {
        return std::borrow::Cow::Borrowed(events);
    }
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        match event {
            SessionEvent::Message { parent_id, message }
                if message.role == Role::Assistant
                    && message
                        .tool_calls
                        .iter()
                        .any(|c| !answered.contains(c.id.as_str())) =>
            {
                let mut kept = message.clone();
                kept.tool_calls.retain(|c| answered.contains(c.id.as_str()));
                if !kept.tool_calls.is_empty() || !kept.content.is_empty() {
                    out.push(SessionEvent::Message {
                        parent_id: *parent_id,
                        message: kept,
                    });
                }
            }
            // Checkpoints around the cut carry no context.
            SessionEvent::Checkpoint { .. } => {}
            // A result whose call is gone would be an orphan tool message.
            SessionEvent::ToolResult { call_id, .. } if !called.contains(call_id.as_str()) => {}
            other => out.push(other.clone()),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn events_to_messages<'a>(events: impl IntoIterator<Item = &'a SessionEvent>) -> Vec<Message> {
    let mut messages = Vec::new();
    for event in events {
        match event {
            SessionEvent::TurnTrace { .. } => {}
            SessionEvent::Task { text } => messages.push(Message::user(text.clone())),
            SessionEvent::UserShell {
                command,
                output,
                private,
                ..
            } => {
                // A private `!!` command is shown to the user only: it is
                // skipped here, so it never reaches a TurnRequest.
                if !private {
                    messages.push(Message::user(user_shell_transcript(command, output)));
                }
            }
            SessionEvent::Message { message, .. } => messages.push(message.clone()),
            SessionEvent::ToolResult { call_id, outcome } => {
                messages.push(Message::tool_result(call_id.clone(), outcome));
            }
            SessionEvent::Compaction { summary, .. } => {
                messages.push(compact_state_message(summary));
            }
            SessionEvent::Checkpoint { .. }
            | SessionEvent::ModelSelected { .. }
            // An ownership fact is not conversation content (C6c).
            | SessionEvent::HandedOff { .. }
            // A review verdict is not conversation content: its feedback
            // is persisted as its own `Message` event.
            | SessionEvent::Review { .. }
            | SessionEvent::Usage { .. } => {}
            // The plan is not a conversation message: `run_loop` re-injects
            // the current plan as a transient tail on every turn (H2a), so
            // raw plan writes stay out of the transcript.
            SessionEvent::Plan { .. } => {}
            // A team stage note is for the transcript only (never a message).
            SessionEvent::Progress { .. } => {}
        }
    }
    messages
}

/// Rebuild the linear transcript from a session's event log (see
/// [`Engine::run_task_resuming`]).
///
/// Compaction-aware: everything before the LAST `Compaction` event collapses
/// into that event's compact-state message, plus the verbatim tail that was
/// never summarized — recomputed with the same boundary rule the compaction
/// step used ([`compact::split_older_tail`]), so items the orphan fold moved
/// into the summary are not replayed — followed by every event after the
/// compaction. Sessions without compaction replay exactly as before.
pub(crate) fn reconstruct_transcript(
    events: &[SessionEvent],
    tail_messages: usize,
) -> Vec<Message> {
    let last_compaction = events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, event)| match event {
            SessionEvent::Compaction { summary, .. } => Some((idx, summary)),
            _ => None,
        });
    // The standing plan is not replayed here: `run_loop` re-injects the
    // current plan as a transient tail on every model turn (H2a).
    match last_compaction {
        None => events_to_messages(events),
        Some((idx, summary)) => {
            let mut messages = vec![compact_state_message(summary)];
            let (_, tail) = compact::split_older_tail(&events[..idx], tail_messages);
            messages.extend(events_to_messages(tail));
            messages.extend(events_to_messages(&events[idx + 1..]));
            messages
        }
    }
}

/// The most recent plan in the log, if any.
fn latest_plan(events: &[SessionEvent]) -> Option<Vec<modron_types::PlanItem>> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::Plan { items } => Some(items.clone()),
        _ => None,
    })
}

/// First line of the task, trimmed to ~[`TITLE_MAX_CHARS`] characters.
fn session_title(task: &str) -> String {
    let first_line = task.trim().lines().next().unwrap_or("").trim();
    let mut title: String = first_line.chars().take(TITLE_MAX_CHARS).collect();
    if first_line.chars().count() > TITLE_MAX_CHARS {
        title.push('…');
    }
    if title.is_empty() {
        title = "(empty task)".into();
    }
    title
}

/// Derive the routing action from the most recent tool call: mutating or
/// executing tools route to `Edit`, read-only search tools to `Search`,
/// anything else to `Chat`. Deliberately simple — richer heuristics live in
/// the router crate.
fn derive_action(messages: &[Message]) -> ActionKind {
    for message in messages.iter().rev() {
        if let Some(call) = message.tool_calls.last() {
            let name = call.name.as_str();
            return if name.contains("edit") || name.contains("write") || name.contains("bash") {
                ActionKind::Edit
            } else if name.contains("grep")
                || name.contains("glob")
                || name.contains("read")
                || name.contains("search")
                || name.contains("find")
            {
                ActionKind::Search
            } else {
                ActionKind::Chat
            };
        }
    }
    ActionKind::Chat
}

fn estimate_context_tokens(system: &str, tools: &[ToolSpec], messages: &[Message]) -> u64 {
    let mut tokens = estimate_tokens(system);
    if let Ok(json) = serde_json::to_string(tools) {
        tokens += estimate_tokens(&json);
    }
    for message in messages {
        tokens += estimate_tokens(&message.content);
        // Attachments ride the first user message as base64 blocks; the
        // pre-flight budget check must see them or a big image spend goes
        // unaccounted until the provider rejects the request (cycle-2 L5).
        for attachment in &message.attachments {
            match attachment {
                crate::Attachment::Image { data, .. } => {
                    tokens += (data.len() as u64).div_ceil(4);
                }
                crate::Attachment::Document { text, .. } => {
                    tokens += estimate_tokens(text);
                }
            }
        }
        for call in &message.tool_calls {
            // Serialized-size estimate WITHOUT building the JSON string:
            // the per-turn pass walks every historical call, and the
            // to_string allocation per call was the O(context) churn
            // (2026-11-12 audit).
            tokens += estimate_tokens(&call.name) + 48 + json_serialized_len(&call.arguments);
        }
    }
    tokens
}

/// Approximate serialized-JSON byte length by traversal (no string built).
fn json_serialized_len(value: &serde_json::Value) -> u64 {
    use serde_json::Value;
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(n) => n.to_string().len() as u64,
        Value::String(s) => s.len() as u64 + 2,
        Value::Array(items) => {
            items.iter().map(json_serialized_len).sum::<u64>() + items.len() as u64 + 2
        }
        Value::Object(map) => {
            map.iter()
                .map(|(k, v)| k.len() as u64 + 3 + json_serialized_len(v))
                .sum::<u64>()
                + 2
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rewind_view_skips_only_the_abandoned_range() {
        use super::rewind_view;
        let ev = |t: &str| crate::SessionEvent::Task { text: t.into() };
        let events = vec![ev("a"), ev("b"), ev("c"), ev("d"), ev("e")];
        let texts = |v: &[crate::SessionEvent]| -> Vec<String> {
            v.iter()
                .map(|e| match e {
                    crate::SessionEvent::Task { text } => text.clone(),
                    _ => String::new(),
                })
                .collect()
        };
        // No cut: everything.
        assert_eq!(texts(&rewind_view(&events, None, Some(3), &[])).len(), 5);
        // Cut only: the old meaning, everything from the cut is dropped.
        assert_eq!(texts(&rewind_view(&events, Some(2), None, &[])), ["a", "b"]);
        // Cut and end: [2, 4) abandoned, later work kept.
        assert_eq!(
            texts(&rewind_view(&events, Some(2), Some(4), &[])),
            ["a", "b", "e"]
        );
        // Restart (cut 0) keeps only post-restart work.
        assert_eq!(
            texts(&rewind_view(&events, Some(0), Some(3), &[])),
            ["d", "e"]
        );
        // End at or past the log end, or below the cut, never panics.
        assert_eq!(
            texts(&rewind_view(&events, Some(2), Some(99), &[])),
            ["a", "b"]
        );
        assert_eq!(
            texts(&rewind_view(&events, Some(4), Some(1), &[])),
            ["a", "b", "c", "d", "e"]
        );
        assert_eq!(texts(&rewind_view(&events, Some(99), None, &[])).len(), 5);
        // Earlier rewinds stay abandoned when a later one is recorded.
        assert_eq!(
            texts(&rewind_view(&events, Some(3), Some(4), &[(0, 1)])),
            ["b", "c", "e"]
        );
        assert_eq!(
            texts(&rewind_view(&events, None, None, &[(1, 3)])),
            ["a", "d", "e"]
        );
    }

    use super::*;
    use crate::{EngineConfig, Tool, ToolOutcome, ToolRegistry, TurnResponse};
    use async_trait::async_trait;
    use serde_json::json;

    #[test]
    fn prune_unanswered_tool_calls_trims_the_orphaned_rewind_tail() {
        use crate::ToolOutcome;
        let mut assistant_with_call = Message::assistant("reading the file");
        assistant_with_call.tool_calls = vec![ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        }];
        let events = vec![
            SessionEvent::Task { text: "t".into() },
            SessionEvent::Message {
                parent_id: None,
                message: assistant_with_call,
            },
            SessionEvent::Checkpoint {
                path: "f".into(),
                prior_content_b64: None,
                event_index: 3,
                uncaptured: false,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: ToolOutcome::ok("contents"),
            },
        ];
        // The rewind cut is at the checkpoint index: the slice keeps
        // [task, assistant(c1), checkpoint]. c1 was abandoned: the call is
        // stripped, the assistant's prose survives, the checkpoint goes.
        let pruned = prune_unanswered_tool_calls(&events[..3]);
        assert_eq!(pruned.len(), 2, "checkpoint dropped, prose kept");
        let kept = match &pruned[1] {
            SessionEvent::Message { message, .. } => message,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert!(kept.tool_calls.is_empty());
        assert_eq!(kept.content, "reading the file");

        // MULTI-call turn (cycle-3 adversarial F2): results interleave, the
        // cut lands before the LAST result, and the kept assistant must
        // lose only the unanswered call - not the whole turn.
        let mut multi = Message::assistant("working on it");
        multi.tool_calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
            },
            ToolCall {
                id: "c2".into(),
                name: "write".into(),
                arguments: serde_json::json!({"path": "b.rs"}),
            },
        ];
        let multi_events = [
            SessionEvent::Task { text: "t".into() },
            SessionEvent::Message {
                parent_id: None,
                message: multi,
            },
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                outcome: ToolOutcome::ok("a"),
            },
            SessionEvent::Checkpoint {
                path: "b.rs".into(),
                prior_content_b64: None,
                event_index: 4,
                uncaptured: false,
            },
            SessionEvent::ToolResult {
                call_id: "c2".into(),
                outcome: ToolOutcome::ok("b"),
            },
        ];
        // Cut before the abandoned c2 result: keep [task, assistant(-c2),
        // ToolResult(c1)].
        let pruned = prune_unanswered_tool_calls(&multi_events[..4]);
        assert_eq!(pruned.len(), 3, "checkpoint stripped, turn kept");
        let kept_calls = match &pruned[1] {
            SessionEvent::Message { message, .. } => &message.tool_calls,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert_eq!(kept_calls.len(), 1, "c2 (unanswered) dropped");
        assert_eq!(kept_calls[0].id, "c1");

        // An answered run (full log) is untouched.
        assert_eq!(prune_unanswered_tool_calls(&events).len(), events.len());

        // Orphan result (its call is not in the slice): dropped, so no
        // tool message reaches the provider without an assistant call.
        let orphan = vec![
            SessionEvent::Task { text: "t".into() },
            SessionEvent::ToolResult {
                call_id: "gone".into(),
                outcome: ToolOutcome::ok("stray"),
            },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("next"),
            },
        ];
        let pruned = prune_unanswered_tool_calls(&orphan);
        assert_eq!(pruned.len(), 2, "orphan result removed");
        assert!(!pruned
            .iter()
            .any(|e| matches!(e, SessionEvent::ToolResult { .. })));

        // A text-only trailing assistant stays.
        let text_only = vec![
            SessionEvent::Task { text: "t".into() },
            SessionEvent::Message {
                parent_id: None,
                message: Message::assistant("done, no tools"),
            },
        ];
        assert_eq!(
            prune_unanswered_tool_calls(&text_only).len(),
            text_only.len()
        );
    }

    #[test]
    fn title_is_first_line_truncated() {
        assert_eq!(session_title("fix the bug"), "fix the bug");
        let long = format!("{}\nsecond line", "x".repeat(100));
        let title = session_title(&long);
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS + 1); // 60 chars + ellipsis
        assert!(title.ends_with('…'));
    }

    #[test]
    fn action_derivation_from_tool_names() {
        let search = vec![assistant_with_call("grep")];
        assert_eq!(derive_action(&search), ActionKind::Search);
        let edit = vec![assistant_with_call("edit")];
        assert_eq!(derive_action(&edit), ActionKind::Edit);
        let bash = vec![assistant_with_call("bash")];
        assert_eq!(derive_action(&bash), ActionKind::Edit);
        assert_eq!(derive_action(&[Message::user("hi")]), ActionKind::Chat);
        // No tool call at all in newer messages either.
        assert_eq!(derive_action(&[]), ActionKind::Chat);
    }

    fn assistant_with_call(name: &str) -> Message {
        let mut message = Message::assistant("working");
        message.tool_calls = vec![ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: json!({}),
        }];
        message
    }

    #[test]
    fn estimate_covers_system_tools_and_transcript() {
        let tools = vec![ToolSpec {
            name: "t".into(),
            description: "d".into(),
            parameters: json!({"type": "object"}),
        }];
        let messages = vec![Message::user("abcd")]; // 1 token
        let est = estimate_context_tokens("abcdefgh", &tools, &messages); // 2 tokens + tools
        assert!(
            est > 3,
            "estimate must include the tool schema cost, got {est}"
        );
    }

    /// A write tool (records the call) and a verify tool whose first run
    /// fails and second passes — the finish-gate scenario.
    struct GateWriteTool;
    #[async_trait]
    impl Tool for GateWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }
    struct GateVerifyTool(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl Tool for GateVerifyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "verify".into(),
                description: "test verify".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(ToolOutcome::err("test run failed: 2 tests failed"))
            } else {
                Ok(ToolOutcome::ok("all green"))
            }
        }
    }

    struct AlwaysFailVerifyTool;
    #[async_trait]
    impl Tool for AlwaysFailVerifyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "verify".into(),
                description: "test verify".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::err("test run failed"))
        }
    }

    fn gate_engine(script: Vec<TurnResponse>) -> (Engine, std::sync::Arc<GateVerifyTool>) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let verify = std::sync::Arc::new(GateVerifyTool(std::sync::atomic::AtomicUsize::new(0)));
        registry.register(std::sync::Arc::clone(&verify) as std::sync::Arc<dyn Tool>);
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(script)),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: approve_all_config(),
        };
        (engine, verify)
    }

    fn call(name: &str) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("c-{name}"),
                name: name.into(),
                arguments: json!({}),
            }],
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn text(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Default::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn finish_gate_feeds_verify_failures_back_until_green() {
        // Turn 1 writes; turn 2 tries to finish (verify FAILS -> feedback);
        // turn 3 finishes again (verify passes -> run ends).
        let (engine, verify) = gate_engine(vec![call("write"), text("done?"), text("done")]);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(
            verify.0.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "verify ran twice (fail then pass)"
        );
        assert!(summary.turns >= 3, "the gate forced an extra model turn");
    }

    /// Engine over an arbitrary provider/registry with the steer inbox wired.
    fn steer_engine(
        provider: Arc<dyn ModelProvider>,
        registry: ToolRegistry,
        inbox: Arc<crate::SteerInbox>,
    ) -> Engine {
        let mut providers = std::collections::HashMap::new();
        providers.insert("mock".to_string(), provider);
        Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                steer: Some(inbox),
                ..approve_all_config()
            },
        }
    }

    /// Tool that types a steer message while it runs.
    struct SteerProbeTool(Arc<crate::SteerInbox>);
    #[async_trait]
    impl Tool for SteerProbeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "steer_probe".into(),
                description: "pushes a steer message".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.0.push("also check the logs".into());
            Ok(ToolOutcome::ok("probed"))
        }
    }

    /// Provider wrapper that pushes a steer message during provider call
    /// number `at_call` (1-based), then answers as the inner mock does.
    struct SteerOnCallProvider {
        inner: Arc<crate::testing::MockProvider>,
        inbox: Arc<crate::SteerInbox>,
        at_call: usize,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl ModelProvider for SteerOnCallProvider {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == self.at_call {
                self.inbox.push("wait, also check the tests".into());
            }
            self.inner.turn(req).await
        }
    }

    #[tokio::test]
    async fn steer_queued_before_the_run_reaches_the_first_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        inbox.push("use tabs".into());
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![text("ok")]));
        let engine = steer_engine(mock.clone(), ToolRegistry::new(), Arc::clone(&inbox));
        let summary = engine.run_task("write it").await.unwrap();
        let reqs = mock.requests();
        let first = &reqs[0].messages;
        assert_eq!(first[0].content, "write it");
        assert!(matches!(first[1].role, Role::User));
        assert_eq!(first[1].content, "use tabs");
        assert!(inbox.is_empty(), "drained by the first iteration");
        let events = engine.store.load(summary.session_id).await.unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, SessionEvent::Task { text } if text == "use tabs")));
    }

    #[tokio::test]
    async fn steer_sent_during_a_tool_call_reaches_the_next_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(SteerProbeTool(Arc::clone(&inbox))));
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            call("steer_probe"),
            text("done"),
        ]));
        let engine = steer_engine(mock.clone(), registry, Arc::clone(&inbox));
        let summary = engine.run_task("investigate").await.unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2);
        let second = &reqs[1].messages;
        let pos = second
            .iter()
            .position(|m| m.content == "also check the logs")
            .expect("steer message in the second turn");
        assert!(matches!(second[pos].role, Role::User));
        assert!(matches!(second[pos - 1].role, Role::Tool));
        let events = engine.store.load(summary.session_id).await.unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, SessionEvent::Task { text } if text == "also check the logs")));
    }

    #[tokio::test]
    async fn steer_arriving_as_the_model_finishes_adds_one_more_turn() {
        let inbox = Arc::new(crate::SteerInbox::new());
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            text("first answer"),
            text("answer to steer"),
        ]));
        let wrapped = Arc::new(SteerOnCallProvider {
            inner: Arc::clone(&mock),
            inbox: Arc::clone(&inbox),
            at_call: 1,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let engine = steer_engine(wrapped, ToolRegistry::new(), Arc::clone(&inbox));
        let summary = engine.run_task("hello").await.unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 2, "the waiting steer forced one more turn");
        assert!(reqs[1]
            .messages
            .iter()
            .any(|m| m.content == "wait, also check the tests"));
        assert_eq!(summary.answer, "answer to steer");
    }

    #[tokio::test]
    async fn turn_trace_records_land_in_the_session_log() {
        let (engine, _verify) = gate_engine(vec![text("done")]);
        let summary = engine.run_task("hello").await.unwrap();
        let events = engine.store.load(summary.session_id).await.unwrap();
        let traces: Vec<(u32, Option<String>, Option<String>)> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::TurnTrace {
                    turn,
                    prompt_hash,
                    failure_label,
                    ..
                } => Some((*turn, prompt_hash.clone(), failure_label.clone())),
                _ => None,
            })
            .collect();
        assert!(
            traces.iter().any(|(t, hash, _)| *t == 1 && hash.is_some()),
            "per-turn record carries the prompt hash: {traces:?}"
        );
        assert!(
            traces
                .iter()
                .any(|(_, _, label)| label.as_deref() == Some("end_turn")),
            "terminal record carries the stop label: {traces:?}"
        );
    }

    /// Observe-only lifecycle hooks (H9c): `session_start` fires once per run,
    /// `turn_end` once per model turn with the right turn numbers, and the
    /// turn_end stdin carries the turn's usage but no assistant text.
    #[tokio::test]
    async fn lifecycle_hooks_fire_once_per_run_and_once_per_turn() {
        let dir = tempfile::tempdir().unwrap();
        let starts = dir.path().join("starts.txt");
        let ends = dir.path().join("ends.txt");
        let json = dir.path().join("turn_end.json");
        let config = EngineConfig {
            hooks: crate::hooks::HookConfig {
                session_start: Some(format!(
                    "printf '%s\\n' \"$MODRON_EVENT\" >> {}",
                    starts.display()
                )),
                turn_end: Some(format!(
                    "printf '%s|%s|%s\\n' \"$MODRON_EVENT\" \"$MODRON_TURN\" \"$MODRON_TOOL_CALLS\" >> {ends}; \
                     cat >> {json}; echo >> {json}",
                    ends = ends.display(),
                    json = json.display()
                )),
                ..Default::default()
            },
            ..approve_all_config()
        };
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut first = call_with("probe", json!({}));
        first.usage = Usage {
            input_tokens: 11,
            output_tokens: 3,
            cached_input_tokens: 0,
        };
        let mut last = text("done");
        last.usage = Usage {
            input_tokens: 20,
            output_tokens: 5,
            cached_input_tokens: 0,
        };
        let tool: Arc<dyn Tool> = Arc::new(CountingTool {
            name: "probe",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(vec![first, last], config, vec![tool]);
        let summary = engine.run_task("go").await.unwrap();
        assert_eq!(summary.turns, 2);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(std::fs::read_to_string(&starts).unwrap(), "session_start\n");
        assert_eq!(
            std::fs::read_to_string(&ends).unwrap(),
            "turn_end|1|1\nturn_end|2|0\n"
        );
        let raw = std::fs::read_to_string(&json).unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{raw}");
        assert_eq!(lines[0]["turn"], 1);
        assert_eq!(lines[0]["input_tokens"], 11);
        assert_eq!(lines[0]["output_tokens"], 3);
        assert_eq!(lines[1]["turn"], 2);
        assert_eq!(lines[1]["input_tokens"], 20);
        assert_eq!(lines[1]["output_tokens"], 5);
        assert!(!raw.contains("done"), "assistant text leaked: {raw}");
    }

    /// Lifecycle hooks are observe-only: a failing hook never fails the run.
    #[tokio::test]
    async fn failing_lifecycle_hooks_never_fail_the_run() {
        let config = EngineConfig {
            hooks: crate::hooks::HookConfig {
                session_start: Some("echo boom >&2; exit 1".into()),
                turn_end: Some("exit 2".into()),
                ..Default::default()
            },
            ..approve_all_config()
        };
        let engine = engine_over(vec![text("fine")], config, Vec::new());
        let summary = engine.run_task("go").await.unwrap();
        assert_eq!(summary.answer, "fine");
        assert_eq!(summary.turns, 1);
    }

    /// Glob stub counting executions (speculative-execution tests).
    struct CountingGlob(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl Tool for CountingGlob {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "glob".into(),
                description: "counting glob".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(ToolOutcome::ok("one file"))
        }
    }

    /// A provider that completes a read tool call MID-STREAM (emitting
    /// ToolCallReady) and returns the same call at turn end.
    struct SpeculativeStreamProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl ModelProvider for SpeculativeStreamProvider {
        fn id(&self) -> &str {
            "spec-stream"
        }
        async fn turn(&self, _req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
            unreachable!("streaming path under test")
        }
        async fn turn_streaming(
            &self,
            _req: std::sync::Arc<TurnRequest>,
            tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        ) -> Result<TurnResponse> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                // Turn 2+: finish with plain text.
                let _ = tx.send(StreamDelta::Text("done".into()));
                return Ok(TurnResponse {
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                });
            }
            let read_call = ToolCall {
                id: "s1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            };
            let _ = tx.send(StreamDelta::Text("checking ".into()));
            let _ = tx.send(StreamDelta::ToolCallReady(read_call.clone()));
            // Simulate the rest of the turn still streaming.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(TurnResponse {
                text: String::new(),
                tool_calls: vec![read_call],
                usage: Default::default(),
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn speculation_disabled_when_a_speculative_tool_is_denied() {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(SpeculativeStreamProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                approvals: crate::ApprovalPolicy {
                    deny: vec!["glob".into()],
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        // glob is denied: the dispatch blocks the call, so the run ends
        // without any glob execution — and crucially the speculative
        // driver must NOT have executed it either.
        let summary = engine.run_task("list files").await.unwrap();
        assert_eq!(
            executions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a denied tool must never execute — not even speculatively"
        );
        // The denied call still counts as dispatched (its blocked outcome
        // enters the transcript) — one call, zero executions is the contract.
        assert_eq!(summary.tool_calls, 1);
    }

    #[tokio::test]
    async fn speculative_read_runs_once_and_is_reused_at_dispatch() {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(SpeculativeStreamProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            // Streaming + an on_delta sink arms the speculative driver.
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("list files").await.unwrap();
        assert!(summary.tool_calls >= 1, "the turn dispatched the glob call");
        assert_eq!(
            executions.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "glob executed exactly once (speculated mid-stream, reused at dispatch)"
        );
    }

    /// Streams one glob `ToolCallReady` mid-stream (speculated), then ends
    /// its first turn with `final_calls`; turn 2+ finishes with text.
    struct StreamThenCalls {
        turns: Arc<std::sync::atomic::AtomicUsize>,
        final_calls: Vec<ToolCall>,
    }
    #[async_trait]
    impl ModelProvider for StreamThenCalls {
        fn id(&self) -> &str {
            "spec-stream"
        }
        async fn turn(&self, _req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
            unreachable!("streaming path under test")
        }
        async fn turn_streaming(
            &self,
            _req: std::sync::Arc<TurnRequest>,
            tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        ) -> Result<TurnResponse> {
            if self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                return Ok(text("done"));
            }
            let speculated = ToolCall {
                id: "spec-glob".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            };
            let _ = tx.send(StreamDelta::ToolCallReady(speculated));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(TurnResponse {
                text: String::new(),
                tool_calls: self.final_calls.clone(),
                usage: Default::default(),
                stop_reason: StopReason::ToolUse,
                provider_blocks: Vec::new(),
            })
        }
    }

    /// Run one streamed turn whose final calls are `final_calls`; returns
    /// how many times glob actually executed.
    async fn glob_executions_for_turn(final_calls: Vec<ToolCall>) -> usize {
        use std::collections::HashMap;
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(CountingGlob(Arc::clone(&executions))));
        registry.register(std::sync::Arc::new(GateWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "spec-stream".into(),
            Arc::new(StreamThenCalls {
                turns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                final_calls,
            }),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "spec-stream")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                on_delta: Some(Arc::new(|_delta| {})),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        engine.run_task("edit then read").await.unwrap();
        executions.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn speculative_read_after_a_mutation_in_the_same_turn_is_reexecuted() {
        // [edit X, read X]: the mid-stream glob ran before the write, so the
        // dispatch must run glob again rather than reuse the stale result.
        let executions = glob_executions_for_turn(vec![
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: json!({}),
            },
            ToolCall {
                id: "g1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            },
        ])
        .await;
        assert_eq!(
            executions, 2,
            "speculated glob + a real re-execution after the write"
        );
    }

    #[tokio::test]
    async fn speculative_read_before_a_mutation_is_still_reused() {
        // [read X, edit X]: nothing mutated before the read, so the
        // speculated result is still valid and reused (one execution).
        let executions = glob_executions_for_turn(vec![
            ToolCall {
                id: "g1".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs"}),
            },
            ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: json!({}),
            },
        ])
        .await;
        assert_eq!(
            executions, 1,
            "read before any mutation reuses the speculation"
        );
    }

    #[test]
    fn auth_failure_matches_the_http_status_prefix_only() {
        let provider_err = |message: &str| Error::Provider {
            provider: "p".into(),
            message: message.into(),
        };
        assert!(Engine::is_auth_failure(&provider_err(
            "HTTP 401 Unauthorized: bad key"
        )));
        assert!(Engine::is_auth_failure(&provider_err(
            "HTTP 403 Forbidden: no access"
        )));
        // A 429 whose body mentions "40300 tokens" is not an auth failure.
        assert!(!Engine::is_auth_failure(&provider_err(
            "HTTP 429 Too Many Requests: request asks for 40300 tokens"
        )));
        // A non-auth status whose body quotes 401 is not an auth failure.
        assert!(!Engine::is_auth_failure(&provider_err(
            "HTTP 500 Internal Server Error: upstream said 401"
        )));
    }

    #[tokio::test]
    async fn spend_cap_stop_keeps_the_capped_turn_text() {
        use std::collections::HashMap;
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    text: "final words".into(),
                    tool_calls: Vec::new(),
                    usage: Usage {
                        input_tokens: 1_000_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    },
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                },
            ])),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                // $1 per million input tokens: the single turn costs $1 > $0.50.
                price_lookup: Some(Arc::new(|_: &str| Some((1.0, 1.0)))),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("big task").await.unwrap();
        assert!(
            summary.answer.starts_with("final words"),
            "the capped turn's text is kept: {:?}",
            summary.answer
        );
        assert!(
            summary.answer.contains("spend cap"),
            "the cap note is still appended: {:?}",
            summary.answer
        );
    }

    /// A stand-in for `delegate`: spent a million tokens behind its
    /// interface, priced by the child at $0.01.
    struct CheapChildTool;
    #[async_trait]
    impl Tool for CheapChildTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "delegate".into(),
                description: "test delegate".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome {
                content: "child done".into(),
                is_error: false,
                usage: Some(Usage {
                    input_tokens: 1_000_000,
                    output_tokens: 0,
                    cached_input_tokens: 0,
                }),
                meta: Some(json!({
                    "delegated_spend_usd": 0.01,
                    "delegated_model": "cheap-partner",
                })),
            })
        }
    }

    #[tokio::test]
    async fn delegated_spend_is_charged_at_the_child_price() {
        // The lead's model costs $10 per million input tokens. Charging the
        // child's million tokens at that rate would trip the $0.50 cap; the
        // child's own $0.01 does not.
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                call("delegate"),
                TurnResponse {
                    text: "all done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                },
            ])),
        );
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(CheapChildTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("lead", "mock")),
            providers,
            tools: Arc::new(tools),
            store: store.clone(),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                price_lookup: Some(Arc::new(|_: &str| Some((10.0, 10.0)))),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("lead and partner").await.unwrap();
        assert!(
            !summary.answer.contains("spend cap"),
            "the child's spend is its own price: {:?}",
            summary.answer
        );
        let events = store.load(summary.session_id).await.unwrap();
        assert!(
            events.iter().any(|e| matches!(
                e,
                SessionEvent::Usage { model, .. } if model == "subagent (delegate: cheap-partner)"
            )),
            "the log names the child's model"
        );
    }

    /// A tool that takes a while, like a partner working on a hand-off.
    struct SlowTool;
    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slow".into(),
                description: "test slow tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            Ok(ToolOutcome::ok("slow done"))
        }
    }

    /// Answers like Anthropic: a tool call, then an answer; a one-token
    /// request is a keep-warm replay and reads the cache.
    struct CachingProvider {
        id: &'static str,
        calls: std::sync::Mutex<Vec<u32>>,
    }
    #[async_trait]
    impl ModelProvider for CachingProvider {
        fn id(&self) -> &str {
            self.id
        }
        async fn turn(&self, req: Arc<TurnRequest>) -> Result<TurnResponse> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(req.max_tokens);
            let main_turns = calls.iter().filter(|m| **m > 1).count();
            if req.max_tokens == 1 {
                return Ok(TurnResponse {
                    text: String::new(),
                    tool_calls: Vec::new(),
                    usage: Usage {
                        input_tokens: 1_000,
                        output_tokens: 1,
                        cached_input_tokens: 1_000,
                    },
                    stop_reason: StopReason::MaxTokens,
                    provider_blocks: Vec::new(),
                });
            }
            Ok(if main_turns == 1 {
                call("slow")
            } else {
                TurnResponse {
                    text: "all done".into(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    stop_reason: StopReason::EndTurn,
                    provider_blocks: Vec::new(),
                }
            })
        }
    }

    async fn run_with_keep_warm(id: &'static str) -> (Vec<u32>, Vec<SessionEvent>) {
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let provider = Arc::new(CachingProvider {
            id,
            calls: Default::default(),
        });
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(id.into(), provider.clone());
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(SlowTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("lead", id)),
            providers,
            tools: Arc::new(tools),
            store: store.clone(),
            config: EngineConfig {
                keep_warm: Some(std::time::Duration::from_millis(40)),
                approvals: crate::ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("lead hands off").await.unwrap();
        assert_eq!(summary.answer, "all done");
        let calls = provider.calls.lock().unwrap().clone();
        (calls, store.load(summary.session_id).await.unwrap())
    }

    #[tokio::test]
    async fn keep_warm_replays_the_lead_request_while_a_tool_runs() {
        let (calls, events) = run_with_keep_warm("anthropic").await;
        let replays = calls.iter().filter(|m| **m == 1).count();
        assert!(replays >= 1, "replays every 40ms for 150ms: {calls:?}");
        assert_eq!(
            calls.last(),
            Some(&MAX_OUTPUT_TOKENS),
            "no replay after the tool"
        );
        let charged = events
            .iter()
            .filter(|e| matches!(e, SessionEvent::Usage { model, usage } if model == "lead" && usage.cached_input_tokens == 1_000))
            .count();
        assert_eq!(
            charged, replays,
            "every replay is charged to the lead model"
        );
    }

    #[tokio::test]
    async fn keep_warm_skips_providers_without_a_prompt_cache() {
        let (calls, _) = run_with_keep_warm("openai-compat").await;
        assert!(calls.iter().all(|m| *m > 1), "{calls:?}");
    }

    #[tokio::test]
    async fn spend_cap_stop_logs_the_billed_tool_call_turn() {
        // The capped turn is billed, so its assistant message (with the tool
        // call it requested) must reach the log even though the run stops
        // before any tool runs. Resume must then prune the dangling call.
        use crate::SessionStore;
        use std::collections::HashMap;
        let store = Arc::new(crate::testing::InMemoryStore::default());
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    text: "reading first".into(),
                    usage: Usage {
                        input_tokens: 1_000_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    },
                    ..call("read")
                },
            ])),
        );
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: store.clone(),
            config: EngineConfig {
                max_cost_usd: Some(0.5),
                price_lookup: Some(Arc::new(|_: &str| Some((1.0, 1.0)))),
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("big task").await.unwrap();
        let events = store.load(summary.session_id).await.unwrap();
        let logged: Vec<&Message> = events
            .iter()
            .filter_map(|e| match e {
                SessionEvent::Message { message, .. } => Some(message),
                _ => None,
            })
            .filter(|m| m.role == Role::Assistant)
            .collect();
        assert_eq!(logged.len(), 1, "the billed turn is in the log");
        assert_eq!(logged[0].content, "reading first");
        assert_eq!(logged[0].tool_calls.len(), 1);
        // Resume: the dangling call is pruned before the next request.
        let pruned = prune_unanswered_tool_calls(&events);
        assert!(
            !pruned.iter().any(|e| matches!(
                e,
                SessionEvent::Message { message, .. }
                    if message.role == Role::Assistant && !message.tool_calls.is_empty()
            )),
            "a dangling tool call is not replayed on resume"
        );
    }

    #[tokio::test]
    async fn usage_totals_saturate_instead_of_wrapping() {
        // Hostile counts: turn 1 reports u64::MAX, turn 2 adds more. Plain
        // `+=` would wrap (release) or panic (debug) on the second add.
        use std::collections::HashMap;
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cached_input_tokens: u64::MAX,
        };
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(crate::testing::MockProvider::with_script(vec![
                TurnResponse {
                    usage: huge,
                    ..call("write")
                },
                TurnResponse {
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                        cached_input_tokens: 1,
                    },
                    ..text("done")
                },
            ])),
        );
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                max_total_tokens: u64::MAX,
                ..EngineConfig::default()
            },
        };
        let summary = engine.run_task("overflow me").await.unwrap();
        assert_eq!(summary.usage.input_tokens, u64::MAX);
        assert_eq!(summary.usage.output_tokens, u64::MAX);
        assert_eq!(summary.usage.cached_input_tokens, u64::MAX);
        assert_eq!(summary.turns, 2);
    }

    #[tokio::test]
    async fn finish_gate_is_inert_without_a_registered_verify_tool() {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(vec![
                call("write"),
                text("done"),
            ])),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig::default(),
        };
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.turns, 2, "no verify tool registered: no gate");
    }

    #[tokio::test]
    async fn finish_gate_gives_up_after_max_rounds() {
        // Verify always fails: the run ends after MAX_VERIFY_ROUNDS rounds
        // of feedback rather than looping forever.
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::new(crate::testing::MockProvider::with_script(vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ])),
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: approve_all_config(),
        };
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer,
            "attempt 3

[verification still failing after 2 rounds — see transcript]"
        );
    }

    /// Gate engine variant for the escalation tests: AlwaysFail verify (so
    /// the bound IS exhausted) plus a handle on the mock to assert the
    /// escalation turn's wire shape.
    fn escalation_engine(
        script: Vec<TurnResponse>,
        escalate: Option<&str>,
    ) -> (Engine, std::sync::Arc<crate::testing::MockProvider>) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                escalate_on_check_failure: escalate.map(str::to_string),
                approvals: approve_all(),
                ..EngineConfig::default()
            },
        };
        (engine, mock)
    }

    #[tokio::test]
    async fn escalation_fires_once_when_the_gate_exhausts_its_rounds() {
        // Turns 1-4 drive the gate to its bound (write, then two failing
        // verify feedback rounds); the 5th scripted response serves the
        // escalation turn and must REPLACE the run answer.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
                text("ESCALATED ANSWER"),
            ],
            Some("claude-opus-escalated"),
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer, "ESCALATED ANSWER",
            "the escalated answer replaces the run answer (give-up note included)"
        );
        assert!(
            summary
                .models_used
                .contains(&"claude-opus-escalated".to_string()),
            "the escalation model is accounted in models_used: {:?}",
            summary.models_used
        );

        // Wire shape of the escalation turn: escalation model id, the
        // system addendum, no tools, and the persisted handoff message as
        // the last transcript entry (the gate's Message::user pattern).
        let requests = mock.requests();
        let escalated = requests.last().expect("escalation turn hit the provider");
        assert_eq!(
            escalated.model, "claude-opus-escalated",
            "the escalation turn must carry the escalation model id"
        );
        assert!(
            escalated.system.contains("VERIFICATION ESCALATION"),
            "the escalated turn carries the system-prompt addendum"
        );
        assert!(
            escalated.tools.is_empty(),
            "the escalation turn is tool-less: one turn cannot service tool calls"
        );
        assert!(
            matches!(escalated.messages.last(), Some(message) if message.role == Role::User
                && message.content.contains("escalated")),
            "the handoff rides the transcript as a user message"
        );

        // Exactly ONE extra turn: the four main-loop requests kept the
        // selector's model; the escalation was granted once.
        assert_eq!(requests.len(), 5);
        assert!(requests[..4].iter().all(|r| r.model == "m"));
        assert_eq!(summary.turns, 5);
    }

    /// The escalation harness with a second provider `other`: the main loop
    /// runs on `mock`, and the escalation model (`other-*`) is served by
    /// `other` through the provider lookup.
    fn escalation_on_other_provider(
        mock_script: Vec<TurnResponse>,
        other_script: Vec<TurnResponse>,
        escalate: &str,
    ) -> (
        Engine,
        std::sync::Arc<crate::testing::MockProvider>,
        std::sync::Arc<crate::testing::MockProvider>,
    ) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(AlwaysFailVerifyTool));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(mock_script));
        let other = std::sync::Arc::new(crate::testing::MockProvider::with_script(other_script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        providers.insert(
            "other".into(),
            std::sync::Arc::clone(&other) as std::sync::Arc<dyn ModelProvider>,
        );
        let lookup: std::sync::Arc<crate::ProviderLookup> = std::sync::Arc::new(|model: &str| {
            model.starts_with("other-").then(|| "other".to_string())
        });
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                escalate_on_check_failure: Some(escalate.to_string()),
                approvals: approve_all(),
                provider_lookup: Some(lookup),
                ..EngineConfig::default()
            },
        };
        (engine, mock, other)
    }

    #[tokio::test]
    async fn escalation_follows_the_lookup_to_its_provider() {
        let (engine, mock, other) = escalation_on_other_provider(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            vec![text("ESCALATED ANSWER")],
            "other-escalated",
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "ESCALATED ANSWER");
        assert_eq!(mock.requests().len(), 4, "main turns stay on the router");
        let escalated = other.requests();
        assert_eq!(escalated.len(), 1, "one escalation turn");
        assert_eq!(escalated[0].model, "other-escalated");
    }

    #[tokio::test]
    async fn escalation_does_not_fire_when_unset() {
        // Same exhausted-gate script without `escalate_on_check_failure`:
        // the give-up note stays the final word and no fifth turn exists.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            None,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert!(summary
            .answer
            .contains("[verification still failing after 2 rounds"));
        // write + attempt 1 + attempt 2 + attempt 3 — no escalation turn.
        assert_eq!(mock.requests().len(), 4);
        assert!(mock.requests().iter().all(|r| r.model == "m"));
        assert_eq!(summary.turns, 4);
    }

    #[tokio::test]
    async fn escalation_provider_failure_keeps_the_pre_escalation_answer() {
        // The script covers only the main-loop turns, so the escalation
        // turn hits the mock's exhausted-script provider error. The run
        // must stay Ok, warn, and keep the honest give-up answer.
        let (engine, mock) = escalation_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("attempt 2"),
                text("attempt 3"),
            ],
            Some("claude-opus-escalated"),
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            summary.answer,
            "attempt 3

[verification still failing after 2 rounds — see transcript]"
        );
        // The attempt reached the provider under the escalation model id
        // (recorded even though the turn errored) — once.
        let requests = mock.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests.last().map(|r| r.model.as_str()),
            Some("claude-opus-escalated")
        );
    }

    /// Mutating tools execute without prompting. The default policy is Ask
    /// with no approver, which blocks every edit, so finish-gate fixtures
    /// that expect a real edit must opt in.
    fn approve_all() -> crate::ApprovalPolicy {
        crate::ApprovalPolicy {
            mode: crate::ApprovalMode::ApproveAll,
            ..crate::ApprovalPolicy::default()
        }
    }

    fn approve_all_config() -> EngineConfig {
        EngineConfig {
            approvals: approve_all(),
            ..EngineConfig::default()
        }
    }

    /// Engine over the write tool (plus the counting verify tool when
    /// `with_verify`) with an explicit config. Returns the verify handle and
    /// the mock for request inspection.
    fn finish_engine(
        script: Vec<TurnResponse>,
        config: EngineConfig,
        with_verify: bool,
    ) -> (
        Engine,
        std::sync::Arc<GateVerifyTool>,
        std::sync::Arc<crate::testing::MockProvider>,
    ) {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        let verify = std::sync::Arc::new(GateVerifyTool(std::sync::atomic::AtomicUsize::new(0)));
        if with_verify {
            registry.register(std::sync::Arc::clone(&verify) as std::sync::Arc<dyn Tool>);
        }
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, std::sync::Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config,
        };
        (engine, verify, mock)
    }

    #[tokio::test]
    async fn blocked_edit_does_not_arm_the_finish_gate() {
        // Default policy (Ask, no approver): the write is refused and never
        // executes, so the finish gate must not run verify on the user's behalf.
        let (engine, verify, _mock) = finish_engine(
            vec![call("write"), text("done")],
            EngineConfig::default(),
            true,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(
            verify.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a blocked edit must not arm verify"
        );
        assert_eq!(summary.answer, "done", "no verification note either");
        assert_eq!(summary.turns, 2);
    }

    #[tokio::test]
    async fn denied_verify_is_never_run_by_the_finish_gate() {
        // A real edit arms the gate, but `verify` is on the deny list: the
        // gate skips verification and the run ends with a visible note.
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: crate::ApprovalMode::ApproveAll,
                deny: vec!["verify".into()],
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let (engine, verify, _mock) =
            finish_engine(vec![call("write"), text("done")], config, true);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(verify.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            summary.answer,
            "done\n\n[verification skipped: verify is not permitted in this approval mode]"
        );
        assert_eq!(summary.turns, 2, "the skip ends the run, no feedback turn");
    }

    /// Tool that counts its executions under a fixed name (rule tests).
    struct CountingTool {
        name: &'static str,
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "counting tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutcome::ok("ran"))
        }
    }

    fn call_with(name: &str, arguments: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("c-{name}"),
                name: name.into(),
                arguments,
            }],
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    /// Engine over the given tools with an explicit config.
    fn engine_over(
        script: Vec<TurnResponse>,
        config: EngineConfig,
        tools: Vec<Arc<dyn Tool>>,
    ) -> Engine {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        let mock = Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock as Arc<dyn ModelProvider>);
        Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config,
        }
    }

    /// An approver that counts its calls and answers `answer`.
    fn counting_approver(
        answer: bool,
    ) -> (Arc<crate::Approver>, Arc<std::sync::atomic::AtomicUsize>) {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            answer
        });
        (approver, asked)
    }

    /// Comparable form of an admission verdict.
    fn admission_tag(admission: &Admission) -> String {
        match admission {
            Admission::Run => "run".to_string(),
            Admission::Ask => "ask".to_string(),
            Admission::Refused(message) => format!("refused: {message}"),
        }
    }

    fn rules_of(specs: &[(crate::permissions::RuleEffect, &str)]) -> crate::permissions::RuleSet {
        crate::permissions::RuleSet::new(
            specs
                .iter()
                .map(|(effect, spec)| crate::permissions::Rule::parse(*effect, spec).unwrap())
                .collect(),
        )
    }

    #[test]
    fn rule_deny_refuses_even_under_approve_all() {
        use crate::permissions::RuleEffect::Deny;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                rules: rules_of(&[(Deny, "bash(rm -rf*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission = engine.admission_for_call("bash", &json!({"command": "rm -rf /tmp/x"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `bash` denied by rule `deny bash(rm -rf*)`"
        );
        // A non-matching call still gets the mode's verdict.
        let ok = engine.admission_for_call("bash", &json!({"command": "ls"}));
        assert_eq!(admission_tag(&ok), "run");
    }

    #[tokio::test]
    async fn rule_ask_forces_an_ungated_tool_to_the_approver() {
        use crate::permissions::RuleEffect::Ask;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (approver, asked) = counting_approver(true);
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                rules: rules_of(&[(Ask, "read(.env*)")]),
                ..crate::ApprovalPolicy::default()
            },
            approver: Some(approver),
            ..EngineConfig::default()
        };
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call_with("read", json!({"path": ".env"})), text("done")],
            config,
            vec![read as Arc<dyn Tool>],
        );
        let admission = engine.admission_for_call("read", &json!({"path": ".env"}));
        assert_eq!(admission_tag(&admission), "ask");
        // Other paths stay on the ungated fast path.
        let plain = engine.admission_for_call("read", &json!({"path": "src/lib.rs"}));
        assert_eq!(admission_tag(&plain), "run");

        engine.run_task("read the secrets").await.unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "approved once"
        );
    }

    #[tokio::test]
    async fn rule_ask_without_an_approver_refuses_the_call() {
        use crate::permissions::RuleEffect::Ask;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                rules: rules_of(&[(Ask, "read(.env*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call_with("read", json!({"path": ".env"})), text("done")],
            config,
            vec![read as Arc<dyn Tool>],
        );
        let admission = engine.admission_for_call("read", &json!({"path": ".env"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `read` requires approval by rule `ask read(.env*)`"
        );
        engine.run_task("read the secrets").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rule_allow_runs_a_gated_tool_without_prompting() {
        use crate::permissions::RuleEffect::Allow;
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // The approver would refuse, so any prompt would block the write.
        let (approver, asked) = counting_approver(false);
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Ask,
                rules: rules_of(&[(Allow, "write(src/**)")]),
                ..crate::ApprovalPolicy::default()
            },
            approver: Some(approver),
            ..EngineConfig::default()
        };
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![
                call_with("write", json!({"path": "src/a.rs"})),
                text("done"),
            ],
            config,
            vec![write as Arc<dyn Tool>],
        );
        let admission = engine.admission_for_call("write", &json!({"path": "src/a.rs"}));
        assert_eq!(admission_tag(&admission), "run");
        engine.run_task("edit").await.unwrap();
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// What the model sees when `approver` answers a gated `write`.
    async fn write_result_with(approver: Option<Arc<crate::Approver>>) -> ToolOutcome {
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Ask,
                ..crate::ApprovalPolicy::default()
            },
            approver,
            ..EngineConfig::default()
        };
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(Vec::new(), config, vec![write as Arc<dyn Tool>]);
        let call = ToolCall {
            id: "c1".into(),
            name: "write".into(),
            arguments: json!({"path": "src/a.rs"}),
        };
        let ctx = ToolCtx {
            sandbox: engine.config.sandbox,
            working_dir: engine.config.working_dir.clone(),
            engine: None,
            session_id: None,
        };
        let (outcome, ran) = engine
            .execute_tool(SessionId::new_v4(), &call, &ctx, false)
            .await;
        assert!(!ran);
        outcome
    }

    /// A tool that records its arguments under a fixed name.
    struct RecordingTool {
        name: &'static str,
        log: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }
    #[async_trait]
    impl Tool for RecordingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "recording tool".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.log.lock().unwrap().push((self.name.to_string(), args));
            Ok(ToolOutcome::ok(format!("{} result", self.name)))
        }
    }

    type ToolLog = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    /// What the model sees for a bash `command` under `config` with the named
    /// file tools registered, and the calls the tools received.
    async fn bash_served(
        command: &str,
        config: EngineConfig,
        tools: &[&'static str],
    ) -> (ToolOutcome, bool, ToolLog) {
        let log: ToolLog = Arc::default();
        let mut registered: Vec<Arc<dyn Tool>> = Vec::new();
        for name in tools.iter().chain(&["bash"]) {
            registered.push(Arc::new(RecordingTool {
                name,
                log: Arc::clone(&log),
            }));
        }
        let engine = engine_over(Vec::new(), config, registered);
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": command}),
        };
        let ctx = ToolCtx {
            sandbox: engine.config.sandbox,
            working_dir: engine.config.working_dir.clone(),
            engine: None,
            session_id: None,
        };
        let session = engine.store.create_session("t").await.unwrap().id;
        let (out, ran) = engine.execute_tool(session, &call, &ctx, false).await;
        (out, ran, log)
    }

    fn ask_config(approve: bool) -> EngineConfig {
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| approve);
        EngineConfig {
            approver: Some(approver),
            ..EngineConfig::default()
        }
    }

    /// What the model sees for a bash `command` with `interceptor` on or off
    /// and the named file tools registered.
    async fn bash_result(
        command: &str,
        interceptor: bool,
        tools: &[&'static str],
    ) -> (ToolOutcome, bool) {
        let config = EngineConfig {
            bash_interceptor: interceptor,
            ..approve_all_config()
        };
        let (out, ran, log) = bash_served(command, config, tools).await;
        // `ran` here means: the bash tool itself executed.
        let bash_ran = log.lock().unwrap().iter().any(|(n, _)| n == "bash");
        let _ = ran;
        (out, bash_ran)
    }

    #[tokio::test]
    async fn a_plain_read_is_served_by_the_read_tool() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served("cat src/a.js", approve_all_config(), &all).await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(out.content, format!("{READ_HINT}\nread result"));
        assert_eq!(
            *log.lock().unwrap(),
            vec![("read".to_string(), json!({"path": "src/a.js"}))]
        );
        // head -n N becomes a limit; several files are each served.
        let (out, _, log) = bash_served("head -n 3 a.js", approve_all_config(), &all).await;
        assert!(out.content.starts_with(READ_HINT));
        assert_eq!(
            log.lock().unwrap()[0].1,
            json!({"path": "a.js", "limit": 3})
        );
        let (out, _, log) = bash_served("cat a.js b.js", approve_all_config(), &all).await;
        assert_eq!(log.lock().unwrap().len(), 2);
        assert!(out.content.contains("==> a.js <==\nread result"));
        assert!(out.content.contains("==> b.js <==\nread result"));
    }

    #[tokio::test]
    async fn one_turn_with_a_read_and_a_command_runs_both() {
        let log: ToolLog = Arc::default();
        let tools: Vec<Arc<dyn Tool>> = ["read", "bash"]
            .into_iter()
            .map(|name| {
                Arc::new(RecordingTool {
                    name,
                    log: Arc::clone(&log),
                }) as Arc<dyn Tool>
            })
            .collect();
        let batch = TurnResponse {
            tool_calls: vec![
                ToolCall {
                    id: "r".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.go"}),
                },
                ToolCall {
                    id: "t".into(),
                    name: "bash".into(),
                    arguments: json!({"command": "go test ./..."}),
                },
            ],
            ..call("read")
        };
        let engine = engine_over(vec![batch, text("done")], approve_all_config(), tools);
        let summary = engine.run_task("look and test").await.unwrap();
        assert_eq!(summary.turns, 2, "one tool turn, one answer");
        let names: Vec<String> = log.lock().unwrap().iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names, ["read", "bash"]);
    }

    #[tokio::test]
    async fn a_tail_runs_in_bash_with_a_hint() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served("tail -n 5 log.txt", approve_all_config(), &all).await;
        assert!(ran);
        assert_eq!(out.content, format!("{READ_HINT}\nbash result"));
        assert_eq!(log.lock().unwrap()[0].0, "bash");
    }

    #[tokio::test]
    async fn a_heredoc_write_goes_through_the_write_tool() {
        let all = ["read", "edit", "write"];
        let (out, ran, log) = bash_served(
            "cat > src/a.js <<'E'\nx = 1;\nE",
            approve_all_config(),
            &all,
        )
        .await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(out.content, format!("{WRITE_HINT}\nwrite result"));
        assert_eq!(
            *log.lock().unwrap(),
            vec![(
                "write".to_string(),
                json!({"path": "src/a.js", "content": "x = 1;\n", "overwrite": true})
            )]
        );
        // A write the shell would expand is refused as before.
        let (out, ran, log) =
            bash_served("cat > a.js <<EOF\n$HOME\nEOF", approve_all_config(), &all).await;
        assert!(out.is_error && !ran && out.content.contains("`write`"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_served_write_keeps_the_approval_semantics_of_write() {
        let all = ["read", "edit", "write"];
        let cmd = "echo hi > a.txt";
        // Ask mode, approver says no: the write tool's refusal comes back.
        let (out, ran, log) = bash_served(cmd, ask_config(false), &all).await;
        assert!(out.is_error && !ran, "{out:?}");
        assert!(log.lock().unwrap().is_empty());
        // Approved: the write runs.
        let (out, ran, log) = bash_served(cmd, ask_config(true), &all).await;
        assert!(ran && !out.is_error);
        assert_eq!(log.lock().unwrap()[0].0, "write");
    }

    #[tokio::test]
    async fn an_in_place_edit_is_refused_in_ask_mode_and_runs_elsewhere() {
        let all = ["read", "edit", "write"];
        let cmd = "sed -i 's/a/b/' src/a.js";
        let (out, ran, log) = bash_served(cmd, ask_config(true), &all).await;
        assert!(
            out.is_error && !ran && out.content.contains("`edit`"),
            "{out:?}"
        );
        assert!(log.lock().unwrap().is_empty());
        let (out, ran, log) = bash_served(cmd, approve_all_config(), &all).await;
        assert!(ran && !out.is_error);
        assert_eq!(out.content, format!("{EDIT_HINT}\nbash result"));
        assert_eq!(log.lock().unwrap()[0].0, "bash");
    }

    #[tokio::test]
    async fn a_served_write_arms_the_finish_gate_only_when_it_ran() {
        let call = ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: json!({"command": "echo hi > a.txt"}),
        };
        assert!(call_mutates_files(&call, &ToolOutcome::ok("served")));
        assert!(!call_mutates_files(&call, &ToolOutcome::err("denied")));
    }

    #[tokio::test]
    async fn the_interceptor_leaves_pipelines_and_other_commands_alone() {
        let all = ["read", "edit", "write"];
        for command in [
            "node --test test/a.test.js | grep ok",
            "cargo test",
            "cat a | head",
        ] {
            let (_, ran) = bash_result(command, true, &all).await;
            assert!(ran, "{command} must run");
        }
    }

    #[tokio::test]
    async fn preflight_refuses_a_command_that_cannot_work_and_runs_the_rest() {
        let on = || EngineConfig {
            shell_preflight: true,
            ..approve_all_config()
        };
        // A syntax error: refused with one line, the tool never runs.
        let (out, ran, log) = bash_served("if true; then echo x", on(), &[]).await;
        assert!(out.is_error && !ran, "{out:?}");
        assert!(out
            .content
            .starts_with("refused before running (preflight): shell syntax error"));
        assert_eq!(out.content.lines().count(), 1, "{}", out.content);
        assert!(log.lock().unwrap().is_empty());
        // A program that is nowhere.
        let (out, ran, _) = bash_served("zzz-no-such-program-qq --x", on(), &[]).await;
        assert!(out.is_error && !ran);
        assert!(out
            .content
            .contains("command not found: zzz-no-such-program-qq"));
        // A usual command runs.
        let (out, ran, log) = bash_served("echo hi && ls | head -1", on(), &[]).await;
        assert!(ran && !out.is_error, "{out:?}");
        assert_eq!(log.lock().unwrap().len(), 1);
        // Off (the default): even the broken command reaches the tool.
        let (_, ran, log) = bash_served("zzz-no-such-program-qq", approve_all_config(), &[]).await;
        assert!(ran);
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_interceptor_can_be_switched_off_and_needs_the_target_tool() {
        let all = ["read", "edit", "write"];
        let (_, ran) = bash_result("cat src/a.js", false, &all).await;
        assert!(ran, "bash_interceptor = false lets the command run");
        // No `read` tool registered: refusing would leave no way to read.
        let (_, ran) = bash_result("cat src/a.js", true, &["edit", "write"]).await;
        assert!(ran);
    }

    #[tokio::test]
    async fn an_explicit_deny_says_denied_by_the_user() {
        let approver: Arc<crate::Approver> = Arc::new(|_ask: &crate::ApprovalAsk<'_>| {
            crate::note_approval_denial(crate::ApprovalDenial::Denied);
            false
        });
        let outcome = write_result_with(Some(approver)).await;
        assert!(outcome.is_error);
        assert_eq!(outcome.content, "denied by the user");
    }

    #[tokio::test]
    async fn an_unanswered_approval_says_timed_out() {
        let approver: Arc<crate::Approver> = Arc::new(|_ask: &crate::ApprovalAsk<'_>| {
            crate::note_approval_denial(crate::ApprovalDenial::TimedOut);
            false
        });
        let outcome = write_result_with(Some(approver)).await;
        assert_eq!(
            outcome.content,
            "approval request timed out (no answer from the user)"
        );
    }

    #[tokio::test]
    async fn a_stale_timeout_note_does_not_leak_into_a_later_denial() {
        crate::note_approval_denial(crate::ApprovalDenial::TimedOut);
        let (approver, _asked) = counting_approver(false);
        let outcome = write_result_with(Some(approver)).await;
        assert_eq!(outcome.content, "denied by the user");
    }

    #[tokio::test]
    async fn no_approver_keeps_the_non_interactive_hint() {
        let outcome = write_result_with(None).await;
        assert!(
            outcome.content.contains("non-interactive run")
                && outcome.content.contains("--approve-all"),
            "{}",
            outcome.content
        );
    }

    #[test]
    fn rule_allow_keeps_deny_mode_blocking() {
        use crate::permissions::RuleEffect::Allow;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::Deny,
                rules: rules_of(&[(Allow, "write")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission = engine.admission_for_call("write", &json!({"path": "a"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: blocked by approval mode: deny"
        );
    }

    #[test]
    fn deny_list_beats_an_allow_rule() {
        use crate::permissions::RuleEffect::Allow;
        let config = EngineConfig {
            approvals: crate::ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                deny: vec!["bash".into()],
                rules: rules_of(&[(Allow, "bash(cargo*)")]),
                ..crate::ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let engine = engine_over(Vec::new(), config, Vec::new());
        let admission = engine.admission_for_call("bash", &json!({"command": "cargo test"}));
        assert_eq!(
            admission_tag(&admission),
            "refused: tool `bash` denied by configuration (--deny)"
        );
    }

    #[test]
    fn no_rules_leaves_admission_unchanged() {
        let cases = [
            (ApprovalMode::Ask, vec![], vec![]),
            (ApprovalMode::Deny, vec![], vec![]),
            (ApprovalMode::ApproveAll, vec![], vec![]),
            (ApprovalMode::Ask, vec!["write".to_string()], vec![]),
            (ApprovalMode::Ask, vec![], vec!["read".to_string()]),
        ];
        for (mode, allow, deny) in cases {
            let config = EngineConfig {
                approvals: crate::ApprovalPolicy {
                    mode,
                    allow: allow.clone(),
                    deny: deny.clone(),
                    ..crate::ApprovalPolicy::default()
                },
                ..EngineConfig::default()
            };
            let engine = engine_over(Vec::new(), config, Vec::new());
            for name in ["read", "write", "bash", "edit_lines", "mcp__fs__x"] {
                let args = json!({"path": "src/a.rs", "command": "ls"});
                assert_eq!(
                    admission_tag(&engine.admission_for_call(name, &args)),
                    admission_tag(&engine.admission(name)),
                    "{name} under {mode:?} allow={allow:?} deny={deny:?}"
                );
            }
        }
    }

    /// A tool-call turn that also carries non-empty assistant text.
    fn call_with_text(text: &str, name: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            ..call(name)
        }
    }

    #[tokio::test]
    async fn no_verify_tool_runs_exactly_one_self_check() {
        // Self-check on, no verify tool, escalation configured: the first
        // finish earns ONE self-check turn; the second finish ends the run.
        // No failure note and no escalation turn.
        let config = EngineConfig {
            self_check_on_finish: true,
            escalate_on_check_failure: Some("claude-opus-escalated".into()),
            ..approve_all_config()
        };
        let (engine, _verify, mock) = finish_engine(
            vec![call("write"), text("attempt 1"), text("attempt 2")],
            config,
            false,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        // The one-line reply to the check is an acknowledgement, not a
        // second answer: the real answer stays.
        assert_eq!(summary.answer, "attempt 1");
        assert_eq!(
            mock.requests().len(),
            3,
            "edit, first answer, exactly one self-check reply"
        );
        assert!(mock.requests().iter().all(|r| r.model == "m"));
    }

    #[test]
    fn short_ack_is_one_short_line_or_empty() {
        assert!(is_short_ack(""));
        assert!(is_short_ack("All requirements verified.\n"));
        assert!(!is_short_ack("| a | b |\n| - | - |"));
        assert!(!is_short_ack(&"x".repeat(201)));
    }

    #[tokio::test]
    async fn a_multi_line_self_check_reply_replaces_the_answer() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        let (engine, _verify, _mock) = finish_engine(
            vec![
                call("write"),
                text("attempt 1"),
                text("fixed the port\nand the name"),
            ],
            config,
            false,
        );
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "fixed the port\nand the name");
    }

    /// A bash stand-in that succeeds or fails on demand.
    struct GateBashTool(bool);
    #[async_trait]
    impl Tool for GateBashTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "test bash".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            // A command naming `FAILING` fails whatever the switch says.
            let failing = args
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("FAILING"));
            let command = args.get("command").and_then(|c| c.as_str()).unwrap_or("");
            // A compound line whose tests pass but whose last segment exits 1.
            if command.contains("SUMMARYOK") {
                return Ok(ToolOutcome::err(
                    "test result: ok. 3 passed; 0 failed; 0 ignored\nexit code: 1",
                ));
            }
            Ok(if self.0 && !failing {
                ToolOutcome::ok("ok\nexit code: 0")
            } else {
                ToolOutcome::err("boom\nexit code: 1")
            })
        }
    }

    fn bash_call(id: &str, command: &str) -> TurnResponse {
        TurnResponse {
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "bash".into(),
                arguments: json!({"command": command}),
            }],
            ..call("bash")
        }
    }

    /// Requests the mock saw after running `script` with bash outcome `ok`.
    async fn self_check_requests(script: Vec<TurnResponse>, bash_ok: bool) -> usize {
        let mut registry = ToolRegistry::new();
        registry.register(std::sync::Arc::new(GateWriteTool));
        registry.register(std::sync::Arc::new(GateBashTool(bash_ok)));
        let mock = std::sync::Arc::new(crate::testing::MockProvider::with_script(script));
        let mut providers: std::collections::HashMap<String, std::sync::Arc<dyn ModelProvider>> =
            std::collections::HashMap::new();
        providers.insert(
            "mock".into(),
            std::sync::Arc::clone(&mock) as std::sync::Arc<dyn ModelProvider>,
        );
        let engine = Engine {
            selector: std::sync::Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: std::sync::Arc::new(registry),
            store: std::sync::Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                self_check_on_finish: true,
                ..approve_all_config()
            },
        };
        engine.run_task("ship it").await.unwrap();
        mock.requests().len()
    }

    #[tokio::test]
    async fn passing_test_after_the_last_edit_skips_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "node --test test/duration.test.js"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "write, test, answer: no self-check turn");
    }

    #[tokio::test]
    async fn an_edit_after_the_passing_test_still_gets_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                call("write"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 5, "the later edit is unverified: self-check runs");
    }

    #[tokio::test]
    async fn failing_or_unrelated_bash_still_gets_the_self_check() {
        let failing = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                text("done"),
                text("ok"),
            ],
            false,
        )
        .await;
        assert_eq!(failing, 4, "a failing test is not evidence");
        let unrelated = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "ls -la"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(unrelated, 4, "ls is not a check");
    }

    #[tokio::test]
    async fn reads_and_test_runs_alone_never_arm_the_finish_gate() {
        let requests = self_check_requests(
            vec![
                bash_call("b1", "cat main.go"),
                bash_call("b2", "go test ./... 2>&1 | tail -20"),
                text("cannot be done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "no mutation: no self-check turn");
    }

    #[tokio::test]
    async fn a_bash_that_may_write_still_arms_the_finish_gate() {
        let requests = self_check_requests(
            vec![bash_call("b1", "python gen.py"), text("done"), text("ok")],
            true,
        )
        .await;
        assert_eq!(requests, 3, "a script may have written files: self-check");
    }

    #[tokio::test]
    async fn a_later_failing_adhoc_command_keeps_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "python adhoc.py FAILING"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 4, "write, test, failing script, answer: skip");
    }

    #[tokio::test]
    async fn a_later_failing_non_check_reader_keeps_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "grep FAILING log.txt"),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 4, "write, test, failing grep, answer: skip");
    }

    #[tokio::test]
    async fn a_compound_check_whose_tests_passed_skips_the_self_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call(
                    "b1",
                    "cargo test 2>&1 | tail -30; grep -rn raw src # SUMMARYOK",
                ),
                text("done"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 3, "write, compound test, answer: skip");
    }

    #[tokio::test]
    async fn a_later_failing_check_cancels_the_passing_check() {
        let requests = self_check_requests(
            vec![
                call("write"),
                bash_call("b1", "npm test"),
                bash_call("b2", "cargo test FAILING"),
                text("done"),
                text("ok"),
            ],
            true,
        )
        .await;
        assert_eq!(requests, 5, "the last check failed: self-check runs");
    }

    #[tokio::test]
    async fn provider_error_on_the_self_check_turn_keeps_the_answer() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        // The self-check reply hits the exhausted script: the pre-check
        // answer survives and the run stays Ok.
        let (engine, _verify, _mock) =
            finish_engine(vec![call("write"), text("attempt 1")], config, false);
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.answer, "attempt 1");
    }

    #[tokio::test]
    async fn provider_error_after_the_self_check_turn_propagates() {
        let config = EngineConfig {
            self_check_on_finish: true,
            ..approve_all_config()
        };
        // The self-check reply is a tool turn with text; the turn after it
        // errors (script exhausted). Only the immediate self-check turn may
        // be swallowed, so the error must reach the caller.
        let (engine, _verify, _mock) = finish_engine(
            vec![
                call("write"),
                text("attempt 1"),
                call_with_text("checking", "write"),
            ],
            config,
            false,
        );
        let result = engine.run_task("ship it").await;
        assert!(
            result.is_err(),
            "a provider error on a later turn must propagate, got {result:?}"
        );
    }

    /// Plan-phase fixtures (H2a). `PlanWriteTool` appends a plan to the
    /// run's log the way the real `plan` tool does (the engine supplies the
    /// session through the tool context).
    struct PlanWriteTool;
    #[async_trait]
    impl Tool for PlanWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "plan".into(),
                description: "test plan".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
            let (Some(engine), Some(session)) = (ctx.engine.as_ref(), ctx.session_id) else {
                return Ok(ToolOutcome::err("no session in context"));
            };
            engine
                .store
                .append(
                    session,
                    &SessionEvent::Plan {
                        items: plan_items(),
                    },
                )
                .await?;
            Ok(ToolOutcome::ok("plan set"))
        }
    }

    fn plan_items() -> Vec<modron_types::PlanItem> {
        vec![
            modron_types::PlanItem {
                text: "map the crate".into(),
                done_criteria: "crate listed".into(),
                status: "done".into(),
            },
            modron_types::PlanItem {
                text: "draft the fix".into(),
                done_criteria: String::new(),
                status: "pending".into(),
            },
        ]
    }

    const PLAN_TAIL: &str = "Current plan:\n[done] map the crate (done: crate listed)\n[pending] draft the fix\nPhase: plan (read-only).";

    fn plan_config(approvals: crate::ApprovalPolicy) -> EngineConfig {
        EngineConfig {
            phase: Phase::Plan,
            approvals,
            ..EngineConfig::default()
        }
    }

    #[test]
    fn plan_phase_refuses_gated_tools_even_under_approve_all_and_allow_rules() {
        let approve_all_plan = admission_engine(plan_config(approve_all()));
        assert_eq!(
            admission_tag(&approve_all_plan.admission_for_call("write", &json!({}))),
            format!("refused: {PLAN_PHASE_REFUSAL}")
        );
        assert_eq!(
            admission_tag(&approve_all_plan.admission("bash")),
            format!("refused: {PLAN_PHASE_REFUSAL}"),
            "every gated tool is refused, not just write"
        );
        let allow_rule_plan = admission_engine(plan_config(crate::ApprovalPolicy {
            mode: ApprovalMode::Ask,
            rules: rules_of(&[(crate::permissions::RuleEffect::Allow, "write")]),
            ..crate::ApprovalPolicy::default()
        }));
        assert_eq!(
            admission_tag(&allow_rule_plan.admission_for_call("write", &json!({"path": "a"}))),
            format!("refused: {PLAN_PHASE_REFUSAL}"),
            "an allow rule cannot lift the plan-phase refusal"
        );
    }

    /// Engine with no tools or script, for admission-level checks.
    fn admission_engine(config: EngineConfig) -> Engine {
        engine_over(Vec::new(), config, Vec::new())
    }

    #[tokio::test]
    async fn plan_phase_never_runs_a_gated_tool() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("write"), text("done")],
            plan_config(approve_all()),
            vec![write],
        );
        let summary = engine.run_task("plan it").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(summary.answer, "done");
    }

    #[tokio::test]
    async fn plan_phase_still_runs_ungated_tools() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read = Arc::new(CountingTool {
            name: "read",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("read"), text("done")],
            plan_config(crate::ApprovalPolicy::default()),
            vec![read],
        );
        engine.run_task("explore").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn build_phase_runs_gated_tools_under_approve_all() {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = Arc::new(CountingTool {
            name: "write",
            runs: Arc::clone(&runs),
        });
        let engine = engine_over(
            vec![call("write"), text("done")],
            approve_all_config(),
            vec![write],
        );
        engine.run_task("build it").await.unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn plan_tail_message_shapes() {
        let items = plan_items();
        let plan_with = plan_tail_message(Phase::Plan, Some(&items)).unwrap();
        assert_eq!(plan_with.content, PLAN_TAIL);
        let build_with = plan_tail_message(Phase::Build, Some(&items)).unwrap();
        assert_eq!(
            build_with.content,
            PLAN_TAIL.replace("\nPhase: plan (read-only).", "")
        );
        let plan_none = plan_tail_message(Phase::Plan, None).unwrap();
        assert_eq!(
            plan_none.content,
            "This session is in plan phase (read-only) and must end by recording a plan with the plan tool."
        );
        assert!(plan_tail_message(Phase::Build, None).is_none());
        assert!(plan_tail_message(Phase::Build, Some(&[])).is_none());
    }

    #[tokio::test]
    async fn plan_tail_is_transient_and_refreshed_after_a_plan_write() {
        use std::collections::HashMap;
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(PlanWriteTool));
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![
            call("plan"),
            text("done"),
        ]));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: plan_config(crate::ApprovalPolicy::default()),
        };
        let summary = engine.run_task("ship it").await.unwrap();
        assert_eq!(summary.turns, 2);

        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        // Turn 1: no plan yet, so the tail only states the phase; the
        // request is the task plus that tail.
        let first = &requests[0].messages;
        assert_eq!(first.len(), 2);
        assert_eq!(
            first.last().unwrap().content,
            "This session is in plan phase (read-only) and must end by recording a plan with the plan tool."
        );
        // Turn 2: the plan written during turn 1 is in the tail, last.
        let second = &requests[1].messages;
        assert_eq!(second.len(), 4, "task, plan call, plan result, tail");
        assert_eq!(second.last().unwrap().content, PLAN_TAIL);
        // Both requests say the tail is request-only, so a prompt cache
        // breakpoint stays before it.
        assert!(requests.iter().all(|r| r.uncached_tail == 1));

        // The tail is never persisted: no event carries it.
        let session = engine.store.list().await.unwrap()[0].id;
        let events = engine.store.load(session).await.unwrap();
        let dump = format!("{events:?}");
        assert!(!dump.contains("Current plan:"), "tail leaked into the log");
        assert!(
            !dump.contains("plan phase (read-only)"),
            "tail leaked into the log"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, SessionEvent::Plan { .. })),
            "the plan itself is recorded"
        );
    }

    #[tokio::test]
    async fn resumed_run_gets_the_plan_tail_not_a_transcript_copy() {
        let mock = Arc::new(crate::testing::MockProvider::with_script(vec![text(
            "continued",
        )]));
        let mut providers: std::collections::HashMap<String, Arc<dyn ModelProvider>> =
            std::collections::HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(crate::testing::StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(ToolRegistry::new()),
            store: Arc::new(crate::testing::InMemoryStore::default()),
            config: EngineConfig {
                phase: Phase::Build,
                ..EngineConfig::default()
            },
        };
        let session = engine.store.create_session("resume").await.unwrap().id;
        engine
            .store
            .append(
                session,
                &SessionEvent::Task {
                    text: "first".into(),
                },
            )
            .await
            .unwrap();
        engine
            .store
            .append(
                session,
                &SessionEvent::Plan {
                    items: plan_items(),
                },
            )
            .await
            .unwrap();
        engine.run_task_resuming(session, "again").await.unwrap();

        let requests = mock.requests();
        let messages = &requests[0].messages;
        // Task, the new task, and exactly one plan tail: the plan is not
        // also replayed as a transcript message.
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages.last().unwrap().content,
            PLAN_TAIL.replace("\nPhase: plan (read-only).", "")
        );
        assert!(messages
            .iter()
            .all(|m| !m.content.contains("standing plan")));
    }
}

#[cfg(test)]
mod claim_pass_tests {
    //! Claim checks and the working-tree diff (H4b) against the scripted
    //! mock provider. Only the new-file test touches git (a temp repo).
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, EngineConfig, ReviewDiffSource, ReviewerConfig, SessionStore,
        Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use modron_types::{Finding, ReviewVerdict, Severity};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A named tool: `write`/`bash` always succeed; `verify` succeeds only
    /// when `passes` is set.
    struct NamedTool {
        name: &'static str,
        passes: bool,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(if self.passes {
                ToolOutcome::ok("ok")
            } else {
                ToolOutcome::err("tests failed")
            })
        }
    }

    struct Harness {
        engine: Engine,
        mock: Arc<MockProvider>,
        store: Arc<InMemoryStore>,
    }

    fn build(script: Vec<TurnResponse>, config: EngineConfig, tools: Vec<NamedTool>) -> Harness {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(Arc::new(tool));
        }
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Harness {
            engine,
            mock,
            store,
        }
    }

    fn auto_approve() -> ApprovalPolicy {
        ApprovalPolicy {
            mode: ApprovalMode::ApproveAll,
            ..ApprovalPolicy::default()
        }
    }

    /// An agent file's body joins the normal prompt as a role section; the
    /// tool list stays.
    #[test]
    fn role_prompt_is_appended_after_the_tool_list() {
        let config = EngineConfig {
            role_prompt: "You review code.".into(),
            ..EngineConfig::default()
        };
        let h = build(
            vec![],
            config,
            vec![NamedTool {
                name: "read",
                passes: true,
            }],
        );
        let system = h.engine.assemble_system(&h.engine.tools.specs());
        let tools_at = system.find("- read:").expect("tool list kept");
        let role_at = system
            .find("## Your role\nYou review code.")
            .expect("role section");
        assert!(tools_at < role_at);
    }

    /// Named agents reach the system prompt only when `delegate` is there to
    /// start them.
    #[test]
    fn subagents_are_listed_only_with_the_delegate_tool() {
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            crate::PersonaSpec {
                description: Some("Reviews a diff for bugs.".into()),
                ..Default::default()
            },
        );
        let config = EngineConfig {
            personas,
            ..EngineConfig::default()
        };
        let with = build(
            vec![],
            config.clone(),
            vec![NamedTool {
                name: "delegate",
                passes: true,
            }],
        );
        let system = with.engine.assemble_system(&with.engine.tools.specs());
        assert!(system.contains("## Subagents"));
        assert!(system.contains("- reviewer: Reviews a diff for bugs."));
        let without = build(vec![], config, vec![]);
        let system = without
            .engine
            .assemble_system(&without.engine.tools.specs());
        assert!(!system.contains("## Subagents"));
    }

    fn fixed_diff(diff: Option<&str>) -> Option<Arc<ReviewDiffSource>> {
        let diff = diff.map(String::from);
        Some(Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>)
    }

    fn tool_turn(name: &str, arguments: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("{name}-call"),
                name: name.into(),
                arguments,
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    async fn reviews(
        h: &Harness,
        session: SessionId,
    ) -> Vec<(ReviewVerdict, Vec<Finding>, String)> {
        h.store
            .load(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Review {
                    verdict,
                    findings,
                    model,
                } => Some((verdict, findings, model)),
                _ => None,
            })
            .collect()
    }

    fn rules_config() -> EngineConfig {
        EngineConfig {
            approvals: auto_approve(),
            ..EngineConfig::default()
        }
    }

    #[tokio::test]
    async fn claim_without_a_reviewer_is_recorded_under_rules() {
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("All tests pass."),
            ],
            rules_config(),
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::Pass);
        assert_eq!(found[0].2, "rules");
        assert_eq!(found[0].1.len(), 1);
        assert_eq!(found[0].1[0].severity, Severity::P2);
        assert_eq!(h.mock.requests().len(), 2, "no reviewer call, no fix round");
    }

    #[tokio::test]
    async fn no_claim_records_nothing_without_a_reviewer() {
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("Edited the file."),
            ],
            rules_config(),
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn a_test_command_that_ran_silences_the_tests_claim() {
        let h = build(
            vec![
                tool_turn("bash", serde_json::json!({"command": "cargo test -q"})),
                tool_turn("write", serde_json::json!({})),
                reply("All tests pass."),
            ],
            rules_config(),
            vec![
                NamedTool {
                    name: "write",
                    passes: true,
                },
                NamedTool {
                    name: "bash",
                    passes: true,
                },
            ],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn failed_verify_claim_flips_pass_to_needs_fix_without_a_round() {
        // Ask mode: the approver grants the model's own verify call and
        // refuses the finish gate's, so verify ends failed and the gate
        // stands down (the run is not extended by the gate or a feedback round).
        let calls = Arc::new(AtomicUsize::new(0));
        let approver_calls = Arc::clone(&calls);
        let approver = Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            approver_calls.fetch_add(1, Ordering::SeqCst) == 0
        }) as Arc<crate::Approver>;
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                allow: vec!["write".into()],
                ..ApprovalPolicy::default()
            },
            approver: Some(approver),
            reviewer: Some(ReviewerConfig {
                model: "rev-model".into(),
                max_rounds: 1,
            }),
            review_diff_source: fixed_diff(Some("diff --git a/a b/a\n+x\n")),
            ..EngineConfig::default()
        };
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                tool_turn("verify", serde_json::json!({})),
                reply("All tests pass."),
                reply("VERDICT: PASS"),
            ],
            config,
            vec![
                NamedTool {
                    name: "write",
                    passes: true,
                },
                NamedTool {
                    name: "verify",
                    passes: false,
                },
            ],
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::NeedsFix);
        assert_eq!(found[0].2, "rev-model");
        assert!(
            found[0].1.iter().any(|f| f.severity == Severity::P1
                && f.text == "claims success, but the verify command failed"),
            "{:?}",
            found[0].1
        );
        assert_eq!(
            h.mock.requests().len(),
            4,
            "write, verify, answer, reviewer: no feedback round"
        );
    }

    #[tokio::test]
    async fn new_files_only_change_is_reviewed_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::write(dir.path().join("new.rs"), "fn main() {}\n").unwrap();

        let config = EngineConfig {
            approvals: auto_approve(),
            working_dir: dir.path().to_path_buf(),
            reviewer: Some(ReviewerConfig {
                model: "rev-model".into(),
                max_rounds: 1,
            }),
            review_diff_source: None,
            ..EngineConfig::default()
        };
        let h = build(
            vec![
                tool_turn("write", serde_json::json!({})),
                reply("Added new.rs."),
                reply("VERDICT: PASS"),
            ],
            config,
            vec![NamedTool {
                name: "write",
                passes: true,
            }],
        );
        let summary = h.engine.run_task("add new.rs").await.unwrap();
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, ReviewVerdict::Pass, "reviewed, not Skipped");
        let requests = h.mock.requests();
        let reviewer_prompt = &requests[2].messages[0].content;
        assert!(reviewer_prompt.contains("diff --git a/new.rs b/new.rs"));
        assert!(reviewer_prompt.contains("+fn main() {}"));
    }
}

#[cfg(test)]
mod review_pass_tests {
    //! Reviewer pass (H4a) against the scripted mock provider. The diff is
    //! injected through `EngineConfig::review_diff_source`, so no git repo
    //! is needed. The mock serves main turns and reviewer calls alike.
    use super::*;
    use crate::review::REVIEWER_SYSTEM;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, EngineConfig, ReviewDiffSource, ReviewerConfig, SessionStore,
        Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use modron_types::{Finding, ReviewVerdict, Severity};
    use std::collections::HashMap;

    /// A file-mutating tool that always succeeds (no verify tool registered,
    /// so the finish gate stays out of the way).
    struct ReviewWriteTool;

    #[async_trait]
    impl Tool for ReviewWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }

    struct Harness {
        engine: Engine,
        mock: Arc<MockProvider>,
        store: Arc<InMemoryStore>,
    }

    fn reviewer(max_rounds: u32) -> Option<ReviewerConfig> {
        Some(ReviewerConfig {
            model: "rev-model".into(),
            max_rounds,
        })
    }

    fn harness(
        script: Vec<TurnResponse>,
        reviewer: Option<ReviewerConfig>,
        diff: Option<&str>,
    ) -> Harness {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReviewWriteTool));
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let diff = diff.map(String::from);
        let source = Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>;
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            reviewer,
            review_diff_source: Some(source),
            ..EngineConfig::default()
        };
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Harness {
            engine,
            mock,
            store,
        }
    }

    fn write_call() -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "w1".into(),
                name: "write".into(),
                arguments: serde_json::json!({}),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn reply_with_usage(text: &str, usage: Usage) -> TurnResponse {
        TurnResponse {
            usage,
            ..reply(text)
        }
    }

    async fn reviews(
        h: &Harness,
        session: SessionId,
    ) -> Vec<(ReviewVerdict, Vec<Finding>, String)> {
        h.store
            .load(session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Review {
                    verdict,
                    findings,
                    model,
                } => Some((verdict, findings, model)),
                _ => None,
            })
            .collect()
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n+let x = 1;\n";

    #[tokio::test]
    async fn pass_verdict_is_recorded_and_the_run_ends() {
        let h = harness(
            vec![
                write_call(),
                reply("done"),
                reply("VERDICT: PASS\nP3 src/a.rs:1 - naming nit"),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done", "a pass leaves the answer alone");
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Pass);
        assert_eq!(found[0].2, "rev-model");
        assert_eq!(found[0].1.len(), 1, "findings on a pass are kept as notes");
        assert_eq!(found[0].1[0].severity, Severity::P3);
        assert_eq!(h.mock.requests().len(), 3, "main, main, one reviewer call");
    }

    #[tokio::test]
    async fn reviewer_call_is_tool_less_with_the_review_prompt() {
        let h = harness(
            vec![write_call(), reply("done"), reply("VERDICT: PASS")],
            reviewer(1),
            Some(DIFF),
        );
        h.engine.run_task("add x").await.unwrap();
        let requests = h.mock.requests();
        let review_request = requests.last().unwrap();
        assert_eq!(review_request.model, "rev-model");
        assert_eq!(review_request.system, REVIEWER_SYSTEM);
        assert!(
            review_request.tools.is_empty(),
            "the reviewer gets no tools"
        );
        assert_eq!(review_request.messages.len(), 1);
        let prompt = &review_request.messages[0].content;
        assert!(prompt.contains("add x") && prompt.contains("+let x = 1;"));
    }

    #[tokio::test]
    async fn needs_fix_feeds_back_then_is_bounded_by_max_rounds() {
        // write -> answer -> review NEEDS_FIX -> feedback -> fixed answer ->
        // review NEEDS_FIX again: max_rounds = 1 spent, so the run ends with
        // the second verdict recorded and no third review.
        let h = harness(
            vec![
                write_call(),
                reply("first answer"),
                reply("VERDICT: NEEDS_FIX\nP1 src/a.rs:4 - off by one in the bound"),
                reply("fixed answer"),
                reply("VERDICT: NEEDS_FIX\nP2 src/a.rs:9 - still wrong"),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "fixed answer");

        let requests = h.mock.requests();
        assert_eq!(
            requests.len(),
            5,
            "main, main, review, main after feedback, review"
        );
        let next_turn = &requests[3];
        assert!(
            next_turn
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.contains("P1 src/a.rs:4 - off by one")),
            "the findings reach the next main TurnRequest"
        );

        let found = reviews(&h, summary.session_id).await;
        let verdicts: Vec<ReviewVerdict> = found.iter().map(|r| r.0).collect();
        assert_eq!(
            verdicts,
            vec![ReviewVerdict::NeedsFix, ReviewVerdict::NeedsFix]
        );
    }

    #[tokio::test]
    async fn no_file_mutation_means_no_review() {
        let h = harness(vec![reply("just an answer")], reviewer(1), Some(DIFF));
        let summary = h.engine.run_task("explain").await.unwrap();
        assert_eq!(summary.answer, "just an answer");
        assert_eq!(h.mock.requests().len(), 1, "no reviewer call");
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn reviewer_not_configured_means_no_review() {
        let h = harness(vec![write_call(), reply("done")], None, Some(DIFF));
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(h.mock.requests().len(), 2);
        assert!(reviews(&h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn empty_diff_records_skipped_without_a_provider_call() {
        let h = harness(vec![write_call(), reply("done")], reviewer(1), None);
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(
            h.mock.requests().len(),
            2,
            "no reviewer call without a diff"
        );
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Skipped);
        assert!(found[0].1.is_empty());
    }

    #[tokio::test]
    async fn reviewer_provider_error_is_skipped_and_the_run_succeeds() {
        // The script ends after the main answer: the reviewer call errors.
        let h = harness(vec![write_call(), reply("done")], reviewer(1), Some(DIFF));
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "done", "the run still succeeds");
        let found = reviews(&h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Skipped);
    }

    #[tokio::test]
    async fn reviewer_usage_is_counted_in_the_run_total() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 10,
            cached_input_tokens: 0,
        };
        let h = harness(
            vec![
                write_call(),
                reply("done"),
                reply_with_usage("VERDICT: PASS", usage),
            ],
            reviewer(1),
            Some(DIFF),
        );
        let summary = h.engine.run_task("add x").await.unwrap();
        assert_eq!(
            summary.usage.input_tokens, 100,
            "review input is in the total"
        );
        assert_eq!(summary.usage.output_tokens, 10);
        let events = h.store.load(summary.session_id).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Usage { model, usage: u } if model == "rev-model" && u.input_tokens == 100
        )));
        assert!(summary.models_used.contains(&"rev-model".to_string()));
    }

    // ---- Independent review (`[review] independent`) ---------------------

    /// A tool that records each call's arguments and answers "ok".
    struct Recording {
        name: &'static str,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Tool for Recording {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.calls.lock().unwrap().push(args.to_string());
            Ok(ToolOutcome::ok("ran"))
        }
    }

    struct Independent {
        h: Harness,
        bash_calls: Arc<std::sync::Mutex<Vec<String>>>,
        dir: tempfile::TempDir,
    }

    fn independent(
        script: Vec<TurnResponse>,
        tweak: impl FnOnce(&mut EngineConfig),
        diff: Option<&str>,
    ) -> Independent {
        let dir = tempfile::tempdir().unwrap();
        let bash_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(ReviewWriteTool));
        registry.register(Arc::new(Recording {
            name: "bash",
            calls: Arc::clone(&bash_calls),
        }));
        registry.register(Arc::new(Recording {
            name: "read",
            calls: Default::default(),
        }));
        registry.register(Arc::new(Recording {
            name: "delegate",
            calls: Default::default(),
        }));
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let diff = diff.map(String::from);
        let source = Arc::new(move || diff.clone()) as Arc<ReviewDiffSource>;
        let mut config = EngineConfig {
            working_dir: dir.path().to_path_buf(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            review_independent: true,
            self_check_on_finish: true,
            review_diff_source: Some(source),
            ..EngineConfig::default()
        };
        tweak(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Independent {
            h: Harness {
                engine,
                mock,
                store,
            },
            bash_calls,
            dir,
        }
    }

    fn bash_call(command: &str) -> TurnResponse {
        TurnResponse {
            tool_calls: vec![ToolCall {
                id: format!("b-{command}"),
                name: "bash".into(),
                arguments: serde_json::json!({ "command": command }),
            }],
            stop_reason: StopReason::ToolUse,
            ..reply("")
        }
    }

    #[tokio::test]
    async fn independent_review_runs_fresh_with_task_diff_and_spec_text() {
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                reply("VERDICT: PASS\nno findings"),
            ],
            |_| {},
            Some(DIFF),
        );
        std::fs::write(i.dir.path().join("SPEC.md"), "RULE: always clamp to 100").unwrap();
        let summary = i.h.engine.run_task("add x per SPEC.md").await.unwrap();
        assert_eq!(summary.answer, "done");
        let requests = i.h.mock.requests();
        assert_eq!(
            requests.len(),
            3,
            "main, main, one review run, and no same-context self-check"
        );
        let review = requests.last().unwrap();
        assert!(review
            .system
            .starts_with(crate::review::INDEPENDENT_REVIEWER_SYSTEM));
        assert_eq!(review.model, "lead-model", "the lead model reviews");
        assert_eq!(review.messages.len(), 1, "fresh context: one message");
        let prompt = &review.messages[0].content;
        assert!(prompt.contains("add x per SPEC.md"));
        assert!(prompt.contains("+let x = 1;"));
        assert!(prompt.contains("RULE: always clamp to 100"), "{prompt}");
        let mut names: Vec<_> = review.tools.iter().map(|t| t.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["bash", "read"], "no write, no delegate");
        let found = reviews(&i.h, summary.session_id).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, ReviewVerdict::Pass);
    }

    #[tokio::test]
    async fn independent_review_uses_the_review_model_and_reports_its_usage() {
        let usage = Usage {
            input_tokens: 400,
            output_tokens: 20,
            cached_input_tokens: 0,
        };
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                reply_with_usage("VERDICT: PASS", usage),
            ],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "rev-model".into(),
                    max_rounds: 1,
                })
            },
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().last().unwrap().model, "rev-model");
        assert_eq!(
            summary.usage.input_tokens, 400,
            "review tokens in the total"
        );
        let events = i.h.store.load(summary.session_id).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::Usage { model, usage: u }
                if model == "review (rev-model)" && u.input_tokens == 400
        )));
    }

    #[tokio::test]
    async fn independent_findings_go_back_to_the_lead_once() {
        let i = independent(
            vec![
                write_call(),
                reply("first answer"),
                reply("VERDICT: NEEDS_FIX\nP1 src/a.rs:4 - off by one"),
                reply("fixed answer"),
                reply("VERDICT: NEEDS_FIX\nP2 src/a.rs:9 - still wrong"),
            ],
            |_| {},
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "fixed answer");
        let requests = i.h.mock.requests();
        assert_eq!(requests.len(), 5, "main, main, review, main, review");
        assert!(
            requests[3]
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.contains("P1 src/a.rs:4 - off by one")),
            "one message with the findings reaches the lead"
        );
        let rounds = reviews(&i.h, summary.session_id).await.len();
        assert_eq!(rounds, 2, "max_rounds = 1 feeds back once, then ends");
    }

    #[tokio::test]
    async fn independent_max_rounds_comes_from_review_max_rounds() {
        let i = independent(
            vec![
                write_call(),
                reply("a1"),
                reply("VERDICT: NEEDS_FIX\nP1 a.rs:1 - x"),
                reply("a2"),
                reply("VERDICT: NEEDS_FIX\nP1 a.rs:1 - y"),
                reply("a3"),
                reply("VERDICT: PASS"),
            ],
            |c| c.review_max_rounds = Some(2),
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(summary.answer, "a3");
        assert_eq!(i.h.mock.requests().len(), 7);
    }

    #[tokio::test]
    async fn independent_review_is_skipped_without_a_file_change() {
        let i = independent(vec![reply("just an answer")], |_| {}, Some(DIFF));
        let summary = i.h.engine.run_task("explain").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 1);
        assert!(reviews(&i.h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn independent_review_is_skipped_on_an_empty_diff() {
        let i = independent(vec![write_call(), reply("done")], |_| {}, None);
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2, "no review run");
        assert_eq!(
            reviews(&i.h, summary.session_id).await[0].0,
            ReviewVerdict::Skipped
        );
    }

    #[tokio::test]
    async fn delegated_work_arms_the_review() {
        let delegate = TurnResponse {
            tool_calls: vec![ToolCall {
                id: "d1".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({"task": "edit files"}),
            }],
            stop_reason: StopReason::ToolUse,
            ..reply("")
        };
        let i = independent(
            vec![delegate, reply("done"), reply("VERDICT: PASS")],
            |_| {},
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("migrate").await.unwrap();
        assert_eq!(
            i.h.mock.requests().len(),
            3,
            "the partner's diff is reviewed"
        );
        assert_eq!(reviews(&i.h, summary.session_id).await.len(), 1);
    }

    #[tokio::test]
    async fn independent_review_respects_the_token_budget_and_turn_cap() {
        // Budget nearly spent: the review is recorded as skipped, no run.
        let i = independent(
            vec![write_call(), reply("done")],
            |c| c.max_total_tokens = 1_000,
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
        assert_eq!(
            reviews(&i.h, summary.session_id).await[0].0,
            ReviewVerdict::Skipped
        );

        // No turn headroom: no review at all.
        let i = independent(
            vec![write_call(), reply("done")],
            |c| c.max_turns = 2,
            Some(DIFF),
        );
        let summary = i.h.engine.run_task("add x").await.unwrap();
        assert_eq!(i.h.mock.requests().len(), 2);
        assert!(reviews(&i.h, summary.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn reviewer_bash_runs_tests_but_refuses_writes() {
        let i = independent(
            vec![
                write_call(),
                reply("done"),
                bash_call("echo pwned > f.txt"),
                bash_call("cargo test"),
                reply("VERDICT: PASS"),
            ],
            |_| {},
            Some(DIFF),
        );
        i.h.engine.run_task("add x").await.unwrap();
        let ran = i.bash_calls.lock().unwrap().clone();
        assert_eq!(ran.len(), 1, "only the test command reached bash: {ran:?}");
        assert!(ran[0].contains("cargo test"));
        let requests = i.h.mock.requests();
        let last = requests.last().unwrap();
        assert!(
            last.messages
                .iter()
                .any(|m| m.content.contains("refused in review")),
            "the reviewer is told why the write was refused"
        );
    }
}

#[cfg(test)]
mod delegation_policy_tests {
    //! `[pair] policy = "auto"`: one steer when a turn's tool output shows
    //! enough independent units; silent otherwise.
    use super::*;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, DelegationPolicy, EngineConfig, SessionStore, Tool,
        ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;

    struct Fixed {
        name: &'static str,
        output: String,
    }

    #[async_trait]
    impl Tool for Fixed {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "test".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _a: serde_json::Value, _c: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok(self.output.clone()))
        }
    }

    fn failing(n: usize) -> String {
        (0..n)
            .map(|i| format!("test mod{i}::case ... FAILED\n"))
            .collect()
    }

    fn call(name: &str, args: serde_json::Value) -> TurnResponse {
        TurnResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("{name}-{}", uuid::Uuid::new_v4()),
                name: name.into(),
                arguments: args,
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn done() -> TurnResponse {
        TurnResponse {
            text: "done".into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn test_run() -> TurnResponse {
        call("bash", serde_json::json!({"command": "cargo test"}))
    }

    async fn run(
        script: Vec<TurnResponse>,
        units: usize,
        policy: Option<DelegationPolicy>,
        with_delegate: bool,
    ) -> Vec<Arc<crate::TurnRequest>> {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Fixed {
            name: "bash",
            output: failing(units),
        }));
        if with_delegate {
            registry.register(Arc::new(Fixed {
                name: "delegate",
                output: "partner done".into(),
            }));
        }
        let mock = Arc::new(MockProvider::with_script(script));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()) as Arc<dyn SessionStore>,
            config: EngineConfig {
                approvals: ApprovalPolicy {
                    mode: ApprovalMode::ApproveAll,
                    ..ApprovalPolicy::default()
                },
                delegation_policy: policy,
                ..EngineConfig::default()
            },
        };
        engine.run_task("fix the tests").await.unwrap();
        mock.requests()
    }

    fn policy(min_units: usize) -> Option<DelegationPolicy> {
        Some(DelegationPolicy {
            min_units,
            agent: "partner".into(),
        })
    }

    fn hints(request: &crate::TurnRequest) -> usize {
        request
            .messages
            .iter()
            .filter(|m| m.role == Role::User && m.content.contains("Delegation hint"))
            .count()
    }

    #[tokio::test]
    async fn enough_failing_modules_steer_the_lead_exactly_once() {
        let requests = run(
            vec![test_run(), test_run(), test_run(), done()],
            7,
            policy(6),
            true,
        )
        .await;
        assert_eq!(requests.len(), 4);
        assert_eq!(hints(&requests[0]), 0, "nothing to measure before turn one");
        assert_eq!(hints(&requests[1]), 1, "the steer follows the first turn");
        assert_eq!(hints(&requests[3]), 1, "and is not repeated");
        let text = requests[1]
            .messages
            .iter()
            .find(|m| m.content.contains("Delegation hint"))
            .unwrap();
        assert!(text.content.contains("7 failing test files or modules"));
        assert!(text.content.contains("review the partner's diffs"));
    }

    #[tokio::test]
    async fn too_few_units_send_no_steer() {
        let requests = run(vec![test_run(), done()], 5, policy(6), true).await;
        assert_eq!(hints(&requests[1]), 0);
    }

    #[tokio::test]
    async fn policy_off_and_non_pair_runs_send_no_steer() {
        let off = run(vec![test_run(), done()], 9, None, true).await;
        assert_eq!(hints(&off[1]), 0, "policy off");
        let no_pair = run(vec![test_run(), done()], 9, policy(6), false).await;
        assert_eq!(hints(&no_pair[1]), 0, "no delegate tool means no pair mode");
    }

    #[tokio::test]
    async fn a_lead_that_already_delegated_is_left_alone() {
        let requests = run(
            vec![
                call("delegate", serde_json::json!({"task": "x"})),
                test_run(),
                done(),
            ],
            9,
            policy(6),
            true,
        )
        .await;
        assert_eq!(hints(requests.last().unwrap()), 0);
    }
}

#[cfg(test)]
mod context_tests {
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        CompactionPolicy, Engine, EngineConfig, ModelProvider, Result, Role, SessionEvent,
        SessionStore, StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec,
        TurnResponse, Usage,
    };
    use async_trait::async_trait;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    const TASK: &str = "Review the login module end to end and list the auth edge cases.";
    const SUMMARY: &str = "TASK: review login module. DECISIONS: none. EDITS: none. \
OPEN ITEMS: write the fix.";

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo_tool".into(),
                description: "Echoes a short confirmation.".into(),
                parameters: json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("echo ok"))
        }
    }

    fn config() -> EngineConfig {
        EngineConfig {
            working_dir: PathBuf::from("/nonexistent/modron-context-test"),
            system: "You are a test agent.".into(),
            compaction: CompactionPolicy {
                // Autocompaction stays out of the way: only the manual
                // command compacts in these tests.
                enabled: false,
                threshold_frac: 0.8,
                min_interval_turns: 2,
                tail_messages: 2,
                summary_max_bytes: 2048,
                bitmap_compaction: false,
            },
            ..EngineConfig::default()
        }
    }

    fn engine(provider: Arc<MockProvider>, store: Arc<InMemoryStore>) -> Engine {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider);
        Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store,
            config: config(),
        }
    }

    fn tool_call(id: &str, text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "echo_tool".into(),
                arguments: json!({}),
            }],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    fn text_reply(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    /// Three tool-call turns with a long chatty middle turn, then a final
    /// answer: the history a manual compaction has real work to do on.
    fn long_run_script() -> Vec<TurnResponse> {
        let long = "chatty analysis of the login module. ".repeat(200);
        vec![
            tool_call("call_1", ""),
            tool_call("call_2", &long),
            tool_call("call_3", "short note"),
            text_reply("finished the sweep"),
        ]
    }

    #[tokio::test]
    async fn compact_session_on_long_history_writes_one_compaction_and_resume_starts_from_summary()
    {
        let mut script = long_run_script();
        // The summarizer call comes next, then the resumed run's answer.
        script.push(text_reply(SUMMARY));
        script.push(text_reply("resumed answer"));
        let provider = Arc::new(MockProvider::with_script(script));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let summary = engine.run_task(TASK).await.unwrap();
        let id = summary.session_id;

        let outcome = engine.compact_session(id).await.unwrap();
        assert!(outcome.compacted, "long history compacts: {outcome:?}");
        assert!(
            outcome.tokens_after < outcome.tokens_before,
            "compaction shrinks the context: {outcome:?}"
        );
        assert!(outcome.note.starts_with("compacted:"), "{}", outcome.note);
        assert_eq!(outcome.usage.input_tokens, 10, "summarizer usage returned");

        let events = store.load(id).await.unwrap();
        let compactions: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                SessionEvent::Compaction { summary, .. } => Some(summary),
                _ => None,
            })
            .collect();
        assert_eq!(compactions.len(), 1, "exactly one Compaction event");
        assert_eq!(compactions[0], SUMMARY);

        let resumed = engine.run_task_resuming(id, "keep going").await.unwrap();
        assert_eq!(resumed.answer, "resumed answer");

        let requests = provider.requests();
        assert_eq!(requests.len(), 6, "4 run turns + summarizer + resumed turn");
        let messages = &requests[5].messages;
        assert_eq!(
            messages[0].content,
            format!("Conversation compacted; summary of earlier work:\n{SUMMARY}"),
            "resume starts from the compact state"
        );
        assert!(
            !messages
                .iter()
                .any(|m| m.content.contains("chatty analysis")),
            "the summarized middle turn is not replayed"
        );
        let last = messages.last().unwrap();
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content, "keep going");
    }

    #[tokio::test]
    async fn compact_session_on_short_history_is_a_noop() {
        let provider = Arc::new(MockProvider::with_script(vec![text_reply("hi")]));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let summary = engine.run_task(TASK).await.unwrap();
        let id = summary.session_id;
        let before = store.load(id).await.unwrap().len();

        let outcome = engine.compact_session(id).await.unwrap();
        assert!(!outcome.compacted, "two items fit in the kept tail");
        assert_eq!(outcome.tokens_after, outcome.tokens_before);
        assert!(!outcome.note.is_empty());
        assert_eq!(
            store.load(id).await.unwrap().len(),
            before,
            "nothing written"
        );
        assert_eq!(provider.requests().len(), 1, "no summarizer call");
    }

    #[tokio::test]
    async fn context_gauge_grows_with_history_and_drops_after_compaction() {
        let mut script = long_run_script();
        script.push(text_reply(SUMMARY));
        let provider = Arc::new(MockProvider::with_script(script));
        let store = Arc::new(InMemoryStore::new());
        let engine = engine(Arc::clone(&provider), Arc::clone(&store));

        let empty_id = store.create_session("empty").await.unwrap().id;
        let empty = engine.context_gauge(empty_id).await.unwrap();
        assert!(empty.used > 0, "system and tool specs always count");
        assert_eq!(
            empty.window, engine.config.max_input_tokens,
            "no model window: the global cap"
        );

        let id = engine.run_task(TASK).await.unwrap().session_id;
        let grown = engine.context_gauge(id).await.unwrap();
        assert!(
            grown.used > empty.used,
            "history grows the gauge: {grown:?} vs {empty:?}"
        );
        assert!(grown.window <= engine.config.max_input_tokens);

        engine.compact_session(id).await.unwrap();
        let compacted = engine.context_gauge(id).await.unwrap();
        assert!(
            compacted.used < grown.used,
            "compaction drops the gauge: {compacted:?} vs {grown:?}"
        );
    }
}

/// H3b: `delegate` starts without its own prompt in Ask mode with an
/// approver (the child's gated calls are the prompts), and several delegate
/// calls in one turn run concurrently.
#[cfg(test)]
mod delegate_approval_tests {
    use crate::permissions::RuleEffect;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalAsk, ApprovalMode, ApprovalPolicy, Engine, EngineConfig, ModelProvider, Result,
        StopReason, Tool, ToolCall, ToolCtx, ToolOutcome, ToolRegistry, ToolSpec, TurnResponse,
        Usage,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Stand-in `delegate` that passes a two-party barrier. Both calls of one
    /// turn reach it only when they run concurrently; sequential dispatch
    /// makes the first wait time out and report `sequential`.
    struct BarrierDelegate {
        barrier: Arc<tokio::sync::Barrier>,
        met: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for BarrierDelegate {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "delegate".into(),
                description: "barrier stand-in".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            let timed =
                tokio::time::timeout(std::time::Duration::from_secs(2), self.barrier.wait()).await;
            if timed.is_ok() {
                self.met.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutcome::ok("met"))
            } else {
                Ok(ToolOutcome::err("sequential"))
            }
        }
    }

    fn engine_with(
        config: EngineConfig,
        tools: Vec<Arc<dyn Tool>>,
        script: MockProvider,
    ) -> Engine {
        let mut registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool);
        }
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("anthropic".into(), Arc::new(script));
        Engine {
            selector: Arc::new(StaticSelector::new("claude-haiku-4-5", "anthropic")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: EngineConfig {
                default_provider: "anthropic".into(),
                default_model: "claude-haiku-4-5".into(),
                ..config
            },
        }
    }

    fn asking_config(mode: ApprovalMode, approver: bool) -> EngineConfig {
        let counting: Arc<crate::Approver> = Arc::new(|_ask: &ApprovalAsk<'_>| true);
        EngineConfig {
            approvals: ApprovalPolicy {
                mode,
                ..ApprovalPolicy::default()
            },
            approver: approver.then_some(counting),
            ..EngineConfig::default()
        }
    }

    fn tag(admission: super::Admission) -> String {
        match admission {
            super::Admission::Run => "run".into(),
            super::Admission::Ask => "ask".into(),
            super::Admission::Refused(message) => format!("refused: {message}"),
        }
    }

    fn admission_tag(engine: &Engine, name: &str) -> String {
        tag(engine.admission(name))
    }

    #[test]
    fn delegate_starts_without_a_prompt_only_in_ask_mode_with_an_approver() {
        let script = || MockProvider::new();
        let ask_with = engine_with(asking_config(ApprovalMode::Ask, true), vec![], script());
        assert_eq!(admission_tag(&ask_with, "delegate"), "run");

        // Non-interactive Ask (no approver) keeps the old gate.
        let ask_without = engine_with(asking_config(ApprovalMode::Ask, false), vec![], script());
        assert!(admission_tag(&ask_without, "delegate").starts_with("refused"));

        // Deny mode stays the ceiling.
        let deny = engine_with(asking_config(ApprovalMode::Deny, true), vec![], script());
        assert!(admission_tag(&deny, "delegate").starts_with("refused"));

        // An ask rule still prompts for delegate; a deny entry still refuses.
        let mut ruled = asking_config(ApprovalMode::Ask, true);
        ruled.approvals.rules =
            crate::permissions::RuleSet::new(vec![crate::permissions::Rule::parse(
                RuleEffect::Ask,
                "delegate",
            )
            .unwrap()]);
        let ruled = engine_with(ruled, vec![], script());
        // Rules are evaluated per call (admission_for_call), not by admission().
        let verdict = ruled.admission_for_call("delegate", &serde_json::json!({}));
        assert_eq!(tag(verdict), "ask");

        let mut denied = asking_config(ApprovalMode::Ask, true);
        denied.approvals.deny = vec!["delegate".into()];
        let denied = engine_with(denied, vec![], script());
        assert!(admission_tag(&denied, "delegate").starts_with("refused"));
    }

    #[tokio::test]
    async fn two_delegates_in_one_turn_run_concurrently_under_ask_with_an_approver() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let met = Arc::new(AtomicUsize::new(0));
        let tool = Arc::new(BarrierDelegate {
            barrier,
            met: Arc::clone(&met),
        });
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "delegate".into(),
            arguments: serde_json::json!({"task": id}),
        };
        let fan_out = TurnResponse {
            text: String::new(),
            tool_calls: vec![call("d1"), call("d2")],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let approver: Arc<crate::Approver> = Arc::new(move |_ask: &ApprovalAsk<'_>| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        });
        let mut config = asking_config(ApprovalMode::Ask, true);
        config.approver = Some(approver);
        let engine = engine_with(
            config,
            vec![tool as Arc<dyn Tool>],
            MockProvider::new()
                .then_response(fan_out)
                .then_text("both started"),
        );
        let summary = engine.run_task("fan out").await.unwrap();
        assert_eq!(summary.answer, "both started");
        assert_eq!(
            met.load(Ordering::SeqCst),
            2,
            "both delegate calls reached the barrier (concurrent dispatch)"
        );
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "starting a delegate asks nobody; its children do"
        );
    }
}

#[cfg(test)]
mod model_role_tests {
    //! H7c model roles against the scripted mock. Every provider call goes to
    //! one recording mock, so each request's `model` shows which role or
    //! route answered the turn.
    use super::*;
    use crate::subagent::ForcedSelector;
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalMode, ApprovalPolicy, CompactionPolicy, EngineConfig, ModelRoles, ReviewDiffSource,
        ReviewerConfig, Tool, ToolRegistry,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;

    /// A file-mutating tool (so the reviewer pass has something to review).
    struct RoleWriteTool;

    #[async_trait]
    impl Tool for RoleWriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "write".into(),
                description: "test write".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> Result<ToolOutcome> {
            Ok(ToolOutcome::ok("wrote"))
        }
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n+let x = 1;\n";

    fn text(text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_blocks: Vec::new(),
        }
    }

    fn write_turn(id: &str, text: &str) -> TurnResponse {
        TurnResponse {
            text: text.into(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: "write".into(),
                arguments: serde_json::json!({}),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            provider_blocks: Vec::new(),
        }
    }

    /// Engine on the mock provider ("mock", routed as `mock-model`), with
    /// the default model `mock-default` for provider fallbacks.
    fn role_engine(
        script: Vec<TurnResponse>,
        configure: impl FnOnce(&mut EngineConfig),
    ) -> (Engine, Arc<MockProvider>) {
        let mock = Arc::new(MockProvider::with_script(script));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RoleWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        let mut config = EngineConfig {
            working_dir: std::env::temp_dir(),
            default_provider: "mock".into(),
            default_model: "mock-default".into(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            compaction: CompactionPolicy {
                enabled: false,
                tail_messages: 2,
                ..CompactionPolicy::default()
            },
            ..EngineConfig::default()
        };
        configure(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config,
        };
        (engine, mock)
    }

    fn roles(plan: Option<&str>, critic: Option<&str>) -> ModelRoles {
        ModelRoles {
            plan: plan.map(String::from),
            critic: critic.map(String::from),
            ..ModelRoles::default()
        }
    }

    #[tokio::test]
    async fn empty_roles_send_the_router_model_as_before() {
        let (engine, mock) = role_engine(vec![text("answer")], |_| {});
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "no extra calls");
        assert_eq!(requests[0].model, "mock-model");
    }

    #[tokio::test]
    async fn plan_role_applies_only_in_the_plan_phase() {
        let (build, build_mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
        });
        build.run_task("task").await.unwrap();
        assert_eq!(build_mock.requests()[0].model, "mock-model");

        let (plan, plan_mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        plan.run_task("task").await.unwrap();
        assert_eq!(plan_mock.requests()[0].model, "plan-model");
    }

    #[tokio::test]
    async fn a_pin_beats_the_plan_role() {
        let (mut engine, mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        engine.selector = Arc::new(ForcedSelector::pin(
            Arc::new(StaticSelector::new("mock-model", "mock")),
            "pinned-model",
            "mock",
        ));
        engine.run_task("task").await.unwrap();
        assert_eq!(mock.requests()[0].model, "pinned-model");
    }

    #[tokio::test]
    async fn unresolvable_plan_role_falls_back_and_the_run_succeeds() {
        let (mut engine, mock) = role_engine(vec![text("answer")], |c| {
            c.roles = roles(Some("plan-model"), None);
            c.phase = Phase::Plan;
        });
        // The selector's provider is not registered: the router's own turn
        // rides the default provider, and the role cannot resolve to itself.
        engine.selector = Arc::new(StaticSelector::new("mock-model", "missing"));
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert_eq!(mock.requests()[0].model, "mock-default");
    }

    #[tokio::test]
    async fn critic_role_alone_enables_one_review_call_on_its_model() {
        let (engine, mock) = role_engine(
            vec![write_turn("w1", ""), text("done"), text("looks fine")],
            |c| {
                c.roles = roles(None, Some("critic-model"));
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 3, "main, main, one reviewer call");
        assert_eq!(requests[2].model, "critic-model");
        assert!(requests[2].tools.is_empty(), "the reviewer is tool-less");
    }

    #[tokio::test]
    async fn explicit_reviewer_model_wins_over_the_critic_role() {
        let (engine, mock) = role_engine(
            vec![write_turn("w1", ""), text("done"), text("looks fine")],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "rev-model".into(),
                    max_rounds: 1,
                });
                c.roles = roles(None, Some("critic-model"));
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].model, "rev-model");
    }

    #[tokio::test]
    async fn unresolvable_critic_role_means_no_review() {
        let (mut engine, mock) = role_engine(vec![write_turn("w1", ""), text("done")], |c| {
            c.roles = roles(None, Some("critic-model"));
            c.review_diff_source =
                Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
        });
        engine.selector = Arc::new(StaticSelector::new("mock-model", "missing"));
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "done");
        assert_eq!(mock.requests().len(), 2, "no reviewer call");
    }

    #[tokio::test]
    async fn subagent_role_reaches_delegate_but_not_explore() {
        let (engine, mock) = role_engine(vec![text("child answer"), text("explore answer")], |c| {
            c.roles = ModelRoles {
                subagent: Some("sub-model".into()),
                ..ModelRoles::default()
            };
        });
        crate::subagent::delegate(&engine, "do a thing", None, None, 50_000, None)
            .await
            .unwrap();
        crate::subagent::explore(&engine, "look around", 50_000)
            .await
            .unwrap();
        let requests = mock.requests();
        assert_eq!(requests[0].model, "sub-model", "delegate child");
        assert_eq!(
            requests[1].model, "mock-model",
            "explore stays on the router"
        );
    }

    #[tokio::test]
    async fn summary_role_drives_the_compaction_summary() {
        let long = "chatty analysis of the login module. ".repeat(200);
        let (engine, mock) = role_engine(
            vec![
                write_turn("w1", &long),
                write_turn("w2", &long),
                write_turn("w3", &long),
                text("final answer"),
                text("summary of earlier work"),
            ],
            |c| {
                c.roles = ModelRoles {
                    summary: Some("summary-model".into()),
                    ..ModelRoles::default()
                };
            },
        );
        let run = engine.run_task("task").await.unwrap();
        let outcome = engine.compact_session(run.session_id).await.unwrap();
        assert!(outcome.compacted, "long history compacts: {outcome:?}");
        let requests = mock.requests();
        assert_eq!(requests[0].model, "mock-model", "run turns use the router");
        assert_eq!(
            requests.last().unwrap().model,
            "summary-model",
            "the summarizer uses the summary role"
        );
    }

    /// Two distinct mock providers: `mock` (the router's, serving
    /// `mock-model`) and `other`. Each records only the requests it served.
    /// The lookup maps every `other-*` model id to `other`.
    fn two_provider_engine(
        mock_script: Vec<TurnResponse>,
        other_script: Vec<TurnResponse>,
        configure: impl FnOnce(&mut EngineConfig),
    ) -> (Engine, Arc<MockProvider>, Arc<MockProvider>) {
        let mock = Arc::new(MockProvider::with_script(mock_script));
        let other = Arc::new(MockProvider::with_script(other_script));
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(RoleWriteTool));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::clone(&mock) as Arc<dyn ModelProvider>);
        providers.insert("other".into(), Arc::clone(&other) as Arc<dyn ModelProvider>);
        let mut config = EngineConfig {
            working_dir: std::env::temp_dir(),
            default_provider: "mock".into(),
            default_model: "mock-default".into(),
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            compaction: CompactionPolicy {
                enabled: false,
                tail_messages: 2,
                ..CompactionPolicy::default()
            },
            provider_lookup: Some(Arc::new(|model: &str| {
                model.starts_with("other-").then(|| "other".to_string())
            }) as Arc<crate::ProviderLookup>),
            ..EngineConfig::default()
        };
        configure(&mut config);
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config,
        };
        (engine, mock, other)
    }

    #[test]
    fn model_refs_parse_bare_and_explicit_forms() {
        use super::parse_model_ref;
        use super::ModelRef::{Bare, Explicit};
        assert_eq!(
            parse_model_ref("claude-opus-5-5"),
            Ok(Bare("claude-opus-5-5"))
        );
        assert_eq!(
            parse_model_ref("anthropic::claude-opus-5-5"),
            Ok(Explicit {
                provider: "anthropic",
                model: "claude-opus-5-5"
            })
        );
        // Single colons and slashes belong to the model id, not a separator.
        assert_eq!(parse_model_ref("llama3:8b"), Ok(Bare("llama3:8b")));
        assert_eq!(
            parse_model_ref("anthropic/claude-x"),
            Ok(Bare("anthropic/claude-x"))
        );
        assert_eq!(
            parse_model_ref("openai-compat::llama3:8b"),
            Ok(Explicit {
                provider: "openai-compat",
                model: "llama3:8b"
            })
        );
        assert_eq!(
            parse_model_ref("openai-compat::anthropic/claude-x"),
            Ok(Explicit {
                provider: "openai-compat",
                model: "anthropic/claude-x"
            })
        );
        // Empty parts are rejected, never guessed.
        assert!(parse_model_ref("").is_err());
        assert!(parse_model_ref("::model").is_err());
        assert!(parse_model_ref("provider::").is_err());
        assert!(parse_model_ref("::").is_err());
    }

    #[tokio::test]
    async fn lookup_sends_the_plan_role_to_its_provider() {
        let (engine, mock, other) = two_provider_engine(vec![], vec![text("answer")], |c| {
            c.roles = roles(Some("other-plan"), None);
            c.phase = Phase::Plan;
        });
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert!(
            mock.requests().is_empty(),
            "the router's provider is not used"
        );
        let requests = other.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "other-plan");
    }

    #[tokio::test]
    async fn explicit_prefix_beats_the_lookup() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("mock::other-plan"), None);
            c.phase = Phase::Plan;
        });
        engine.run_task("task").await.unwrap();
        assert!(other.requests().is_empty(), "the lookup would pick `other`");
        assert_eq!(
            mock.requests()[0].model,
            "other-plan",
            "the prefix is stripped on the wire"
        );
    }

    /// A pick whose provider has no credentials (and no usable default) is
    /// worded for the user: which provider, and `/auth` as the way out, not
    /// the engine's provider map.
    #[test]
    fn an_unconfigured_provider_is_named_with_the_way_out() {
        let (engine, _mock, _other) = two_provider_engine(vec![], vec![], |c| {
            c.default_provider = "nowhere".into();
        });
        let choice = ModelChoice {
            model: "gpt-6-luna".into(),
            provider: "chatgpt".into(),
            reason: "test".into(),
            confident: true,
            context_window: None,
        };
        let err = match engine.resolve_provider(&choice) {
            Ok(_) => panic!("chatgpt is not registered"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("chatgpt is not set up"), "{err}");
        assert!(err.contains("/auth chatgpt"), "{err}");
        assert!(!err.contains("Engine.providers"), "{err}");
    }

    #[tokio::test]
    async fn unregistered_prefix_falls_back_and_the_run_succeeds() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("nope::mock-plan"), None);
            c.phase = Phase::Plan;
        });
        let summary = engine.run_task("task").await.unwrap();
        assert_eq!(summary.answer, "answer");
        assert!(other.requests().is_empty());
        assert_eq!(mock.requests()[0].model, "mock-plan");
    }

    #[tokio::test]
    async fn without_a_lookup_a_role_stays_on_the_turn_provider() {
        let (engine, mock, other) = two_provider_engine(vec![text("answer")], vec![], |c| {
            c.roles = roles(Some("other-plan"), None);
            c.phase = Phase::Plan;
            c.provider_lookup = None;
        });
        engine.run_task("task").await.unwrap();
        assert!(other.requests().is_empty());
        assert_eq!(mock.requests()[0].model, "other-plan");
    }

    #[tokio::test]
    async fn reviewer_call_follows_the_lookup() {
        let (engine, mock, other) = two_provider_engine(
            vec![write_turn("w1", ""), text("done")],
            vec![text("looks fine")],
            |c| {
                c.reviewer = Some(ReviewerConfig {
                    model: "other-review".into(),
                    max_rounds: 1,
                });
                c.review_diff_source =
                    Some(Arc::new(|| Some(DIFF.to_string())) as Arc<ReviewDiffSource>);
            },
        );
        engine.run_task("task").await.unwrap();
        assert_eq!(
            mock.requests().len(),
            2,
            "the main turns stay on the router"
        );
        let reviewed = other.requests();
        assert_eq!(reviewed.len(), 1, "one reviewer call");
        assert_eq!(reviewed[0].model, "other-review");
        assert!(reviewed[0].tools.is_empty(), "the reviewer is tool-less");
    }

    #[tokio::test]
    async fn subagent_role_child_runs_on_the_resolved_provider() {
        let (engine, mock, other) = two_provider_engine(vec![], vec![text("child answer")], |c| {
            c.roles = ModelRoles {
                subagent: Some("other-sub".into()),
                ..ModelRoles::default()
            };
        });
        crate::subagent::delegate(&engine, "do a thing", None, None, 50_000, None)
            .await
            .unwrap();
        assert!(
            mock.requests().is_empty(),
            "the child is not routed to the router's provider"
        );
        let requests = other.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "other-sub");
    }
}

#[cfg(test)]
mod user_shell_tests {
    use super::*;
    use crate::permissions::{Rule, RuleEffect, RuleSet};
    use crate::testing::{InMemoryStore, MockProvider, StaticSelector};
    use crate::{
        ApprovalPolicy, EngineConfig, ModelProvider, SandboxPolicy, SessionStore, Tool,
        ToolRegistry,
    };
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stand-in `bash` tool: counts its runs, records the sandbox policy
    /// it was handed, and answers with a fixed output.
    struct FakeBash {
        runs: Arc<AtomicUsize>,
        sandbox_seen: Arc<std::sync::Mutex<Option<SandboxPolicy>>>,
        output: String,
    }

    #[async_trait::async_trait]
    impl Tool for FakeBash {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".into(),
                description: "fake bash".into(),
                parameters: json!({"type": "object"}),
            }
        }

        async fn execute(&self, _args: serde_json::Value, ctx: &ToolCtx) -> Result<ToolOutcome> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            *self.sandbox_seen.lock().unwrap() = Some(ctx.sandbox);
            Ok(ToolOutcome {
                content: self.output.clone(),
                is_error: false,
                usage: None,
                meta: None,
            })
        }
    }

    struct Fixture {
        engine: Engine,
        store: Arc<InMemoryStore>,
        session: SessionId,
        runs: Arc<AtomicUsize>,
        sandbox_seen: Arc<std::sync::Mutex<Option<SandboxPolicy>>>,
        asked: Arc<AtomicUsize>,
    }

    /// An engine with a fake `bash` tool (unless `with_bash` is false) and
    /// an approver that answers `approve`. The approver counts its calls, so
    /// a test can prove a user-typed command never asks.
    async fn fixture(
        config: EngineConfig,
        output: &str,
        with_bash: bool,
        approve: bool,
    ) -> Fixture {
        let runs = Arc::new(AtomicUsize::new(0));
        let sandbox_seen = Arc::new(std::sync::Mutex::new(None));
        let asked = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        if with_bash {
            registry.register(Arc::new(FakeBash {
                runs: Arc::clone(&runs),
                sandbox_seen: Arc::clone(&sandbox_seen),
                output: output.to_string(),
            }));
        }
        let counter = Arc::clone(&asked);
        let mut config = config;
        config.approver = Some(Arc::new(move |_ask: &crate::ApprovalAsk<'_>| {
            counter.fetch_add(1, Ordering::SeqCst);
            approve
        }));
        let mock = Arc::new(MockProvider::with_script(Vec::new()));
        let mut providers: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock as Arc<dyn ModelProvider>);
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("shell").await.unwrap().id;
        let engine = Engine {
            selector: Arc::new(StaticSelector::new("m", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            config,
        };
        Fixture {
            engine,
            store,
            session,
            runs,
            sandbox_seen,
            asked,
        }
    }

    fn approve_all() -> EngineConfig {
        EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        }
    }

    fn with_rules(mode: ApprovalMode, effect: RuleEffect, spec: &str) -> EngineConfig {
        EngineConfig {
            approvals: ApprovalPolicy {
                mode,
                rules: RuleSet::new(vec![Rule::parse(effect, spec).unwrap()]),
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        }
    }

    async fn persisted_shell(f: &Fixture) -> Vec<(String, String, bool, bool)> {
        f.store
            .load(f.session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::UserShell {
                    command,
                    output,
                    is_error,
                    private,
                } => Some((command, output, is_error, private)),
                _ => None,
            })
            .collect()
    }

    async fn persisted_tasks(f: &Fixture) -> Vec<String> {
        f.store
            .load(f.session)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                SessionEvent::Task { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn allowed_command_runs_returns_output_and_persists_it() {
        let mut config = approve_all();
        config.sandbox = SandboxPolicy::Bubblewrap;
        let f = fixture(config, "hello\nexit code: 0", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "  echo hello  ", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert!(!outcome.is_error);
        assert_eq!(outcome.refused_reason, None);
        assert_eq!(outcome.output, "hello\nexit code: 0");
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        // The same sandbox policy the model's bash calls get.
        assert_eq!(
            *f.sandbox_seen.lock().unwrap(),
            Some(SandboxPolicy::Bubblewrap)
        );
        // Persisted as a shared UserShell event (decision 1).
        assert_eq!(
            persisted_shell(&f).await,
            vec![(
                "echo hello".to_string(),
                "hello\nexit code: 0".to_string(),
                false,
                false
            )]
        );
        assert!(persisted_tasks(&f).await.is_empty());
        assert_eq!(f.asked.load(Ordering::SeqCst), 0, "ApproveAll never asks");
    }

    #[tokio::test]
    async fn private_command_runs_and_persists_as_private() {
        let f = fixture(approve_all(), "secret=1", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "env", true)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        assert_eq!(
            persisted_shell(&f).await,
            vec![("env".to_string(), "secret=1".to_string(), false, true)]
        );
    }

    #[tokio::test]
    async fn deny_rule_refuses_and_persists_nothing() {
        let f = fixture(
            with_rules(ApprovalMode::ApproveAll, RuleEffect::Deny, "bash(rm -rf*)"),
            "out",
            true,
            true,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "rm -rf /tmp/x", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("tool `bash` denied by rule `deny bash(rm -rf*)`")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn compound_command_hitting_a_deny_rule_in_a_later_segment_is_refused() {
        let f = fixture(
            with_rules(ApprovalMode::ApproveAll, RuleEffect::Deny, "bash(rm -rf*)"),
            "out",
            true,
            true,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls && rm -rf /tmp/x", false)
            .await
            .unwrap();
        assert!(!outcome.allowed, "{outcome:?}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn deny_list_refuses_the_bash_tool() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::ApproveAll,
                deny: vec!["bash".into()],
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("tool `bash` denied by configuration (--deny)")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn ask_rule_runs_without_asking_the_approver() {
        let f = fixture(
            with_rules(ApprovalMode::Ask, RuleEffect::Ask, "bash(*)"),
            "listing",
            true,
            false,
        )
        .await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(
            f.asked.load(Ordering::SeqCst),
            0,
            "the owner is never prompted"
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn plan_phase_does_not_block_the_owners_command() {
        let mut config = approve_all();
        config.phase = Phase::Plan;
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed, "{outcome:?}");
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn deny_mode_does_not_block_the_owners_command() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Deny,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
        assert_eq!(f.asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ask_mode_runs_the_command_without_a_prompt() {
        let config = EngineConfig {
            approvals: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                ..ApprovalPolicy::default()
            },
            ..EngineConfig::default()
        };
        let f = fixture(config, "out", true, false).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert_eq!(f.asked.load(Ordering::SeqCst), 0);
        assert_eq!(f.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pre_tool_hook_veto_refuses() {
        let mut config = approve_all();
        config.hooks.pre_tool = Some("exit 1".into());
        let f = fixture(config, "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert!(
            outcome
                .refused_reason
                .as_deref()
                .unwrap_or_default()
                .contains("blocked by pre_tool hook"),
            "{outcome:?}"
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
        assert!(persisted_shell(&f).await.is_empty());
    }

    #[tokio::test]
    async fn private_and_shared_output_stay_out_of_model_context_and_compaction() {
        let f = fixture(approve_all(), "TOPSECRET", true, true).await;
        f.engine
            .run_user_shell(f.session, "cat .env", true)
            .await
            .unwrap();
        // A shared entry with its own output (the fake bash answers the same
        // text to every call, so the shared one is seeded directly).
        f.store
            .append(
                f.session,
                &SessionEvent::UserShell {
                    command: "git status".into(),
                    output: "On branch main".into(),
                    is_error: false,
                    private: false,
                },
            )
            .await
            .unwrap();
        let events = f.store.load(f.session).await.unwrap();

        // The model's transcript (what every TurnRequest is built from).
        let transcript = reconstruct_transcript(&events, 0);
        let rendered: String = transcript.iter().map(|m| m.content.as_str()).collect();
        assert!(!rendered.contains("cat .env"), "{rendered}");
        assert!(!rendered.contains("TOPSECRET"), "{rendered}");
        assert!(
            rendered.contains("$ git status\nOn branch main"),
            "{rendered}"
        );

        // The compaction summarizer's input.
        let older = crate::compact::older_transcript_text(&events, 0);
        assert!(!older.contains("cat .env"), "{older}");
        assert!(!older.contains("TOPSECRET"), "{older}");
        assert!(older.contains("On branch main"), "{older}");
    }

    #[tokio::test]
    async fn output_is_capped_keeping_the_tail() {
        let big = format!("{}TAILMARK", "x".repeat(50_000));
        let f = fixture(approve_all(), &big, true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "cat big", false)
            .await
            .unwrap();
        assert!(outcome.allowed);
        assert!(
            outcome.output.len() <= USER_SHELL_MAX_BYTES + 32,
            "{}",
            outcome.output.len()
        );
        assert!(outcome.output.starts_with("... (output truncated)\n"));
        assert!(outcome.output.ends_with("TAILMARK"));
    }

    #[tokio::test]
    async fn missing_bash_tool_and_empty_command_are_refused() {
        let f = fixture(approve_all(), "out", false, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "ls", false)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert!(outcome.refused_reason.unwrap().contains("no `bash` tool"));

        let f = fixture(approve_all(), "out", true, true).await;
        let outcome = f
            .engine
            .run_user_shell(f.session, "   ", true)
            .await
            .unwrap();
        assert!(!outcome.allowed);
        assert_eq!(
            outcome.refused_reason.as_deref(),
            Some("usage: !<shell command>")
        );
        assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    }
}
