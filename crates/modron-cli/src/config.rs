//! L2 — Modron configuration: optional TOML file + environment overrides.
//!
//! Precedence: env > file > none. Config problems are never fatal: a missing
//! file is normal, a malformed file warns and falls back to defaults, and a
//! malformed numeric env var warns and is ignored (the file value survives).
//! Nothing in this module panics.
//!
//! File location: `~/.config/modron/config.toml`. Env keys:
//! `MODRON_DEFAULT_PROVIDER`, `MODRON_DEFAULT_MODEL`,
//! `MODRON_MAX_INPUT_TOKENS`, `MODRON_MAX_TOTAL_TOKENS`. An empty env value
//! counts as unset (so wrappers can pass through unset vars harmlessly).
//!
//! API keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, …) are
//! read by the provider factory (modron-providers, P3), not here.

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Runtime configuration for the CLI. Every field is optional; when a field
/// is absent the engine defaults apply (`modron_core::EngineConfig`).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct Config {
    /// Provider id, e.g. "anthropic", "openai-compat", "mock".
    pub default_provider: Option<String>,
    /// Model name, e.g. "claude-sonnet-5-5".
    pub default_model: Option<String>,
    /// Per-turn assembled-context cap (pre-flight token estimate).
    pub max_input_tokens: Option<u64>,
    /// Cumulative token budget for a whole task run.
    pub max_total_tokens: Option<u64>,
    /// Verify-failure escalation model id (engine `escalate_on_check_failure`):
    /// when the finish gate exhausts its feedback rounds with verification
    /// still failing, the run gets ONE extra model turn on this model whose
    /// answer replaces the run answer on success. Unset = never escalate.
    #[serde(default)]
    pub escalate_on_check_failure: Option<String>,
    /// Reviewer model id (engine `reviewer`): when set, a run that changed
    /// files ends with an independent review of the diff on this model.
    /// `None` (default) = no review pass.
    #[serde(default)]
    pub review_model: Option<String>,
    /// Reasoning effort for model turns: `low`, `medium`, `high`, `xhigh` or
    /// `max`. Kept raw here so a bad value is a startup error (see
    /// [`resolve_effort`]), not a silent fallback to defaults. Unset = the
    /// provider default. `--effort` overrides it.
    #[serde(default)]
    pub effort: Option<String>,
    /// Ask supporting providers for a readable reasoning summary (H7b).
    /// Default `false`. Only Anthropic models in its supported table honour
    /// it (adaptive thinking, `display: "summarized"`); it changes what the
    /// reasoning display can show, not billing. See docs/CONFIG.md.
    #[serde(default)]
    pub reasoning_summary: bool,
    /// Fix rounds the reviewer may request per run (default 1).
    #[serde(default)]
    pub review_max_rounds: Option<u32>,
    /// Named model roles (H7c): `[roles] plan / subagent / critic / summary`,
    /// each an optional model id. See [`model_roles`].
    #[serde(default)]
    pub roles: Option<RolesConfig>,
    /// Lifecycle hooks around tool calls (Phase-1c I4): `pre_tool` may veto
    /// (non-zero exit blocks the tool), `post_tool` observes. Shell commands
    /// receiving the `MODRON_TOOL_*` env contract.
    #[serde(default)]
    pub hooks: Option<HooksConfig>,
    /// Autocompaction tuning (Phase-2a D2); CLI flags override these.
    #[serde(default)]
    pub compaction: Option<CompactionConfig>,
    /// `[cache]`: prompt-cache lifetime (`ttl = "5m"` or `"1h"`).
    #[serde(default)]
    pub cache: Option<CacheConfig>,
    /// Tool behaviour (`[tools]`): output trimming for `bash` and the bash
    /// interceptor.
    #[serde(default)]
    pub tools: Option<ToolsConfig>,
    /// `[review]` section: how the end-of-run review runs.
    #[serde(default)]
    pub review: Option<ReviewConfig>,
    /// The project's verify command (Phase-2a D3): when set, the `verify`
    /// tool is registered and the agent is told to run it after edits.
    #[serde(default)]
    pub verify: Option<VerifyConfig>,
    /// Router tuning (Phase-3a R1): tier models, mode, per-action overrides.
    #[serde(default)]
    pub router: Option<RouterConfig>,
    /// Pair mode: a strong lead hands broad or long work to a cheap partner.
    #[serde(default)]
    pub pair: Option<PairConfig>,
    /// LLM routing judge (Phase-3b M3): any OpenAI-compatible provider as a
    /// pure routing agent (e.g. Ollama + a 0.5B model locally).
    #[serde(default)]
    pub judge: Option<JudgeConfig>,
    /// Kev / TypeSafe Jev SystemOne endpoint (Phase-3b M2): a local or
    /// hosted decision model (wire-compatible APIs).
    #[serde(default)]
    pub kev: Option<KevConfig>,
    /// MCP servers (Phase 5a): stdio servers whose tools join the registry
    /// as `mcp__<server>__<tool>`, with per-server schema token accounting.
    #[serde(default)]
    pub mcp: Option<McpConfig>,
    /// Named agent personas (competitive review A1): tailored system prompt,
    /// forced model, tool allow/deny. Selected with `--agent <name>`.
    #[serde(default)]
    pub agents: Option<std::collections::BTreeMap<String, AgentPersona>>,
    /// Session lifecycle (Phase 6a): auto-vacuum TTL.
    #[serde(default)]
    pub sessions: Option<SessionsConfig>,
    /// `[permissions]`: `allow` / `ask` / `deny` rules such as
    /// `bash(cargo test*)` or `read(.env*)`. Validated at startup by
    /// [`PermissionsConfig::rule_set`], not while loading, so a bad rule is a
    /// startup error rather than a silently ignored file.
    #[serde(default)]
    pub permissions: Option<PermissionsConfig>,
    /// `[handoff]`: how a session moves between hosts (C6c). See
    /// docs/HANDOFF.md.
    #[serde(default)]
    pub handoff: Option<HandoffConfig>,
}

