//! The `delegate` tool (Phase 5c A2 — the Kilo post-orchestrator pattern):
//! spawns a subagent in an isolated context, optionally shaped by a named
//! persona (`[agents.<name>]` — its own system prompt, forced model, tool
//! permissions) with its own token budget. Large tasks become subtasks that
//! run in their own context; the parent sees the result, not the work.
//!
//! `explore` remains the read-only special case; `delegate` is the general
//! form (it can edit files when the run's approval mode and the persona's
//! lists allow it).

use crate::common::{internal_tool_error, tool_err};
use crate::reduce::reduce_output;
use crate::subagent_output;
use crate::validate::validate_args;
use modron_core::{Tool, ToolCtx, ToolOutcome, ToolSpec};
use std::sync::Mutex;

const NAME: &str = "delegate";
const MERGE_NAME: &str = "merge_worktree";
/// The agent a call runs when it names none (when defined).
const DEFAULT_AGENT: &str = "general";
const MAX_BYTES: usize = 10 * 1024;
/// Budget when neither the call nor the agent names one.
const DEFAULT_BUDGET_TOKENS: u64 = modron_core::agents::GENERAL_BUDGET_TOKENS;
const MAX_BUDGET_TOKENS: u64 = 200_000;
/// Process-wide cap on background delegates that are running at once.
const MAX_BACKGROUND_DELEGATES: usize = 4;

/// Builds a `git` command rooted at `dir` with provider credentials removed
/// from its environment (the git steps themselves live in
/// `modron_core::worktree`, which scrubs the same way).
#[cfg(test)]
fn git_command(dir: &std::path::Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    modron_core::hooks::scrub_tokio_command(&mut cmd);
    cmd.current_dir(dir);
    cmd
}

/// A running background delegate's join handle, kept so the engine can abort
/// it on interrupt. `registry` and `id` let an abort mark the status entry.
struct BackgroundTask {
    id: String,
    registry:
        std::sync::Arc<Mutex<std::collections::HashMap<String, modron_core::BackgroundDelegate>>>,
    handle: tokio::task::JoinHandle<()>,
}

static BACKGROUND_TASKS: Mutex<Vec<BackgroundTask>> = Mutex::new(Vec::new());

fn background_tasks() -> std::sync::MutexGuard<'static, Vec<BackgroundTask>> {
    BACKGROUND_TASKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Drops finished tasks and returns how many are still running.
fn running_background_count(tasks: &mut Vec<BackgroundTask>) -> usize {
    tasks.retain(|t| !t.handle.is_finished());
    tasks.len()
}

fn background_cap_error() -> ToolOutcome {
    tool_err(
        NAME,
        format!(
            "{MAX_BACKGROUND_DELEGATES} background subagents are already running; wait for one \
             to finish (check with delegate_status), then retry"
        ),
        MAX_BYTES,
    )
}

/// Aborts every background delegate that is still running and marks its
/// status entry as failed. Returns how many were aborted. Registered as a
/// `modron_core::interrupt` hook by the default tool registry, so a user
/// interrupt (TUI Esc, Ctrl-C) stops detached delegates too.
pub fn abort_background_delegates() -> usize {
    let tasks = std::mem::take(&mut *background_tasks());
    let mut aborted = 0;
    for task in tasks {
        if task.handle.is_finished() {
            continue;
        }
        task.handle.abort();
        aborted += 1;
        if let Ok(mut guard) = task.registry.lock() {
            if let Some(entry) = guard.get_mut(&task.id) {
                if matches!(entry.status, modron_core::BackgroundStatus::Running) {
                    entry.status = modron_core::BackgroundStatus::Done {
                        brief: "aborted before it finished".to_string(),
                        tokens: 0,
                        turns: 0,
                        is_error: true,
                    };
                }
            }
        }
    }
    aborted
}

/// The child's tool filter: the call's list narrowed to the agent's list.
/// A call can narrow an agent's tools, never widen them.
fn narrow_tools(asked: Option<Vec<String>>, allowed: Option<Vec<String>>) -> Option<Vec<String>> {
    match (asked, allowed) {
        (Some(asked), Some(allowed)) => {
            Some(asked.into_iter().filter(|t| allowed.contains(t)).collect())
        }
        (Some(asked), None) => Some(asked),
        (None, allowed) => allowed,
    }
}

/// Most children one batch call may name.
const MAX_BATCH_TASKS: usize = 8;
/// Children of one batch that run at the same time; the rest wait
/// (`[pair] max_parallel` raises or lowers it for pair mode's tool).
const MAX_PARALLEL_CHILDREN: usize = 4;
/// Room for a batch's combined result (each brief gets an equal share).
const MAX_BATCH_BYTES: usize = 24 * 1024;

/// One child, resolved from a call (or one item of a batch): its row label,
/// the full task text, the agent, the tool filter and the budget.
struct Job {
    label: String,
    task: String,
    persona: Option<modron_core::PersonaSpec>,
    tool_filter: Option<Vec<String>>,
    budget: u64,
}

/// Resolves one child from `item` (the call's own arguments, or one entry
/// of `tasks`). An unknown agent is an error listing what exists, never a
/// silent fall-through to another agent.
fn prepare_job(
    engine: &modron_core::Engine,
    item: &serde_json::Value,
    shared_context: Option<&str>,
    lead_context: Option<&str>,
    default_agent: Option<&str>,
) -> Result<Job, String> {
    let task = item
        .get("task")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "missing `task`".to_string())?;
    // An explicitly named agent always wins; the tool's default agent (pair
    // mode's partner) only fills in when the call names none.
    let named = named_agent(item).or(default_agent);
    let personas = &engine.config.personas;
    let nested = engine.config.subagent_depth > 0;
    // No agent named: the `general` agent when it is defined (its budget),
    // else the plain parent-shaped child. A subagent's own children must be
    // one of the agents its `spawns` lists, never the plain child.
    let persona = match named {
        None if nested && !personas.contains_key(DEFAULT_AGENT) => {
            let allowed: Vec<&str> = personas.keys().map(|s| s.as_str()).collect();
            return Err(format!(
                "name an `agent`: this subagent may start {}",
                allowed.join(", ")
            ));
        }
        None => personas.get(DEFAULT_AGENT),
        Some(name) => match personas.get(name) {
            Some(persona) => Some(persona),
            None => {
                let available: Vec<&str> = personas.keys().map(|s| s.as_str()).collect();
                return Err(format!(
                    "unknown agent `{name}` — configured: {}",
                    if available.is_empty() {
                        "(none)".to_string()
                    } else {
                        available.join(", ")
                    }
                ));
            }
        },
    };
    let agent_name = named.unwrap_or(if personas.contains_key(DEFAULT_AGENT) {
        DEFAULT_AGENT
    } else {
        NAME
    });
    let label = modron_core::subagent::child_label(
        agent_name,
        item.get("description").and_then(|v| v.as_str()),
        task,
    );
    let asked_tools = item.get("tools").and_then(|v| v.as_array()).map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<String>>()
    });
    let budget = item
        .get("budget_tokens")
        .and_then(|v| v.as_u64())
        .or(persona.and_then(|p| p.budget_tokens))
        .unwrap_or(DEFAULT_BUDGET_TOKENS)
        .clamp(1_000, MAX_BUDGET_TOKENS);
    // A nested child never gets more than its parent subagent's own budget.
    let budget = match engine.config.max_total_tokens {
        cap if nested && cap > 0 => budget.min(cap.max(1_000)),
        _ => budget,
    };
    // The call can narrow the agent's tools, never widen them.
    let tool_filter = narrow_tools(asked_tools, persona.and_then(|p| p.tools.clone()));
    let task = match shared_context {
        Some(context) => format!("{context}\n\n## Your task\n{task}"),
        None => task.to_string(),
    };
    // An agent with `full_context` (pair mode's partner) also gets the
    // lead's conversation so far, ahead of everything else.
    let task = match lead_context.filter(|_| persona.and_then(|p| p.full_context) == Some(true)) {
        Some(conversation) if shared_context.is_some() => format!("{conversation}\n\n{task}"),
        Some(conversation) => format!("{conversation}\n\n## Your task\n{task}"),
        None => task,
    };
    Ok(Job {
        label,
        task,
        persona: persona.cloned(),
        tool_filter,
        budget,
    })
}

/// The lead's conversation, when any child of this call goes to an agent
/// with `full_context`; read once per call. `None` otherwise, or outside a
/// session (unit tests).
async fn lead_context_for(
    engine: &modron_core::Engine,
    ctx: &ToolCtx,
    items: Option<&serde_json::Value>,
    args: &serde_json::Value,
    seen: usize,
    default_agent: Option<&str>,
) -> Option<(String, usize)> {
    let wants_full = |item: &serde_json::Value| {
        named_agent(item)
            .or(default_agent)
            .and_then(|name| engine.config.personas.get(name))
            .and_then(|p| p.full_context)
            == Some(true)
    };
    let any = match items.and_then(|v| v.as_array()) {
        Some(list) => list.iter().any(wants_full),
        None => wants_full(args),
    };
    if !any {
        return None;
    }
    modron_core::subagent::handoff_transcript(
        engine,
        ctx.session_id?,
        modron_core::subagent::MAX_HANDOFF_CHARS,
        seen,
    )
    .await
}

