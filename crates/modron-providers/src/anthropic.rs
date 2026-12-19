//! Anthropic Messages API provider — LEDGER item P1.
//!
//! Non-streaming `POST {base_url}/v1/messages` with `x-api-key` and
//! `anthropic-version: 2023-06-01` headers. Maps the crate-agnostic
//! [`TurnRequest`]/[`TurnResponse`] types to/from Anthropic content blocks
//! (text, tool_use, tool_result) and usage (incl. `cache_read_input_tokens`).
//!
//! Request building ([`build_body`]) and response parsing ([`parse_response`])
//! are pure functions so tests assert the exact wire shape from recorded-JSON
//! fixtures — no network.

use crate::stream::StreamDelta;
use async_trait::async_trait;
use modron_core::{
    replayable_blocks, Error, ModelProvider, ProviderBlock, Result, Role, StopReason, ToolCall,
    TurnRequest, TurnResponse, Usage,
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

/// Anthropic provider id ([`ModelProvider::id`]).
pub const PROVIDER_ID: &str = "anthropic";
/// Wire api of this provider for provider-block replay (H7b-2).
const REPLAY_API: &str = "messages";

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
use crate::http::{
    build_client, check_status, drain_sse, finish_json, with_401_retry, within_idle, StreamPeek,
    REQUEST_TIMEOUT, STREAM_IDLE_TIMEOUT,
};

/// Anthropic Messages API client.
pub struct AnthropicProvider {
    auth: std::sync::RwLock<Auth>,
    base_url: String,
    http: Client,
    /// Single-flight guard for subscription refreshes: refresh tokens
    /// rotate, so two concurrent 401s must not both POST the same
    /// single-use token (the loser's rotation kills the sign-in).
    refresh_lock: tokio::sync::Mutex<()>,
    /// Where a newer subscription sign-in is read from before each request
    /// (the stored token file for a client built from the environment).
    /// A sign-in made while modron runs then takes effect on the next
    /// turn, with no restart; `None` keeps the tokens it was built with.
    sign_in_source: Option<SignInSource>,
    /// API key to restore when a followed subscription sign-in is removed
    /// (logout). Set when the client started from a key or adopted one.
    fallback_api_key: std::sync::Mutex<Option<String>>,
    /// Claude Code session id for OAuth `metadata.user_id` (stable per client).
    session_id: String,
    /// Account uuid from the stored OAuth grant, when known.
    account_id: std::sync::RwLock<Option<String>>,
}

/// Reads the current stored subscription sign-in: `(access, refresh)`.
pub type SignInSource = std::sync::Arc<dyn Fn() -> Option<(String, Option<String>)> + Send + Sync>;

/// How the provider authenticates.
enum Auth {
    /// Pay-per-token API key (`x-api-key`).
    ApiKey(String),
    /// Claude-subscription OAuth (tokens from `/auth` → Anthropic →
    /// sign in with browser): `Authorization: Bearer` + the oauth beta
    /// header, and the server-validated Claude Code system-prompt
    /// prefix. Access tokens live ~8h; refresh tokens ROTATE on every
    /// refresh (the response's new one must be persisted).
    Subscription {
        access_token: String,
        refresh_token: Option<String>,
    },
    /// Stored subscription tokens were removed (logout) and no API key
    /// remains. Requests fail fast instead of sending a stale bearer.
    SignedOut,
}

/// The Messages API validates that subscription requests carry Claude
/// Code's identity sentence (see [`crate::claude_code::SYSTEM_INSTRUCTION`]).
#[cfg(test)]
const CLAUDE_CODE_SYSTEM_PREFIX: &str = crate::claude_code::SYSTEM_INSTRUCTION;

impl AnthropicProvider {
    /// Create a client against the public API (`https://api.anthropic.com`).
    /// Fails only if the HTTP client cannot be built (TLS backend init).
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let api_key = api_key.into();
        Ok(Self {
            auth: std::sync::RwLock::new(Auth::ApiKey(api_key.clone())),
            base_url: DEFAULT_BASE_URL.to_string(),
            http: build_client()?,
            refresh_lock: tokio::sync::Mutex::new(()),
            sign_in_source: None,
            fallback_api_key: std::sync::Mutex::new(Some(api_key)),
            session_id: crate::claude_code::new_session_id(),
            account_id: std::sync::RwLock::new(None),
        })
    }

    /// Create a client riding a Claude-subscription sign-in (tokens from
    /// `/auth`; see [`Auth::Subscription`]). ToS-gray and experimental:
    /// API keys remain the first-class path.
    pub fn from_subscription(
        access_token: impl Into<String>,
        refresh_token: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            auth: std::sync::RwLock::new(Auth::Subscription {
                access_token: access_token.into(),
                refresh_token,
            }),
            base_url: DEFAULT_BASE_URL.to_string(),
            http: build_client()?,
            refresh_lock: tokio::sync::Mutex::new(()),
            sign_in_source: None,
            fallback_api_key: std::sync::Mutex::new(None),
            session_id: crate::claude_code::new_session_id(),
            account_id: std::sync::RwLock::new(None),
        })
    }

    /// Whether the subscription (OAuth) auth mode is active.
    fn is_subscription(&self) -> bool {
        matches!(
            &*self.auth.read().expect("auth lock"),
            Auth::Subscription { .. }
        )
    }

    fn is_signed_out(&self) -> bool {
        matches!(&*self.auth.read().expect("auth lock"), Auth::SignedOut)
    }

    /// The system-prefix requirement for this auth mode (subscription
    /// only; empty = none). Kept for tests; live requests use separate
    /// billing + identity system blocks via [`build_subscription_body`].
    #[cfg(test)]
    fn system_prefix(&self) -> &'static str {
        if self.is_subscription() {
            CLAUDE_CODE_SYSTEM_PREFIX
        } else {
            ""
        }
    }

    /// Send one `/v1/messages` request with the mode's headers; a 401 in
    /// subscription mode triggers one refresh-and-retry (refresh tokens
    /// rotate — the new pair is persisted before the retry). The cycle is
    /// the shared [`with_401_retry`] helper (the openai-responses provider
    /// shipped the same twin; 2026-11-12 audit DRY fix).
    async fn post_messages(
        &self,
        url: &str,
        body: &Value,
        streaming: bool,
    ) -> Result<reqwest::Response> {
        with_401_retry(
            || self.send_messages(url, body, streaming),
            || self.refresh_if_possible(),
        )
        .await
    }

    async fn send_messages(
        &self,
        url: &str,
        body: &Value,
        streaming: bool,
    ) -> Result<reqwest::Response> {
        self.adopt_stored_sign_in();
        if self.is_signed_out() {
            return Err(Error::Provider {
                provider: PROVIDER_ID.into(),
                message: "not signed in: run `/auth` → Anthropic or set ANTHROPIC_API_KEY".into(),
            });
        }
        if self.is_subscription() {
            let _ = self.refresh_if_needed().await?;
        }
        // Header values are extracted under a scoped guard: the future
        // must be Send, so no guard may live across the await.
        let (bearer, api_key) = {
            let auth = self.auth.read().expect("auth lock");
            match &*auth {
                Auth::ApiKey(key) => (None, Some(key.clone())),
                Auth::Subscription { access_token, .. } => (Some(access_token.clone()), None),
                Auth::SignedOut => unreachable!("checked above"),
            }
        };
        let thinking = body.get("thinking").map(|v| !v.is_null()).unwrap_or(false);
        let mut wire = body.to_string().into_bytes();
        if bearer.is_some() {
            let _ = crate::claude_code::patch_cch(&mut wire);
        }
        let mut request = self
            .http
            .post(url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("Content-Type", "application/json")
            .body(wire);
        if !streaming {
            request = request.timeout(REQUEST_TIMEOUT);
        }
        let request = match (bearer, api_key) {
            (Some(token), _) => {
                let betas = crate::claude_code::agent_betas(thinking).join(",");
                let mut request = request
                    .header("Authorization", format!("Bearer {token}"))
                    .header("anthropic-beta", betas)
                    .header("Accept", "application/json")
                    .header("User-Agent", crate::claude_code::user_agent())
                    .header("x-app", "cli")
                    .header("anthropic-dangerous-direct-browser-access", "true")
                    .header("X-Claude-Code-Session-Id", &self.session_id)
                    .header("x-claude-code-request-class", "main")
                    .header("x-claude-1p-request-class", "main")
                    .header(
                        "x-claude-code-sandy-plover",
                        crate::claude_code::tools_used_header(body),
                    )
                    .header("x-client-request-id", crate::claude_code::new_request_id())
                    // Do not set Accept-Encoding by hand: reqwest then skips
                    // decompression and a br/gzip body becomes
                    // "malformed response: expected value at line 1". Let
                    // the client advertise and decode (gzip/brotli/deflate).
                    .header("Connection", "keep-alive");
                for (key, value) in crate::claude_code::stainless_headers() {
                    request = request.header(key, value);
                }
                request
            }
            (None, Some(key)) => request.header("x-api-key", key),
            (None, None) => unreachable!("auth is always one of the two"),
        };
        request
            .send()
            .await
            .map_err(|err| crate::transport_error(PROVIDER_ID, err))
    }

    /// Proactive Claude Code refresh window (5 minutes before expiry).
    async fn refresh_if_needed(&self) -> Result<bool> {
        use modron_core::auth::oauth;
        let due = oauth::load_tokens()
            .ok()
            .flatten()
            .is_some_and(|tokens| oauth::needs_refresh(&tokens));
        if due {
            self.refresh_if_possible().await
        } else {
            Ok(false)
        }
    }

    /// Refresh an expired subscription access token. True when the tokens
    /// were rotated (persisted) and the caller should retry. The whole
    /// read-token → POST → persist → swap sequence runs under
    /// [`Self::refresh_lock`]: concurrent 401s re-read the (possibly
    /// already-rotated) token inside the lock instead of racing the same
    /// single-use token onto the wire twice.
    async fn refresh_if_possible(&self) -> Result<bool> {
        use modron_core::auth::oauth;
        // The access token the failed request used, read BEFORE waiting on
        // any lock: if it has changed by the time we hold the lock, someone
        // else already refreshed and the single-use refresh token must not
        // be spent again.
        let subscription_tokens = || {
            let auth = self.auth.read().expect("auth lock");
            match &*auth {
                Auth::Subscription {
                    access_token,
                    refresh_token: Some(refresh),
                } => Some((access_token.clone(), refresh.clone())),
                _ => None,
            }
        };
        let Some((stale_access, _)) = subscription_tokens() else {
            return Ok(false);
        };
        let _guard = self.refresh_lock.lock().await;
        let Some((current_access, refresh_token)) = subscription_tokens() else {
            return Ok(false);
        };
        if current_access != stale_access {
            return Ok(true); // another task in this process refreshed
        }
        // Cross-process (E8): hold the file lock, then re-read the token
        // file. Another Modron process may have rotated the tokens while we
        // waited; adopt them instead of replaying a dead refresh token.
        let _file_lock = match oauth::auth_file() {
            Ok(path) => Some(modron_core::auth::RefreshFileLock::acquire(&path).await),
            Err(_) => None,
        };
        match oauth::load_tokens() {
            Ok(None) => {
                // Logout deleted the file: do not refresh with a stale
                // token or rewrite credentials onto disk.
                self.clear_subscription_auth();
                return Err(Error::Provider {
                    provider: PROVIDER_ID.into(),
                    message: "not signed in: stored subscription tokens were removed".into(),
                });
            }
            Ok(Some(disk)) => {
                if let Some(adopted) = adopt_rotated_tokens(&stale_access, &refresh_token, disk) {
                    *self.auth.write().expect("auth lock") = Auth::Subscription {
                        access_token: adopted.access_token,
                        refresh_token: adopted.refresh_token,
                    };
                    return Ok(true);
                }
            }
            Err(_) => {}
        }
        let refreshed = oauth::refresh_tokens(&refresh_token).await.map_err(|e| {
            let message = e.to_string();
            let hint = if oauth::is_definitive_oauth_failure(&message) {
                " — run /auth and sign in again"
            } else {
                ""
            };
            Error::Provider {
                provider: PROVIDER_ID.into(),
                message: format!("subscription token refresh failed: {message}{hint}"),
            }
        })?;
        let stored = oauth::load_tokens().ok().flatten().unwrap_or_else(|| {
            let mut tokens = oauth::TokenSet::new(&stale_access);
            tokens.refresh_token = Some(refresh_token.clone());
            tokens
        });
        let tokens = oauth::merge_refreshed(
            &stored,
            keep_previous_refresh_token(&refresh_token, refreshed),
        );
        // Persist BEFORE swapping in memory: rotation means a crash must
        // never leave only the dead refresh token on disk.
        oauth::save_tokens(&tokens).map_err(|e| Error::Provider {
            provider: PROVIDER_ID.into(),
            message: format!("cannot persist refreshed tokens: {e}"),
        })?;
        if let Some(account) = tokens.account_id.clone() {
            *self.account_id.write().expect("account lock") = Some(account);
        }
        *self.auth.write().expect("auth lock") = Auth::Subscription {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
        };
        Ok(true)
    }

    /// Follow the stored subscription sign-in (`~/.modron/auth`): before
    /// each request a sign-in newer than the one in use replaces it, a
    /// sign-in made after an API-key start switches to the subscription
    /// (the same precedence as the factory), and a logout that removes
    /// the file drops the in-memory tokens without waiting for a 401.
    pub fn following_stored_sign_in(self) -> Self {
        if let Ok(Some(tokens)) = modron_core::auth::oauth::load_tokens() {
            *self.account_id.write().expect("account lock") = tokens.account_id;
        }
        self.with_sign_in_source(std::sync::Arc::new(|| {
            modron_core::auth::oauth::load_tokens()
                .ok()
                .flatten()
                .map(|tokens| (tokens.access_token, tokens.refresh_token))
        }))
    }

    /// [`Self::following_stored_sign_in`] with the sign-in read from
    /// `source` (the test seam).
    pub fn with_sign_in_source(mut self, source: SignInSource) -> Self {
        self.sign_in_source = Some(source);
        self
    }

    /// Drop in-memory subscription tokens after logout: restore a known
    /// API key when one exists, otherwise [`Auth::SignedOut`].
    fn clear_subscription_auth(&self) {
        let fallback = self
            .fallback_api_key
            .lock()
            .expect("fallback lock")
            .clone()
            .or_else(|| {
                std::env::var("ANTHROPIC_API_KEY")
                    .ok()
                    .filter(|key| !key.is_empty())
            });
        let mut auth = self.auth.write().expect("auth lock");
        match fallback {
            Some(key) => {
                tracing::info!("anthropic: stored subscription sign-in was removed; using API key");
                *auth = Auth::ApiKey(key);
            }
            None => {
                tracing::info!("anthropic: stored subscription sign-in was removed");
                *auth = Auth::SignedOut;
            }
        }
    }

    /// Swap in the stored sign-in when it differs from the one in use, or
    /// clear in-memory subscription tokens when the store is empty.
    fn adopt_stored_sign_in(&self) {
        let Some(source) = &self.sign_in_source else {
            return;
        };
        match source() {
            Some((access_token, refresh_token)) => {
                let prior_key = {
                    let mut auth = self.auth.write().expect("auth lock");
                    let same = matches!(
                        &*auth,
                        Auth::Subscription {
                            access_token: current,
                            ..
                        } if current == &access_token
                    );
                    if same {
                        return;
                    }
                    let prior_key = match &*auth {
                        Auth::ApiKey(key) => Some(key.clone()),
                        _ => None,
                    };
                    tracing::info!("anthropic: using the newer stored subscription sign-in");
                    *auth = Auth::Subscription {
                        access_token,
                        refresh_token,
                    };
                    prior_key
                };
                if let Some(key) = prior_key {
                    *self.fallback_api_key.lock().expect("fallback lock") = Some(key);
                }
            }
            None => {
                if matches!(
                    &*self.auth.read().expect("auth lock"),
                    Auth::Subscription { .. }
                ) {
                    self.clear_subscription_auth();
                }
            }
        }
    }

    #[cfg(test)]
    fn current_bearer(&self) -> Option<String> {
        match &*self.auth.read().expect("auth lock") {
            Auth::Subscription { access_token, .. } => Some(access_token.clone()),
            Auth::ApiKey(_) | Auth::SignedOut => None,
        }
    }

    /// Point the client at another deployment (proxy, gateway, Bedrock-style
    /// endpoint). The base URL has no trailing path: the `/v1/messages` suffix
    /// is appended per request.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        crate::http::warn_cleartext_once(PROVIDER_ID, &self.base_url);
        self
    }

    /// Configured base URL (for diagnostics and factory tests).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Streaming variant of [`ModelProvider::turn`] — LEDGER item S1
    /// (inherent method; deliberately NOT on the [`ModelProvider`] trait).
    ///
    /// POSTs the same `/v1/messages` body plus `"stream": true` and decodes
    /// the Anthropic SSE protocol:
    /// `message_start` (input usage), `content_block_start` (tool_use →
    /// accumulate id/name), `content_block_delta` (`text_delta` →
    /// [`StreamDelta::Text`], `input_json_delta` → accumulate
    /// `partial_json`, `thinking_delta` → [`StreamDelta::Reasoning`]),
    /// `content_block_stop`, `message_delta` (`stop_reason` + output
    /// usage), `message_stop`.
    ///
    /// The returned [`TurnResponse`] must equal — field for field — what
    /// [`parse_response`] produces for the equivalent non-streaming body:
    /// same text (text blocks joined with `\n`), tool_calls with fully
    /// accumulated and parsed JSON arguments, usage, stop_reason. Thinking
    /// is streamed via [`StreamDelta::Reasoning`] and excluded from the
    /// response, exactly like the non-streaming path ignores thinking
    /// blocks. `StreamDelta::Done` is sent after the last delta, only on
    /// success.
    ///
    /// `tx` is a best-effort observer: sends to a dropped receiver are
    /// ignored (the authoritative result is the returned [`TurnResponse`]).
    ///
    /// NOT auto-retried: a retried stream would re-emit deltas to `tx`.
    /// Transport failures use the same message-prefix taxonomy as
    /// [`crate::retry::is_retryable`] (`timeout: …`, `connection error: …`,
    /// `request failed: …`) so the policy can be decided above this layer.
    /// A stream that ends without `message_stop` is an incomplete response
    /// (`incomplete stream: …`) — not a transport death — so the retry
    /// layer fails fast instead of replaying for ~45s.
    async fn turn_streaming_inner(
        &self,
        req: &TurnRequest,
        tx: UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        let url = self.messages_url();
        let mut body = self.request_body(req);
        body["stream"] = json!(true);
        tracing::debug!(
            provider = PROVIDER_ID,
            model = %req.model,
            url = %url,
            messages = req.messages.len(),
            body_bytes = body.to_string().len(),
            "sending streaming turn request"
        );

        let response = within_idle(
            PROVIDER_ID,
            STREAM_IDLE_TIMEOUT,
            self.post_messages(&url, &body, true),
        )
        .await?;
        // Streaming failures arrive as a plain (non-SSE) error body; the
        // shared status check maps them to the canonical error text.
        let response = check_status(PROVIDER_ID, response).await?;
        let peek = StreamPeek::from_response(&response);

        let mut acc = StreamAccumulator::default();
        drain_sse(
            PROVIDER_ID,
            peek.wrap(response.bytes_stream()),
            STREAM_IDLE_TIMEOUT,
            |payload| acc.ingest(payload, &tx).map(|()| false),
        )
        .await?;
        let mut parsed = match acc.finish() {
            Ok(parsed) => parsed,
            Err(err) => {
                if matches!(
                    &err,
                    Error::Provider { message, .. }
                        if message.starts_with("incomplete stream:")
                ) {
                    peek.log_incomplete(PROVIDER_ID, "stream ended without message_stop");
                }
                return Err(err);
            }
        };
        if self.is_subscription() {
            strip_response_tool_prefixes(&mut parsed);
        }
        tracing::debug!(
            provider = PROVIDER_ID,
            stop = ?parsed.stop_reason,
            input_tokens = parsed.usage.input_tokens,
            output_tokens = parsed.usage.output_tokens,
            tool_calls = parsed.tool_calls.len(),
            "streaming turn complete"
        );
        // Success: the last delta the consumer sees for this turn.
        let _ = tx.send(StreamDelta::Done);
        Ok(parsed)
    }
}