/// Resolve the reasoning effort: the `--effort` flag wins over the config
/// file's top-level `effort`; neither set = `None` (provider default). An
/// invalid or empty value is an error that names the five accepted levels.
pub fn resolve_effort(
    flag: Option<&str>,
    file: Option<&str>,
) -> Result<Option<modron_core::Effort>, String> {
    use std::str::FromStr;
    let (raw, source) = match (flag, file) {
        (Some(raw), _) => (raw, "--effort"),
        (None, Some(raw)) => (raw, "effort in config.toml"),
        (None, None) => return Ok(None),
    };
    modron_core::Effort::from_str(raw)
        .map(Some)
        .map_err(|err| format!("invalid {source}: {err}"))
}

/// `[permissions]` section: rule text lists, one list per effect. Stored as
/// raw strings so a malformed rule cannot make the whole file fall back to
/// defaults; [`PermissionsConfig::rule_set`] parses them.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct PermissionsConfig {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl PermissionsConfig {
    /// Parse every rule. The error names the first rule that is invalid.
    pub fn rule_set(&self) -> Result<modron_core::permissions::RuleSet, String> {
        use modron_core::permissions::{Rule, RuleEffect, RuleSet};
        let groups = [
            (RuleEffect::Allow, &self.allow),
            (RuleEffect::Ask, &self.ask),
            (RuleEffect::Deny, &self.deny),
        ];
        let mut rules = Vec::new();
        for (effect, specs) in groups {
            for spec in specs {
                let rule = Rule::parse(effect, spec)
                    .map_err(|err| format!("invalid permission rule `{spec}`: {err}"))?;
                rules.push(rule);
            }
        }
        Ok(RuleSet::new(rules))
    }
}

/// `[handoff]` section (C6c). `carrier` is `"git"` (default) or `"furrow"`.
/// `furrow_store` is the furrow store URL (`s3://bucket/prefix` or a local
/// directory) for the furrow carrier. Credentials are never read from here:
/// furrow takes them from the environment (docs/CONFIG.md).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct HandoffConfig {
    pub carrier: Option<String>,
    pub furrow_store: Option<String>,
}

/// `[sessions]` section (Phase 6a). `ttl_days` enables auto-vacuum at
/// startup: sessions not updated within N days are deleted. Unset = never
/// delete automatically (explicit `modron sessions vacuum` still works).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct SessionsConfig {
    pub ttl_days: Option<u64>,
}

/// `[agents.<name>]` — a Kilo-style custom mode.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct AgentPersona {
    /// One line on when to use this agent; listed to the model so it can
    /// pick the agent for `delegate`.
    pub description: Option<String>,
    /// Replaces the assembled system prompt entirely when set.
    pub system: Option<String>,
    /// Force every routing decision onto this model.
    pub model: Option<String>,
    /// Provider for the forced model (default: catalog lookup of `model`).
    pub provider: Option<String>,
    /// Extra tool allow list (merged with --allow).
    pub allow: Option<Vec<String>>,
    /// Extra tool deny list (merged with --deny; wins).
    pub deny: Option<Vec<String>>,
    /// The only tools this agent gets as a subagent (a call can narrow it).
    pub tools: Option<Vec<String>>,
    /// Token budget when a `delegate` call names none.
    pub budget_tokens: Option<u64>,
    /// Agents this one may start in turn as a subagent (two levels at most).
    pub spawns: Option<Vec<String>>,
    /// Model turns per `delegate` call (default 24, at most 200).
    pub max_turns: Option<u32>,
    /// Send the lead's conversation with each task, not only the task.
    pub full_context: Option<bool>,
    /// Keep one session per lead session across hand-offs.
    pub persistent: Option<bool>,
}

/// `[mcp]` section (Phase 5a).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct McpConfig {
    /// Server name → launch config. Names appear in tool ids.
    #[serde(default)]
    pub servers: std::collections::BTreeMap<String, McpServerConfig>,
}

/// One MCP server: a stdio child (`command`) or a Streamable HTTP endpoint
/// (`url`). Exactly one of the two must be set; see [`McpServerConfig::validate`].
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Launch command for a stdio server (empty when `url` is set).
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<std::collections::BTreeMap<String, String>>,
    /// Streamable HTTP endpoint, e.g. `https://host/mcp` (exclusive with `command`).
    #[serde(default)]
    pub url: Option<String>,
    /// Request headers for an HTTP server. Values may reference `${ENV_VAR}`,
    /// expanded at connect time; secrets belong in the environment, not here.
    #[serde(default)]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    /// Refuse the server if its tools' combined schema cost exceeds this
    /// (prompt budget is a product principle; default 20_000 tokens).
    pub max_schema_tokens: Option<u64>,
}