/// The agent a call names (`agent`, or the older `persona`).
fn named_agent(item: &serde_json::Value) -> Option<&str> {
    item.get("agent")
        .or_else(|| item.get("persona"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty())
}

/// Runs a batch: every item is checked first (one bad item fails the call
/// before any child starts), then up to `parallel` run at
/// once ([`MAX_PARALLEL_CHILDREN`] unless pair mode sets `max_parallel`). The result lists each child in order, with its own outcome; the
/// call is an error only when every child failed.
#[allow(clippy::too_many_arguments)]
async fn run_batch(
    engine: &std::sync::Arc<modron_core::Engine>,
    ctx: &ToolCtx,
    items: &serde_json::Value,
    shared_context: Option<&str>,
    lead_context: Option<&str>,
    schema: Option<&serde_json::Value>,
    args: &serde_json::Value,
    default_agent: Option<&str>,
    parallel: usize,
) -> ToolOutcome {
    let Some(items) = items.as_array() else {
        return tool_err(NAME, "`tasks` must be an array of objects", MAX_BYTES);
    };
    if items.is_empty() {
        return tool_err(NAME, "`tasks` is empty", MAX_BYTES);
    }
    if items.len() > MAX_BATCH_TASKS {
        return tool_err(
            NAME,
            format!(
                "`tasks` has {} items; at most {MAX_BATCH_TASKS} per call",
                items.len()
            ),
            MAX_BYTES,
        );
    }
    for key in ["background", "isolate"] {
        if args.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
            return tool_err(
                NAME,
                format!("`{key}` works with a single `task`, not with `tasks`"),
                MAX_BYTES,
            );
        }
    }
    let mut jobs = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if !item.is_object() {
            return tool_err(
                NAME,
                format!("`tasks[{index}]` must be an object with a `task`"),
                MAX_BYTES,
            );
        }
        match prepare_job(engine, item, shared_context, lead_context, default_agent) {
            Ok(mut job) => {
                if let Some(schema) = schema {
                    job.task.push_str(&subagent_output::schema_prompt(schema));
                }
                jobs.push(job);
            }
            Err(message) => {
                return tool_err(NAME, format!("`tasks[{index}]`: {message}"), MAX_BYTES);
            }
        }
    }

    let owner = modron_core::subagent::ChildOwner::for_session(ctx.session_id);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(parallel));
    // A JoinSet aborts its children when dropped, so a cancelled turn stops
    // the whole batch.
    let mut set = tokio::task::JoinSet::new();
    let labels: Vec<String> = jobs.iter().map(|job| job.label.clone()).collect();
    for (index, job) in jobs.into_iter().enumerate() {
        let engine = std::sync::Arc::clone(engine);
        let slots = std::sync::Arc::clone(&slots);
        let dir = ctx.working_dir.clone();
        let schema = schema.cloned();
        set.spawn(async move {
            let _slot = slots.acquire_owned().await;
            let report = modron_core::subagent::delegate_labeled(
                owner,
                &job.label,
                &engine,
                &job.task,
                job.persona.as_ref(),
                job.tool_filter.as_deref(),
                job.budget,
                Some(&dir),
            )
            .await;
            let typed = match (report, schema) {
                (Ok(mut report), Some(schema)) if !report.killed => {
                    let typed =
                        finish_typed(owner, &job.label, &engine, &dir, &schema, &mut report).await;
                    (Ok(report), Some(typed))
                }
                (report, _) => (report, None),
            };
            (index, typed)
        });
    }
    type Typed = Option<Result<serde_json::Value, String>>;
    let mut reports: Vec<Option<(Result<modron_core::subagent::ExploreReport, String>, Typed)>> =
        (0..labels.len()).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((index, (report, typed))) => {
                reports[index] = Some((report.map_err(|e| e.to_string()), typed));
            }
            Err(e) => tracing::warn!(error = %e, "batch subagent task ended abnormally"),
        }
    }

    let share = MAX_BATCH_BYTES / labels.len();
    let mut usage = modron_core::Usage::default();
    let mut spend_usd = 0.0;
    let mut model_tokens: std::collections::BTreeMap<String, u64> = Default::default();
    let mut ok = 0usize;
    let mut not_done: Vec<usize> = Vec::new();
    let mut sections = Vec::with_capacity(labels.len());
    for (index, (label, report)) in labels.iter().zip(reports).enumerate() {
        let n = index + 1;
        let done_before = ok;
        let section = match report {
            Some((Ok(report), typed)) => {
                add_usage(&mut usage, &report.usage);
                spend_usd += report.spend_usd;
                if !report.model.is_empty() {
                    *model_tokens.entry(report.model.clone()).or_default() += report.usage.total();
                }
                let (state, text) = match typed {
                    _ if report.killed => ("stopped", report.brief),
                    Some(Ok(value)) => {
                        ok += 1;
                        (
                            "done",
                            serde_json::to_string_pretty(&value).unwrap_or_default(),
                        )
                    }
                    Some(Err(problem)) => (
                        "result did not match output_schema",
                        format!("{problem}\n\nIts answer:\n{}", report.brief),
                    ),
                    None if report.brief.trim().is_empty() => ("no result", report.brief),
                    None => {
                        ok += 1;
                        ("done", report.brief)
                    }
                };
                format!(
                    "### {n}. {label} ({state} · {} tok · {} turns)\n{}",
                    report.usage.total(),
                    report.turns,
                    reduce_output(text, share)
                )
            }
            Some((Err(message), _)) => {
                format!(
                    "### {n}. {label} (failed)\n{}",
                    reduce_output(message, share)
                )
            }
            None => format!("### {n}. {label} (failed)\nthe subagent ended without a result"),
        };
        if ok == done_before {
            not_done.push(n);
        }
        sections.push(section);
    }
    let total = labels.len();
    let failed = total - ok;
    let head = if failed == 0 {
        format!("{total} subagents finished.")
    } else {
        let numbers: Vec<String> = not_done.iter().map(|n| n.to_string()).collect();
        format!(
            "{total} subagents finished: {ok} done, {failed} did not. \
             Not done: item {}. Rerun only those in a new `tasks` call.",
            numbers.join(", ")
        )
    };
    ToolOutcome {
        content: reduce_output(
            format!("{head}\n\n{}", sections.join("\n\n")),
            MAX_BATCH_BYTES + 1024,
        ),
        is_error: ok == 0,
        usage: Some(usage),
        meta: Some(serde_json::json!({
            "delegated_spend_usd": spend_usd,
            "delegated_model": model_tokens
                .into_iter()
                .max_by_key(|(_, tokens)| *tokens)
                .map(|(model, _)| model)
                .unwrap_or_default(),
        })),
    }
}

/// Tokens one repair run may spend turning an answer into the schema.
const REPAIR_BUDGET_TOKENS: u64 = 8_000;

fn add_usage(total: &mut modron_core::Usage, more: &modron_core::Usage) {
    total.input_tokens = total.input_tokens.saturating_add(more.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(more.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(more.cached_input_tokens);
}

/// Reads a child's answer as the typed result `schema` asks for. When it
/// does not match, one tool-less repair run rewrites it; its spend is added
/// to `report`. The error says what was still wrong.
async fn finish_typed(
    owner: modron_core::subagent::ChildOwner,
    label: &str,
    engine: &modron_core::Engine,
    dir: &std::path::Path,
    schema: &serde_json::Value,
    report: &mut modron_core::subagent::ExploreReport,
) -> Result<serde_json::Value, String> {
    let problem = match subagent_output::typed_result(schema, &report.brief) {
        Ok(value) => return Ok(value),
        Err(problem) => problem,
    };
    let repair = modron_core::subagent::delegate_labeled(
        owner,
        &format!("{label} · format"),
        engine,
        &subagent_output::repair_task(schema, &report.brief, &problem),
        None,
        Some(&[]),
        REPAIR_BUDGET_TOKENS,
        Some(dir),
    )
    .await;
    match repair {
        Ok(fixed) => {
            add_usage(&mut report.usage, &fixed.usage);
            report.turns = report.turns.saturating_add(fixed.turns);
            report.spend_usd += fixed.spend_usd;
            subagent_output::typed_result(schema, &fixed.brief)
        }
        Err(e) => Err(format!("{problem} (repair failed: {e})")),
    }
}

/// The `delegate` tool. See [`DelegateTool::with_default_agent`] for pair mode.
#[derive(Default)]
pub struct DelegateTool {
    /// Pair mode: the agent a call runs when it names none, and the model
    /// behind it. `None` outside pair mode (the `general` agent or the plain
    /// child stays the default).
    partner: Option<PartnerRoute>,
    /// Children of one batch that run at once; `None` = the default (4).
    max_parallel: Option<usize>,
}

/// The default agent of a pair-mode `delegate` and the model it runs on.
#[derive(Debug, Clone)]
struct PartnerRoute {
    agent: String,
    model: String,
}

impl DelegateTool {
    /// A `delegate` whose calls go to `agent` (running on `model`) unless
    /// they name another agent. Pair mode's way to make the cheap partner
    /// the default instead of the lead's own model.
    pub fn with_default_agent(agent: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            partner: Some(PartnerRoute {
                agent: agent.into(),
                model: model.into(),
            }),
            max_parallel: None,
        }
    }

    /// Sets how many children of one batch run at once (1 to 8; the rest
    /// wait their turn). Without it the cap is 4.
    pub fn with_max_parallel(mut self, n: usize) -> Self {
        self.max_parallel = Some(n.clamp(1, MAX_BATCH_TASKS));
        self
    }

    fn parallel(&self) -> usize {
        self.max_parallel.unwrap_or(MAX_PARALLEL_CHILDREN)
    }

    /// The default agent for this call: the partner, at the session's own
    /// level only (a subagent's children pick from the agents it may
    /// spawn) and only while that agent is defined.
    fn default_agent<'a>(&'a self, engine: &modron_core::Engine) -> Option<&'a str> {
        self.partner
            .as_ref()
            .filter(|_| engine.config.subagent_depth == 0)
            .map(|p| p.agent.as_str())
            .filter(|agent| engine.config.personas.contains_key(*agent))
    }
}