/// Tokens another process already rotated (E8): the token file holds a
/// different access token AND a different refresh token than the pair that
/// just failed. Returns them so the caller adopts them without a network
/// refresh. `None` when the file still holds our own (stale) pair.
fn adopt_rotated_tokens(
    stale_access: &str,
    our_refresh: &str,
    disk: modron_core::auth::oauth::TokenSet,
) -> Option<modron_core::auth::oauth::TokenSet> {
    let rotated = disk.access_token != stale_access
        && disk
            .refresh_token
            .as_deref()
            .is_some_and(|token| token != our_refresh);
    rotated.then_some(disk)
}

/// A refresh response may omit `refresh_token` when the existing one stays
/// valid. Keep the previous token then, instead of persisting `None` and
/// losing the ability to refresh again (the ChatGPT path does the same).
fn keep_previous_refresh_token(
    previous: &str,
    mut tokens: modron_core::auth::oauth::TokenSet,
) -> modron_core::auth::oauth::TokenSet {
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(previous.to_string());
    }
    tokens
}

/// Incremental state for one streaming turn. Reconstructs exactly what
/// [`parse_response`] would produce for the equivalent complete body:
/// per-content-block accumulators keyed by the protocol's block `index`,
/// text blocks joined with `\n` in block order, tool arguments accumulated
/// as a JSON string and parsed at the end.
#[derive(Default)]
struct StreamAccumulator {
    /// `(block index, accumulated text)` for `text` content blocks.
    text_blocks: Vec<(u64, String)>,
    /// `(block index, id, name, accumulated partial_json)` for `tool_use`
    /// blocks, in first-appearance order.
    tool_blocks: Vec<(u64, String, String, String)>,
    /// `(block index, block JSON)` for `thinking` and `redacted_thinking`
    /// blocks, built up from their deltas (thinking text, signature). The
    /// JSON is replayed unchanged (H7b-2).
    replay_blocks: Vec<(u64, Value)>,
    /// Anthropic's uncached `input_tokens` (message_start only).
    input_tokens: u64,
    /// `cache_read_input_tokens` (message_start only).
    cache_read_input_tokens: u64,
    /// `cache_creation_input_tokens` (message_start only).
    cache_creation_input_tokens: u64,
    output_tokens: u64,
    stop_reason: Option<String>,
    saw_message_start: bool,
    saw_stop: bool,
}