impl McpServerConfig {
    /// Startup check: the transport fields must name exactly one transport.
    /// The error names the server, never a header value.
    pub fn validate(&self, name: &str) -> Result<(), String> {
        match (&self.url, self.command.is_empty()) {
            (Some(_), false) => Err(format!(
                "MCP server `{name}` sets both `url` and `command` — pick one transport"
            )),
            (None, true) => Err(format!(
                "MCP server `{name}` needs `command` (stdio) or `url` (Streamable HTTP)"
            )),
            (None, false) if self.headers.is_some() => {
                Err(format!("MCP server `{name}`: `headers` requires `url`"))
            }
            _ => Ok(()),
        }
    }
}

/// `[judge]` section (Phase-3b M3).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct JudgeConfig {
    /// "ambiguous" (default: only unconfident sync decisions) or "always".
    pub mode: Option<String>,
    /// Judge model (default: the cheap-tier model).
    pub model: Option<String>,
    /// Provider id (default: the run's default provider).
    pub provider: Option<String>,
}

/// `[kev]` section (Phase-3b M3).
#[derive(Deserialize, Default, Clone, PartialEq, Eq)]
pub struct KevConfig {
    /// Base URL of the Kev/Jev server, e.g. http://127.0.0.1:8009.
    pub endpoint: String,
    /// Decision model id (default "kev-latest").
    pub model: Option<String>,
    /// Optional bearer token (KEV_API_KEY-equivalent).
    pub api_key: Option<String>,
    /// Same gating as `[judge]`.
    pub mode: Option<String>,
}

/// The bearer token must not reach a log line through `{:?}` of the config.
impl std::fmt::Debug for KevConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KevConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("mode", &self.mode)
            .finish()
    }
}

/// `[roles]` section (H7c): one optional model id per kind of work. Blank
/// values count as unset (see [`model_roles`]).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct RolesConfig {
    /// Main-loop turns while the run phase is `plan`.
    pub plan: Option<String>,
    /// Default model for `delegate` children without a persona model.
    pub subagent: Option<String>,
    /// Reviewer model; setting it enables one review round.
    pub critic: Option<String>,
    /// Compaction summary model.
    pub summary: Option<String>,
}

/// The engine's [`modron_core::ModelRoles`] from `[roles]`. Blank or
/// whitespace-only values are unset, so an empty table changes nothing.
pub fn model_roles(cfg: &Config) -> modron_core::ModelRoles {
    let roles = cfg.roles.clone().unwrap_or_default();
    let clean = |raw: Option<String>| raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    modron_core::ModelRoles {
        plan: clean(roles.plan),
        subagent: clean(roles.subagent),
        critic: clean(roles.critic),
        summary: clean(roles.summary),
    }
}

/// `[pair]` section: lead/partner pair mode. Every field is optional; with
/// none set, pair mode turns itself on when a partner is available (see
/// `modron_router::pair`) and `[router]`, `[judge]` and `[kev]` are unset.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct PairConfig {
    /// `true` = always try pair mode, `false` = never. Unset = automatic.
    pub enabled: Option<bool>,
    /// Lead model (default: the run's model when one is set, else the
    /// strongest-tier model of your signed-in providers).
    pub lead: Option<String>,
    /// Partner model (default: picked from your signed-in providers).
    pub partner: Option<String>,
    /// Model turns the partner may take per hand-off (default 80).
    pub partner_max_turns: Option<u32>,
    /// Token budget per hand-off (default 200000, the delegate maximum).
    pub partner_budget_tokens: Option<u64>,
    /// What the partner gets with a task: `full` (default) sends the lead's
    /// conversation so far; `brief` sends only the lead's written brief.
    pub handoff_context: Option<String>,
    /// Keep the partner's session across hand-offs, so it remembers its own
    /// earlier work (default `true`).
    pub persistent: Option<bool>,
    /// Partner instances of one `tasks` batch that run at once (default 4,
    /// 1 to 8). A batch always runs on fresh sessions, side by side.
    pub max_parallel: Option<usize>,
    /// While the partner works, replay an Anthropic lead's last request
    /// every 4 minutes so its prompt cache stays warm (default `true`).
    pub keep_warm: Option<bool>,
    /// Delegation policy: `off` (default; the lead decides alone) or `auto`
    /// (after a turn whose tool output shows at least `auto_min_units`
    /// independent units, the lead gets one steer suggesting a parallel
    /// `tasks` batch for the partner).
    pub policy: Option<String>,
    /// Independent units at which `policy = "auto"` steers (default 6).
    pub auto_min_units: Option<usize>,
}

/// `[router]` section (Phase-3a R1).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct RouterConfig {
    /// Cheap-tier model (default: claude-haiku-5-5).
    pub cheap_model: Option<String>,
    /// Strong-tier model (default: claude-sonnet-5-5).
    pub strong_model: Option<String>,
    /// "learned" (default; corpus centroids with heuristic fallback) or
    /// "heuristic" (rules only).
    pub mode: Option<String>,
    /// Per-action overrides: `plan = "glm-5.3"` etc. Win over tier rules.
    #[serde(default)]
    pub actions: Option<std::collections::BTreeMap<String, String>>,
}