#[async_trait::async_trait]
impl Tool for DelegateTool {
    fn spec(&self) -> ToolSpec {
        let default_note = match &self.partner {
            Some(p) => format!(
                "Agent to run (see Subagents in the system prompt). Default: {} ({}, cheaper than you).",
                p.agent, p.model
            ),
            None => "Agent to run (see Subagents in the system prompt). Default: general.".to_string(),
        };
        ToolSpec {
            name: NAME.to_string(),
            description: match &self.partner {
                Some(p) => format!(
                    "Spawn a subagent in an isolated context to run a subtask end-to-end \
                     (its own budget and session; results come back as a summary). \
                     With no `agent`, the subagent is `{agent}`, your cheaper partner ({model}); \
                     name another `agent` (see Subagents in the system prompt) for work that needs your own model. \
                     Independent parts go in ONE `tasks` call, one item per part (they run in parallel, up to {par} at once), \
                     each with a self-contained brief; use a single `task` only for work that is sequential. \
                     The parent context only sees the result.",
                    agent = p.agent,
                    model = p.model,
                    par = self.parallel()
                ),
                None => "Spawn a subagent in an isolated context to run a subtask end-to-end \
                         (its own budget and session; results come back as a summary). \
                         Pick an agent by name (see Subagents in the system prompt) and give \
                         a short description. For several independent subtasks, pass \
                         `tasks` (with shared `context`) to run them in parallel. Use for self-contained subtasks; the parent context only \
                         sees the result."
                    .to_string(),
            },
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "description": {"type": "string", "description": "A 3-6 word label for the subagent, shown to the user (e.g. \"Audit rate limiter\")."},
                    "task": {"type": "string", "description": "The subtask to run. Use this or `tasks`."},
                    "agent": {"type": "string", "description": default_note},
                    "persona": {"type": "string", "description": "Older name for `agent`."},
                    "tools": {"type": "array", "items": {"type": "string"}, "description": "Optional tool allow-list for the subagent."},
                    "budget_tokens": {"type": "integer", "description": "Max tokens (default: the agent's budget, else 100000; max 200000)."},
                    "context": {"type": "string", "description": "Background every subagent of this call gets before its task (files, decisions, constraints)."},
                    "tasks": {
                        "type": "array",
                        "description": format!("Run several subagents at once (up to {MAX_BATCH_TASKS}, {} at a time) and get one combined result. Each item takes task, description, agent, tools and budget_tokens.", self.parallel()),
                        "items": {
                            "type": "object",
                            "properties": {
                                "task": {"type": "string"},
                                "description": {"type": "string"},
                                "agent": {"type": "string", "description": default_note},
                                "tools": {"type": "array", "items": {"type": "string"}},
                                "budget_tokens": {"type": "integer"}
                            },
                            "required": ["task"]
                        }
                    },
                    "output_schema": {"type": "object", "description": "A JSON Schema the result must match. The subagent ends with that JSON and you get it back as JSON (checked; one repair try). Applies to every item of `tasks`."},
                    "background": {"type": "boolean", "description": "Run detached; check later with delegate_status (single task only)."},
                    "isolate": {"type": "boolean", "description": "Run in a git worktree under .modron/worktrees/ (requires git; results reported, never auto-merged; single task only)."}
                },
                "required": []
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> modron_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(engine) = ctx.engine.as_ref() else {
            return Ok(tool_err(
                NAME,
                "no engine attached to this context — delegate needs a running agent",
                MAX_BYTES,
            ));
        };
        // Nested delegation (a subagent starting its own): only at the
        // levels `subagent::may_nest` allows, in the foreground, and in the
        // parent's own worktree.
        let depth = engine.config.subagent_depth;
        if depth >= modron_core::subagent::MAX_SUBAGENT_DEPTH {
            return Ok(tool_err(
                NAME,
                "subagents nest two levels at most; finish this task yourself",
                MAX_BYTES,
            ));
        }
        if depth > 0 {
            for key in ["background", "isolate"] {
                if args.get(key).and_then(|v| v.as_bool()).unwrap_or(false) {
                    return Ok(tool_err(
                        NAME,
                        format!("a subagent's own subagents run in the foreground; drop `{key}`"),
                        MAX_BYTES,
                    ));
                }
            }
        }
        let schema = args.get("output_schema").filter(|v| !v.is_null());
        if let Some(schema) = schema {
            if let Err(message) = subagent_output::check_schema(schema) {
                return Ok(tool_err(NAME, message, MAX_BYTES));
            }
            if args
                .get("background")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return Ok(tool_err(
                    NAME,
                    "`output_schema` works in the foreground, not with `background`",
                    MAX_BYTES,
                ));
            }
        }
        let default_agent = self.default_agent(engine);
        let shared_context = args
            .get("context")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty());

        // Batch form: `tasks` runs several children at once and returns one
        // combined result.
        if let Some(items) = args.get("tasks") {
            if args.get("task").is_some() {
                return Ok(tool_err(
                    NAME,
                    "pass either `task` or `tasks`, not both",
                    MAX_BYTES,
                ));
            }
            // A batch runs its children side by side, so a persistent agent
            // starts fresh here; its kept session is for single hand-offs.
            let lead_context =
                lead_context_for(engine, ctx, Some(items), &args, 0, default_agent).await;
            return Ok(run_batch(
                engine,
                ctx,
                items,
                shared_context,
                lead_context.as_ref().map(|(text, _)| text.as_str()),
                schema,
                &args,
                default_agent,
                self.parallel(),
            )
            .await);
        }

        // A persistent agent (pair mode's partner) continues its session
        // from the last hand-off of this lead session, in the foreground
        // and in the lead's own working tree only.
        let keep = named_agent(&args)
            .or(default_agent)
            .filter(|name| {
                engine.config.personas.get(*name).and_then(|p| p.persistent) == Some(true)
            })
            .filter(|_| {
                !args
                    .get("background")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    && !args
                        .get("isolate")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
            })
            .zip(ctx.session_id)
            .map(|(name, lead)| (name.to_string(), lead));
        let earlier = keep
            .as_ref()
            .and_then(|(name, lead)| modron_core::subagent::persistent_session(*lead, name));
        let lead_context = lead_context_for(
            engine,
            ctx,
            None,
            &args,
            earlier.map_or(0, |(_, seen)| seen),
            default_agent,
        )
        .await;
        let lead_seen = lead_context
            .as_ref()
            .map(|(_, count)| *count)
            .or(earlier.map(|(_, seen)| seen))
            .unwrap_or(0);
        let mut job = match prepare_job(
            engine,
            &args,
            shared_context,
            lead_context.as_ref().map(|(text, _)| text.as_str()),
            default_agent,
        ) {
            Ok(job) => job,
            Err(message) => return Ok(tool_err(NAME, message, MAX_BYTES)),
        };
        if let Some(schema) = schema {
            job.task.push_str(&subagent_output::schema_prompt(schema));
        }
        let Job {
            label: row_label,
            task,
            persona,
            tool_filter,
            budget,
        } = job;
        let task = task.as_str();
        let persona = persona.as_ref();

        // Worktree isolation (Phase 5i I3): the child's working dir becomes
        // a fresh git worktree; results are reported, never auto-merged.
        let mut child_working_dir = ctx.working_dir.clone();
        let isolate = args
            .get("isolate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Background mode (Phase 5i I2): detached child, state in the
        // engine registry, `delegate_status` reads it later.
        let background = args
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Fast refusal before any worktree is created; the authoritative
        // check happens under the lock at spawn time below.
        if background
            && running_background_count(&mut background_tasks()) >= MAX_BACKGROUND_DELEGATES
        {
            return Ok(background_cap_error());
        }
        if isolate {
            let id = modron_core::subagent::new_worktree_id();
            let worktree = modron_core::worktree::path_for(&ctx.working_dir, &id);
            match modron_core::worktree::create(&ctx.working_dir, &worktree).await {
                Ok(()) => {
                    child_working_dir = worktree;
                }
                Err(detail) => {
                    return Ok(tool_err(
                        NAME,
                        format!(
                            "worktree isolation failed (is this a git repo with at least one commit?): {detail}"
                        ),
                        MAX_BYTES,
                    ));
                }
            }
        }
        // The child runs IN the worktree (its ToolCtx working dir follows
        // via delegate's working_dir parameter) — results are reported,
        // never auto-merged.

        // H3c: the child belongs to the run that spawns it. Capture that run's
        // token now, during the call, so a background child started here can
        // ask only while this run lasts (never during a later run). H3d: the
        // owner also names the session the child is steerable/killable under.
        let owner = modron_core::subagent::ChildOwner::for_session(ctx.session_id)
            .resuming(earlier.map(|(child, _)| child));

        if background {
            let bg = engine.config.background_subagents.clone();
            let id = modron_core::subagent::new_worktree_id();
            let id_for_msg = id.clone();
            let persona_for_task = persona.cloned();
            let task = task.to_string();
            let tool_filter = tool_filter.clone();
            let engine = std::sync::Arc::clone(engine);
            let child_dir = child_working_dir.clone();
            // Hold the task registry across the cap check, the status insert
            // and the spawn so concurrent requests cannot both take the last
            // slot. The spawned body never takes this lock.
            let mut tasks = background_tasks();
            if running_background_count(&mut tasks) >= MAX_BACKGROUND_DELEGATES {
                return Ok(background_cap_error());
            }
            bg.lock().unwrap().insert(
                id.clone(),
                modron_core::BackgroundDelegate {
                    label: row_label.clone(),
                    status: modron_core::BackgroundStatus::Running,
                },
            );
            let registry = bg.clone();
            let task_id = id.clone();
            let label = row_label.clone();
            let handle = tokio::spawn(async move {
                let report = modron_core::subagent::delegate_labeled(
                    owner.detached(),
                    &label,
                    &engine,
                    &task,
                    persona_for_task.as_ref(),
                    tool_filter.as_deref(),
                    budget,
                    Some(&child_dir),
                )
                .await;
                let mut guard = registry.lock().unwrap();
                if let Some(entry) = guard.get_mut(&task_id) {
                    entry.status = match report {
                        Ok(report) if report.killed => modron_core::BackgroundStatus::Killed {
                            brief: report.brief,
                            tokens: report.usage.total(),
                            turns: report.turns,
                        },
                        Ok(report) => modron_core::BackgroundStatus::Done {
                            brief: report.brief,
                            tokens: report.usage.total(),
                            turns: report.turns,
                            is_error: false,
                        },
                        Err(e) => modron_core::BackgroundStatus::Done {
                            brief: e.to_string(),
                            tokens: 0,
                            turns: 0,
                            is_error: true,
                        },
                    };
                }
            });
            tasks.push(BackgroundTask {
                id,
                registry: bg,
                handle,
            });
            drop(tasks);
            return Ok(ToolOutcome::ok(format!(
                "subagent {id_for_msg} started in the background — check with delegate_status {{\"id\": \"{id_for_msg}\"}}"
            )));
        }

        match modron_core::subagent::delegate_labeled(
            owner,
            &row_label,
            engine,
            task,
            persona,
            tool_filter.as_deref(),
            budget,
            Some(&child_working_dir),
        )
        .await
        {
            Ok(mut report) => {
                if let Some((name, lead)) = &keep {
                    let entry = report.session.map(|child| (child, lead_seen));
                    modron_core::subagent::remember_persistent_session(*lead, name, entry);
                }
                // H3d: a user stop is a failed call; its spend still counts.
                let killed = report.killed;
                let mut mismatch = false;
                if let (Some(schema), false) = (schema, killed) {
                    let dir = child_working_dir.clone();
                    match finish_typed(owner, &row_label, engine, &dir, schema, &mut report).await {
                        Ok(value) => {
                            report.brief = serde_json::to_string_pretty(&value).unwrap_or_default();
                        }
                        Err(problem) => {
                            mismatch = true;
                            report.brief = format!(
                                "the subagent's result did not match output_schema: {problem}\n\nIts answer:\n{}",
                                report.brief
                            );
                        }
                    }
                }
                let meta = modron_core::subagent::spend_meta(&report);
                let mut brief = report.brief;
                if isolate {
                    brief = format!(
                        "{brief}\n(worktree: {} — results are NOT merged; review and merge explicitly)",
                        child_working_dir.display()
                    );
                }
                let body = reduce_output(
                    format!(
                        "{}\n(delegate: {} tok, {} turns)",
                        brief,
                        report.usage.total(),
                        report.turns
                    ),
                    MAX_BYTES,
                );
                Ok(ToolOutcome {
                    content: body,
                    is_error: killed || mismatch || brief.is_empty(),
                    usage: Some(report.usage),
                    meta: Some(meta),
                })
            }
            Err(e) => {
                // A kept session that cannot continue is dropped, so the
                // next hand-off starts fresh.
                if let Some((name, lead)) = &keep {
                    modron_core::subagent::remember_persistent_session(*lead, name, None);
                }
                Err(internal_tool_error(NAME, e.to_string()))
            }
        }
    }
}