impl StreamAccumulator {
    /// Ingest one SSE `data:` payload (a single decoded Anthropic stream
    /// event). Unknown event types and delta types are ignored
    /// (forward-compatible), matching how [`parse_response`] skips unknown
    /// content blocks.
    fn ingest(&mut self, payload: &str, tx: &UnboundedSender<StreamDelta>) -> Result<()> {
        let event: Value = serde_json::from_str(payload).map_err(|err| Error::Provider {
            provider: PROVIDER_ID.into(),
            message: format!("malformed stream event: {err}"),
        })?;
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.saw_message_start = true;
                if let Some(usage) = event.pointer("/message/usage") {
                    if let Some(n) = usage.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = n;
                    }
                    if let Some(n) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
                        self.cache_read_input_tokens = n;
                    }
                    if let Some(n) = usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                    {
                        self.cache_creation_input_tokens = n;
                    }
                }
            }
            Some("content_block_start") => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => self.text_blocks.push((index, String::new())),
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into();
                        self.tool_blocks.push((index, id, name, String::new()));
                    }
                    Some("thinking") | Some("redacted_thinking") => {
                        self.replay_blocks.push((index, block.clone()));
                    }
                    // Unknown blocks carry nothing that belongs in the
                    // TurnResponse.
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(slot) = self.text_blocks.iter_mut().find(|(i, _)| *i == index) {
                            slot.1.push_str(text);
                        }
                        if !text.is_empty() {
                            let _ = tx.send(StreamDelta::Text(text.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        let fragment = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(slot) = self.tool_blocks.iter_mut().find(|(i, ..)| *i == index)
                        {
                            slot.3.push_str(fragment);
                        }
                    }
                    Some("thinking_delta") => {
                        let thinking = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(slot) = self.replay_blocks.iter_mut().find(|(i, _)| *i == index)
                        {
                            append_string_field(&mut slot.1, "thinking", thinking);
                        }
                        if !thinking.is_empty() {
                            let _ = tx.send(StreamDelta::Reasoning(thinking.to_string()));
                        }
                    }
                    Some("signature_delta") => {
                        let signature = delta
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if let Some(slot) = self.replay_blocks.iter_mut().find(|(i, _)| *i == index)
                        {
                            append_string_field(&mut slot.1, "signature", signature);
                        }
                    }
                    // Other delta types are bookkeeping only.
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                // The block's arguments are COMPLETE: emit the call now so
                // the engine can speculatively execute idempotent read
                // tools while later blocks still stream. finish() re-parses
                // from tool_blocks for the final TurnResponse (unchanged).
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some((_, id, name, partial_json)) =
                    self.tool_blocks.iter().find(|(i, ..)| *i == index).cloned()
                {
                    // Empty arguments are a legal no-arg call; malformed
                    // JSON degrades to null exactly like finish() does.
                    // Mirror finish(): empty partial_json is a no-arg call;
                    // MALFORMED json is skipped here (no speculation on a
                    // call the turn is about to fail on) — finish() errors
                    // the whole turn for it.
                    let raw_args = partial_json.trim();
                    let arguments = if raw_args.is_empty() {
                        serde_json::json!({})
                    } else {
                        match serde_json::from_str::<Value>(raw_args) {
                            Ok(value) => value,
                            Err(_) => return Ok(()),
                        }
                    };
                    let _ = tx.send(StreamDelta::ToolCallReady(modron_core::ToolCall {
                        id,
                        name,
                        arguments,
                    }));
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.into());
                }
                if let Some(n) = event
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = n;
                }
            }
            Some("message_stop") => self.saw_stop = true,
            Some("ping") => {}
            Some("error") => {
                let kind = event
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let message = event
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream error");
                return Err(Error::Provider {
                    provider: PROVIDER_ID.into(),
                    message: format!("request failed: upstream stream error ({kind}): {message}"),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Assemble the final [`TurnResponse`] once the byte stream has ended.
    fn finish(mut self) -> Result<TurnResponse> {
        if !self.saw_stop {
            return Err(Error::Provider {
                provider: PROVIDER_ID.into(),
                message: "incomplete stream: ended before message_stop".into(),
            });
        }
        if !self.saw_message_start {
            // Usage is ground truth (PLAN §3.2); a stream without
            // message_start usage fails rather than reporting zeros.
            return Err(Error::Provider {
                provider: PROVIDER_ID.into(),
                message: "malformed stream: missing message_start usage".into(),
            });
        }

        self.text_blocks.sort_by_key(|(index, _)| *index);
        let mut text = String::new();
        for (_, block_text) in &self.text_blocks {
            // Same join semantics as parse_response: a `\n` separator
            // whenever the accumulated text is non-empty.
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(block_text);
        }

        self.tool_blocks.sort_by_key(|(index, ..)| *index);
        let mut tool_calls = Vec::new();
        for (_, id, name, partial_json) in &self.tool_blocks {
            let arguments = if partial_json.is_empty() {
                json!({})
            } else {
                serde_json::from_str(partial_json).map_err(|err| Error::Provider {
                    provider: PROVIDER_ID.into(),
                    message: format!("malformed tool arguments from model: {err}"),
                })?
            };
            tool_calls.push(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments,
            });
        }

        self.replay_blocks.sort_by_key(|(index, _)| *index);
        let provider_blocks = self
            .replay_blocks
            .into_iter()
            .map(|(index, payload)| replay_block(index, payload))
            .collect();

        Ok(TurnResponse {
            text,
            tool_calls,
            usage: Usage {
                input_tokens: billed_input_tokens(
                    self.input_tokens,
                    self.cache_read_input_tokens,
                    self.cache_creation_input_tokens,
                ),
                output_tokens: self.output_tokens,
                cached_input_tokens: self.cache_read_input_tokens,
            },
            stop_reason: map_stop_reason(self.stop_reason.as_deref()),
            provider_blocks,
        })
    }
}

/// Append a streamed fragment to a string field of a replayed block (the
/// thinking text or the signature). Byte-exact: fragments concatenate as
/// received.
fn append_string_field(payload: &mut Value, key: &str, fragment: &str) {
    if let Some(obj) = payload.as_object_mut() {
        if let Value::String(current) = obj
            .entry(key)
            .or_insert_with(|| Value::String(String::new()))
        {
            current.push_str(fragment);
        }
    }
}

/// Wrap one thinking / redacted_thinking block JSON as a [`ProviderBlock`]
/// for this provider. The payload is kept exactly as the API sent it.
fn replay_block(index: u64, payload: Value) -> ProviderBlock {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    ProviderBlock {
        provider: PROVIDER_ID.into(),
        api: REPLAY_API.into(),
        kind,
        index: u32::try_from(index).unwrap_or(u32::MAX),
        payload,
    }
}

/// The thinking and redacted_thinking blocks of a complete (non-streaming)
/// response body, with their content positions (H7b-2).
fn replay_blocks_from_body(body: &Value) -> Vec<ProviderBlock> {
    body.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, block)| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("thinking") | Some("redacted_thinking")
            )
        })
        .map(|(index, block)| replay_block(index as u64, block.clone()))
        .collect()
}