/// `[compaction]` section (Phase-2a D2). Every field optional — unset fields
/// keep the engine default (`modron_core::CompactionPolicy`).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
pub struct CompactionConfig {
    pub enabled: Option<bool>,
    pub threshold_frac: Option<f64>,
    pub min_interval_turns: Option<u32>,
    pub tail_messages: Option<usize>,
    pub summary_max_bytes: Option<usize>,
    /// Kill-switch for the bitmap compaction attachment (default on): set
    /// `false` to keep summary text only.
    pub bitmap_compaction: Option<bool>,
}

/// `[cache]` section: Anthropic prompt-cache TTL, `"5m"` (default) or `"1h"`.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    pub ttl: Option<String>,
}

/// `[tools]` section.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct ToolsConfig {
    /// Refuse bash commands that are plainly file IO (`cat file`, `sed -i`,
    /// heredoc writes) and point the model at `read`/`edit`/`write`.
    /// Default true; `false` lets them run.
    pub bash_interceptor: Option<bool>,
    /// Trim the output of common commands (git, cargo, test runners,
    /// installers) before it reaches the model (default on). Set `false` to
    /// send command output as printed. `MODRON_COMPRESS_OUTPUT` overrides it.
    pub compress_output: Option<bool>,
    /// Check a model-issued `bash` command before running it: a shell syntax
    /// error, a first word that is not a builtin, a function defined in the
    /// command or a program on PATH, a `cd` into a missing directory, or a
    /// redirect into a missing directory is refused with a one-line reason.
    /// Default `false`.
    pub preflight: Option<bool>,
}

/// `[review]` section: the end-of-run review. `review_model` (top level) and
/// `[roles] critic` still choose the reviewer model.
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct ReviewConfig {
    /// `true` = a run that changed files ends with ONE fresh-context review
    /// by an independent agent (task, full diff and spec files in; read-only
    /// tools plus a test-only bash), on `review_model` or else the lead
    /// model. Its findings go back to the lead as one message. The
    /// same-context self-check is skipped when it runs. Default `false`.
    pub independent: Option<bool>,
    /// Feedback rounds a review may ask for (default 1). Overrides
    /// `review_max_rounds`.
    pub max_rounds: Option<u32>,
}

/// `[verify]` section (Phase-2a D3).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfig {
    /// The shell command to run, e.g. `cargo test --quiet`.
    pub command: String,
}

/// `[hooks]` section of config.toml (Phase-1c I4).
#[derive(Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct HooksConfig {
    /// Run before every tool call; non-zero exit or timeout vetoes the call.
    pub pre_tool: Option<String>,
    /// Run after every tool call; failures never block.
    pub post_tool: Option<String>,
    /// Run once at the start of each run; observe-only, never blocks.
    pub session_start: Option<String>,
    /// Run once per model turn after its tools; observe-only, never blocks.
    pub turn_end: Option<String>,
}

/// `~/.config/modron/config.toml`, or `None` when no home directory is
/// known (the rest of the stack must treat that as "no config file").
pub fn config_path() -> Option<PathBuf> {
    // `MODRON_CONFIG` overrides the default location — how tests and
    // multi-project setups inject configuration. Convention: a DIRECTORY
    // (holding config.toml and the auth `env` file — see
    // `modron_core::auth::env_file`); a value naming a `.toml` file is
    // honored as-is so both styles work.
    if let Ok(path) = std::env::var("MODRON_CONFIG") {
        if !path.is_empty() {
            let path = PathBuf::from(path);
            let file = if path.extension().is_some_and(|e| e == "toml") || path.is_file() {
                path
            } else {
                path.join("config.toml")
            };
            return Some(file);
        }
    }
    dirs::home_dir().map(|home| home.join(".config").join("modron").join("config.toml"))
}

/// Per-run overlay set by the global `--config <path>` flag.
static CLI_OVERLAY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Register the `--config <path>` overlay for this process (first call wins).
pub fn set_cli_overlay(path: PathBuf) {
    let _ = CLI_OVERLAY.set(path);
}

/// `MODRON_CONFIG` when it names a TOML file (not a directory). That form is
/// a per-run overlay merged over the default config, not a replacement.
fn env_overlay_file() -> Option<PathBuf> {
    let raw = std::env::var("MODRON_CONFIG")
        .ok()
        .filter(|v| !v.is_empty())?;
    let path = PathBuf::from(raw);
    (path.extension().is_some_and(|e| e == "toml") || path.is_file()).then_some(path)
}

/// Load config from the default path with process-environment overrides, then
/// the per-run overlays (`MODRON_CONFIG` naming a file, then `--config`).
/// Never fails: see the module docs for the degradation ladder.
pub fn load() -> Config {
    let env_reader = |key: &str| std::env::var(key).ok();
    let mut overlays: Vec<PathBuf> = Vec::new();
    overlays.extend(env_overlay_file());
    overlays.extend(CLI_OVERLAY.get().cloned());
    let base = if env_overlay_file().is_some() {
        dirs::home_dir().map(|h| h.join(".config").join("modron").join("config.toml"))
    } else {
        config_path()
    };
    match base {
        Some(path) => load_layered(&path, &overlays, env_reader),
        None => {
            tracing::warn!("no home directory found; skipping config file, using environment only");
            load_layered(Path::new(""), &overlays, env_reader)
        }
    }
}

/// Pure, testable loader: the file at `path` is the base layer (missing file
/// = empty base; malformed file = warn + default base), then `env` overrides
/// win. The `env` closure makes this side-effect free and testable.
pub fn load_from(path: &Path, env: impl Fn(&str) -> Option<String>) -> Config {
    load_layered(path, &[], env)
}