/// `delegate_status` (Phase 5i I2): list background subagents — running
/// ones with their label, completed ones with their brief.
pub struct DelegateStatusTool;

impl Default for DelegateStatusTool {
    fn default() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl Tool for DelegateStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate_status".to_string(),
            description: "Check background subagents: list all, or fetch one by id (returns the result brief when done)."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "Optional subagent id."}}
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> modron_core::Result<ToolOutcome> {
        let Some(engine) = ctx.engine.as_ref() else {
            return Ok(tool_err(NAME, "no engine attached", MAX_BYTES));
        };
        let registry = engine.config.background_subagents.clone();
        let guard = registry.lock().unwrap();
        if let Some(id) = args.get("id").and_then(|v| v.as_str()) {
            return match guard.get(id) {
                Some(entry) => Ok(ToolOutcome::ok(format_status(id, entry))),
                None => Ok(tool_err(
                    NAME,
                    format!(
                        "no background subagent `{id}` — use delegate_status with no id to list"
                    ),
                    MAX_BYTES,
                )),
            };
        }
        if guard.is_empty() {
            return Ok(ToolOutcome::ok("no background subagents"));
        }
        let mut lines = Vec::new();
        for (id, entry) in guard.iter() {
            lines.push(format_status(id, entry));
        }
        Ok(ToolOutcome::ok(lines.join("\n")))
    }
}

fn format_status(id: &str, entry: &modron_core::BackgroundDelegate) -> String {
    match &entry.status {
        modron_core::BackgroundStatus::Running => {
            format!("{id}: running ({})", entry.label)
        }
        modron_core::BackgroundStatus::Done {
            brief,
            tokens,
            turns,
            is_error,
        } => {
            let mark = if *is_error { "FAILED" } else { "done" };
            format!("{id}: {mark} ({tokens} tok, {turns} turns)\n{brief}")
        }
        modron_core::BackgroundStatus::Killed {
            brief,
            tokens,
            turns,
        } => format!("{id}: killed ({tokens} tok, {turns} turns)\n{brief}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_an_engine_it_errors_honestly() {
        let outcome = DelegateTool::default()
            .execute(serde_json::json!({"task": "x"}), &ToolCtx::new("."))
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("no engine attached"));
    }

    #[test]
    fn a_call_narrows_but_never_widens_an_agents_tools() {
        let v = |items: &[&str]| Some(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(narrow_tools(None, None), None);
        assert_eq!(narrow_tools(None, v(&["read"])), v(&["read"]));
        assert_eq!(narrow_tools(v(&["bash"]), None), v(&["bash"]));
        assert_eq!(
            narrow_tools(v(&["read", "bash"]), v(&["read", "grep"])),
            v(&["read"])
        );
    }

    #[tokio::test]
    async fn unknown_persona_lists_configured_agents() {
        let dir = tempfile::tempdir().unwrap();
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "reviewer".to_string(),
            modron_core::PersonaSpec {
                system: Some("review".into()),
                ..Default::default()
            },
        );
        let engine = modron_core::Engine {
            selector: std::sync::Arc::new(modron_core::testing::StaticSelector::new("m", "mock")),
            providers: std::collections::HashMap::new(),
            tools: std::sync::Arc::new(modron_core::ToolRegistry::new()),
            store: std::sync::Arc::new(modron_core::testing::InMemoryStore::default()),
            config: modron_core::EngineConfig {
                working_dir: dir.path().to_path_buf(),
                personas,
                ..modron_core::EngineConfig::default()
            },
        };
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "x", "persona": "nope"}),
                &ToolCtx {
                    working_dir: dir.path().to_path_buf(),
                    sandbox: Default::default(),
                    engine: Some(std::sync::Arc::new(engine)),
                    session_id: None,
                },
            )
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("unknown agent `nope`"));
        assert!(outcome.content.contains("configured: reviewer"));
    }
}