/// Build the `/v1/messages` request body from a [`TurnRequest`] (no
/// system prefix — see [`build_body_with_prefix`]).
pub fn build_body(req: &TurnRequest) -> Value {
    build_body_with_prefix(req, "")
}

/// [`build_body`] with a system-prompt prefix. Subscription (OAuth)
/// requests MUST carry a system prompt beginning with the Claude Code
/// sentence — the API validates it server-side; an empty prefix keeps
/// `req.system` verbatim (and skips the clone).
///
/// Mapping rules:
/// - `system` becomes a top-level `system` array of one text block carrying
///   `cache_control: {"type": "ephemeral"}` (omitted when empty) — prompt
///   cache breakpoint #1 (PLAN.md §4.11).
/// - `Role::User` → a user message with one text block.
/// - `Role::Assistant` → an assistant message with a text block (when
///   non-empty) plus one `tool_use` block per tool call.
/// - `Role::Tool` → a user message with a `tool_result` block; consecutive
///   same-role messages are merged (the API requires strictly alternating
///   roles).
/// - each [`ToolSpec`](modron_core::ToolSpec) → `{"name", "description",
///   "input_schema"}`; the LAST tool also carries
///   `cache_control: {"type": "ephemeral"}` — prompt cache breakpoint #2,
///   marking the end of the cacheable tools+system prefix.
/// - rolling conversation breakpoints ([`apply_cache_breakpoints`]): the
///   last eligible block of the last message the next turn repeats, and of
///   the previous user turn when the 4-breakpoint budget allows, so each
///   turn (and a pair-mode keep-warm replay) reads the conversation so far
///   from cache. Request-only trailing messages
///   ([`TurnRequest::uncached_tail`]) stay after them.
pub fn build_body_with_prefix(req: &TurnRequest, system_prefix: &str) -> Value {
    let (mut body, repeated_end) = build_body_inner(req);
    apply_cache_breakpoints(&mut body, repeated_end);
    if system_prefix.is_empty() {
        return body;
    }
    // Splice the prefix into the assembled system blocks - no request
    // clone (the subscription path ran this every turn over the whole
    // transcript; 2026-11-12 cycle-2 audit).
    let combined = if req.system.is_empty() {
        system_prefix.to_string()
    } else {
        format!("{system_prefix}\n\n{}", req.system)
    };
    if let Some(system) = body.get_mut("system").and_then(|v| v.as_array_mut()) {
        if let Some(first) = system.first_mut() {
            if let Some(text) = first.get_mut("text") {
                if text.is_string() {
                    *text = serde_json::Value::String(combined);
                    return body;
                }
            }
        }
        system.insert(0, serde_json::json!({"type": "text", "text": combined}));
        return body;
    }
    body["system"] = serde_json::json!([{ "type": "text", "text": combined }]);
    body
}

/// Anthropic accepts at most this many `cache_control` breakpoints per request.
const MAX_CACHE_BREAKPOINTS: usize = 4;

/// Cache lifetime requested on every breakpoint. `5m` is the API default
/// (no `ttl` field is sent); `1h` sends `"ttl": "1h"` in the request body
/// (no beta header) and costs more per cache write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheTtl {
    #[default]
    FiveMinutes,
    OneHour,
}

impl CacheTtl {
    /// Parse the `[cache] ttl` config value (`"5m"` or `"1h"`).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "5m" => Some(Self::FiveMinutes),
            "1h" => Some(Self::OneHour),
            _ => None,
        }
    }
}

static CACHE_TTL_ONE_HOUR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set the process-wide cache TTL (called once at startup from config).
pub fn set_cache_ttl(ttl: CacheTtl) {
    CACHE_TTL_ONE_HOUR.store(
        ttl == CacheTtl::OneHour,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The cache TTL in effect.
pub fn cache_ttl() -> CacheTtl {
    if CACHE_TTL_ONE_HOUR.load(std::sync::atomic::Ordering::Relaxed) {
        CacheTtl::OneHour
    } else {
        CacheTtl::FiveMinutes
    }
}

fn cache_marker(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::FiveMinutes => json!({ "type": "ephemeral" }),
        CacheTtl::OneHour => json!({ "type": "ephemeral", "ttl": "1h" }),
    }
}

/// Can this content block carry `cache_control`? Never thinking /
/// redacted_thinking; text blocks must be non-empty.
fn can_carry_cache_control(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty()),
        Some("tool_use") | Some("tool_result") | Some("image") => true,
        _ => false,
    }
}

/// Index of the last block of `message`, no later than `upto`, that can
/// carry a breakpoint.
fn last_markable_block(message: &Value, upto: usize) -> Option<usize> {
    message
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .take(upto.saturating_add(1))
        .rposition(can_carry_cache_control)
}

/// Finalize prompt-cache breakpoints on an assembled body: rewrite the
/// existing system/tool markers to the configured TTL, then add rolling
/// conversation breakpoints within the 4-breakpoint cap. Body-only, so it
/// is identical for API-key and subscription auth.
///
/// `repeated_end` is the last block the NEXT turn will repeat. Request-only
/// trailing messages (the per-turn plan message, [`TurnRequest::uncached_tail`])
/// come after it and never carry a marker: they change every turn, so a
/// breakpoint on one is written and never read.
///
/// Message breakpoints: (1) the last markable block at or before
/// `repeated_end`, so the next turn reads this whole prefix (falling back
/// past thinking and empty text blocks); (2) the last markable block of the
/// previous user message, which is where the prior request's breakpoint
/// sat - a hit survives even when a long tool turn pushes the newest
/// marker past the 20-block lookback.
fn apply_cache_breakpoints(body: &mut Value, repeated_end: RepeatedEnd) {
    apply_cache_breakpoints_with(body, cache_ttl(), repeated_end);
}

fn apply_cache_breakpoints_with(body: &mut Value, ttl: CacheTtl, repeated_end: RepeatedEnd) {
    let marker = cache_marker(ttl);
    let mut used = 0usize;
    for key in ["system", "tools"] {
        if let Some(items) = body.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                if item.get("cache_control").is_some() {
                    item["cache_control"] = marker.clone();
                    used += 1;
                }
            }
        }
    }
    let budget = MAX_CACHE_BREAKPOINTS.saturating_sub(used).min(2);
    let Some((end_message, end_block)) = repeated_end else {
        return;
    };
    if budget == 0 {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let Some(last) = messages.len().checked_sub(1) else {
        return;
    };
    // (message index, block index) targets, newest first.
    let mut targets: Vec<(usize, usize)> = Vec::new();
    if let Some((mi, bi)) = (0..=end_message.min(last)).rev().find_map(|mi| {
        let upto = if mi == end_message {
            end_block
        } else {
            usize::MAX
        };
        last_markable_block(&messages[mi], upto).map(|bi| (mi, bi))
    }) {
        targets.push((mi, bi));
        if budget > 1 {
            if let Some(second) = (0..mi)
                .rev()
                .filter(|&i| messages[i].get("role").and_then(Value::as_str) == Some("user"))
                .find_map(|i| last_markable_block(&messages[i], usize::MAX).map(|bi| (i, bi)))
            {
                targets.push(second);
            }
        }
    }
    for (mi, bi) in targets {
        messages[mi]["content"][bi]["cache_control"] = marker.clone();
    }
}

/// The wire position `(message, block)` of the last content block the next
/// turn repeats; `None` when every message is request-only.
type RepeatedEnd = Option<(usize, usize)>;