/// [`load_from`] plus overlay files merged over the base, later overlays
/// winning. Tables merge key by key; any other value (including arrays) in an
/// overlay replaces the base value. An unreadable or malformed overlay warns
/// and is skipped. Env overrides apply last.
pub fn load_layered(
    base: &Path,
    overlays: &[PathBuf],
    env: impl Fn(&str) -> Option<String>,
) -> Config {
    let mut merged = read_config_file(base)
        .and_then(|src| parse_table(&src, base))
        .unwrap_or_default();
    for overlay in overlays {
        match read_config_file(overlay).and_then(|src| parse_table(&src, overlay)) {
            Some(table) => merge_tables(&mut merged, table),
            None => tracing::warn!(path = %overlay.display(), "config overlay not applied"),
        }
    }
    let base = match toml::Value::Table(merged).try_into::<Config>() {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "malformed config; ignoring it and using defaults");
            Config::default()
        }
    };
    apply_env(base, &env)
}

fn parse_table(src: &str, path: &Path) -> Option<toml::value::Table> {
    match toml::from_str::<toml::value::Table>(src) {
        Ok(table) => Some(table),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "malformed config file; ignoring it");
            None
        }
    }
}

/// Deep-merge `over` into `base`; `over` wins on conflicts.
fn merge_tables(base: &mut toml::value::Table, over: toml::value::Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge_tables(b, o),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Read the file. `None` = "no usable file contents" (missing, unreadable,
/// or malformed); a missing file is normal and
/// stays quiet, anything else warns.
fn read_config_file(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(src) => Some(src),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "cannot read config file; ignoring it"
            );
            None
        }
    }
}

/// Parse one TOML document straight into a [`Config`] (tests only; the
/// loader merges tables first).
#[cfg(test)]
fn parse_config(src: &str) -> Option<Config> {
    toml::from_str(src).ok()
}