#[cfg(test)]
mod phase5i_tests {
    use super::*;
    use modron_core::testing::{InMemoryStore, MockProvider, StaticSelector};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Background tests share the process-wide task registry, so they run
    /// one at a time.
    static BG_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn engine_with(
        script: MockProvider,
        personas: Option<modron_core::PersonaSpec>,
    ) -> Arc<modron_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), Arc::new(script));
        let mut personas_map = std::collections::BTreeMap::new();
        if let Some(p) = personas {
            personas_map.insert("builder".to_string(), p);
        }
        Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig {
                personas: personas_map,
                ..modron_core::EngineConfig::default()
            },
        })
    }

    fn ctx_with(engine: &Arc<modron_core::Engine>, dir: &std::path::Path) -> ToolCtx {
        ToolCtx {
            working_dir: dir.to_path_buf(),
            sandbox: Default::default(),
            engine: Some(Arc::clone(engine)),
            session_id: None,
        }
    }

    /// An agent that lists `spawns` starts its own subagent; the grandchild
    /// runs without `delegate`, so nesting stops at two levels.
    #[tokio::test]
    async fn an_agent_with_spawns_starts_its_own_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(
            MockProvider::new()
                .then_tool_call(
                    "c1",
                    "delegate",
                    serde_json::json!({"agent": "explore", "task": "find the callers"}),
                )
                .then_text("found three callers")
                .then_text("lead: three callers, all in core"),
        );
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider.clone());
        let mut registry = modron_core::ToolRegistry::new();
        registry.register(Arc::new(DelegateTool::default()));
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "lead".to_string(),
            modron_core::PersonaSpec {
                spawns: vec!["explore".into()],
                ..Default::default()
            },
        );
        personas.insert("explore".to_string(), modron_core::PersonaSpec::default());
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig {
                personas,
                approvals: modron_core::ApprovalPolicy {
                    mode: modron_core::ApprovalMode::ApproveAll,
                    ..Default::default()
                },
                ..modron_core::EngineConfig::default()
            },
        });
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"agent": "lead", "task": "map the callers"}),
                &ctx_with(&engine, dir.path()),
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("lead: three callers"),
            "{}",
            outcome.content
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        let has_delegate = |i: usize| requests[i].tools.iter().any(|t| t.name == "delegate");
        // The lead child keeps `delegate`; its explore child does not.
        assert!(has_delegate(0));
        assert!(!has_delegate(1));
    }

    /// A subagent cannot start the plain child, nest past two levels, or
    /// run its own children in the background.
    #[tokio::test]
    async fn nested_calls_are_limited() {
        let dir = tempfile::tempdir().unwrap();
        let engine_at = |depth: u8| {
            let mut personas = std::collections::BTreeMap::new();
            personas.insert("explore".to_string(), modron_core::PersonaSpec::default());
            Arc::new(modron_core::Engine {
                selector: Arc::new(StaticSelector::new("mock-model", "mock")),
                providers: HashMap::new(),
                tools: Arc::new(modron_core::ToolRegistry::new()),
                store: Arc::new(InMemoryStore::default()),
                config: modron_core::EngineConfig {
                    personas,
                    subagent_depth: depth,
                    ..modron_core::EngineConfig::default()
                },
            })
        };
        let run = |engine: Arc<modron_core::Engine>, args: serde_json::Value| {
            let ctx = ctx_with(&engine, dir.path());
            async move { DelegateTool::default().execute(args, &ctx).await.unwrap() }
        };
        let no_agent = run(engine_at(1), serde_json::json!({"task": "x"})).await;
        assert!(no_agent.is_error);
        assert!(
            no_agent.content.contains("may start explore"),
            "{}",
            no_agent.content
        );
        let background = run(
            engine_at(1),
            serde_json::json!({"agent": "explore", "task": "x", "background": true}),
        )
        .await;
        assert!(
            background.content.contains("run in the foreground"),
            "{}",
            background.content
        );
        let too_deep = run(
            engine_at(2),
            serde_json::json!({"agent": "explore", "task": "x"}),
        )
        .await;
        assert!(
            too_deep.content.contains("two levels at most"),
            "{}",
            too_deep.content
        );
    }

    /// The swarm row names the agent and what it is doing, not a generic
    /// `delegate` / `persona` word.
    #[tokio::test]
    async fn rows_carry_the_agent_and_description() {
        let dir = tempfile::tempdir().unwrap();
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(MockProvider::new().then_text("a").then_text("b")),
        );
        let mut personas = std::collections::BTreeMap::new();
        personas.insert("builder".to_string(), modron_core::PersonaSpec::default());
        let labels: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&labels);
        let sink: Arc<dyn Fn(modron_core::ToolActivity) + Send + Sync> =
            Arc::new(move |activity| {
                if let modron_core::ToolActivity::SubagentStarted { label, .. } = activity {
                    seen.lock().unwrap().push(label);
                }
            });
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig {
                personas,
                on_tool_event: Some(sink),
                ..modron_core::EngineConfig::default()
            },
        });
        let ctx = ctx_with(&engine, dir.path());
        DelegateTool::default()
            .execute(
                serde_json::json!({"task": "fix it", "persona": "builder", "description": "Fix the rate limiter"}),
                &ctx,
            )
            .await
            .unwrap();
        DelegateTool::default()
            .execute(
                serde_json::json!({"task": "Count the callers of foo"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            *labels.lock().unwrap(),
            vec![
                "builder · Fix the rate limiter".to_string(),
                "delegate · Count the callers of foo".to_string(),
            ]
        );
    }

    /// An agent with `full_context` gets the lead's conversation ahead of
    /// its task; other agents get only the task.
    #[tokio::test]
    async fn a_full_context_agent_gets_the_leads_conversation() {
        use modron_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new().then_text("report").then_text("report"));
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let store = Arc::new(InMemoryStore::default());
        let session = store.create_session("lead").await.unwrap().id;
        store
            .append(
                session,
                &modron_core::SessionEvent::Task {
                    text: "Make the flaky parser test pass".into(),
                },
            )
            .await
            .unwrap();
        let mut config = modron_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            modron_core::PersonaSpec {
                full_context: Some(true),
                ..Default::default()
            },
        );
        config
            .personas
            .insert("helper".into(), modron_core::PersonaSpec::default());
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store,
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(session);
        for agent in ["partner", "helper"] {
            let out = DelegateTool::default()
                .execute(
                    serde_json::json!({"task": "Fix parser.rs", "agent": agent}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
        }
        let asked: Vec<String> = mock
            .requests()
            .iter()
            .map(|r| r.messages[0].content.clone())
            .collect();
        assert!(
            asked[0].starts_with("## The lead's conversation so far"),
            "{}",
            asked[0]
        );
        assert!(asked[0].contains("User: Make the flaky parser test pass"));
        assert!(
            asked[0].ends_with("## Your task\nFix parser.rs"),
            "{}",
            asked[0]
        );
        assert_eq!(asked[1], "Fix parser.rs");
    }

    /// A persistent agent's second hand-off continues its first session and
    /// gets only the lead's messages since the first.
    #[tokio::test]
    async fn a_persistent_agent_continues_its_session() {
        use modron_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("first report")
                .then_text("second report"),
        );
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let store = Arc::new(InMemoryStore::default());
        let lead = store.create_session("lead").await.unwrap().id;
        let task = |text: &str| modron_core::SessionEvent::Task { text: text.into() };
        store
            .append(lead, &task("Make the flaky parser test pass"))
            .await
            .unwrap();
        let mut config = modron_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            modron_core::PersonaSpec {
                full_context: Some(true),
                persistent: Some(true),
                ..Default::default()
            },
        );
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: store.clone(),
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        let call = |text: &str| serde_json::json!({"task": text, "agent": "partner"});
        let out = DelegateTool::default()
            .execute(call("Fix parser.rs"), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        store
            .append(lead, &task("Also handle empty input"))
            .await
            .unwrap();
        let out = DelegateTool::default()
            .execute(call("Handle empty input"), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let requests = mock.requests();
        let second = &requests[1].messages;
        assert!(
            second.iter().any(|m| m.content.contains("first report")),
            "the second hand-off continues the first session: {second:?}"
        );
        let newest = &second.last().unwrap().content;
        assert!(
            newest.starts_with("## The lead's conversation since your last task"),
            "{newest}"
        );
        assert!(newest.contains("Also handle empty input"), "{newest}");
        assert!(
            !newest.contains("Make the flaky parser test pass"),
            "{newest}"
        );
    }

    /// A batch runs every item, hands each child the shared context, and
    /// returns one result that lists the children in order.
    #[tokio::test]
    async fn a_batch_runs_every_task_and_lists_each_result() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("finding")
                .then_text("finding"),
        );
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({
                    "context": "The repo is a Rust workspace.",
                    "tasks": [
                        {"task": "Read the README", "description": "Read README"},
                        {"task": "Count the crates", "description": "Count crates"}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("2 subagents finished."),
            "{}",
            out.content
        );
        let first = out
            .content
            .find("### 1. delegate · Read README (done")
            .unwrap();
        let second = out
            .content
            .find("### 2. delegate · Count crates (done")
            .unwrap();
        assert!(first < second, "{}", out.content);
        let asked: Vec<String> = mock
            .requests()
            .iter()
            .map(|r| r.messages[0].content.clone())
            .collect();
        assert_eq!(asked.len(), 2);
        assert!(
            asked
                .iter()
                .all(|text| text.starts_with("The repo is a Rust workspace.\n\n## Your task\n")),
            "{asked:?}"
        );
        assert!(out.usage.is_some());
    }

    /// One bad item fails the whole call before any child starts, and the
    /// batch refuses the single-task options.
    /// One failed item is named in the header, so the lead can rerun just
    /// that item; the finished items keep their short reports.
    #[tokio::test]
    async fn a_batch_names_the_items_that_did_not_finish() {
        let dir = tempfile::tempdir().unwrap();
        // Three items; the script has two replies, so one child fails.
        let mock = Arc::new(MockProvider::new().then_text("ok one").then_text("ok two"));
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock);
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .with_max_parallel(1)
            .execute(
                serde_json::json!({"tasks": [
                    {"task": "a", "description": "A"},
                    {"task": "b", "description": "B"},
                    {"task": "c", "description": "C"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let head = out.content.lines().next().unwrap();
        assert!(
            head.starts_with("3 subagents finished: 2 done, 1 did not. Not done: item 3."),
            "{head}"
        );
        assert!(head.contains("Rerun only those"), "{head}");
        assert!(out.content.contains("### 3. "), "{}", out.content);
        assert!(out.content.contains("(failed)"), "{}", out.content);
        assert!(
            out.content.contains("### 1. delegate \u{b7} A (done"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn a_batch_checks_every_item_before_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new().then_text("never"));
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig::default(),
        });
        let ctx = ctx_with(&engine, dir.path());
        for (args, expect) in [
            (
                serde_json::json!({"tasks": [{"task": "ok"}, {"task": "x", "agent": "nope"}]}),
                "`tasks[1]`: unknown agent `nope`",
            ),
            (
                serde_json::json!({"tasks": [{"task": "ok"}, {"description": "no task"}]}),
                "`tasks[1]`: missing `task`",
            ),
            (serde_json::json!({"tasks": []}), "`tasks` is empty"),
            (
                serde_json::json!({"tasks": [{"task": "a"}], "background": true}),
                "`background` works with a single `task`",
            ),
            (
                serde_json::json!({"task": "a", "tasks": [{"task": "b"}]}),
                "either `task` or `tasks`",
            ),
            (serde_json::json!({}), "missing `task`"),
        ] {
            let out = DelegateTool::default().execute(args, &ctx).await.unwrap();
            assert!(
                out.is_error && out.content.contains(expect),
                "{}",
                out.content
            );
        }
        let many: Vec<serde_json::Value> = (0..9)
            .map(|i| serde_json::json!({"task": format!("t{i}")}))
            .collect();
        let out = DelegateTool::default()
            .execute(serde_json::json!({"tasks": many}), &ctx)
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("at most 8"),
            "{}",
            out.content
        );
        assert!(mock.requests().is_empty(), "no child may start");
    }

    fn mock_engine(mock: &Arc<MockProvider>) -> Arc<modron_core::Engine> {
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig::default(),
        })
    }

    fn count_schema() -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        })
    }

    /// A typed call gets the checked JSON back, and the child was told the
    /// schema.
    #[tokio::test]
    async fn a_typed_call_returns_the_checked_json() {
        let dir = tempfile::tempdir().unwrap();
        let mock =
            Arc::new(MockProvider::new().then_text("Counted.\n```json\n{\"count\": 3}\n```"));
        let engine = mock_engine(&mock);
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "count the crates", "output_schema": count_schema()}),
                &ctx_with(&engine, dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with("{\n  \"count\": 3\n}"),
            "{}",
            out.content
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "no repair run when the answer matches");
        assert!(requests[0].messages[0].content.contains("## Result format"));
    }

    /// An answer that does not match gets one tool-less repair run; when
    /// that fails too, the call is an error that says why.
    #[tokio::test]
    async fn a_mismatched_answer_gets_one_repair_run() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(
            MockProvider::new()
                .then_text("There are three crates.")
                .then_text("```json\n{\"count\": 3}\n```"),
        );
        let engine = mock_engine(&mock);
        let ctx = ctx_with(&engine, dir.path());
        let args = serde_json::json!({"task": "count", "output_schema": count_schema()});
        let out = DelegateTool::default()
            .execute(args.clone(), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("\"count\": 3"), "{}", out.content);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].tools.is_empty(), "the repair run has no tools");
        assert!(requests[1].messages[0]
            .content
            .contains("the answer has no JSON value"));

        let mock = Arc::new(
            MockProvider::new()
                .then_text("{\"count\": \"three\"}")
                .then_text("still not right"),
        );
        let engine = mock_engine(&mock);
        let out = DelegateTool::default()
            .execute(args, &ctx_with(&engine, dir.path()))
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.starts_with(
                "the subagent's result did not match output_schema: the answer has no JSON value"
            ),
            "{}",
            out.content
        );
        assert_eq!(mock.requests().len(), 2, "one repair try, no more");
    }

    #[tokio::test]
    async fn a_typed_call_refuses_background_and_bad_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let mock = Arc::new(MockProvider::new());
        let engine = mock_engine(&mock);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "a", "background": true, "output_schema": count_schema()}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("foreground"),
            "{}",
            out.content
        );
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "a", "output_schema": {"description": "x".repeat(9000)}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            out.is_error && out.content.contains("at most"),
            "{}",
            out.content
        );
        assert!(mock.requests().is_empty());
    }

    /// A batch where every child fails is an error; the text says why.
    #[tokio::test]
    async fn a_batch_where_every_child_fails_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // An empty script: every child's first turn errors.
        let engine = engine_with(MockProvider::new(), None);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"tasks": [{"task": "a"}, {"task": "b"}]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content
                .starts_with("2 subagents finished: 0 done, 2 did not."),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn background_delegate_reports_started_then_done() {
        let _guard = BG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with(
            MockProvider::new().then_text("background brief result"),
            None,
        );
        let ctx = ctx_with(&engine, dir.path());

        let started = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error);
        assert!(
            started.content.contains("started in the background"),
            "{started:?}"
        );

        // The child completes quickly (mock); poll status.
        let status = DelegateStatusTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap();
        let mut saw_done = false;
        for _ in 0..50 {
            let status = DelegateStatusTool
                .execute(serde_json::json!({}), &ctx)
                .await
                .unwrap();
            if status.content.contains("done") {
                saw_done = true;
                assert!(
                    status.content.contains("background brief result"),
                    "{status:?}"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_done, "background child must complete: {status:?}");
    }

    #[tokio::test]
    async fn background_cap_refuses_fifth_and_abort_marks_status() {
        let _guard = BG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with(MockProvider::new().then_text("ok"), None);
        let ctx = ctx_with(&engine, dir.path());
        // Fill the cap with tasks that never finish on their own.
        let bg = engine.config.background_subagents.clone();
        for n in 0..MAX_BACKGROUND_DELEGATES {
            let id = format!("pending-{n}");
            bg.lock().unwrap().insert(
                id.clone(),
                modron_core::BackgroundDelegate {
                    label: "delegate".into(),
                    status: modron_core::BackgroundStatus::Running,
                },
            );
            let handle = tokio::spawn(std::future::pending::<()>());
            background_tasks().push(BackgroundTask {
                id,
                registry: bg.clone(),
                handle,
            });
        }
        let refused = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "background": true}), &ctx)
            .await
            .unwrap();
        assert!(refused.is_error, "{refused:?}");
        assert!(
            refused.content.contains("wait for one"),
            "{}",
            refused.content
        );

        // Abort stops the four and marks their status entries failed.
        assert_eq!(abort_background_delegates(), MAX_BACKGROUND_DELEGATES);
        assert_eq!(
            abort_background_delegates(),
            0,
            "second abort finds nothing"
        );
        let status = DelegateStatusTool
            .execute(serde_json::json!({"id": "pending-0"}), &ctx)
            .await
            .unwrap();
        assert!(status.content.contains("FAILED"), "{}", status.content);
        assert!(
            status.content.contains("aborted before it finished"),
            "{}",
            status.content
        );

        // With slots free again, a new background delegate is accepted.
        let started = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "background": true}), &ctx)
            .await
            .unwrap();
        assert!(!started.is_error, "{started:?}");
        abort_background_delegates();
    }

    /// A `read` the child calls; it blocks until the child is killed.
    struct BlockingRead;

    #[async_trait::async_trait]
    impl Tool for BlockingRead {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read".into(),
                description: "blocks until killed".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolCtx,
        ) -> modron_core::Result<ToolOutcome> {
            std::future::pending().await
        }
    }

    /// Parent whose child spends 1000 in + 50 out on a `read` that blocks.
    /// Every tool-activity event the parent sees is captured.
    fn blocking_engine() -> (
        Arc<modron_core::Engine>,
        Arc<Mutex<Vec<modron_core::ToolActivity>>>,
    ) {
        let spent = modron_core::TurnResponse {
            text: String::new(),
            tool_calls: vec![modron_core::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            usage: modron_core::Usage {
                input_tokens: 1_000,
                output_tokens: 50,
                cached_input_tokens: 0,
            },
            stop_reason: modron_core::StopReason::ToolUse,
            provider_blocks: Vec::new(),
        };
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert(
            "mock".into(),
            Arc::new(MockProvider::new().then_response(spent)),
        );
        let mut registry = modron_core::ToolRegistry::new();
        registry.register(Arc::new(BlockingRead));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink: Arc<modron_core::ToolActivitySink> =
            Arc::new(move |activity: modron_core::ToolActivity| {
                sink_events.lock().unwrap().push(activity);
            });
        let engine = modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(registry),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig {
                on_tool_event: Some(sink),
                ..modron_core::EngineConfig::default()
            },
        };
        (Arc::new(engine), events)
    }

    /// The id of the first sub-agent the events announce (2s budget).
    async fn wait_for_started(events: &Mutex<Vec<modron_core::ToolActivity>>) -> String {
        for _ in 0..400 {
            let found = events.lock().unwrap().iter().find_map(|e| match e {
                modron_core::ToolActivity::SubagentStarted { id, .. } => Some(id.clone()),
                _ => None,
            });
            if let Some(id) = found {
                return id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the sub-agent never started");
    }

    #[tokio::test]
    async fn killing_a_foreground_child_fails_the_call_and_keeps_its_spend() {
        let _guard = BG_TEST_LOCK.lock().await;
        let (engine, events) = blocking_engine();
        let session = modron_core::SessionId::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let call = {
            let ctx = ToolCtx {
                working_dir: dir.path().to_path_buf(),
                sandbox: Default::default(),
                engine: Some(Arc::clone(&engine)),
                session_id: Some(session),
            };
            tokio::spawn(async move {
                DelegateTool::default()
                    .execute(serde_json::json!({"task": "find it"}), &ctx)
                    .await
            })
        };
        let id = wait_for_started(&events).await;
        modron_core::subagent::kill_agent(session, &id).unwrap();
        let outcome = call.await.unwrap().unwrap();
        assert!(outcome.is_error, "{outcome:?}");
        assert!(
            outcome.content.contains("was stopped by the user"),
            "{}",
            outcome.content
        );
        assert_eq!(
            outcome.usage.map(|u| u.total()),
            Some(1_050),
            "the spend before the stop is charged to the parent"
        );
    }

    #[tokio::test]
    async fn killing_a_background_child_marks_it_killed_in_delegate_status() {
        let _guard = BG_TEST_LOCK.lock().await;
        let (engine, events) = blocking_engine();
        let session = modron_core::SessionId::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            working_dir: dir.path().to_path_buf(),
            sandbox: Default::default(),
            engine: Some(Arc::clone(&engine)),
            session_id: Some(session),
        };
        let started = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "work", "background": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!started.is_error, "{started:?}");
        let id = wait_for_started(&events).await;
        modron_core::subagent::kill_agent(session, &id).unwrap();

        let mut status = String::new();
        for _ in 0..200 {
            status = DelegateStatusTool
                .execute(serde_json::json!({}), &ctx)
                .await
                .unwrap()
                .content;
            if status.contains("killed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(status.contains("killed"), "{status}");
        assert!(status.contains("was stopped by the user"), "{status}");
        assert!(status.contains("1050 tok"), "{status}");

        // The settlement is pushed once, and it is a failure.
        let finished: Vec<bool> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                modron_core::ToolActivity::BackgroundFinished { ok, .. } => Some(*ok),
                _ => None,
            })
            .collect();
        assert_eq!(finished, vec![false]);
        assert!(
            modron_core::subagent::kill_agent(session, &id).is_err(),
            "a settled child is no longer live"
        );
    }

    #[tokio::test]
    async fn worktree_isolation_creates_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        // git repo with one commit.
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-C",
                dir.path().to_str().unwrap(),
                "config",
                "user.email",
                "t@t",
            ])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args([
                "-C",
                dir.path().to_str().unwrap(),
                "config",
                "user.name",
                "t",
            ])
            .status()
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::process::Command::new("git")
            .args(["-C", dir.path().to_str().unwrap(), "add", "-A"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["-C", dir.path().to_str().unwrap(), "commit", "-qm", "init"])
            .status()
            .unwrap();

        let engine = engine_with(MockProvider::new().then_text("isolated work done"), None);
        let ctx = ctx_with(&engine, dir.path());
        let outcome = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "mutate freely", "isolate": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!outcome.is_error, "{outcome:?}");
        assert!(outcome.content.contains("worktree:"), "{outcome:?}");
        assert!(
            outcome.content.contains("NOT merged"),
            "review-first semantics: {outcome:?}"
        );
        let wt = dir.path().join(".modron").join("worktrees");
        assert!(wt.exists(), "worktree dir created");
    }

    #[tokio::test]
    async fn worktree_isolation_without_git_errors_actionably() {
        let dir = tempfile::tempdir().unwrap(); // not a git repo
        let engine = engine_with(MockProvider::new(), None);
        let ctx = ctx_with(&engine, dir.path());
        let outcome = DelegateTool::default()
            .execute(serde_json::json!({"task": "x", "isolate": true}), &ctx)
            .await
            .unwrap();
        assert!(outcome.is_error);
        assert!(outcome.content.contains("worktree isolation failed"));
    }

    /// An engine for the pair-mode routing tests: a `partner` agent forced
    /// to `cheap-model` and a `reviewer` agent on the session's model; every
    /// child's row label lands in `labels`.
    fn pair_engine(
        replies: usize,
    ) -> (
        Arc<modron_core::Engine>,
        Arc<MockProvider>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let mock = Arc::new((0..replies).fold(MockProvider::new(), |m, _| m.then_text("report")));
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), mock.clone());
        let mut personas = std::collections::BTreeMap::new();
        personas.insert(
            "partner".to_string(),
            modron_core::PersonaSpec {
                model: Some("cheap-model".into()),
                provider: Some("mock".into()),
                ..Default::default()
            },
        );
        personas.insert("reviewer".to_string(), modron_core::PersonaSpec::default());
        let labels: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&labels);
        let sink: Arc<dyn Fn(modron_core::ToolActivity) + Send + Sync> =
            Arc::new(move |activity| {
                if let modron_core::ToolActivity::SubagentStarted { label, .. } = activity {
                    seen.lock().unwrap().push(label);
                }
            });
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config: modron_core::EngineConfig {
                personas,
                on_tool_event: Some(sink),
                ..modron_core::EngineConfig::default()
            },
        });
        (engine, mock, labels)
    }

    fn pair_tool() -> DelegateTool {
        DelegateTool::with_default_agent("partner", "cheap-model")
    }

    /// Pair mode: a call that names no agent runs the partner, on the
    /// partner's model, and the spend is booked to that model.
    #[tokio::test]
    async fn pair_mode_sends_an_unnamed_delegate_to_the_partner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let ctx = ctx_with(&engine, dir.path());
        let out = pair_tool()
            .execute(
                serde_json::json!({"task": "Count the callers", "description": "Count callers"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["partner \u{b7} Count callers".to_string()]
        );
        let meta = out.meta.expect("spend meta");
        assert_eq!(meta["delegated_model"], "cheap-model");
    }

    /// An agent the call names still wins over the pair default.
    #[tokio::test]
    async fn pair_mode_keeps_an_explicitly_named_agent() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(2);
        let ctx = ctx_with(&engine, dir.path());
        for key in ["agent", "persona"] {
            let out = pair_tool()
                .execute(
                    serde_json::json!({"task": "Review it", "description": "Review", key: "reviewer"}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(!out.is_error, "{}", out.content);
            assert_eq!(out.meta.unwrap()["delegated_model"], "lead-model");
        }
        assert_eq!(
            *labels.lock().unwrap(),
            vec![
                "reviewer \u{b7} Review".to_string(),
                "reviewer \u{b7} Review".to_string()
            ]
        );
    }

    /// Outside pair mode nothing changes: no agent named means the plain
    /// child on the session's model, even when a `partner` agent exists.
    #[tokio::test]
    async fn without_pair_mode_an_unnamed_delegate_stays_the_plain_child() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let ctx = ctx_with(&engine, dir.path());
        let out = DelegateTool::default()
            .execute(
                serde_json::json!({"task": "Count the callers", "description": "Count callers"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["delegate \u{b7} Count callers".to_string()]
        );
        assert_eq!(out.meta.unwrap()["delegated_model"], "lead-model");
    }

    /// Batch items that name no agent go to the partner; a named item keeps
    /// its own agent.
    #[tokio::test]
    async fn pair_mode_routes_unnamed_batch_items_to_the_partner() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, _labels) = pair_engine(3);
        let ctx = ctx_with(&engine, dir.path());
        let out = pair_tool()
            .execute(
                serde_json::json!({"tasks": [
                    {"task": "Read the README", "description": "Read README"},
                    {"task": "Review it", "description": "Review", "agent": "reviewer"},
                    {"task": "Count crates", "description": "Count crates"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        for heading in [
            "### 1. partner \u{b7} Read README (done",
            "### 2. reviewer \u{b7} Review (done",
            "### 3. partner \u{b7} Count crates (done",
        ] {
            assert!(out.content.contains(heading), "{heading}: {}", out.content);
        }
    }

    /// A provider whose turns all wait until `want` of them are in flight at
    /// once; it fails the turn when they never meet. Records the peak.
    struct MeetingProvider {
        want: usize,
        inflight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl modron_core::ModelProvider for MeetingProvider {
        fn id(&self) -> &str {
            "mock"
        }
        async fn turn(
            &self,
            _req: Arc<modron_core::TurnRequest>,
        ) -> modron_core::Result<modron_core::TurnResponse> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.inflight.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            let met = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while self.peak.load(SeqCst) < self.want {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            self.inflight.fetch_sub(1, SeqCst);
            if met.is_err() {
                return Err(modron_core::Error::Provider {
                    provider: "mock".into(),
                    message: format!("only {} turns ran at once", self.peak.load(SeqCst)),
                });
            }
            Ok(modron_core::TurnResponse {
                text: "report".into(),
                tool_calls: vec![],
                usage: modron_core::Usage::default(),
                stop_reason: modron_core::StopReason::EndTurn,
                provider_blocks: vec![],
            })
        }
    }

    /// With a persistent partner that already has a kept session, a batch
    /// still runs its items side by side on fresh sessions, up to the cap,
    /// and a single hand-off afterwards continues the kept session.
    async fn persistent_batch(
        want: usize,
        tool: DelegateTool,
        items: usize,
    ) -> (ToolOutcome, Arc<MeetingProvider>) {
        use modron_core::SessionStore as _;
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MeetingProvider {
            want,
            inflight: Default::default(),
            peak: Default::default(),
        });
        let mut providers: HashMap<String, Arc<dyn modron_core::ModelProvider>> = HashMap::new();
        providers.insert("mock".into(), provider.clone());
        let store = Arc::new(InMemoryStore::default());
        let lead = store.create_session("lead").await.unwrap().id;
        store
            .append(
                lead,
                &modron_core::SessionEvent::Task {
                    text: "Fix 8 modules".into(),
                },
            )
            .await
            .unwrap();
        let mut config = modron_core::EngineConfig::default();
        config.personas.insert(
            "partner".into(),
            modron_core::PersonaSpec {
                full_context: Some(true),
                persistent: Some(true),
                ..Default::default()
            },
        );
        let engine = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("mock-model", "mock")),
            providers,
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store,
            config,
        });
        let mut ctx = ctx_with(&engine, dir.path());
        ctx.session_id = Some(lead);
        let tasks: Vec<_> = (0..items)
            .map(|i| serde_json::json!({"task": format!("Fix module {i}"), "description": format!("Module {i}")}))
            .collect();
        let out = tool
            .execute(serde_json::json!({"tasks": tasks}), &ctx)
            .await
            .unwrap();
        (out, provider)
    }

    #[tokio::test]
    async fn a_batch_of_a_persistent_partner_runs_its_items_concurrently() {
        let (out, provider) = persistent_batch(4, pair_tool(), 6).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("6 subagents finished."),
            "{}",
            out.content
        );
        assert_eq!(
            provider.peak.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "the default cap is 4 at once"
        );
    }

    #[tokio::test]
    async fn max_parallel_raises_and_lowers_the_batch_cap() {
        let (out, provider) = persistent_batch(6, pair_tool().with_max_parallel(6), 8).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(provider.peak.load(std::sync::atomic::Ordering::SeqCst), 6);
        // Cap 1 runs one at a time: four never meet, so the turns fail.
        let (out, provider) = persistent_batch(2, pair_tool().with_max_parallel(1), 2).await;
        assert!(out.is_error, "{}", out.content);
        assert_eq!(provider.peak.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The cap never exceeds the 8 items a batch may hold.
        let wide = pair_tool().with_max_parallel(99);
        assert!(wide.spec().description.contains("up to 8 at once"));
    }

    /// The pair default needs the agent to exist, and a subagent's own
    /// children never inherit it.
    #[tokio::test]
    async fn the_pair_default_needs_a_defined_partner_at_the_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _mock, labels) = pair_engine(1);
        let mut config = engine.config.clone();
        config.personas.remove("partner");
        let without = Arc::new(modron_core::Engine {
            selector: Arc::new(StaticSelector::new("lead-model", "mock")),
            providers: engine.providers.clone(),
            tools: Arc::new(modron_core::ToolRegistry::new()),
            store: Arc::new(InMemoryStore::default()),
            config,
        });
        let out = pair_tool()
            .execute(
                serde_json::json!({"task": "x", "description": "Plain"}),
                &ctx_with(&without, dir.path()),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *labels.lock().unwrap(),
            vec!["delegate \u{b7} Plain".to_string()]
        );
    }

    /// What the lead sees: in pair mode the description and the `agent`
    /// schema say the default is the partner (and its model); otherwise
    /// they keep naming `general`.
    #[test]
    fn the_description_names_the_partner_as_the_default_in_pair_mode() {
        let pair = pair_tool().spec();
        assert!(
            pair.description
                .contains("`partner`, your cheaper partner (cheap-model)"),
            "{}",
            pair.description
        );
        assert!(pair.description.contains("name another `agent`"));
        // Fan-out steering lives here, not in the system prompt.
        assert!(
            pair.description
                .contains("Independent parts go in ONE `tasks` call"),
            "{}",
            pair.description
        );
        assert!(pair.description.contains("up to 4 at once"));
        assert!(pair.description.contains("self-contained brief"));
        assert!(pair
            .description
            .contains("only for work that is sequential"));
        assert!(pair.description.len() < 900, "keep it short");
        assert!(DelegateTool::default()
            .spec()
            .description
            .contains("run them in parallel"));
        let wide = pair_tool().with_max_parallel(6).spec();
        assert!(wide.description.contains("up to 6 at once"));
        assert!(wide.parameters["properties"]["tasks"]["description"]
            .as_str()
            .unwrap()
            .contains("6 at a time"));
        let agent_help = |spec: &ToolSpec| {
            spec.parameters["properties"]["agent"]["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(agent_help(&pair).contains("Default: partner (cheap-model, cheaper than you)"));
        let batch_item = pair.parameters["properties"]["tasks"]["items"]["properties"]["agent"]
            ["description"]
            .as_str()
            .unwrap();
        assert!(batch_item.contains("Default: partner"), "{batch_item}");

        let plain = DelegateTool::default().spec();
        assert!(!plain.description.contains("partner"));
        assert!(agent_help(&plain).contains("Default: general."));
    }
}
/// `merge_worktree` (Phase 6f): merge an isolated delegate's git worktree
/// back into the current branch with a merge commit. Conflicts abort with
/// an actionable error — review-first; the agent never force-resolves.
pub struct MergeWorktreeTool;

impl Default for MergeWorktreeTool {
    fn default() -> Self {
        Self
    }
}

#[async_trait::async_trait]
impl Tool for MergeWorktreeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: MERGE_NAME.to_string(),
            description: "Merge an isolated delegate's worktree (path from a delegate result) \
                          back into the current branch. Conflicts abort with an error — resolve \
                          them yourself; never force."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The worktree directory to merge."},
                    "message": {"type": "string", "description": "Optional merge commit message."}
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolCtx,
    ) -> modron_core::Result<ToolOutcome> {
        let spec = self.spec();
        if let Err(message) = validate_args(&spec, &args) {
            return Ok(tool_err(
                MERGE_NAME,
                format!("invalid arguments: {message}"),
                MAX_BYTES,
            ));
        }
        let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
            return Ok(tool_err(MERGE_NAME, "missing `path`", MAX_BYTES));
        };
        // A relative path is relative to the run's working dir, not the
        // process cwd.
        let raw = std::path::Path::new(path);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            ctx.working_dir.join(raw)
        };
        // The worktree must live under the repo's .modron/worktrees —
        // merging arbitrary paths is not this tool's contract.
        let canonical = joined
            .canonicalize()
            .map_err(|e| modron_core::Error::Tool {
                tool: MERGE_NAME.into(),
                message: format!("worktree path unreadable: {e}"),
            })?;
        let allowed_root = ctx
            .working_dir
            .join(".modron")
            .join("worktrees")
            .canonicalize()
            .unwrap_or_else(|_| ctx.working_dir.join(".modron").join("worktrees"));
        if !canonical.starts_with(&allowed_root) {
            return Ok(tool_err(
                MERGE_NAME,
                "path is not under .modron/worktrees — only isolated delegate worktrees can be merged",
                MAX_BYTES,
            ));
        }

        // Commit any uncommitted work in the worktree first (the delegate
        // may not have committed), then merge its HEAD.
        let sha = match modron_core::worktree::commit_all(&canonical).await {
            Ok(sha) => sha,
            Err(message) => return Ok(tool_err(MERGE_NAME, message, MAX_BYTES)),
        };
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("merge delegated work ({sha:.8})"));
        match modron_core::worktree::merge_into(&ctx.working_dir, &sha, &message).await {
            Ok(modron_core::worktree::MergeOutcome::Merged) => Ok(ToolOutcome::ok(format!(
                "merged {sha:.8} into the current branch ({})",
                ctx.working_dir.display()
            ))),
            Ok(modron_core::worktree::MergeOutcome::Conflict(report)) => Ok(tool_err(
                MERGE_NAME,
                format!("merge conflicted and was aborted — resolve manually: {report}"),
                MAX_BYTES,
            )),
            Err(message) => Err(modron_core::Error::Tool {
                tool: MERGE_NAME.into(),
                message,
            }),
        }
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn git_helper_scrubs_provider_keys_but_keeps_path() {
        // Unique name: no other test reads or sets it.
        let key = "MODRON_LD_TEST_API_KEY";
        std::env::set_var(key, "sekrit");
        let cmd = git_command(std::path::Path::new("."));
        std::env::remove_var(key);
        let envs: Vec<(String, bool)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.is_some()))
            .collect();
        assert!(
            envs.iter().any(|(k, set)| k == key && !set),
            "secret removed from child env: {envs:?}"
        );
        assert!(
            !envs.iter().any(|(k, _)| k == "PATH"),
            "PATH is inherited, not overridden: {envs:?}"
        );
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo_with_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "t@t"]);
        git(dir.path(), &["config", "user.name", "t"]);
        std::fs::write(dir.path().join("base.txt"), "base").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "init"]);
        // The worktree an isolated delegate would have created.
        let wt = dir
            .path()
            .join(".modron")
            .join("worktrees")
            .join("abc12345");
        git(dir.path(), &["worktree", "add", wt.to_str().unwrap()]);
        // Uncommitted delegate work inside it.
        std::fs::write(wt.join("feature.txt"), "delegated").unwrap();
        (dir, wt)
    }

    #[tokio::test]
    async fn merges_delegated_work_with_commit() {
        let (dir, wt) = repo_with_worktree();
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": wt.to_str().unwrap(), "message": "merge feat"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        assert!(
            dir.path().join("feature.txt").exists(),
            "file landed in main tree"
        );
        let log = std::process::Command::new("git")
            .args(["log", "--oneline", "-1"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&log.stdout).contains("merge feat"),
            "merge commit exists"
        );
    }

    #[tokio::test]
    async fn refuses_paths_outside_worktrees() {
        let (dir, _wt) = repo_with_worktree();
        let outside = dir.path().join("..");
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(serde_json::json!({"path": outside.to_str().unwrap()}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("not under .modron/worktrees"));
    }

    #[tokio::test]
    async fn relative_worktree_path_resolves_against_working_dir() {
        let (dir, _wt) = repo_with_worktree();
        // Relative to ctx.working_dir, not the process cwd (the test binary
        // runs from the crate directory, where this path does not exist).
        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": ".modron/worktrees/abc12345"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{out:?}");
        assert!(
            dir.path().join("feature.txt").exists(),
            "relative path merged the worktree"
        );
    }

    #[tokio::test]
    async fn merge_tool_errors_are_labelled_merge_worktree() {
        let (dir, _wt) = repo_with_worktree();
        let ctx = ToolCtx::new(dir.path());
        // Outcome error from the path guard.
        let out = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": dir.path().join("..").to_str().unwrap()}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(
            out.content.starts_with("merge_worktree:"),
            "{}",
            out.content
        );
        // Hard error from an unreadable path.
        let err = MergeWorktreeTool
            .execute(
                serde_json::json!({"path": dir.path().join("no-such-dir").to_str().unwrap()}),
                &ctx,
            )
            .await
            .unwrap_err();
        match err {
            modron_core::Error::Tool { tool, .. } => assert_eq!(tool, "merge_worktree"),
            other => panic!("expected a tool error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn conflict_aborts_review_first() {
        let (dir, wt) = repo_with_worktree();
        // Diverge: main and worktree both change base.txt differently.
        std::fs::write(dir.path().join("base.txt"), "main-change").unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "main change"]);
        std::fs::write(wt.join("base.txt"), "delegate-change").unwrap();
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", "delegate change"]);

        let ctx = ToolCtx::new(dir.path());
        let out = MergeWorktreeTool
            .execute(serde_json::json!({"path": wt.to_str().unwrap()}), &ctx)
            .await
            .unwrap();
        assert!(out.is_error, "conflict must fail the tool");
        assert!(out.content.contains("conflicted"), "{}", out.content);
        // Repo is left clean (merge aborted), not mid-conflict.
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&status.stdout).contains("UU"),
            "no unresolved conflict state left behind"
        );
    }
}