/// The body without conversation breakpoints, and where the repeated part of
/// the conversation ends (see [`apply_cache_breakpoints`]).
fn build_body_inner(req: &TurnRequest) -> (Value, RepeatedEnd) {
    let mut messages: Vec<Value> = Vec::new();
    let mut last_role: Option<&'static str> = None;
    // Stored thinking blocks go back only on a request that itself turns
    // thinking on: a request without the `thinking` field must not carry
    // thinking content (conservative; the blocks stay in the log).
    let thinking_on = req.reasoning_summary && summarized_thinking_supported(&req.model);

    // The last message the next turn repeats: request-only trailing
    // messages (the plan message) stay out of the cached prefix.
    let cached_last = req
        .messages
        .len()
        .checked_sub(req.uncached_tail.min(req.messages.len()) + 1);
    // Wire position (message, block) of `cached_last`'s last block.
    let mut repeated_end: RepeatedEnd = None;

    for (index, message) in req.messages.iter().enumerate() {
        let (role, blocks): (&'static str, Vec<Value>) = match message.role {
            Role::User => {
                // Multimodal (Phase 7): attachments become content blocks
                // BEFORE the text — Anthropic image blocks are base64
                // sources; documents inline as text blocks.
                let mut blocks: Vec<Value> = Vec::new();
                for attachment in &message.attachments {
                    match attachment {
                        modron_core::Attachment::Image { media_type, data } => {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data,
                                }
                            }));
                        }
                        modron_core::Attachment::Document { name, text } => {
                            blocks.push(json!({
                                "type": "text",
                                "text": format!("[Attached document: {name}]\n{text}")
                            }));
                        }
                    }
                }
                blocks.push(json!({
                    "type": "text",
                    "text": non_empty(&message.content, "(empty message)")
                }));
                ("user", blocks)
            }
            Role::Assistant => {
                // Thinking blocks first, in their original order, exactly as
                // the API sent them (H7b-2). Only blocks from this provider
                // and api are replayed.
                let mut blocks: Vec<Value> = if thinking_on {
                    replayable_blocks(message, PROVIDER_ID, REPLAY_API)
                        .into_iter()
                        .map(|block| block.payload.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                if !message.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": message.content }));
                }
                for call in &message.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "(empty assistant message)" }));
                }
                ("assistant", blocks)
            }
            Role::Tool => (
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": non_empty(&message.content, "(empty result)"),
                })],
            ),
        };

        if last_role == Some(role) {
            if let Some(last) = messages.last_mut() {
                if let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut) {
                    existing.extend(blocks);
                }
            }
        } else {
            messages.push(json!({ "role": role, "content": blocks }));
            last_role = Some(role);
        }
        if Some(index) == cached_last {
            let wire = messages.len() - 1;
            let count = messages[wire]["content"].as_array().map_or(0, Vec::len);
            repeated_end = count.checked_sub(1).map(|block| (wire, block));
        }
    }

    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "messages": messages,
    });
    if !req.system.is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": req.system,
            "cache_control": { "type": "ephemeral" },
        }]);
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        // Prompt cache breakpoint #2: only the last tool definition may carry
        // cache_control (Anthropic allows at most 4 breakpoints; marking the
        // last tool caches the entire tools+system prefix).
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({ "type": "ephemeral" });
        }
        body["tools"] = Value::Array(tools);
    }
    // Reasoning summary (H7b): only when the caller opted in AND the model
    // accepts adaptive thinking with `display: "summarized"`. Every other
    // request keeps no `thinking` field at all (older models use a
    // `budget_tokens` form this code never sends).
    if thinking_on {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
    }
    // Reasoning effort (H7a): the GA `output_config.effort` field, merged
    // into `output_config` when another feature already set one. No beta
    // header; absent when the provider default applies.
    if let Some(effort) = req.effort {
        if !body["output_config"].is_object() {
            body["output_config"] = json!({});
        }
        body["output_config"]["effort"] = json!(effort.label());
    }
    (body, repeated_end)
}

/// Model-id prefixes that accept `thinking: {type: "adaptive", display:
/// "summarized"}` (H7b). Matched on the id after an optional provider
/// namespace (`anthropic.` or `anthropic/`); a prefix matches the id itself
/// or the id followed by `-`, so `claude-opus-4-6` does not match
/// `claude-opus-4-60`. Anything absent here (Haiku 4.5, Sonnet 4.5, Opus 4.5
/// and earlier, unknown or non-Claude ids) gets no `thinking` field.
const SUMMARIZED_THINKING_PREFIXES: &[&str] = &[
    "claude-fable-5",
    "claude-mythos-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
    "claude-haiku-5",
];

/// True when `model` is one of the documented ids in
/// [`SUMMARIZED_THINKING_PREFIXES`] (H7b), with or without a provider
/// namespace prefix.
pub fn summarized_thinking_supported(model: &str) -> bool {
    let bare = model
        .strip_prefix("anthropic.")
        .or_else(|| model.strip_prefix("anthropic/"))
        .unwrap_or(model);
    SUMMARIZED_THINKING_PREFIXES.iter().any(|prefix| {
        bare.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    })
}

/// Parse a `/v1/messages` response body into a [`TurnResponse`].
///
/// Unknown content-block types (e.g. `thinking`) are skipped. `usage` is
/// required — provider-reported usage is ground truth for accounting, so a
/// response without it is a protocol error, not a zero.
pub fn parse_response(body: Value) -> Result<TurnResponse> {
    let provider_blocks = replay_blocks_from_body(&body);
    let resp: AnthropicResponse = serde_json::from_value(body).map_err(|err| Error::Provider {
        provider: PROVIDER_ID.into(),
        message: format!("malformed response body: {err}"),
    })?;

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for block in resp.content {
        match block {
            ContentBlock::Text { text: chunk } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&chunk);
            }
            ContentBlock::ToolUse { id, name, input } => {
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: if input.is_null() { json!({}) } else { input },
                });
            }
            ContentBlock::Other => {}
        }
    }

    let cache_read = resp.usage.cache_read_input_tokens.unwrap_or(0);
    let cache_creation = resp.usage.cache_creation_input_tokens.unwrap_or(0);
    let usage = Usage {
        input_tokens: billed_input_tokens(resp.usage.input_tokens, cache_read, cache_creation),
        output_tokens: resp.usage.output_tokens,
        cached_input_tokens: cache_read,
    };
    Ok(TurnResponse {
        text,
        tool_calls,
        usage,
        stop_reason: map_stop_reason(resp.stop_reason.as_deref()),
        provider_blocks,
    })
}

fn map_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        _ => StopReason::Other,
    }
}