/// Apply env overrides on top of a base config. String keys override when
/// non-empty; numeric keys must parse as `u64` or they warn and are ignored.
fn apply_env(mut config: Config, env: &impl Fn(&str) -> Option<String>) -> Config {
    if let Some(value) = non_empty(env("MODRON_DEFAULT_PROVIDER")) {
        config.default_provider = Some(value);
    }
    if let Some(value) = non_empty(env("MODRON_DEFAULT_MODEL")) {
        config.default_model = Some(value);
    }
    if let Some(raw) = non_empty(env("MODRON_MAX_INPUT_TOKENS")) {
        if let Some(n) = parse_env_number("MODRON_MAX_INPUT_TOKENS", &raw) {
            config.max_input_tokens = Some(n);
        }
    }
    if let Some(raw) = non_empty(env("MODRON_MAX_TOTAL_TOKENS")) {
        if let Some(n) = parse_env_number("MODRON_MAX_TOTAL_TOKENS", &raw) {
            config.max_total_tokens = Some(n);
        }
    }
    config
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

fn parse_env_number(key: &str, raw: &str) -> Option<u64> {
    match raw.trim().parse::<u64>() {
        Ok(n) => Some(n),
        Err(error) => {
            tracing::warn!(key, value = %raw, %error, "ignoring non-numeric env override");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn write_config(dir: &Path, contents: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, contents).expect("write temp config");
        path
    }

    #[test]
    fn overlay_keys_win_and_tables_merge_key_by_key() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(
            dir.path(),
            "default_model = 'base-model'\n[tools]\nbash_interceptor = true\ncompress_output = true\n",
        );
        let over = dir.path().join("overlay.toml");
        fs::write(
            &over,
            "default_provider = 'mock'\n[tools]\ncompress_output = false\n",
        )
        .unwrap();
        let config = load_layered(&base, &[over], no_env);
        assert_eq!(config.default_model.as_deref(), Some("base-model"));
        assert_eq!(config.default_provider.as_deref(), Some("mock"));
        let tools = config.tools.expect("tools");
        assert_eq!(tools.compress_output, Some(false));
        assert_eq!(tools.bash_interceptor, Some(true));
    }

    #[test]
    fn later_overlay_beats_earlier_and_env_beats_overlay() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let o1 = dir.path().join("o1.toml");
        let o2 = dir.path().join("o2.toml");
        fs::write(&o1, "default_model = 'b'\n").unwrap();
        fs::write(&o2, "default_model = 'c'\ndefault_provider = 'p'\n").unwrap();
        let config = load_layered(&base, &[o1.clone(), o2.clone()], no_env);
        assert_eq!(config.default_model.as_deref(), Some("c"));
        let config = load_layered(&base, &[o1, o2], |k| {
            (k == "MODRON_DEFAULT_MODEL").then(|| "env".to_string())
        });
        assert_eq!(config.default_model.as_deref(), Some("env"));
    }

    #[test]
    fn missing_or_malformed_overlay_is_skipped_and_base_survives() {
        let dir = tempdir().expect("tempdir");
        let base = write_config(dir.path(), "default_model = 'a'\n");
        let bad = dir.path().join("bad.toml");
        fs::write(&bad, "default_model = [oops").unwrap();
        let config = load_layered(&base, &[bad, dir.path().join("nope.toml")], no_env);
        assert_eq!(config.default_model.as_deref(), Some("a"));
    }

    #[test]
    fn overlay_without_a_base_file_still_applies() {
        let dir = tempdir().expect("tempdir");
        let over = dir.path().join("o.toml");
        fs::write(&over, "default_model = 'x'\n").unwrap();
        let config = load_layered(Path::new("/nonexistent/c.toml"), &[over], no_env);
        assert_eq!(config.default_model.as_deref(), Some("x"));
    }

    #[test]
    fn file_only_values_are_used() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_provider = 'openai-compat'\n\
             default_model = 'gpt-5-mini'\n\
             max_input_tokens = 100_000\n\
             max_total_tokens = 1_000_000\n",
        );
        let config = load_from(&path, no_env);
        assert_eq!(config.default_provider.as_deref(), Some("openai-compat"));
        assert_eq!(config.default_model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(config.max_input_tokens, Some(100_000));
        assert_eq!(config.max_total_tokens, Some(1_000_000));
    }

    #[test]
    fn env_overrides_file() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_provider = 'openai-compat'\n\
             default_model = 'gpt-5-mini'\n\
             max_input_tokens = 100_000\n",
        );
        let config = load_from(&path, |key| match key {
            "MODRON_DEFAULT_MODEL" => Some("claude-haiku-4-5".to_string()),
            "MODRON_MAX_INPUT_TOKENS" => Some("999".to_string()),
            _ => None,
        });
        // File value kept where env is silent.
        assert_eq!(config.default_provider.as_deref(), Some("openai-compat"));
        // Env wins where env speaks.
        assert_eq!(config.default_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(config.max_input_tokens, Some(999));
    }

    #[test]
    fn missing_everything_yields_all_none() {
        let config = load_from(Path::new("/nonexistent/modron/config.toml"), no_env);
        assert_eq!(config, Config::default());
        assert!(config.default_provider.is_none());
        assert!(config.default_model.is_none());
        assert!(config.max_input_tokens.is_none());
        assert!(config.max_total_tokens.is_none());
    }

    #[test]
    fn malformed_toml_falls_back_to_default() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(dir.path(), "default_provider = [oops, not toml");
        let config = load_from(&path, no_env);
        assert_eq!(config, Config::default());
    }

    #[test]
    fn unknown_file_fields_are_tolerated() {
        // Forward compatibility: newer config files must not break older CLIs.
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "default_model = 'claude-haiku-4-5'\nfuture_option = 'whatever'\n",
        );
        let config = load_from(&path, no_env);
        assert_eq!(config.default_model.as_deref(), Some("claude-haiku-4-5"));
    }

    #[test]
    fn bad_numeric_env_is_ignored_and_file_value_survives() {
        let dir = tempdir().expect("tempdir");
        let path = write_config(
            dir.path(),
            "max_input_tokens = 5_000\nmax_total_tokens = 10_000\n",
        );
        let config = load_from(&path, |key| match key {
            "MODRON_MAX_INPUT_TOKENS" => Some("abc".to_string()),
            "MODRON_MAX_TOTAL_TOKENS" => Some("12.5".to_string()),
            _ => None,
        });
        assert_eq!(config.max_input_tokens, Some(5_000));
        assert_eq!(config.max_total_tokens, Some(10_000));
    }

    #[test]
    fn bad_numeric_env_with_no_file_stays_none() {
        let config = load_from(
            Path::new("/nonexistent/modron/config.toml"),
            |key| match key {
                "MODRON_MAX_TOTAL_TOKENS" => Some("not-a-number".to_string()),
                _ => None,
            },
        );
        assert_eq!(config.max_total_tokens, None);
    }

    #[test]
    fn empty_env_values_count_as_unset() {
        let config = load_from(
            Path::new("/nonexistent/modron/config.toml"),
            |key| match key {
                "MODRON_DEFAULT_PROVIDER" => Some("   ".to_string()),
                _ => None,
            },
        );
        assert_eq!(config.default_provider, None);
    }

    #[test]
    fn permissions_section_parses_into_rules() {
        use modron_core::permissions::RuleEffect;
        use serde_json::json;
        let src = "[permissions]\nallow = [\"bash(cargo test*)\"]\nask = [\"bash(git push*)\"]\ndeny = [\"read(.env*)\"]\n";
        let config = parse_config(src).expect("valid config");
        let rules = config
            .permissions
            .expect("section present")
            .rule_set()
            .expect("valid rules");
        let eval = |tool: &str, args: serde_json::Value| {
            rules.evaluate(tool, &args).map(|v| (v.effect, v.rule))
        };
        assert_eq!(
            eval("bash", json!({"command": "cargo test --workspace"})),
            Some((RuleEffect::Allow, "allow bash(cargo test*)".to_string()))
        );
        assert_eq!(
            eval("bash", json!({"command": "git push origin"})),
            Some((RuleEffect::Ask, "ask bash(git push*)".to_string()))
        );
        assert_eq!(
            eval("read", json!({"path": ".env.local"})),
            Some((RuleEffect::Deny, "deny read(.env*)".to_string()))
        );
        // A file without the section yields no rules at all.
        assert!(parse_config("default_model = \"m\"\n")
            .expect("valid config")
            .permissions
            .is_none());
    }

    #[test]
    fn mcp_http_server_parses_url_and_headers() {
        let config = parse_config(
            "[mcp.servers.web]\nurl = \"https://example.test/mcp\"\n\
             headers = { Authorization = \"Bearer ${MODRON_MCP_TOKEN}\" }\n",
        )
        .expect("valid TOML");
        let server = &config.mcp.expect("mcp section").servers["web"];
        assert_eq!(server.url.as_deref(), Some("https://example.test/mcp"));
        assert!(server.command.is_empty());
        assert_eq!(
            server.headers.as_ref().unwrap()["Authorization"],
            "Bearer ${MODRON_MCP_TOKEN}"
        );
        assert!(server.validate("web").is_ok());
    }

    #[test]
    fn mcp_server_with_url_and_command_is_a_conflict() {
        let config = parse_config(
            "[mcp.servers.both]\ncommand = \"srv\"\nurl = \"https://example.test/mcp\"\n",
        )
        .expect("valid TOML");
        let server = &config.mcp.unwrap().servers["both"];
        let err = server
            .validate("both")
            .expect_err("url + command must conflict");
        assert!(
            err.contains("both") && err.contains("url") && err.contains("command"),
            "{err}"
        );
    }

    #[test]
    fn mcp_server_needs_command_or_url_and_headers_need_url() {
        let config = parse_config("[mcp.servers.none]\nargs = []\n").expect("valid TOML");
        let err = config.mcp.unwrap().servers["none"]
            .validate("none")
            .unwrap_err();
        assert!(err.contains("`command`") && err.contains("`url`"), "{err}");

        let config =
            parse_config("[mcp.servers.stdio]\ncommand = \"srv\"\nheaders = { A = \"b\" }\n")
                .expect("valid TOML");
        let err = config.mcp.unwrap().servers["stdio"]
            .validate("stdio")
            .unwrap_err();
        assert!(err.contains("requires `url`"), "{err}");
    }

    #[test]
    fn invalid_permission_rule_is_a_startup_error_naming_the_rule() {
        let config = parse_config("[permissions]\ndeny = [\"bash(cargo\"]\n")
            .expect("the file itself is valid TOML");
        let err = config
            .permissions
            .unwrap_or_default()
            .rule_set()
            .expect_err("unbalanced rule must be rejected");
        assert!(err.contains("bash(cargo"), "error names the rule: {err}");
    }

    #[test]
    fn config_path_points_at_modron_config() {
        if let Some(path) = config_path() {
            assert!(
                path.ends_with(".config/modron/config.toml"),
                "path: {path:?}"
            );
        }
        // None (no home dir) is equally acceptable; nothing to assert.
    }

    #[test]
    fn lifecycle_hooks_parse_alongside_tool_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[hooks]\nsession_start = \"echo start\"\nturn_end = \"echo end\"\n",
        )
        .unwrap();
        let hooks = load_from(&path, no_env)
            .hooks
            .expect("hooks section parsed");
        assert_eq!(hooks.session_start.as_deref(), Some("echo start"));
        assert_eq!(hooks.turn_end.as_deref(), Some("echo end"));
        assert!(hooks.pre_tool.is_none() && hooks.post_tool.is_none());
    }

    #[test]
    fn hooks_section_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[hooks]\npre_tool = \"echo check\"\npost_tool = \"echo done\"\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        let hooks = config.hooks.expect("hooks section parsed");
        assert_eq!(hooks.pre_tool.as_deref(), Some("echo check"));
        assert_eq!(hooks.post_tool.as_deref(), Some("echo done"));

        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "default_model = \"m\"\n").unwrap();
        assert!(load_from(&empty, no_env).hooks.is_none());
    }

    #[test]
    fn tools_section_switches_the_bash_interceptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[tools]\nbash_interceptor = false\n").unwrap();
        let tools = load_from(&path, no_env)
            .tools
            .expect("tools section parsed");
        assert_eq!(tools.bash_interceptor, Some(false));
        std::fs::write(&path, "default_model = \"m\"\n").unwrap();
        assert!(load_from(&path, no_env).tools.is_none());
    }

    #[test]
    fn cache_ttl_section_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[cache]\nttl = \"1h\"\n").unwrap();
        let cache = load_from(&path, |_| None).cache.expect("cache section");
        assert_eq!(cache.ttl.as_deref(), Some("1h"));
    }

    #[test]
    fn compaction_and_verify_sections_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[compaction]\nthreshold_frac = 0.7\ntail_messages = 8\nbitmap_compaction = false\n\n[verify]\ncommand = \"cargo test --quiet\"\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        let compaction = config.compaction.expect("compaction section parsed");
        assert_eq!(compaction.threshold_frac, Some(0.7));
        assert_eq!(compaction.tail_messages, Some(8));
        assert_eq!(compaction.bitmap_compaction, Some(false));
        assert_eq!(compaction.enabled, None, "unset fields stay None");
        assert_eq!(
            config.verify.expect("verify parsed").command,
            "cargo test --quiet"
        );
    }

    #[test]
    fn compaction_section_without_bitmap_field_keeps_engine_default() {
        // Old configs (pre-bitmap field) must parse; the engine default
        // (on) applies because the section simply omits the key.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[compaction]\nenabled = true\n").unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(
            config.compaction.unwrap().bitmap_compaction,
            None,
            "unset bitmap_compaction stays None (engine default wins)"
        );
    }

    #[test]
    fn tools_section_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[tools]\ncompress_output = false\n").unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(config.tools.unwrap().compress_output, Some(false));
        std::fs::write(&path, "default_model = \"x\"\n").unwrap();
        assert!(load_from(&path, no_env).tools.is_none());
    }

    #[test]
    fn escalate_on_check_failure_parses_and_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "escalate_on_check_failure = 'claude-sonnet-5-5'\ndefault_model = 'm'\n",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(
            config.escalate_on_check_failure.as_deref(),
            Some("claude-sonnet-5-5")
        );

        // Key omitted: stays None (escalation off — the engine default).
        let empty = dir.path().join("empty.toml");
        std::fs::write(&empty, "default_model = 'm'\n").unwrap();
        assert!(load_from(&empty, no_env)
            .escalate_on_check_failure
            .is_none());
    }

    /// H7a: top-level `effort` loads as the raw word; the flag beats it, an
    /// invalid value is an error naming the five levels, and nothing set is
    /// the provider default.
    #[test]
    fn effort_loads_from_the_file_and_the_flag_overrides_it() {
        use modron_core::Effort;
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "effort = 'high'
",
        )
        .unwrap();
        let config = load_from(&path, no_env);
        assert_eq!(config.effort.as_deref(), Some("high"));

        assert_eq!(
            resolve_effort(None, config.effort.as_deref()),
            Ok(Some(Effort::High))
        );
        assert_eq!(
            resolve_effort(Some("max"), config.effort.as_deref()),
            Ok(Some(Effort::Max)),
            "--effort wins over config"
        );
        assert_eq!(resolve_effort(None, None), Ok(None));
    }

    /// H7b: `reasoning_summary` loads as a bool and defaults to off.
    #[test]
    fn reasoning_summary_loads_from_the_file_and_defaults_off() {
        let default: Config = toml::from_str("").unwrap();
        assert!(!default.reasoning_summary);
        let on: Config = toml::from_str("reasoning_summary = true").unwrap();
        assert!(on.reasoning_summary);
    }

    /// C6c: `[handoff] carrier` loads; unset means the git carrier.
    #[test]
    fn handoff_carrier_loads_from_the_file() {
        let default: Config = toml::from_str("").unwrap();
        assert!(default.handoff.is_none());
        let furrow: Config = toml::from_str("[handoff]\ncarrier = \"furrow\"\n").unwrap();
        assert_eq!(
            furrow.handoff.and_then(|h| h.carrier).as_deref(),
            Some("furrow")
        );
    }

    #[test]
    fn invalid_effort_is_an_error_that_names_the_five_levels() {
        let err = resolve_effort(None, Some("extreme")).unwrap_err();
        assert!(err.contains("effort in config.toml"), "{err}");
        for level in ["low", "medium", "high", "xhigh", "max"] {
            assert!(err.contains(level), "{err} should list {level}");
        }
        let flag_err = resolve_effort(Some(""), None).unwrap_err();
        assert!(flag_err.contains("--effort"), "{flag_err}");
    }
}

#[cfg(test)]
mod roles_config_tests {
    //! H7c: the `[roles]` table loads per role, and blank values are unset.
    use super::*;

    #[test]
    fn roles_table_loads_per_role_and_blank_values_are_unset() {
        let config = parse_config("[roles]\nplan = 'plan-m'\ncritic = '   '\nsummary = 'sum-m'\n")
            .expect("the file parses");
        let roles = model_roles(&config);
        assert_eq!(roles.plan.as_deref(), Some("plan-m"));
        assert_eq!(roles.subagent, None);
        assert_eq!(roles.critic, None, "whitespace counts as unset");
        assert_eq!(roles.summary.as_deref(), Some("sum-m"));
    }

    #[test]
    fn no_roles_table_means_no_roles() {
        let config = parse_config("default_model = 'm'\n").expect("the file parses");
        assert!(model_roles(&config).is_empty());
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    /// Item 4: `[tools] compress_output` is settable from an overlay. The
    /// value is what `main` hands to `modron_tools::compress::configure`
    /// for every run (headless included), so an ablation needs no edit to
    /// the user's own config.toml.
    #[test]
    fn compress_output_can_be_set_by_an_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config.toml");
        std::fs::write(&base, "[tools]\ncompress_output = true\n").unwrap();
        let over = dir.path().join("ablate.toml");
        std::fs::write(&over, "[tools]\ncompress_output = false\n").unwrap();
        let cfg = load_layered(&base, &[over], |_| None);
        assert_eq!(cfg.tools.and_then(|t| t.compress_output), Some(false));
    }
}

#[cfg(test)]
mod review_config_tests {
    use super::*;

    #[test]
    fn review_section_parses_and_defaults_off() {
        let cfg = parse_config("[review]\nindependent = true\nmax_rounds = 2\n").unwrap();
        let review = cfg.review.expect("review");
        assert_eq!(review.independent, Some(true));
        assert_eq!(review.max_rounds, Some(2));
        assert!(parse_config("default_model = 'm'\n")
            .unwrap()
            .review
            .is_none());
    }
}

#[cfg(test)]
mod preflight_config_tests {
    use super::*;

    #[test]
    fn tools_preflight_parses_and_defaults_unset() {
        let cfg = parse_config("[tools]\npreflight = true\n").unwrap();
        assert_eq!(cfg.tools.unwrap().preflight, Some(true));
        assert!(parse_config("[tools]\ncompress_output = false\n")
            .unwrap()
            .tools
            .unwrap()
            .preflight
            .is_none());
    }
}