fn non_empty<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.is_empty() {
        fallback
    } else {
        s
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    content: Vec<ContentBlock>,
    #[serde(default)]
    stop_reason: Option<String>,
    usage: AnthropicUsage,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    /// Uncached input only; cache reads and writes are reported separately.
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

/// Modron's `Usage.input_tokens` meaning (E3): every prompt token billed for
/// the request. Anthropic reports `input_tokens` EXCLUDING cache reads and
/// writes, so the three counts are summed here (saturating).
fn billed_input_tokens(input: u64, cache_read: u64, cache_creation: u64) -> u64 {
    input
        .saturating_add(cache_read)
        .saturating_add(cache_creation)
}

/// Known content-block shapes; anything else (e.g. `thinking`) is ignored.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    #[serde(other)]
    Other,
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    /// Trait-level streaming override (S1 lift): delegates to the inherent
    /// implementation so `dyn ModelProvider` dispatch streams, not just
    /// concrete-type callers.
    async fn turn_streaming(
        &self,
        req: std::sync::Arc<TurnRequest>,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<TurnResponse> {
        self.turn_streaming_inner(&req, tx).await
    }
    fn id(&self) -> &str {
        PROVIDER_ID
    }

    async fn turn(&self, req: std::sync::Arc<TurnRequest>) -> Result<TurnResponse> {
        let url = self.messages_url();
        let body = self.request_body(&req);
        // Log shapes and sizes only — never the API key or full body.
        tracing::debug!(
            provider = PROVIDER_ID,
            model = %req.model,
            url = %url,
            messages = req.messages.len(),
            body_bytes = body.to_string().len(),
            "sending turn request"
        );

        let response = self.post_messages(&url, &body, false).await?;
        // Text + status-check + parse tail is the shared [`finish_json`]
        // (the 401 retry already ran inside post_messages).
        let value = finish_json(PROVIDER_ID, response).await?;
        let mut parsed = parse_response(value)?;
        if self.is_subscription() {
            strip_response_tool_prefixes(&mut parsed);
        }
        tracing::debug!(
            provider = PROVIDER_ID,
            stop = ?parsed.stop_reason,
            input_tokens = parsed.usage.input_tokens,
            output_tokens = parsed.usage.output_tokens,
            tool_calls = parsed.tool_calls.len(),
            "turn complete"
        );
        Ok(parsed)
    }
}

impl AnthropicProvider {
    /// Build the Messages body for the active auth mode.
    fn request_body(&self, req: &TurnRequest) -> Value {
        if self.is_subscription() {
            let account = self.account_id.read().expect("account lock").clone();
            build_subscription_body(req, &self.session_id, account.as_deref())
        } else {
            build_body(req)
        }
    }

    /// omp/Claude Code always hit `/v1/messages?beta=true` for OAuth.
    fn messages_url(&self) -> String {
        let base = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        if self.is_subscription() {
            format!("{base}?beta=true")
        } else {
            base
        }
    }
}

fn strip_response_tool_prefixes(response: &mut TurnResponse) {
    for call in &mut response.tool_calls {
        call.name = crate::claude_code::strip_tool_prefix(&call.name);
    }
}

/// Subscription (OAuth) Messages body: Claude Code system blocks, tool
/// prefix, and metadata.user_id.
pub fn build_subscription_body(
    req: &TurnRequest,
    session_id: &str,
    account_id: Option<&str>,
) -> Value {
    let mut prefixed = req.clone();
    for tool in &mut prefixed.tools {
        tool.name = crate::claude_code::apply_tool_prefix(&tool.name);
    }
    for message in &mut prefixed.messages {
        for call in &mut message.tool_calls {
            call.name = crate::claude_code::apply_tool_prefix(&call.name);
        }
    }
    let first_user = prefixed
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .map(|m| m.content.as_str())
        .unwrap_or("");
    let (mut body, repeated_end) = build_body_inner(&prefixed);
    let mut system = vec![
        json!({
            "type": "text",
            "text": crate::claude_code::billing_header(first_user),
        }),
        json!({
            "type": "text",
            "text": crate::claude_code::SYSTEM_INSTRUCTION,
            "cache_control": { "type": "ephemeral" },
        }),
    ];
    if !prefixed.system.is_empty() {
        system.push(json!({
            "type": "text",
            "text": prefixed.system,
            "cache_control": { "type": "ephemeral" },
        }));
    }
    body["system"] = Value::Array(system);
    body["metadata"] = json!({
        "user_id": crate::claude_code::metadata_user_id(session_id, account_id),
    });
    apply_cache_breakpoints(&mut body, repeated_end);
    body
}

#[cfg(test)]
mod sign_in_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_newer_stored_sign_in_replaces_the_one_in_use() {
        type Stored = Option<(String, Option<String>)>;
        let stored: Arc<Mutex<Stored>> = Arc::new(Mutex::new(Some((
            "old-access".into(),
            Some("old-refresh".into()),
        ))));
        let read = Arc::clone(&stored);
        let provider =
            AnthropicProvider::from_subscription("old-access", Some("old-refresh".into()))
                .unwrap()
                .with_sign_in_source(Arc::new(move || read.lock().unwrap().clone()));
        provider.adopt_stored_sign_in();
        assert_eq!(provider.current_bearer().as_deref(), Some("old-access"));
        // A sign-in made while it runs takes over on the next request.
        *stored.lock().unwrap() = Some(("new-access".into(), Some("new-refresh".into())));
        provider.adopt_stored_sign_in();
        assert_eq!(provider.current_bearer().as_deref(), Some("new-access"));
        assert!(provider.is_subscription());
    }

    #[test]
    fn a_cleared_store_drops_in_memory_subscription_tokens() {
        type Stored = Option<(String, Option<String>)>;
        let stored: Arc<Mutex<Stored>> = Arc::new(Mutex::new(Some((
            "old-access".into(),
            Some("old-refresh".into()),
        ))));
        let read = Arc::clone(&stored);
        let provider =
            AnthropicProvider::from_subscription("old-access", Some("old-refresh".into()))
                .unwrap()
                .with_sign_in_source(Arc::new(move || read.lock().unwrap().clone()));
        *stored.lock().unwrap() = None;
        provider.adopt_stored_sign_in();
        assert!(provider.is_signed_out());
        assert_eq!(provider.current_bearer(), None);
    }

    #[test]
    fn a_cleared_store_restores_the_api_key_fallback() {
        type Stored = Option<(String, Option<String>)>;
        let stored: Arc<Mutex<Stored>> = Arc::new(Mutex::new(None));
        let read = Arc::clone(&stored);
        let provider = AnthropicProvider::new("sk-ant-key")
            .unwrap()
            .with_sign_in_source(Arc::new(move || read.lock().unwrap().clone()));
        *stored.lock().unwrap() = Some(("signed-in".into(), None));
        provider.adopt_stored_sign_in();
        assert!(provider.is_subscription());
        *stored.lock().unwrap() = None;
        provider.adopt_stored_sign_in();
        assert!(!provider.is_subscription());
        assert!(!provider.is_signed_out());
        assert_eq!(
            match &*provider.auth.read().expect("auth lock") {
                Auth::ApiKey(key) => key.as_str(),
                _ => "",
            },
            "sk-ant-key"
        );
    }

    #[test]
    fn a_sign_in_after_an_api_key_start_switches_to_the_subscription() {
        let provider = AnthropicProvider::new("sk-ant-key")
            .unwrap()
            .with_sign_in_source(Arc::new(|| Some(("signed-in".into(), None))));
        assert!(!provider.is_subscription());
        provider.adopt_stored_sign_in();
        assert!(provider.is_subscription());
        assert_eq!(provider.system_prefix(), CLAUDE_CODE_SYSTEM_PREFIX);
    }

    #[test]
    fn a_client_without_a_source_keeps_its_key() {
        let provider = AnthropicProvider::new("sk-ant-key").unwrap();
        provider.adopt_stored_sign_in();
        assert!(!provider.is_subscription());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn rotated_tokens_on_disk_are_adopted_and_own_tokens_are_not() {
        use modron_core::auth::oauth::TokenSet;
        let disk = |access: &str, refresh: Option<&str>| {
            let mut tokens = TokenSet::new(access);
            tokens.refresh_token = refresh.map(String::from);
            tokens
        };
        // Another process rotated both tokens: adopt, no network refresh.
        let adopted = adopt_rotated_tokens("old-access", "rt1", disk("new-access", Some("rt2")));
        assert_eq!(adopted.unwrap().access_token, "new-access");
        // The file still holds our own stale pair: refresh normally.
        assert!(
            adopt_rotated_tokens("old-access", "rt1", disk("old-access", Some("rt1"))).is_none()
        );
        // Same refresh token on disk means nobody rotated yet.
        assert!(adopt_rotated_tokens("old-access", "rt1", disk("other", Some("rt1"))).is_none());
        // No refresh token on disk: nothing to adopt.
        assert!(adopt_rotated_tokens("old-access", "rt1", disk("other", None)).is_none());
    }

    use super::*;
    use modron_core::{Message, ToolOutcome, ToolSpec};
    use serde_json::json;

    #[test]
    fn subscription_mode_carries_claude_code_system_blocks() {
        // Subscription (OAuth) requests: billing header + identity + caller
        // system, Claude Code tool prefix, and metadata.user_id.
        let provider = AnthropicProvider::from_subscription("at-token", Some("rt".into())).unwrap();
        assert!(provider.is_subscription());
        let body = provider.request_body(&sample_request());
        let system = body["system"].as_array().unwrap();
        assert!(
            system[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header:"),
            "{system:?}"
        );
        assert_eq!(
            system[1]["text"].as_str().unwrap(),
            "You are Claude Code, Anthropic's official CLI for Claude."
        );
        assert_eq!(system[2]["text"].as_str().unwrap(), "You are Modron.");
        assert_eq!(body["tools"][0]["name"], "_glob");
        assert!(body["metadata"]["user_id"]
            .as_str()
            .unwrap()
            .contains("session_id"));
        assert!(
            provider.messages_url().ends_with("/v1/messages?beta=true"),
            "{}",
            provider.messages_url()
        );

        // API-key mode: no fingerprint, verbatim system and tool names.
        let key_provider = AnthropicProvider::new("sk").unwrap();
        assert!(!key_provider.is_subscription());
        assert_eq!(key_provider.system_prefix(), "");
        let body = key_provider.request_body(&sample_request());
        assert_eq!(
            body["system"][0]["text"].as_str().unwrap(),
            "You are Modron."
        );
        assert_eq!(body["tools"][0]["name"], "glob");
        assert!(body.get("metadata").is_none());
        assert!(
            !key_provider.messages_url().contains("beta=true"),
            "{}",
            key_provider.messages_url()
        );
    }

    /// Count `cache_control` markers in the system blocks and tools.
    fn count_markers(items: Option<&Value>) -> usize {
        items
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|b| b.get("cache_control").is_some())
                    .count()
            })
            .unwrap_or(0)
    }

    /// cache_control markers in system + tools only (conversation
    /// breakpoints are counted separately).
    fn prefix_markers(body: &Value) -> usize {
        count_markers(body.get("system")) + count_markers(body.get("tools"))
    }

    /// cache_control markers anywhere in the messages: (message, block).
    fn message_markers(body: &Value) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (mi, m) in body["messages"].as_array().unwrap().iter().enumerate() {
            for (bi, b) in m["content"].as_array().unwrap().iter().enumerate() {
                if b.get("cache_control").is_some() {
                    out.push((mi, bi));
                }
            }
        }
        out
    }

    /// The end of a body whose every message the next turn repeats.
    fn whole(body: &Value) -> RepeatedEnd {
        let messages = body["messages"].as_array()?;
        let last = messages.len().checked_sub(1)?;
        let blocks = messages[last]["content"].as_array()?.len();
        Some((last, blocks.checked_sub(1)?))
    }

    fn sample_request() -> TurnRequest {
        TurnRequest {
            model: "claude-sonnet-4-5".into(),
            system: "You are Modron.".into(),
            messages: vec![
                Message::user("list the rust files"),
                {
                    let mut message = Message::assistant("Checking.");
                    message.tool_calls = vec![ToolCall {
                        id: "toolu_1".into(),
                        name: "glob".into(),
                        arguments: json!({"pattern": "*.rs"}),
                    }];
                    message
                },
                Message::tool_result("toolu_1", &ToolOutcome::ok("main.rs\nlib.rs")),
            ],
            tools: vec![ToolSpec {
                name: "glob".into(),
                description: "Find files by pattern.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"pattern": {"type": "string"}},
                    "required": ["pattern"]
                }),
            }],
            max_tokens: 8192,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        }
    }

    #[test]
    fn attachments_encode_as_image_blocks() {
        let req = TurnRequest {
            model: "claude-sonnet-4-5".into(),
            system: String::new(),
            messages: vec![modron_core::Message::user_with_attachments(
                "what is this?",
                vec![modron_core::Attachment::Image {
                    media_type: "image/png".into(),
                    data: "aGVsbG8=".into(),
                }],
            )],
            tools: Vec::new(),
            max_tokens: 128,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        };
        let body = build_body(&req);
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "aGVsbG8=");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "what is this?");
    }

    #[test]
    fn documents_inline_as_text_blocks() {
        let req = TurnRequest {
            model: "claude-sonnet-4-5".into(),
            system: String::new(),
            messages: vec![modron_core::Message::user_with_attachments(
                "summarize",
                vec![modron_core::Attachment::Document {
                    name: "notes.md".into(),
                    text: "hello notes".into(),
                }],
            )],
            tools: Vec::new(),
            max_tokens: 128,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        };
        let body = build_body(&req);
        let content = &body["messages"][0]["content"];
        assert!(content[0]["text"]
            .as_str()
            .unwrap()
            .contains("[Attached document: notes.md]"));
        assert!(content[0]["text"].as_str().unwrap().contains("hello notes"));
    }

    #[test]
    fn effort_is_absent_from_the_body_when_unset() {
        let body = build_body(&sample_request());
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["max_tokens", "messages", "model", "system", "tools"]);
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn effort_maps_to_output_config_for_every_level() {
        use modron_core::Effort;
        for (effort, label) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Xhigh, "xhigh"),
            (Effort::Max, "max"),
        ] {
            let mut req = sample_request();
            req.effort = Some(effort);
            let body = build_body(&req);
            assert_eq!(body["output_config"], json!({ "effort": label }));
            assert!(body.get("thinking").is_none(), "no thinking field added");
            assert_eq!(body["max_tokens"], 8192, "rest of the body unchanged");
        }
    }

    /// H7b: flag false = byte-identical body (no `thinking` key at all),
    /// for a model that would otherwise be supported.
    #[test]
    fn reasoning_summary_false_leaves_the_body_unchanged() {
        let mut req = sample_request();
        req.model = "claude-opus-5-5".into();
        req.reasoning_summary = false;
        let off = build_body(&req);
        assert!(off.get("thinking").is_none());
        let baseline = {
            let mut plain = sample_request();
            plain.model = "claude-opus-5-5".into();
            build_body(&plain)
        };
        assert_eq!(off, baseline);
    }

    /// H7b: flag true on a supported id = exact adaptive+summarized field.
    #[test]
    fn reasoning_summary_true_adds_adaptive_summarized_thinking() {
        let mut req = sample_request();
        req.model = "claude-opus-5-5".into();
        req.reasoning_summary = true;
        let body = build_body(&req);
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert!(body["thinking"].get("budget_tokens").is_none());
        assert!(body.get("output_config").is_none(), "effort unset here");
    }

    /// H7b: the thinking field coexists with `output_config.effort`.
    #[test]
    fn reasoning_summary_coexists_with_output_config_effort() {
        let mut req = sample_request();
        req.model = "claude-sonnet-5-5".into();
        req.reasoning_summary = true;
        req.effort = Some(modron_core::Effort::High);
        let body = build_body(&req);
        assert_eq!(
            body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort": "high"}));
    }

    /// H7b: the supported table, including namespaced ids, and the
    /// negative cases that must send nothing.
    #[test]
    fn summarized_thinking_table_matches_the_documented_ids() {
        for id in [
            "claude-fable-5",
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
            "anthropic.claude-opus-5-5",
            "anthropic/claude-sonnet-4-6",
        ] {
            assert!(
                summarized_thinking_supported(id),
                "{id} should be supported"
            );
        }
        for id in [
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-opus-4-5",
            "claude-opus-4-60",
            "claude-opus-4-6x",
            "some-unknown-model",
            "gpt-5",
            "",
        ] {
            assert!(
                !summarized_thinking_supported(id),
                "{id} should not be supported"
            );
        }
    }

    /// H7b: unsupported ids get no `thinking` field even when opted in.
    #[test]
    fn reasoning_summary_adds_nothing_for_unsupported_models() {
        for model in [
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "some-unknown-model",
            "gpt-5",
        ] {
            let mut req = sample_request();
            req.model = model.into();
            req.reasoning_summary = true;
            let body = build_body(&req);
            assert!(body.get("thinking").is_none(), "{model} sends no thinking");
        }
    }

    #[test]
    fn request_body_shape() {
        let body = build_body(&sample_request());
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 8192);
        // System is a one-block array with the cache breakpoint (K1), not a
        // bare string.
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["type"], "text");
        assert_eq!(system[0]["text"], "You are Modron.");
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages.len(),
            3,
            "roles must alternate user/assistant/user"
        );
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"][0]["type"], "text");
        assert_eq!(messages[0]["content"][0]["text"], "list the rust files");

        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "text");
        assert_eq!(messages[1]["content"][0]["text"], "Checking.");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[1]["content"][1]["id"], "toolu_1");
        assert_eq!(messages[1]["content"][1]["name"], "glob");
        assert_eq!(messages[1]["content"][1]["input"]["pattern"], "*.rs");

        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(messages[2]["content"][0]["content"], "main.rs\nlib.rs");

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "glob");
        assert_eq!(tools[0]["description"], "Find files by pattern.");
        assert_eq!(tools[0]["input_schema"]["required"][0], "pattern");
        // With one tool it is the last (and only) tool → carries the second
        // cache breakpoint.
        assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn prefix_cache_control_is_on_system_and_last_tool_only() {
        let mut req = sample_request();
        req.tools.push(ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object"}),
        });
        req.tools.push(ToolSpec {
            name: "grep".into(),
            description: "Search files.".into(),
            parameters: json!({"type": "object"}),
        });
        let body = build_body(&req);

        // Prefix breakpoints: system block + last tool only.
        assert_eq!(
            prefix_markers(&body),
            2,
            "system + last tool carry the prefix breakpoints: {body}"
        );
        assert!(body["system"][0].get("cache_control").is_some());

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert!(
            tools[0].get("cache_control").is_none(),
            "only the LAST tool is marked"
        );
        assert!(
            tools[1].get("cache_control").is_none(),
            "only the LAST tool is marked"
        );
        assert_eq!(tools[2]["name"], "grep");
        assert_eq!(tools[2]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn empty_system_keeps_tools_breakpoint_and_omits_system() {
        let mut req = sample_request();
        req.system = String::new();
        req.tools.push(ToolSpec {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object"}),
        });
        let body = build_body(&req);

        assert!(body.get("system").is_none(), "empty system stays omitted");
        let tools = body["tools"].as_array().unwrap();
        assert!(tools[0].get("cache_control").is_none());
        assert_eq!(tools[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(prefix_markers(&body), 1);
    }

    #[test]
    fn system_without_tools_has_single_breakpoint() {
        let req = TurnRequest {
            model: "claude-sonnet-4-5".into(),
            system: "You are Modron.".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: 16,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        };
        let body = build_body(&req);
        assert!(body.get("tools").is_none());
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["type"], "text");
        assert_eq!(system[0]["text"], "You are Modron.");
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(prefix_markers(&body), 1);
    }

    #[test]
    fn consecutive_tool_results_merge_into_one_user_message() {
        let mut req = sample_request();
        req.messages
            .push(Message::tool_result("toolu_2", &ToolOutcome::err("boom")));
        let body = build_body(&req);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn empty_system_and_tools_are_omitted() {
        let req = TurnRequest {
            model: "claude-sonnet-4-5".into(),
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: 16,
            effort: None,
            reasoning_summary: false,
            uncached_tail: 0,
        };
        let body = build_body(&req);
        assert!(body.get("system").is_none());
        assert!(body.get("tools").is_none());
        assert_eq!(
            prefix_markers(&body),
            0,
            "no prefix breakpoints without a system block or tools"
        );
    }

    fn assistant_with(text: &str, calls: &[(&str, &str)]) -> Message {
        let mut m = Message::assistant(text);
        m.tool_calls = calls
            .iter()
            .map(|(id, name)| ToolCall {
                id: (*id).into(),
                name: (*name).into(),
                arguments: json!({}),
            })
            .collect();
        m
    }

    #[test]
    fn text_only_history_marks_last_and_previous_user_message() {
        let mut req = sample_request();
        req.messages = vec![
            Message::user("one"),
            Message::assistant("a"),
            Message::user("two"),
            Message::assistant("b"),
            Message::user("three"),
        ];
        let body = build_body(&req);
        // system + tool + 2 messages = 4 total.
        assert_eq!(message_markers(&body), vec![(2, 0), (4, 0)]);
        assert_eq!(body.to_string().matches("cache_control").count(), 4);
    }

    #[test]
    fn a_request_only_tail_never_carries_a_breakpoint_but_the_rolling_pair_stays_before_it() {
        let mut req = sample_request();
        req.messages = vec![
            Message::user("task"),
            assistant_with("", &[("t1", "glob")]),
            Message::tool_result("t1", &ToolOutcome::ok("x")),
            assistant_with("", &[("t2", "glob")]),
            Message::tool_result("t2", &ToolOutcome::ok("y")),
            Message::user("Current plan:\n[todo] step"),
        ];
        req.uncached_tail = 1;
        let body = build_body(&req);
        // The plan shares the last user message with t2's result (blocks 0
        // and 1): the marker is on the result, not the plan; the second
        // rolling marker is the previous user message (t1's result).
        assert_eq!(message_markers(&body), vec![(2, 0), (4, 0)]);
        assert_eq!(body["messages"][4]["content"][1]["type"], "text");
        assert!(body["messages"][4]["content"][1]
            .get("cache_control")
            .is_none());
        assert_eq!(body.to_string().matches("cache_control").count(), 4);
        let sub = build_subscription_body(&req, "sess", None);
        assert_eq!(message_markers(&sub), vec![(4, 0)]);
    }

    #[test]
    fn a_tail_that_is_the_whole_request_has_no_message_breakpoint() {
        let mut req = sample_request();
        req.messages = vec![Message::user("only the plan")];
        req.uncached_tail = 1;
        assert!(message_markers(&build_body(&req)).is_empty());
    }

    #[test]
    fn the_breakpoint_falls_back_past_a_thinking_block_before_the_tail() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "q"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "answer"},
                    {"type": "thinking", "thinking": "hm", "signature": "s"},
                ]},
                {"role": "user", "content": [{"type": "text", "text": "plan"}]},
            ],
        });
        // The next turn repeats up to the assistant message's last block.
        apply_cache_breakpoints_with(&mut body, CacheTtl::FiveMinutes, Some((1, 1)));
        assert_eq!(message_markers(&body), vec![(0, 0), (1, 0)]);
    }

    #[test]
    fn single_message_gets_one_conversation_breakpoint() {
        let mut req = sample_request();
        req.messages = vec![Message::user("only")];
        let body = build_body(&req);
        assert_eq!(message_markers(&body), vec![(0, 0)]);
    }

    #[test]
    fn tool_use_and_tool_result_blocks_carry_breakpoints() {
        let mut req = sample_request();
        req.messages = vec![
            Message::user("go"),
            assistant_with("", &[("t1", "glob"), ("t2", "glob")]),
            Message::tool_result("t1", &ToolOutcome::ok("x")),
            Message::tool_result("t2", &ToolOutcome::ok("y")),
        ];
        let body = build_body(&req);
        // Tool results merge into one user message (index 2) with 2 blocks;
        // the marker lands on its LAST block; the previous user message is 0.
        assert_eq!(message_markers(&body), vec![(0, 0), (2, 1)]);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["content"][1]["type"], "tool_result");

        // Trailing assistant tool_use: marker goes on the tool_use block.
        req.messages.truncate(2);
        let body = build_body(&req);
        assert_eq!(message_markers(&body), vec![(0, 0), (1, 1)]);
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
    }

    #[test]
    fn trailing_thinking_block_never_carries_cache_control() {
        let mut req = sample_request();
        req.model = "claude-sonnet-5-5".into();
        req.reasoning_summary = true;
        let mut m = Message::assistant("answer");
        m.provider_blocks = vec![ProviderBlock {
            provider: PROVIDER_ID.into(),
            api: REPLAY_API.into(),
            kind: "thinking".into(),
            index: 0,
            payload: json!({"type": "thinking", "thinking": "hm", "signature": "sig"}),
        }];
        req.messages = vec![Message::user("q"), m];
        let mut body = build_body(&req);
        // Force a thinking block to be last in the final message.
        body["messages"][1]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "redacted_thinking", "data": "x"}));
        for msg in body["messages"].as_array_mut().unwrap() {
            for b in msg["content"].as_array_mut().unwrap() {
                b.as_object_mut().unwrap().remove("cache_control");
            }
        }
        let end = whole(&body);
        apply_cache_breakpoints_with(&mut body, CacheTtl::FiveMinutes, end);
        for msg in body["messages"].as_array().unwrap() {
            for b in msg["content"].as_array().unwrap() {
                let t = b["type"].as_str().unwrap();
                if t == "thinking" || t == "redacted_thinking" {
                    assert!(b.get("cache_control").is_none(), "{t} must stay bare");
                }
            }
        }
        let marked = message_markers(&body);
        assert!(
            marked.contains(&(1, 1)),
            "falls back to the text block: {marked:?}"
        );
    }

    #[test]
    fn image_blocks_can_carry_breakpoints_and_empty_text_cannot() {
        let img = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}});
        assert!(can_carry_cache_control(&img));
        assert!(!can_carry_cache_control(
            &json!({"type": "text", "text": ""})
        ));
        assert!(!can_carry_cache_control(
            &json!({"type": "thinking", "thinking": "x"})
        ));
        // A user message ending in an image-only content array marks the image.
        let mut body = json!({
            "messages": [{"role": "user", "content": [img, {"type": "text", "text": ""}]}]
        });
        let end = whole(&body);
        apply_cache_breakpoints_with(&mut body, CacheTtl::FiveMinutes, end);
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_some());
        assert!(body["messages"][0]["content"][1]
            .get("cache_control")
            .is_none());
    }

    #[test]
    fn total_breakpoints_never_exceed_four() {
        // Subscription shape: 2 system markers + tools marker leaves one slot.
        let mut req = sample_request();
        req.messages = vec![
            Message::user("one"),
            Message::assistant("a"),
            Message::user("two"),
        ];
        let body = build_subscription_body(&req, "sess", None);
        let total = body.to_string().matches("cache_control").count();
        assert!(total <= MAX_CACHE_BREAKPOINTS, "{total} breakpoints");
        assert_eq!(prefix_markers(&body), 3);
        assert_eq!(message_markers(&body), vec![(2, 0)]);

        // API-key shape with everything present: exactly 4.
        let body = build_body(&req);
        assert_eq!(body.to_string().matches("cache_control").count(), 4);

        // Fully saturated prefix: no message markers at all.
        let mut saturated = json!({
            "system": [
                {"type":"text","text":"a","cache_control":{"type":"ephemeral"}},
                {"type":"text","text":"b","cache_control":{"type":"ephemeral"}},
            ],
            "tools": [
                {"name":"x","cache_control":{"type":"ephemeral"}},
                {"name":"y","cache_control":{"type":"ephemeral"}},
            ],
            "messages": [{"role":"user","content":[{"type":"text","text":"hi"}]}],
        });
        let end = whole(&saturated);
        apply_cache_breakpoints_with(&mut saturated, CacheTtl::FiveMinutes, end);
        assert_eq!(saturated.to_string().matches("cache_control").count(), 4);
    }

    /// Remove every cache_control so bodies can be compared byte-for-byte
    /// the way the API's prefix hash sees them.
    fn strip_markers(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("cache_control");
                map.values_mut().for_each(strip_markers);
            }
            Value::Array(items) => items.iter_mut().for_each(strip_markers),
            _ => {}
        }
    }

    #[test]
    fn earlier_turns_are_byte_stable_as_the_conversation_grows() {
        let mut req = sample_request();
        let mut turns: Vec<Value> = Vec::new();
        for i in 0..4 {
            let mut body = build_body(&req);
            strip_markers(&mut body);
            turns.push(body);
            let id = format!("n{i}");
            req.messages.push(assistant_with("step", &[(&id, "glob")]));
            req.messages
                .push(Message::tool_result(&id, &ToolOutcome::ok("out")));
        }
        for pair in turns.windows(2) {
            assert_eq!(pair[0]["system"], pair[1]["system"]);
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            let (a, b) = (
                pair[0]["messages"].as_array().unwrap(),
                pair[1]["messages"].as_array().unwrap(),
            );
            // Every message of the earlier turn is a prefix of the later one
            // (the last may have grown through role-merging).
            for (x, y) in a.iter().zip(b.iter()).take(a.len() - 1) {
                assert_eq!(x, y);
            }
        }
    }

    #[test]
    fn one_hour_ttl_is_applied_to_every_breakpoint_in_the_body() {
        let mut body = build_body(&sample_request());
        let end = whole(&body);
        apply_cache_breakpoints_with(&mut body, CacheTtl::OneHour, end);
        let s = body.to_string();
        assert_eq!(
            s.matches("cache_control").count(),
            s.matches(r#""ttl":"1h""#).count()
        );
        assert!(s.contains(r#""ttl":"1h""#));
        assert_eq!(CacheTtl::parse("1h"), Some(CacheTtl::OneHour));
        assert_eq!(CacheTtl::parse("5m"), Some(CacheTtl::FiveMinutes));
        assert_eq!(CacheTtl::parse("2h"), None);
    }

    #[test]
    fn parses_recorded_fixture_with_tool_use() {
        let fixture = r#"{
            "id": "msg_01ABC",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [
                {"type": "text", "text": "Let me check the repo."},
                {"type": "tool_use", "id": "toolu_01XYZ", "name": "glob", "input": {"pattern": "*.rs"}}
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {"input_tokens": 2095, "output_tokens": 121, "cache_read_input_tokens": 1024, "cache_creation_input_tokens": 512}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();

        assert_eq!(parsed.text, "Let me check the repo.");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].id, "toolu_01XYZ");
        assert_eq!(parsed.tool_calls[0].name, "glob");
        assert_eq!(parsed.tool_calls[0].arguments["pattern"], "*.rs");
        assert_eq!(parsed.stop_reason, StopReason::ToolUse);
        // input = uncached + cache reads + cache writes (E3).
        assert_eq!(parsed.usage.input_tokens, 2095 + 1024 + 512);
        assert_eq!(parsed.usage.output_tokens, 121);
        assert_eq!(parsed.usage.cached_input_tokens, 1024);
        assert!(parsed.usage.cached_input_tokens <= parsed.usage.input_tokens);
    }

    #[test]
    fn skips_unknown_content_blocks_and_maps_stop_reasons() {
        let fixture = r#"{
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "text", "text": "Done."}
            ],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.text, "Done.");
        assert!(parsed.tool_calls.is_empty());
        assert_eq!(parsed.stop_reason, StopReason::EndTurn);
        assert_eq!(parsed.usage.cached_input_tokens, 0);
    }

    #[test]
    fn max_tokens_stop_reason_maps() {
        let fixture = r#"{
            "content": [{"type": "text", "text": "truncat"}],
            "stop_reason": "max_tokens",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.stop_reason, StopReason::MaxTokens);
    }

    #[test]
    fn tool_use_with_null_input_becomes_empty_object() {
        let fixture = r#"{
            "content": [{"type": "tool_use", "id": "t1", "name": "bash", "input": null}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        }"#;
        let parsed = parse_response(serde_json::from_str::<Value>(fixture).unwrap()).unwrap();
        assert_eq!(parsed.tool_calls[0].arguments, json!({}));
    }

    #[test]
    fn missing_usage_is_a_protocol_error() {
        // Usage is ground truth for accounting — a response without it fails.
        let parsed = parse_response(json!({"content": [], "stop_reason": "end_turn"}));
        assert!(
            matches!(parsed, Err(Error::Provider { .. })),
            "got: {parsed:?}"
        );
    }

    #[test]
    fn base_url_defaults_and_overrides() {
        let provider = AnthropicProvider::new("sk-test").unwrap();
        assert_eq!(provider.base_url(), "https://api.anthropic.com");
        let overridden = provider.with_base_url("http://localhost:8082/");
        assert_eq!(overridden.base_url(), "http://localhost:8082/");
    }

    /// Serve one canned JSON response; returns the token endpoint URL.
    fn one_shot_token_endpoint(body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = sock.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}/oauth/token")
    }

    #[tokio::test]
    async fn refresh_response_without_refresh_token_keeps_the_previous_one() {
        use modron_core::auth::oauth;
        let url = one_shot_token_endpoint(r#"{"access_token":"at-new","expires_in":28800}"#);
        let tokens = oauth::refresh_tokens_at(&url, "rt-old").await.unwrap();
        assert_eq!(tokens.refresh_token, None, "wire response omits it");
        let kept = keep_previous_refresh_token("rt-old", tokens);
        assert_eq!(kept.access_token, "at-new");
        assert_eq!(kept.refresh_token.as_deref(), Some("rt-old"));
    }

    #[tokio::test]
    async fn rotated_refresh_token_replaces_the_previous_one() {
        use modron_core::auth::oauth;
        let url = one_shot_token_endpoint(
            r#"{"access_token":"at-new","refresh_token":"rt-rotated","expires_in":28800}"#,
        );
        let tokens = oauth::refresh_tokens_at(&url, "rt-old").await.unwrap();
        let kept = keep_previous_refresh_token("rt-old", tokens);
        assert_eq!(kept.refresh_token.as_deref(), Some("rt-rotated"));
    }
}
