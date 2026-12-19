//! `RemoteClient` — the mobile remote-control client: one WebSocket to
//! the modron server, one background task folding every inbound [`Frame`]
//! into a [`SessionViewModel`] behind a std mutex, and a polling API for
//! UI shells (`state()` / `take_new_entries()` / `take_pending_approval()`
//! plus one method per client command). No callbacks: a shell ticks the
//! snapshot on its render loop.
//!
//! ```ignore
//! let client = RemoteClient::connect(&url, None)?; // fire-and-forget
//! // render loop polls:
//! let snap = client.state();                     // cheap clone, serde-ready
//! for entry in client.take_new_entries() { ... } // incremental rows
//! client.submit(Some(session_id), "fix the bug")?;
//! ```
//!
//! `connect` never blocks the caller: it flips the state to `Connecting`
//! and completes the handshake + run loop on a background task (tokio on
//! native, `spawn_local` on wasm — a browser main thread cannot block).
//! Errors land in `state().last_error`. Reconnect is explicit
//! (`reconnect`), resuming from the last seen per-session `seq` so the
//! server replays exactly the missed events.

use crate::error::ClientError;
use crate::transport;
use crate::view::{
    fold_snapshot, fold_turn_done, fold_turn_unfinished, FoldState, OAuthProgressView,
    PendingApprovalView, PendingPlanView, SessionViewModel, TaskStatusRecord, ViewModelSnapshot,
};
use modron_protocol::{
    ApprovalModeWire, ConfigPatch, ContextGaugeWire, Decision, ErrorKind, Frame, Payload,
    PlanDecision, WireDelta, WireToolActivity, DEFAULT_PORT, PROTOCOL_VERSION,
};
use modron_types::{Attachment, Effort, Phase, SandboxPolicy, SessionEvent, ToolActivity};
use modron_view::TranscriptEntry;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

/// The `client` string sent in the hello frame.
pub const CLIENT_NAME: &str = "modron-mobile";

/// Loopback URL for the default remote port (TLS terminates in front of
/// the server; the client speaks wss:// in production).
pub fn default_url() -> String {
    format!("ws://127.0.0.1:{DEFAULT_PORT}")
}

/// Deadline for the whole connect: TCP/TLS open plus the hello/welcome
/// handshake (native), or the browser open plus welcome (web).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Protocol keepalive: a `ping` every `ping_every` while connected. A
/// connection with no inbound frame for `idle_timeout` counts as dropped
/// (checked on the ping cadence, so the drop lands within one `ping_every`
/// after that window).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepaliveConfig {
    pub ping_every: Duration,
    pub idle_timeout: Duration,
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(90),
        }
    }
}

/// Per-client connect settings. Defaults: loopback-only plain `ws://`,
/// the 15 second connect deadline, and the 30s/90s keepalive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Allow plain `ws://` to a non-loopback host (trusted LAN only). The
    /// shell's explicit opt-in toggle; `wss://` never needs it.
    pub allow_insecure: bool,
    /// Deadline for connect plus handshake.
    pub connect_timeout: Duration,
    pub keepalive: KeepaliveConfig,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            allow_insecure: false,
            connect_timeout: HANDSHAKE_TIMEOUT,
            keepalive: KeepaliveConfig::default(),
        }
    }
}

/// The one notice a connection shows when it receives a frame this client
/// cannot decode (shared copy: the same words in every client).
pub const UNDECODABLE_NOTE: &str = modron_view::UNDECODABLE_FRAME_NOTICE;

/// Inbound events after the handshake; the transport-specific shapes
/// (tungstenite messages / browser events) normalize to these.
#[allow(dead_code)] // `Open` is wasm-only (browser onopen)
pub(crate) enum In {
    /// Browser sockets only: `onopen` fired (the handshake uses it).
    Open,
    /// A text frame (the wire speaks JSON).
    Text(String),
    /// The socket closed (cleanly or not).
    Closed,
}

/// Reject URLs a browser `WebSocket` constructor would throw on
/// (a JS exception inside wasm aborts the whole module — validate first).
///
/// Plain `ws://` is only accepted for loopback hosts (`localhost`,
/// `127.0.0.0/8`, `::1`) unless `allow_insecure` is set: a non-loopback
/// device must be reached over `wss://`, or the device token travels in clear.
fn validate_ws_url(url: &str, allow_insecure: bool) -> Result<(), ClientError> {
    let (secure, after_scheme) = match url.strip_prefix("wss://") {
        Some(rest) => (true, rest),
        None => (
            false,
            url.strip_prefix("ws://").ok_or_else(|| {
                ClientError::Connect("url must start with ws:// or wss://".into())
            })?,
        ),
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    // Userinfo ends at the last '@'; anything before it is not the host.
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = url_host(host_port);
    if host.is_empty() {
        return Err(ClientError::Connect("url has no host".into()));
    }
    if !secure && !allow_insecure && !is_loopback_host(host) {
        return Err(ClientError::Connect(
            "ws:// is only allowed to loopback hosts; use wss:// for this device".into(),
        ));
    }
    Ok(())
}

/// The host part of a `host[:port]` or `[v6][:port]` authority.
fn url_host(host_port: &str) -> &str {
    if let Some(bracketed) = host_port.strip_prefix('[') {
        return bracketed.split(']').next().unwrap_or("");
    }
    host_port.split(':').next().unwrap_or("")
}

/// True for `localhost` and any IPv4 `127.0.0.0/8` or IPv6 `::1` address.
fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// The token query parameter a ws(s) target may carry
/// (`ws://host:7699/?token=...`), and the environment fallback
/// [`device_token_from_env`] reads (the names the terminal client uses,
/// crates/modron-tui/src/remote.rs).
const TOKEN_PARAM: &str = "token";
/// The environment variable [`device_token_from_env`] reads.
pub const DEVICE_TOKEN_ENV: &str = "MODRON_DEVICE_TOKEN";

/// Split a `token` query parameter off a ws(s) target. Returns the target
/// without that parameter (safe to show or log) and the token, if one was
/// given and is not empty. Other targets (unix sockets) pass through
/// untouched. The token is never part of the URL the client dials.
pub fn split_url_token(url: &str) -> (String, Option<String>) {
    let is_ws = url.starts_with("ws://") || url.starts_with("wss://");
    let Some((base, query)) = url.split_once('?').filter(|_| is_ws) else {
        return (url.to_string(), None);
    };
    let mut token = None;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| match pair.split_once('=') {
            Some((TOKEN_PARAM, value)) => {
                if !value.is_empty() {
                    token = Some(value.to_string());
                }
                false
            }
            _ => true,
        })
        .collect();
    let stripped = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    (stripped, token)
}

/// The device token from `MODRON_DEVICE_TOKEN`, when set and non-empty.
/// Not read implicitly: a shell passes the result to `connect` as the
/// explicit token. Precedence in `connect`: the explicit argument, then the
/// URL's `?token=`.
pub fn device_token_from_env() -> Option<String> {
    std::env::var(DEVICE_TOKEN_ENV)
        .ok()
        .filter(|token| !token.is_empty())
}

/// True for the unix-socket targets: `unix` (the default socket),
/// `unix:<path>` and `unix:///abs/path`.
fn is_unix_target(url: &str) -> bool {
    url == "unix" || url.starts_with("unix:")
}

/// The default local socket: `~/.modron/serve.sock` (the terminal client's
/// default; `.` stands in when no home is known, as there).
#[cfg(not(target_arch = "wasm32"))]
pub fn default_socket_path() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".modron").join("serve.sock")
}

/// The socket a unix target names. `Ok(None)` for a ws(s) target. An empty
/// path is refused.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn unix_socket_path(url: &str) -> Result<Option<std::path::PathBuf>, ClientError> {
    if !is_unix_target(url) {
        return Ok(None);
    }
    let path = if url == "unix" {
        default_socket_path()
    } else {
        let explicit = url
            .strip_prefix("unix://")
            .or_else(|| url.strip_prefix("unix:"))
            .unwrap_or("");
        std::path::PathBuf::from(explicit)
    };
    if path.as_os_str().is_empty() {
        return Err(ClientError::Connect("unix socket path is empty".into()));
    }
    Ok(Some(path))
}

/// Accept a target before any dial: a ws(s) URL under the loopback/LAN rule
/// ([`validate_ws_url`]), or a unix socket (native only).
fn validate_target(url: &str, allow_insecure: bool) -> Result<(), ClientError> {
    if is_unix_target(url) {
        return validate_unix_target(url);
    }
    validate_ws_url(url, allow_insecure)
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_unix_target(url: &str) -> Result<(), ClientError> {
    unix_socket_path(url).map(|_| ())
}

#[cfg(target_arch = "wasm32")]
fn validate_unix_target(_url: &str) -> Result<(), ClientError> {
    Err(ClientError::Connect(
        "unix sockets are not available in the browser; use ws:// or wss://".into(),
    ))
}

/// Runtime-agnostic deadline wrapper. Native: futures-timer polls a
/// deadline against `Instant`. Wasm: `Instant` is unimplemented on
/// wasm32-unknown-unknown (panics), so the delay is a browser `setTimeout`
/// resolving a oneshot; the waiter races it with `select`.
pub(crate) async fn with_timeout<F: Future>(dur: Duration, fut: F) -> Option<F::Output> {
    use futures_util::future::{select, Either};
    let mut fut = Box::pin(fut);
    let mut delay = Box::pin(delay(dur));
    match select(&mut fut, &mut delay).await {
        Either::Left((out, _)) => Some(out),
        Either::Right(_) => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn delay(dur: Duration) {
    futures_timer::Delay::new(dur).await;
}

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

#[cfg(target_arch = "wasm32")]
pub(crate) async fn delay(dur: Duration) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let cb = wasm_bindgen::closure::Closure::once(move || {
        let _ = tx.send(());
    });
    let window = web_sys::window().expect("browser window");
    window
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            cb.as_ref().unchecked_ref(),
            dur.as_millis() as i32,
        )
        .expect("setTimeout");
    // `Closure::once` releases itself when the timer fires; a never-fired
    // timer (page unload) leaks the box, which is fine at that point.
    std::mem::forget(cb);
    let _ = rx.await;
}
pub(crate) fn handshake_timeout() -> Duration {
    HANDSHAKE_TIMEOUT
}

/// The uncorrelated hello frame (id 0 is reserved for it).
/// The uncorrelated hello frame (id 0 is reserved for it) - shared
/// construction via modron_protocol::client.
pub(crate) fn hello_frame(token: Option<&str>) -> Frame {
    modron_protocol::client::hello_frame(CLIENT_NAME, token.map(Into::into))
}

// ---------------------------------------------------------------------------
// Background task driver
//
// Native: the client owns its runtime (the shell's thread has no tokio
// context). Wasm: `spawn_local` runs the task on the JS microtask queue,
// woken by socket callbacks and channel sends.
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
static RT: std::sync::LazyLock<tokio::runtime::Runtime> = std::sync::LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime for the remote client")
});

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn spawn_task(fut: impl Future<Output = ()> + Send + 'static) {
    RT.spawn(fut);
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn_task(fut: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(fut);
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// Everything the run loop and the UI-facing methods share.
struct Shared {
    /// View model + fold bookkeeping.
    state: Mutex<CoreState>,
    /// The current connection's command side; `None` when down. Lock
    /// order: `live` before `state` (every path that takes both follows
    /// it), so the generation checks and the installs are serialized.
    live: Mutex<Option<Live>>,
    /// Flips to true once the connection dies (`wait_closed`).
    closed_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    /// Connection generation: a stale loop's shutdown must not clobber a
    /// newer connection's state (reconnect while an old loop is still
    /// draining).
    gen: AtomicU64,
    /// Request-id counter (0 is reserved for the uncorrelated hello).
    next_id: AtomicU64,
    /// Connect deadline and keepalive, fixed for this client's lifetime.
    options: ConnectOptions,
}

#[derive(Default)]
struct CoreState {
    vm: SessionViewModel,
    fold: FoldState,
    /// True when `vm.session_id` came from a frame rather than from an
    /// explicit command (see [`accept_session`]).
    adopted: bool,
    /// Where the next [`RemoteClient::refresh_task_statuses`] call starts in
    /// the task list (round robin, so every task is asked in turn).
    task_status_cursor: usize,
    /// Approvals the client answered and removed from the queue, by the id
    /// of the `Approve` frame that carried the answer. A server refusal of
    /// that frame (an `Error` echoing the id) puts the request back, so the
    /// strip returns instead of the run hanging on an unanswered request.
    answered: Vec<(u64, crate::view::PendingApprovalView)>,
}

/// How many answered approvals the client remembers for a refusal.
const ANSWERED_KEEP: usize = 16;

/// Most `task_status` requests one [`RemoteClient::refresh_task_statuses`]
/// call sends. A longer task list is covered over several calls.
pub const TASK_STATUS_REFRESH_BATCH: usize = 10;

/// The next round-robin batch of task ids: at most
/// [`TASK_STATUS_REFRESH_BATCH`] ids starting at `cursor` (wrapping), and
/// the cursor the following call starts from. Empty list, empty batch.
fn next_task_status_batch(ids: &[Uuid], cursor: usize) -> (Vec<Uuid>, usize) {
    if ids.is_empty() {
        return (Vec::new(), 0);
    }
    let start = cursor % ids.len();
    let count = ids.len().min(TASK_STATUS_REFRESH_BATCH);
    let batch = (0..count).map(|i| ids[(start + i) % ids.len()]).collect();
    (batch, (start + count) % ids.len())
}

/// The session a frame belongs to: its envelope's `session`, or for a
/// `Snapshot` its own `session_id`.
fn frame_session(frame: &Frame) -> Option<Uuid> {
    frame.session.or(match &frame.payload {
        Payload::Snapshot { session_id, .. } => Some(*session_id),
        _ => None,
    })
}

/// Decides whether a frame that names a session may fold.
///
/// With no session attached (a share link: the page has no `session` to
/// attach to), the first session a frame names is adopted as the attached
/// session, so later session-scoped commands target it. After an adoption,
/// frames for a different session are ignored (debug log): the first
/// session wins. An explicit command (attach, new session, fork, task)
/// clears the adoption, so its answer is taken as the new session.
fn accept_session(vm: &mut SessionViewModel, adopted: &mut bool, id: Uuid) -> bool {
    match vm.session_id {
        None => {
            vm.session_id = Some(id);
            *adopted = true;
            true
        }
        Some(current) if current == id => true,
        Some(current) if *adopted => {
            tracing::debug!(attached = %current, frame = %id, "ignoring frame for another session");
            false
        }
        Some(_) => true,
    }
}

/// One installed connection: the outgoing frame channel the UI-facing
/// methods write to, and the signal that makes its run loop send a close
/// frame and exit. Holding `tx` here (not in `establish`) is what lets the
/// run loop see the channel close.
struct Live {
    tx: mpsc::UnboundedSender<Frame>,
    close: oneshot::Sender<()>,
}

/// Retire the installed connection, if any: ask its run loop to close the
/// socket and drop the outgoing channel. Caller holds the `live` lock.
fn retire(slot: &mut Option<Live>) {
    if let Some(old) = slot.take() {
        let _ = old.close.send(());
    }
}

impl Shared {
    fn new(options: ConnectOptions) -> Self {
        let (closed_tx, closed_rx) = watch::channel(false);
        Self {
            state: Mutex::new(CoreState::default()),
            live: Mutex::new(None),
            closed_tx,
            closed_rx,
            gen: AtomicU64::new(0),
            next_id: AtomicU64::new(0),
            options,
        }
    }

    fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 1
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// A handle to the remote connection + folded view state. Cloneable; all
/// clones share one connection and one view.
#[derive(Clone)]
pub struct RemoteClient {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for RemoteClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.shared.state.lock().unwrap();
        f.debug_struct("RemoteClient")
            .field("connection", &st.vm.connection)
            .field("session_id", &st.vm.session_id)
            .field("last_seq", &st.vm.last_seq)
            .finish()
    }
}

impl RemoteClient {
    /// Validate the URL, mark `Connecting`, and start the handshake +
    /// run loop on a background task. Errors land in `state().last_error`
    /// (and `connection` goes `Disconnected`); only a malformed URL
    /// fails synchronously.
    pub fn connect(url: &str, token: Option<&str>) -> Result<Self, ClientError> {
        Self::connect_with_options(url, token, ConnectOptions::default())
    }

    /// [`Self::connect`] with explicit options: the LAN `ws://` opt-in
    /// (`allow_insecure`), the connect deadline, and the keepalive timing.
    ///
    /// `url` may be `ws://`, `wss://`, or a unix socket (`unix`,
    /// `unix:<path>`, `unix:///path`, native only; `allow_insecure` does not
    /// apply to it). A `?token=` on a ws(s) URL is taken out before the dial
    /// and used when `token` is `None`; the token never reaches the wire
    /// URL or an error message. [`device_token_from_env`] supplies the
    /// environment fallback explicitly.
    pub fn connect_with_options(
        url: &str,
        token: Option<&str>,
        options: ConnectOptions,
    ) -> Result<Self, ClientError> {
        let (url, url_token) = split_url_token(url);
        validate_target(&url, options.allow_insecure)?;
        let client = Self {
            shared: Arc::new(Shared::new(options)),
        };
        let token = token.map(str::to_string).or(url_token);
        client.spin_up(&url, token.as_deref(), None);
        Ok(client)
    }

    /// Reconnect and re-`attach` from the last seen seq: the server
    /// replays every event the client missed while offline. The attach
    /// goes out right after the welcome (inside the same background
    /// task), so the caller just watches the state.
    pub fn reconnect(
        &self,
        url: &str,
        session_id: Uuid,
        token: Option<&str>,
    ) -> Result<(), ClientError> {
        self.reconnect_with_options(url, session_id, token, false)
    }

    /// [`Self::reconnect`] with the LAN `ws://` opt-in (`allow_insecure`),
    /// passed through to the URL check exactly as at connect time.
    pub fn reconnect_with_options(
        &self,
        url: &str,
        session_id: Uuid,
        token: Option<&str>,
        allow_insecure: bool,
    ) -> Result<(), ClientError> {
        let (url, url_token) = split_url_token(url);
        validate_target(&url, allow_insecure)?;
        let last_seq = {
            let st = self.shared.state.lock().unwrap();
            st.vm.last_seq
        };
        let token = token.map(str::to_string).or(url_token);
        self.spin_up(&url, token.as_deref(), Some((session_id, last_seq)));
        Ok(())
    }

    /// Mark connecting, clear stale state, and spawn the establish task.
    /// Bumps the generation so a still-draining old loop cannot clobber
    /// state. `resume` is the reconnect's post-handshake attach.
    fn spin_up(&self, url: &str, token: Option<&str>, resume: Option<(Uuid, u64)>) {
        // Tear down any previous live connection first, and supersede any
        // handshake still in flight: its late welcome is then ignored.
        let gen = {
            let mut slot = self.shared.live.lock().unwrap();
            let gen = self.shared.gen.fetch_add(1, Ordering::SeqCst) + 1;
            retire(&mut slot);
            gen
        };
        {
            let mut st = self.shared.state.lock().unwrap();
            st.vm.connection = crate::view::ConnectionState::Connecting;
            st.vm.last_error = None;
            st.vm.sessions.clear();
            // The next welcome carries this server's list; until then no
            // project command is known (unknown `/word`s stay local).
            st.vm.project_commands.clear();
            st.vm.pending_approvals.clear();
        }
        let _ = self.shared.closed_tx.send(false);
        let shared = self.shared.clone();
        let url = url.to_string();
        let token = token.map(str::to_string);
        spawn_task(establish(shared, gen, url, token, resume));
    }

    // -- polling API ------------------------------------------------------

    /// Cheap clone of the view state plus every pre-rendered string a
    /// shell displays verbatim.
    pub fn state(&self) -> ViewModelSnapshot {
        let st = self.shared.state.lock().unwrap();
        ViewModelSnapshot::from_vm(&st.vm)
    }

    /// Drain transcript rows committed since the last call (polling UIs
    /// append these instead of re-rendering `state().history`).
    pub fn take_new_entries(&self) -> Vec<TranscriptEntry> {
        let mut st = self.shared.state.lock().unwrap();
        std::mem::take(&mut st.vm.new_entries)
    }

    /// Take the front pending approval out of the queue (the wire truth
    /// stays authoritative: the server's `ApprovalResolved` echo removes
    /// the rest). The next queued request becomes the front. Non-destructive
    /// reads use `state().pending_approval`.
    pub fn take_pending_approval(&self) -> Option<PendingApprovalView> {
        let mut st = self.shared.state.lock().unwrap();
        st.vm.pending_approvals.pop_front()
    }

    /// Frames this client could not decode, since the client was created
    /// (each one also counts toward the single per-connection notice).
    pub fn undecodable_frames(&self) -> u64 {
        self.shared.state.lock().unwrap().vm.undecodable_frames
    }

    /// Last seen server seq for the attached session (reconnect resumes
    /// from here).
    pub fn last_seq(&self) -> u64 {
        self.shared.state.lock().unwrap().vm.last_seq
    }

    pub fn is_connected(&self) -> bool {
        self.shared.state.lock().unwrap().vm.connection == crate::view::ConnectionState::Connected
    }

    /// Opt in to streamed reasoning (AGENTS.md invariant 5: reasoning
    /// streams only when the user opted in; the TUI's `/reasoning` and
    /// the desktop's reasoning chip default off). While off, reasoning
    /// deltas are dropped in the fold and never reach the snapshot.
    /// Turning it off clears the live buffer, like the TUI's toggle.
    pub fn set_show_reasoning(&self, enable: bool) {
        let mut st = self.shared.state.lock().unwrap();
        st.vm.show_reasoning = enable;
        if !enable {
            st.vm.streaming_reasoning.clear();
        }
    }

    /// Resolves when the connection dies (server close, network loss).
    /// Errors (sender dropped with the last client clone) count as closed.
    pub async fn wait_closed(&self) {
        let mut rx = self.shared.closed_rx.clone();
        let _ = rx.wait_for(|closed| *closed).await;
    }

    // -- commands ---------------------------------------------------------

    /// Subscribe to a session's events; the `Snapshot` folds into the
    /// view in the background (poll `state()` / `take_new_entries()`).
    /// `last_seq = 0` asks for the full replay.
    pub fn attach(&self, session_id: Uuid, last_seq: u64) -> Result<(), ClientError> {
        self.explicit_session();
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Attach {
                session_id,
                last_seq,
            },
        ))
    }

    /// Stop receiving the session's events (the session keeps running).
    pub fn detach(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(self.next_request_id(), Payload::Detach {}))
    }

    /// Submit a task; `None` starts a new session (the server echoes the
    /// assigned id on subsequent frames).
    pub fn submit(
        &self,
        session_id: Option<Uuid>,
        task: impl Into<String>,
    ) -> Result<(), ClientError> {
        self.submit_with(session_id, task, Vec::new())
    }

    /// [`Self::submit`] carrying attachments (images from
    /// [`crate::attach::attachment_from_bytes`]). The server runs the task
    /// with them as multimodal input.
    pub fn submit_with(
        &self,
        session_id: Option<Uuid>,
        task: impl Into<String>,
        attachments: Vec<Attachment>,
    ) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Submit {
                session_id,
                task: task.into(),
                attachments,
            },
        ))
    }

    /// Abort the session's active run (TUI Esc parity).
    pub fn interrupt(&self, session_id: Uuid) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Interrupt { session_id },
        ))
    }

    /// Answer a pending approval: the shared decisions (`allow once` /
    /// `allow all` / `allow <tool> for session` / `deny`); allow-all is
    /// sticky for the rest of the run, allow-tool for the session,
    /// both resolved server-side.
    pub fn approve(
        &self,
        request_id: impl Into<String>,
        decision: Decision,
    ) -> Result<(), ClientError> {
        let request_id = request_id.into();
        let frame_id = self.next_request_id();
        self.send_frame(Frame::request(
            frame_id,
            Payload::Approve {
                request_id: request_id.clone(),
                decision,
            },
        ))?;
        // Answered: the view moves on to the next queued request now. The
        // server's ApprovalResolved echo is then a no-op for this id. The
        // request is kept aside so a refusal of this frame can restore it.
        let mut st = self.shared.state.lock().unwrap();
        let taken = st
            .vm
            .pending_approvals
            .iter()
            .find(|p| p.request_id == request_id)
            .cloned();
        crate::view::resolve_approval(&mut st.vm, &request_id);
        if let Some(view) = taken {
            st.answered.push((frame_id, view));
            let excess = st.answered.len().saturating_sub(ANSWERED_KEEP);
            st.answered.drain(..excess);
        }
        Ok(())
    }

    /// "Type to deny and steer": deny the front pending approval and send
    /// `text` to the model as a steer. The model sees the denial in its tool
    /// result and the steer text at the next safe boundary. With no pending
    /// approval this is a plain [`send_message`](Self::send_message).
    pub fn deny_and_steer(&self, text: impl Into<String>) -> Result<(), ClientError> {
        let front = {
            let st = self.shared.state.lock().unwrap();
            st.vm
                .pending_approvals
                .front()
                .map(|p| p.request_id.clone())
        };
        if let Some(request_id) = front {
            self.approve(request_id, Decision::Deny)?;
        }
        self.send_message(text)
    }

    /// The attached session, the target of every session-scoped command
    /// (steer, queue, plan, compact). Set by an explicit attach, by the
    /// first session a frame names when none was attached (a share link),
    /// or by a task or snapshot answer. `None` before any of those.
    pub fn attached_session(&self) -> Option<Uuid> {
        self.shared.state.lock().unwrap().vm.session_id
    }

    /// [`Self::attached_session`] as a request error when there is none.
    fn require_session(&self) -> Result<Uuid, ClientError> {
        self.attached_session()
            .ok_or_else(|| ClientError::Request("no session attached".into()))
    }

    /// Shows a call the client could not make (it was never sent) in
    /// `state().last_error`, where the server's own refusals land too.
    pub fn note_local_error(&self, text: impl Into<String>) {
        self.shared.state.lock().unwrap().vm.last_error = Some(text.into());
    }

    /// Clears a notice set with [`Self::note_local_error`] once it no
    /// longer applies (for example "attached ..." after the message it
    /// refers to has been sent). Server errors arriving later set it again.
    pub fn clear_local_error(&self) {
        self.shared.state.lock().unwrap().vm.last_error = None;
    }

    /// Marks the session id as explicitly chosen: a later frame naming
    /// another session is not ignored as a mismatch.
    fn explicit_session(&self) {
        self.shared.state.lock().unwrap().adopted = false;
    }

    /// Composer submit (PROTOCOL_V2 section 2): while the attached session
    /// runs, the text is a steer (injected at the next safe boundary);
    /// otherwise it is a submit (a new run, or a new session when none is
    /// attached).
    pub fn send_message(&self, text: impl Into<String>) -> Result<(), ClientError> {
        self.send_message_with(text, Vec::new())
    }

    /// [`Self::send_message`] with attachments. Attachments ride only on a
    /// submit: while the attached session runs, a message with attachments
    /// is refused (the steer frame has no attachment field), so nothing is
    /// dropped silently. Wait for the turn to finish, then send again.
    pub fn send_message_with(
        &self,
        text: impl Into<String>,
        attachments: Vec<Attachment>,
    ) -> Result<(), ClientError> {
        let text = text.into();
        let (session_id, running) = {
            let st = self.shared.state.lock().unwrap();
            (st.vm.session_id, st.vm.running)
        };
        match (running, session_id) {
            (true, Some(_)) if !attachments.is_empty() => Err(ClientError::Request(
                "attachments can only be sent when the session is idle".into(),
            )),
            (true, Some(session_id)) => self.send_frame(Frame::request(
                self.next_request_id(),
                Payload::Steer { session_id, text },
            )),
            _ => self.submit_with(session_id, text, attachments),
        }
    }

    /// Steer a running session: the text joins the active run at the next
    /// safe boundary. Errors when no session is attached.
    pub fn steer(&self, text: impl Into<String>) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Steer {
                session_id,
                text: text.into(),
            },
        ))
    }

    /// Steer one live sub-agent of the attached session (PROTOCOL_V2 section
    /// 4, H3d). `agent` is the swarm row's id.
    pub fn steer_agent(
        &self,
        agent: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::SteerAgent {
                session_id,
                agent: agent.into(),
                text: text.into(),
            },
        ))
    }

    /// Stop one live sub-agent of the attached session (H3d). Only that
    /// child ends; its row turns killed in place.
    pub fn kill_agent(&self, agent: impl Into<String>) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::KillAgent {
                session_id,
                agent: agent.into(),
            },
        ))
    }

    /// Run `command` in the attached session's shell: the terminal's
    /// `!command` passthrough, executed on the server host under the same
    /// approval and permission rules as a model `bash` call. The answer
    /// (labelled output, or a refusal) arrives as a note or an error. An
    /// empty command and a missing session fail here, nothing is sent.
    pub fn shell(&self, command: impl Into<String>) -> Result<(), ClientError> {
        self.send_shell(command.into(), false)
    }

    /// Run a `!!` command: shown in the transcript, never sent to the model
    /// (see [`parse_shell_input`] for the composer rule that picks this).
    pub fn shell_private(&self, command: impl Into<String>) -> Result<(), ClientError> {
        self.send_shell(command.into(), true)
    }

    fn send_shell(&self, command: String, private: bool) -> Result<(), ClientError> {
        if command.trim().is_empty() {
            return Err(ClientError::Request("usage: !<shell command>".into()));
        }
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Shell {
                session_id,
                command,
                private,
            },
        ))
    }

    /// Hold a message for the session's next run (the alternate submit).
    pub fn enqueue(&self, text: impl Into<String>) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Enqueue {
                session_id,
                text: text.into(),
            },
        ))
    }

    /// Remove one queued message by position (0 = next to run).
    pub fn dequeue(&self, index: u32) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Dequeue { session_id, index },
        ))
    }

    /// Answer the proposed plan: `Approve` flips to build and runs the
    /// plan; `Revise` plans again with the note as the task.
    pub fn decide_plan(
        &self,
        decision: PlanDecision,
        note: Option<String>,
    ) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::DecidePlan {
                session_id,
                decision,
                note,
            },
        ))
    }

    /// Compact the attached session now (idle sessions only; the server
    /// refuses while a run is active).
    pub fn compact(&self) -> Result<(), ClientError> {
        let session_id = self.require_session()?;
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Compact { session_id },
        ))
    }

    /// Set the reasoning effort for future turns. `None` clears it back to
    /// the provider default.
    pub fn set_effort(&self, effort: Option<Effort>) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            effort,
            clear_effort: effort.is_none(),
            ..ConfigPatch::default()
        })
    }

    /// Set the per-turn context cap for future turns, in tokens (the
    /// server rejects values below `MIN_CONTEXT_LIMIT`).
    pub fn set_context_limit(&self, tokens: u64) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            max_input_tokens: Some(tokens),
            ..ConfigPatch::default()
        })
    }

    /// Turn autocompaction on or off, and/or move its trigger (a fraction
    /// of the context window), for future turns. `None` leaves that part.
    pub fn set_auto_compact(
        &self,
        on: Option<bool>,
        threshold: Option<f64>,
    ) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            auto_compact: on,
            compact_threshold: threshold,
            ..ConfigPatch::default()
        })
    }

    /// Turn trimming of noisy command output (`bash`) on or off. The server
    /// applies it process-wide, so every session it hosts follows.
    pub fn set_trim_output(&self, on: bool) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            trim_output: Some(on),
            ..ConfigPatch::default()
        })
    }

    /// Ask the provider for a reasoning summary on future turns (H7b). This
    /// is the request side only; the reasoning DISPLAY stays gated by
    /// `set_show_reasoning`.
    pub fn set_reasoning_summary(&self, enable: bool) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            reasoning_summary: Some(enable),
            ..ConfigPatch::default()
        })
    }

    /// Switch the run phase for future runs (`plan` read-only, `build`).
    pub fn set_phase(&self, phase: Phase) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            phase: Some(phase),
            ..ConfigPatch::default()
        })
    }

    /// Approval mode for future runs (`ask`, `yolo` = `ApproveAll`, `deny`).
    /// The terminal's `--yolo` startup flag sends `ApproveAll`.
    pub fn set_approval_mode(&self, mode: ApprovalModeWire) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            approval_mode: Some(mode),
            ..ConfigPatch::default()
        })
    }

    /// Sandbox policy for future tool runs (`--sandbox`). The server refuses
    /// a policy its platform cannot enforce.
    pub fn set_sandbox(&self, policy: SandboxPolicy) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            sandbox: Some(policy),
            ..ConfigPatch::default()
        })
    }

    /// Standing goal prepended to submitted tasks (`--goal`, `/goal`). An
    /// empty string clears it (the server treats it as no goal).
    pub fn set_goal(&self, goal: impl Into<String>) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            goal: Some(goal.into()),
            ..ConfigPatch::default()
        })
    }

    /// Persona switch (`--agent`, `/agent`). The server refuses a name that
    /// is not configured; an empty name clears the persona (sent unchanged).
    pub fn set_persona(&self, persona: impl Into<String>) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            persona: Some(persona.into()),
            ..ConfigPatch::default()
        })
    }

    /// Tool allow and deny lists for future runs (`--allow`, `--deny`). `None`
    /// leaves that list alone; `Some(vec![])` clears it.
    pub fn set_tool_lists(
        &self,
        allow: Option<Vec<String>>,
        deny: Option<Vec<String>>,
    ) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            allow,
            deny,
            ..ConfigPatch::default()
        })
    }

    /// Mutate config for future turns only (server semantics).
    pub fn set_config(&self, patch: ConfigPatch) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::SetConfig { patch },
        ))
    }

    /// Model switch: send the model only. The server follows the provider
    /// through the catalog (hub.apply_config); pinning the CURRENT provider
    /// here would cross-pin a foreign model to the old provider
    /// (2026-11-12 audit fix - desktop parity via modron_router::lookup).
    pub fn select_model(&self, model: impl Into<String>) -> Result<(), ClientError> {
        self.set_config(ConfigPatch {
            model: Some(model.into()),
            ..ConfigPatch::default()
        })
    }

    /// List sessions: fires the request; the rows land in
    /// `state().sessions` (polling UIs read them there).
    pub fn list_sessions(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::ListSessions {},
        ))
    }

    /// List automations: fires the request; the rows land in
    /// `state().automations` (settings views read them there).
    pub fn list_automations(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AutomationsList {},
        ))
    }

    /// Add an automation (a prompt on an interval); the refreshed rows
    /// land in `state().automations`.
    pub fn add_automation(
        &self,
        name: impl Into<String>,
        prompt: impl Into<String>,
        interval_minutes: u32,
    ) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AutomationAdd {
                name: name.into(),
                prompt: prompt.into(),
                interval_minutes,
            },
        ))
    }

    /// Remove an automation by name; the refreshed rows land in
    /// `state().automations`.
    pub fn remove_automation(&self, name: impl Into<String>) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AutomationRemove { name: name.into() },
        ))
    }

    /// Publish the transcript as a read-only page on the bridge; the URL
    /// lands in `state().last_note`.
    pub fn publish_page(
        &self,
        session_id: Uuid,
        title: impl Into<String>,
        content_md: impl Into<String>,
    ) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::PublishPage {
                session_id,
                title: title.into(),
                content_md: content_md.into(),
            },
        ))
    }

    /// Open a remote-control tunnel for the session; the share URL lands
    /// in `state().last_note` (the server notes it too).
    pub fn remote_control(&self, session_id: Uuid, bridge_url: &str) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::RemoteControl {
                session_id,
                bridge_url: bridge_url.into(),
            },
        ))
    }

    /// Delete a session on the server. The server replies with a note
    /// (or an error when the session is running); refresh the list with
    /// [`Self::list_sessions`] after the delete settles.
    pub fn delete_session(&self, session_id: Uuid) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::DeleteSession { session_id },
        ))
    }

    /// Request the provider auth rows; the reply lands in
    /// `state().providers` (the same payload doubles as request with
    /// empty rows and reply, matching the desktop client).
    pub fn auth_providers(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AuthProvidersReq {},
        ))
    }

    /// Start a provider's sign-in flow on the server; progress streams
    /// into `state().oauth` and the outcome arrives as a note.
    pub fn auth_start(&self, session_id: Uuid, provider: &str) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AuthStart {
                session_id,
                provider: provider.into(),
            },
        ))
    }

    /// Save an API key for a provider; the outcome arrives as a note.
    pub fn auth_set_key(
        &self,
        session_id: Uuid,
        provider: &str,
        key: &str,
    ) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AuthSetKey {
                session_id,
                provider: provider.into(),
                key: key.into(),
            },
        ))
    }

    /// Reuse a sign-in another tool on the server's machine holds (listed in
    /// the setup mark's `reusable`); the outcome arrives as a note and the
    /// refreshed rows land in `state().providers`.
    pub fn auth_reuse(&self, session_id: Uuid, provider: &str) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AuthReuse {
                session_id,
                provider: provider.into(),
            },
        ))
    }

    /// Remove a provider's saved credential (the env-file key and Modron's
    /// own sign-in tokens). The outcome arrives as a note and the refreshed
    /// rows land in `state().providers`.
    pub fn auth_remove(&self, session_id: Uuid, provider: &str) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::AuthRemove {
                session_id,
                provider: provider.into(),
            },
        ))
    }

    /// Create an empty session without submitting a task.
    pub fn new_session(&self, title: Option<&str>) -> Result<(), ClientError> {
        self.explicit_session();
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::NewSession {
                title: title.map(Into::into),
            },
        ))
    }

    /// Fork a session: the server copies its log under a fresh id and
    /// both sessions get a note.
    pub fn fork_session(&self, session_id: Uuid) -> Result<(), ClientError> {
        self.fork_session_at(session_id, None)
    }

    /// Fork a session after user turn `turn` (1-based); `None` forks the
    /// tip. The server refuses an out-of-range turn with an error frame.
    pub fn fork_session_at(&self, session_id: Uuid, turn: Option<u32>) -> Result<(), ClientError> {
        self.explicit_session();
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::Fork { session_id, turn },
        ))
    }

    /// Create a task: a new session in a dedicated worktree/branch off
    /// `base` (the reply adopts the new session).
    pub fn create_task(&self, title: &str, base: Option<&str>) -> Result<(), ClientError> {
        self.explicit_session();
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::CreateTask {
                title: title.into(),
                base: base.map(Into::into),
            },
        ))
    }

    /// Request a task's diff/branch status; the answer lands in
    /// `state().last_note`.
    pub fn task_status(&self, session_id: Uuid) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::GetTaskStatus { session_id },
        ))
    }

    /// Merge a task's branch back into its base; the answer (ok or the
    /// abort summary) lands in `state().last_note`.
    pub fn merge_task(&self, session_id: Uuid, message: Option<&str>) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::MergeTask {
                session_id,
                message: message.map(Into::into),
            },
        ))
    }

    /// Request the router's default-model picture; the answer lands in
    /// `state().router_defaults`.
    pub fn router_defaults(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::RouterDefaultsReq {},
        ))
    }

    /// Request the model catalog for a picker; the rows land in
    /// `state().models`.
    pub fn request_models(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::ModelsReq {},
        ))
    }

    /// Request the configured personas for the persona picker; the rows
    /// land in `state().personas`, the current one marked.
    pub fn request_personas(&self) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::PersonasReq {},
        ))
    }

    /// Ask for the status of the task sessions, at most
    /// [`TASK_STATUS_REFRESH_BATCH`] per call: the next batch starts where
    /// the previous call stopped, so a long list is covered over several
    /// calls. Answers land in each task row's `summary` (`state().task_rows`).
    /// Returns how many requests were sent.
    pub fn refresh_task_statuses(&self) -> Result<usize, ClientError> {
        let picked: Vec<Uuid> = {
            let mut st = self.shared.state.lock().unwrap();
            let ids: Vec<Uuid> = st
                .vm
                .sessions
                .iter()
                .filter(|meta| meta.task_branch.as_deref().is_some_and(|b| !b.is_empty()))
                .map(|meta| meta.id)
                .collect();
            let (picked, next) = next_task_status_batch(&ids, st.task_status_cursor);
            st.task_status_cursor = next;
            picked
        };
        for id in &picked {
            self.task_status(*id)?;
        }
        Ok(picked.len())
    }

    /// Persist router defaults into the server's config; the outcome
    /// lands as a note.
    pub fn persist_router(
        &self,
        cheap: &str,
        strong: &str,
        cheap_fallback: Option<&str>,
        strong_fallback: Option<&str>,
    ) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::PersistRouter {
                cheap: cheap.into(),
                strong: strong.into(),
                cheap_fallback: cheap_fallback.map(Into::into),
                strong_fallback: strong_fallback.map(Into::into),
            },
        ))
    }

    /// Save a default model and provider for FUTURE sessions on the server
    /// (written to its config.toml). The current session keeps its model.
    /// Answered by a correlated note, or an error for a refused pair.
    pub fn persist_default_model(&self, model: &str, provider: &str) -> Result<(), ClientError> {
        self.send_frame(Frame::request(
            self.next_request_id(),
            Payload::PersistDefaultModel {
                model: model.into(),
                provider: provider.into(),
            },
        ))
    }

    /// Close the connection: the live run loop sends a close frame and
    /// exits (the server sees the socket close), any handshake still in
    /// flight is superseded, and the state goes `Disconnected`. Resolves
    /// [`Self::wait_closed`] immediately; the close frame itself goes out
    /// on the run loop's next poll.
    pub fn disconnect(&self) {
        let mut slot = self.shared.live.lock().unwrap();
        self.shared.gen.fetch_add(1, Ordering::SeqCst);
        retire(&mut slot);
        {
            let mut st = self.shared.state.lock().unwrap();
            st.vm.connection = crate::view::ConnectionState::Disconnected;
            st.vm.last_error = None;
            st.vm.pending_approvals.clear();
        }
        drop(slot);
        let _ = self.shared.closed_tx.send(true);
    }

    // -- internals --------------------------------------------------------

    fn next_request_id(&self) -> u64 {
        self.shared.next_request_id()
    }

    fn send_frame(&self, frame: Frame) -> Result<(), ClientError> {
        let guard = self.shared.live.lock().unwrap();
        let result = match &*guard {
            Some(live) => live.tx.send(frame).map_err(|_| ClientError::Closed),
            None => Err(ClientError::Closed),
        };
        if let Err(e) = &result {
            // A refused send says why in the snapshot, not only in the
            // return value. Lock order: live, then state.
            self.shared.state.lock().unwrap().vm.last_error = Some(format!("not sent: {e}"));
        }
        result
    }
}

// ---------------------------------------------------------------------------
// Establish + run loop
// ---------------------------------------------------------------------------

/// The background connection task: handshake, wire the command channel,
/// optionally send the reconnect attach, then run the loop to completion.
async fn establish(
    shared: Arc<Shared>,
    gen: u64,
    url: String,
    token: Option<String>,
    resume: Option<(Uuid, u64)>,
) {
    // One deadline over connect plus handshake, on every transport: a
    // server that accepts the socket but never welcomes fails here with a
    // clear error instead of hanging the connecting state.
    let deadline = shared.options.connect_timeout;
    let attempt = transport::handshake(&url, token.as_deref());
    let handshake = match with_timeout(deadline, attempt).await {
        Some(result) => result,
        None => Err(ClientError::Connect(format!(
            "timed out after {deadline:?} waiting to connect and receive the server's welcome"
        ))),
    };
    match handshake {
        Ok((mut conn, welcome)) => {
            let (tx, rx) = mpsc::unbounded_channel();
            let (close, close_rx) = oneshot::channel();
            // The generation check and the install happen under one lock,
            // so a handshake superseded by connect/disconnect cannot replace
            // the newer connection's state.
            let installed = {
                let mut slot = shared.live.lock().unwrap();
                if shared.gen.load(Ordering::SeqCst) != gen {
                    false
                } else {
                    if let Some((session_id, last_seq)) = resume {
                        // Queued before any caller frame can interleave.
                        let _ = tx.send(Frame::request(
                            shared.next_request_id(),
                            Payload::Attach {
                                session_id,
                                last_seq,
                            },
                        ));
                    }
                    *slot = Some(Live { tx, close });
                    let mut st = shared.state.lock().unwrap();
                    st.vm.connection = crate::view::ConnectionState::Connected;
                    st.vm.server_version = welcome.server_version;
                    st.vm.project_commands = welcome.commands;
                    true
                }
            };
            if !installed {
                conn.close().await;
                return;
            }
            run_loop(&mut conn, shared, gen, rx, close_rx).await;
        }
        Err(e) => {
            // A stale establish task (reconnect superseded it) must not
            // clobber the newer connection's state.
            if shared.gen.load(Ordering::SeqCst) == gen {
                let mut st = shared.state.lock().unwrap();
                st.vm.connection = crate::view::ConnectionState::Disconnected;
                st.vm.last_error = Some(e.to_string());
            }
        }
    }
}

async fn run_loop(
    conn: &mut transport::Conn,
    shared: Arc<Shared>,
    gen: u64,
    mut rx: mpsc::UnboundedReceiver<Frame>,
    mut close_rx: oneshot::Receiver<()>,
) {
    let keepalive = shared.options.keepalive;
    // Keepalive runs on one timer (one per ping period, never per frame).
    // Each tick sends a ping and checks whether any inbound frame arrived
    // since the previous tick; `silent_limit` consecutive silent ticks mean
    // the idle window has passed, so the drop lands between `idle_timeout`
    // and `idle_timeout + ping_every` after the last frame.
    let ping_ms = keepalive.ping_every.as_millis().max(1);
    let silent_limit = keepalive.idle_timeout.as_millis().div_ceil(ping_ms).max(1);
    let mut next_ping = Box::pin(delay(keepalive.ping_every));
    let mut heard_since_tick = false;
    let mut silent_ticks: u128 = 0;
    // One undecodable-frame notice per connection (this loop is one
    // connection; a reconnect runs a fresh loop with the flag cleared).
    let mut noted_undecodable = false;
    let reason: Option<String> = loop {
        tokio::select! {
            // Retired by disconnect() or a newer connect(): close the socket.
            _ = &mut close_rx => {
                conn.close().await;
                break None;
            }
            cmd = rx.recv() => match cmd {
                Some(frame) => {
                    let json = match serde_json::to_string(&frame) {
                        Ok(json) => json,
                        Err(e) => {
                            tracing::warn!(error = %e, "outgoing frame encode failed");
                            continue;
                        }
                    };
                    if let Err(e) = conn.send_text(&json).await {
                        break Some(format!("send failed: {e}"));
                    }
                }
                None => {
                    conn.close().await;
                    break None;
                }
            },
            msg = conn.next_in() => {
                if matches!(msg, Some(Ok(_))) {
                    heard_since_tick = true;
                }
                match msg {
                    Some(Ok(In::Text(json))) => match serde_json::from_str::<Frame>(&json) {
                        Ok(frame) => fold_frame(&shared, frame),
                        Err(e) => {
                            tracing::warn!(error = %e, "inbound frame decode failed");
                            note_undecodable(&shared, &mut noted_undecodable);
                        }
                    },
                    Some(Ok(In::Open)) => {}
                    Some(Ok(In::Closed)) | None => {
                        break Some("server closed the connection".into());
                    }
                    Some(Err(e)) => break Some(e.to_string()),
                }
            },
            _ = &mut next_ping => {
                next_ping = Box::pin(delay(keepalive.ping_every));
                if std::mem::take(&mut heard_since_tick) {
                    silent_ticks = 0;
                } else {
                    silent_ticks += 1;
                }
                if silent_ticks >= silent_limit {
                    conn.close().await;
                    break Some(format!(
                        "connection lost: no frames from the server for {:?}",
                        keepalive.idle_timeout
                    ));
                }
                let ping = Frame::request(shared.next_request_id(), Payload::Ping {});
                let sent = match serde_json::to_string(&ping) {
                    Ok(json) => conn.send_text(&json).await,
                    Err(e) => Err(ClientError::Json(e.to_string())),
                };
                if let Err(e) = sent {
                    break Some(format!("keepalive failed: {e}"));
                }
            },
        }
    };
    shutdown(&shared, gen, reason);
}

/// Count one undecodable frame; the first in a connection also raises the
/// shared notice (later ones only count).
fn note_undecodable(shared: &Shared, noted: &mut bool) {
    let mut st = shared.state.lock().unwrap();
    st.vm.undecodable_frames += 1;
    if !*noted {
        *noted = true;
        st.vm.last_note = Some(UNDECODABLE_NOTE.into());
    }
}

/// Mark the connection down and release the command channel. Guarded by
/// generation so a stale loop (reconnect in progress) leaves the newer
/// connection's state alone. `None` = clean close (no error surface);
/// `Some` = the cause string.
fn shutdown(shared: &Shared, gen: u64, reason: Option<String>) {
    let mut slot = shared.live.lock().unwrap();
    if shared.gen.load(Ordering::SeqCst) != gen {
        return;
    }
    *slot = None;
    {
        let mut st = shared.state.lock().unwrap();
        st.vm.connection = crate::view::ConnectionState::Disconnected;
        st.vm.last_error = reason;
        st.vm.pending_approvals.clear();
    }
    drop(slot);
    let _ = shared.closed_tx.send(true);
}

// ---------------------------------------------------------------------------
// Frame folding (one defined effect per payload, per modron-protocol docs)
// ---------------------------------------------------------------------------

/// Whether a live frame can only come from a run in progress. The server
/// announces a run's start with no frame of its own (its `busy` flag is set
/// at spawn, and a snapshot carries it only to a client that attaches
/// later), so a client attached before the run learns of it from the first
/// frame that the run sends. Until a terminal frame clears `running` (see
/// the view fold), that frame keeps the session running, and an approval
/// wait counts as running too: the run is still live and accepts a steer.
///
/// Tool completions, reasoning-done markers and persisted events other
/// than a task echo are left out, because they can trail a run's end.
fn implies_run(payload: &Payload) -> bool {
    match payload {
        Payload::Event { event } => matches!(event, SessionEvent::Task { .. }),
        Payload::Delta { delta } => {
            matches!(
                delta,
                WireDelta::Text { .. } | WireDelta::Reasoning { .. } | WireDelta::Retrying { .. }
            )
        }
        Payload::Tool { activity } => matches!(
            activity,
            WireToolActivity::Start { .. } | WireToolActivity::SubagentStarted { .. }
        ),
        Payload::ApprovalRequested { .. } => true,
        _ => false,
    }
}

fn fold_frame(shared: &Shared, frame: Frame) {
    let mut st = shared.state.lock().unwrap();
    let CoreState {
        vm,
        fold,
        adopted,
        answered,
        ..
    } = &mut *st;

    // A task's status is keyed by its own session id, so it is recorded
    // before the attached-session gate: a share link that adopted another
    // session still keeps every task's summary.
    if let Payload::TaskStatus {
        session_id,
        ahead,
        files,
        ..
    } = &frame.payload
    {
        vm.task_statuses.insert(
            *session_id,
            TaskStatusRecord {
                ahead: *ahead,
                files: files.clone(),
            },
        );
    }

    if let Some(id) = frame_session(&frame) {
        if !accept_session(vm, adopted, id) {
            return;
        }
    }

    // Any session-scoped sequenced frame advances the resume cursor.
    if frame.session.is_some() && frame.seq > vm.last_seq {
        vm.last_seq = frame.seq;
    }
    if implies_run(&frame.payload) {
        vm.running = true;
    }
    // A retry notice lasts until the turn shows any other sign of life.
    if matches!(
        frame.payload,
        Payload::Delta { .. } | Payload::Tool { .. } | Payload::Event { .. }
    ) {
        vm.retry = None;
    }

    match frame.payload {
        Payload::Welcome {
            server_version,
            protocol,
            commands,
        } => {
            if protocol == PROTOCOL_VERSION {
                vm.connection = crate::view::ConnectionState::Connected;
                vm.server_version = server_version;
                vm.project_commands = commands;
            }
        }
        Payload::Snapshot {
            session_id,
            last_seq,
            events,
            live,
        } => {
            fold_snapshot(vm, fold, session_id, last_seq, &events, &live);
        }
        Payload::Event { event } => fold.fold_event(vm, event),
        Payload::Delta { delta } => match delta {
            WireDelta::Text { text } => vm.streaming_text.push_str(&text),
            // Parity invariant 5 (reasoning streams only when the user
            // opted in): dropped while `show_reasoning` is off, so the
            // buffer stays empty and no shell can render it. The TUI's
            // `/reasoning` and the desktop's reasoning chip default off.
            WireDelta::Reasoning { text } => {
                if vm.show_reasoning {
                    vm.streaming_reasoning.push_str(&text);
                }
            }
            WireDelta::Retrying {
                retry,
                wait_ms,
                reason,
            } => {
                vm.retry = Some(crate::view::RetryNotice {
                    retry,
                    wait_ms,
                    reason,
                });
            }
            WireDelta::Done => {}
        },
        Payload::Tool { activity } => {
            let core: ToolActivity = activity.into();
            fold.fold_tool(vm, &core);
        }
        Payload::ApprovalRequested {
            request_id,
            call,
            agent,
            deadline_ms,
        } => {
            crate::view::enqueue_approval(vm, request_id, &call, agent.as_deref(), deadline_ms);
        }
        Payload::ApprovalResolved { request_id, .. } => {
            crate::view::resolve_approval(vm, &request_id);
            answered.retain(|(_, view)| view.request_id != request_id);
        }
        // Steer echo: pending until its persisted Task event arrives.
        Payload::Steered { text } => vm.pending_steers.push(text),
        // Queue chips: the server's full list replaces ours.
        Payload::QueueChanged { queued } => vm.queued = queued,
        Payload::ContextChanged { used, window } => {
            vm.context = Some(ContextGaugeWire { used, window });
        }
        Payload::PlanProposed { items } => {
            vm.plan_pending = Some(PendingPlanView::new(&items));
        }
        Payload::PlanDecided { .. } => vm.plan_pending = None,
        Payload::WorkspaceChanged { dirty } => vm.workspace_dirty = Some(dirty),
        Payload::ConfigChanged { patch } => apply_config(vm, &patch),
        Payload::Sessions { sessions } => vm.sessions = sessions,
        Payload::Automations { rows } => vm.automations = rows,
        Payload::AuthProviders { rows, setup } => {
            vm.providers = rows;
            vm.provider_setup = setup;
        }
        Payload::RouterDefaults {
            authed,
            recommended_cheap,
            recommended_strong,
            cheap_fallback,
            strong_fallback,
        } => {
            vm.router_defaults = Some(modron_protocol::RouterDefaults {
                authed,
                recommended_cheap,
                recommended_strong,
                cheap_fallback,
                strong_fallback,
            });
        }
        Payload::Models { models } => vm.models = models,
        // The persona picker's rows; the current marker comes from the
        // session's persona, not from this list.
        Payload::Personas { personas } => vm.personas = personas,
        // A task creation adopts the fresh session (the desktop does the
        // same); status and merge answers land as scrollback notes.
        Payload::TaskCreated {
            session_id,
            worktree,
            branch,
        } => {
            vm.session_id = Some(session_id);
            *adopted = false;
            vm.last_note = Some(format!("task created: {branch} in {worktree}"));
        }
        Payload::TaskStatus {
            session_id,
            branch,
            running,
            ahead,
            files,
            ..
        } => {
            vm.last_note = Some(format!(
                "task {session_id}: {branch}, {ahead} ahead, {} files, {}",
                files.len(),
                if running { "running" } else { "idle" }
            ));
        }
        Payload::TaskMerged {
            session_id,
            ok,
            summary,
        } => {
            vm.last_note = Some(if ok {
                format!("merged task {session_id}: {summary}")
            } else {
                format!("merge aborted: {summary}")
            });
        }
        Payload::PagePublished { url } => {
            vm.last_note = Some(format!("published: {url}"));
        }
        // Desktop parity (app_state.rs folds this into last_note too): the
        // share URL lands in the note, which the TSX renders in the chat.
        Payload::RemoteControlStarted { url } => {
            vm.last_note = Some(format!("remote-control live: {url} - open on any device"));
        }
        Payload::TurnDone { summary } => fold_turn_done(vm, fold, &summary),
        Payload::TurnFailed { error } => fold_turn_unfinished(vm, fold, Some(error)),
        Payload::TurnAborted {} => fold_turn_unfinished(vm, fold, None),
        Payload::Note { text } => vm.last_note = Some(text),
        // H3d: a background sub-agent settled. The shared view wording goes
        // to the last-note line; the label comes from its swarm row.
        Payload::AgentFinished { agent, ok, .. } => {
            let label = vm
                .subagents
                .iter()
                .find(|row| row.id == agent)
                .map(|row| row.label.clone())
                .unwrap_or_else(|| agent.chars().take(8).collect());
            vm.last_note = Some(modron_view::agent_finished_text(&label, ok));
        }
        Payload::OAuthProgress {
            provider,
            stage,
            message,
            url,
            user_code,
        } => {
            vm.oauth = Some(OAuthProgressView {
                provider,
                stage,
                message,
                url,
                user_code,
            });
        }
        Payload::Error { message, kind, .. } => {
            // The server refused an approval answer (not "already
            // resolved"): the request is still open there, so it shows
            // again. A NotFound means someone else answered first.
            if let Some(at) = frame
                .id
                .and_then(|id| answered.iter().position(|(frame_id, _)| *frame_id == id))
            {
                let (_, view) = answered.remove(at);
                if kind != Some(ErrorKind::NotFound)
                    && !vm
                        .pending_approvals
                        .iter()
                        .any(|p| p.request_id == view.request_id)
                {
                    vm.pending_approvals.push_front(view);
                }
            }
            vm.last_error = Some(message.clone());
        }
        Payload::Pong {} => {}
        // Client->server payloads never arrive inbound; ignore defensively.
        _ => {}
    }
}

/// Config labels update immediately; the server applies the patch to
/// future turns only.
fn apply_config(vm: &mut SessionViewModel, patch: &ConfigPatch) {
    if let Some(model) = &patch.model {
        if !model.is_empty() {
            vm.last_note = Some(modron_view::model_pinned_note(model));
        }
        vm.model = model.clone();
    }
    if let Some(provider) = &patch.provider {
        vm.provider = provider.clone();
    }
    if patch.approval_mode.is_some() {
        vm.approval_mode = patch.approval_mode;
    }
    if let Some(policy) = patch.sandbox {
        vm.sandbox = policy;
    }
    if let Some(allow) = &patch.allow {
        vm.allow_tools = allow.clone();
    }
    if let Some(deny) = &patch.deny {
        vm.deny_tools = deny.clone();
    }
    if let Some(goal) = &patch.goal {
        vm.goal = goal.clone();
    }
    if let Some(persona) = &patch.persona {
        // An empty name is the clear: no persona, same as a fresh snapshot.
        vm.persona = Some(persona.clone()).filter(|p| !p.is_empty());
    }
    if let Some(phase) = patch.phase {
        vm.phase = phase;
    }
    // `clear_effort` wins over `effort`, as on the server (H7a).
    if patch.clear_effort {
        vm.effort = None;
    } else if let Some(effort) = patch.effort {
        vm.effort = Some(effort);
    }
    if let Some(rules) = &patch.rules {
        vm.rules = rules.clone();
    }
    if let Some(limit) = patch.max_input_tokens {
        vm.context_limit = Some(limit);
    }
    if let Some(on) = patch.auto_compact {
        vm.auto_compact = Some(on);
    }
    if let Some(frac) = patch.compact_threshold {
        vm.compact_threshold = Some(frac);
    }
    if let Some(on) = patch.trim_output {
        vm.trim_output = Some(on);
    }
}

/// A composer line read as a shell command (decision 1, PLAN.md 10.2a).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellInput {
    /// The command, trimmed. Empty when the user typed only `!` or `!!`.
    pub command: String,
    /// `true` for `!!`: the output is shown but never reaches the model.
    pub private: bool,
}

/// The one composer rule for shell input, shared by every client. Text
/// starting with `!!` is a private command, `!` is a shared one; the rest is
/// trimmed. Anything else is not shell input (`None`). An empty command is
/// `Some` with an empty `command`, so the caller can show the usage line.
pub fn parse_shell_input(text: &str) -> Option<ShellInput> {
    if let Some(rest) = text.strip_prefix("!!") {
        return Some(ShellInput {
            command: rest.trim().to_string(),
            private: true,
        });
    }
    let rest = text.strip_prefix('!')?;
    Some(ShellInput {
        command: rest.trim().to_string(),
        private: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_url_uses_the_protocol_port() {
        assert_eq!(default_url(), "ws://127.0.0.1:7699");
    }

    #[test]
    fn client_name_is_set() {
        assert_eq!(CLIENT_NAME, "modron-mobile");
    }

    #[test]
    fn url_validation() {
        assert!(validate_ws_url("ws://127.0.0.1:7699", false).is_ok());
        assert!(validate_ws_url("wss://modron.example.com", false).is_ok());
        assert!(validate_ws_url("http://127.0.0.1:7699", false).is_err());
        assert!(validate_ws_url("ws://", false).is_err());
        assert!(validate_ws_url("ws:///path", false).is_err());
    }

    /// The persona reply folds into the picker rows, and the current marker
    /// follows the snapshot's persona and then a `ConfigChanged` switch.
    #[test]
    fn welcome_commands_fold_into_the_snapshot() {
        use modron_protocol::PROTOCOL_VERSION;
        let welcome = |commands: Vec<String>| Frame {
            id: None,
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Welcome {
                server_version: "0.2.0".into(),
                protocol: PROTOCOL_VERSION,
                commands,
            },
        };
        let snap = folded_all(vec![welcome(vec!["deploy".into(), "triage".into()])]);
        assert_eq!(snap.project_commands, vec!["deploy", "triage"]);
        assert_eq!(snap.server_version, "0.2.0");
        // A welcome from a server that predates the list reads as none.
        assert!(folded_all(vec![welcome(Vec::new())])
            .project_commands
            .is_empty());
    }

    #[test]
    fn personas_reply_marks_the_current_persona() {
        use modron_protocol::{LiveState, PersonaWire};
        let session = Uuid::new_v4();
        let snapshot = Frame {
            id: None,
            session: Some(session),
            seq: 1,
            role: None,
            payload: Payload::Snapshot {
                session_id: session,
                last_seq: 1,
                events: Vec::new(),
                live: LiveState {
                    persona: Some("reviewer".into()),
                    ..LiveState::default()
                },
            },
        };
        let catalog = Frame {
            id: Some(9),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Personas {
                personas: vec![
                    PersonaWire {
                        name: "reviewer".into(),
                        model: None,
                        summary: "Review diffs.".into(),
                        source: None,
                    },
                    PersonaWire {
                        name: "writer".into(),
                        model: Some("claude-haiku-4-5".into()),
                        summary: String::new(),
                        source: None,
                    },
                ],
            },
        };
        let snap = folded_all(vec![snapshot.clone(), catalog.clone()]);
        assert_eq!(snap.personas.len(), 2);
        assert_eq!(snap.personas[0].text, "reviewer - Review diffs.");
        assert!(snap.personas[0].current);
        assert_eq!(snap.personas[1].text, "writer");
        assert!(!snap.personas[1].current);

        let switched = Frame {
            id: None,
            session: Some(session),
            seq: 2,
            role: None,
            payload: Payload::ConfigChanged {
                patch: ConfigPatch {
                    persona: Some("writer".into()),
                    ..ConfigPatch::default()
                },
            },
        };
        let snap = folded_all(vec![snapshot.clone(), catalog.clone(), switched.clone()]);
        assert!(!snap.personas[0].current);
        assert!(snap.personas[1].current);

        // An empty name clears: no row is current and the persona is absent.
        let cleared = Frame {
            id: None,
            session: Some(session),
            seq: 3,
            role: None,
            payload: Payload::ConfigChanged {
                patch: ConfigPatch {
                    persona: Some(String::new()),
                    ..ConfigPatch::default()
                },
            },
        };
        let snap = folded_all(vec![snapshot, catalog, switched, cleared]);
        assert!(snap.personas.iter().all(|p| !p.current));
        assert_eq!(snap.persona, None);
    }

    /// The batch helper asks for at most ten tasks per call, round robin:
    /// a 25-task list is covered over three calls, the last one wrapping.
    #[test]
    fn task_status_batches_are_capped_and_round_robin() {
        let ids: Vec<Uuid> = (0..25).map(Uuid::from_u128).collect();
        let (first, cursor) = next_task_status_batch(&ids, 0);
        assert_eq!(first, ids[0..10].to_vec());
        assert_eq!(cursor, 10);
        let (second, cursor) = next_task_status_batch(&ids, cursor);
        assert_eq!(second, ids[10..20].to_vec());
        assert_eq!(cursor, 20);
        let (third, cursor) = next_task_status_batch(&ids, cursor);
        let wrapped: Vec<Uuid> = ids[20..25]
            .iter()
            .chain(ids[0..5].iter())
            .copied()
            .collect();
        assert_eq!(third, wrapped);
        assert_eq!(cursor, 5);
        assert_eq!(next_task_status_batch(&[], 3), (Vec::new(), 0));
    }

    /// Task rows carry the summary of the latest status for their own
    /// session, a status for another task folds without touching the rest,
    /// and a task with no status yet has an empty summary. Non-task sessions
    /// get no row.
    #[test]
    fn task_status_folds_into_the_task_rows() {
        use modron_protocol::{SessionMetaWire, TaskFileStat};
        let meta = |n: u128, branch: Option<&str>| SessionMetaWire {
            forked_from: None,
            id: Uuid::from_u128(n),
            title: format!("task {n}"),
            created_at: String::new(),
            updated_at: String::new(),
            message_count: 0,
            task_branch: branch.map(String::from),
            task_state: None,
            working_dir: None,
        };
        let listed = Frame {
            id: Some(3),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Sessions {
                sessions: vec![
                    meta(1, Some("task/one")),
                    meta(2, None),
                    meta(3, Some("task/three")),
                ],
            },
        };
        let status = Frame {
            id: Some(4),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::TaskStatus {
                session_id: Uuid::from_u128(1),
                worktree: "/wt/one".into(),
                branch: "task/one".into(),
                running: false,
                ahead: 3,
                files: vec![
                    TaskFileStat {
                        path: "a.rs".into(),
                        added: 100,
                        deleted: 10,
                    },
                    TaskFileStat {
                        path: "b.rs".into(),
                        added: 20,
                        deleted: 4,
                    },
                ],
            },
        };
        let snap = folded_all(vec![listed, status]);
        assert_eq!(snap.task_rows.len(), 2, "the plain session has no row");
        assert_eq!(snap.task_rows[0].session_id, Uuid::from_u128(1));
        assert_eq!(snap.task_rows[0].summary, "ahead 3 - 2 files (+120 -14)");
        assert_eq!(snap.task_rows[0].text, "task 1 \u{b7} task/one \u{b7} idle");
        assert_eq!(snap.task_rows[1].session_id, Uuid::from_u128(3));
        assert_eq!(snap.task_rows[1].summary, "");
    }

    /// The catalog reply folds into the picker rows: the session's model
    /// is marked current, and an unavailable row keeps its flag.
    #[test]
    fn models_reply_folds_into_picker_rows() {
        use modron_protocol::ModelWire;
        let row = |id: &str, provider: &str, window: u64, available: bool| ModelWire {
            id: id.into(),
            provider: provider.into(),
            label: id.into(),
            context_window: Some(window),
            available,
            tier: Some("cheap".into()),
        };
        let current = Frame {
            id: None,
            session: None,
            seq: 0,
            role: None,
            payload: Payload::ConfigChanged {
                patch: ConfigPatch {
                    model: Some("claude-haiku-4-5".into()),
                    provider: Some("anthropic".into()),
                    ..ConfigPatch::default()
                },
            },
        };
        let catalog = Frame {
            id: Some(7),
            session: None,
            seq: 0,
            role: None,
            payload: Payload::Models {
                models: vec![
                    row("claude-haiku-4-5", "anthropic", 200_000, true),
                    row("llama-3.3-70b", "ollama", 128_000, false),
                ],
            },
        };
        let snap = folded_all(vec![current, catalog]);
        assert_eq!(snap.models.len(), 2);
        assert_eq!(
            snap.models[0].text,
            "claude-haiku-4-5 - anthropic - 200k ctx"
        );
        assert!(snap.models[0].current && snap.models[0].available);
        assert!(!snap.models[1].available && !snap.models[1].current);
        assert_eq!(snap.models[1].text, "llama-3.3-70b - ollama - 128k ctx");
    }

    /// Fold one frame into a fresh shared state and return the snapshot.
    fn folded(frame: Frame) -> ViewModelSnapshot {
        let shared = Shared::new(ConnectOptions::default());
        fold_frame(&shared, frame);
        let st = shared.state.lock().unwrap();
        ViewModelSnapshot::from_vm(&st.vm)
    }

    /// H3d: a background settlement folds into last_note with the shared
    /// wording, labelled from the swarm row when the row is live.
    #[test]
    fn agent_finished_folds_into_the_last_note_with_the_row_label() {
        let session = Uuid::new_v4();
        let snap = folded_all(vec![
            Frame::event(
                Some(session),
                1,
                Payload::Tool {
                    activity: modron_protocol::WireToolActivity::SubagentStarted {
                        id: "agent-1".into(),
                        label: "delegate".into(),
                        agent: None,
                        parent_id: None,
                        task: None,
                    },
                },
            ),
            Frame::event(
                Some(session),
                2,
                Payload::AgentFinished {
                    agent: "agent-1".into(),
                    ok: true,
                    brief: "all good".into(),
                },
            ),
        ]);
        assert_eq!(
            snap.last_note.as_deref(),
            Some("sub-agent delegate finished")
        );

        // No live row for the id: the note falls back to a short id.
        let snap = folded(Frame::event(
            Some(session),
            3,
            Payload::AgentFinished {
                agent: "zz".into(),
                ok: false,
                brief: "stopped by the user".into(),
            },
        ));
        assert_eq!(snap.last_note.as_deref(), Some("sub-agent zz failed"));
    }

    #[test]
    fn remote_control_started_lands_in_the_note() {
        // Desktop parity: the share URL surfaces through last_note (the
        // TSX renders the note in the chat scrollback).
        let snap = folded(Frame::event(
            None,
            0,
            Payload::RemoteControlStarted {
                url: "https://bridge.example.com/s/abc".into(),
            },
        ));
        assert_eq!(
            snap.last_note.as_deref(),
            Some("remote-control live: https://bridge.example.com/s/abc - open on any device")
        );
    }

    /// A client with no connection, for folding frames by hand.
    fn bare_client() -> RemoteClient {
        RemoteClient {
            shared: Arc::new(Shared::new(ConnectOptions::default())),
        }
    }

    fn snapshot_for(session: Uuid) -> Frame {
        Frame::event(
            Some(session),
            0,
            Payload::Snapshot {
                session_id: session,
                last_seq: 0,
                events: vec![],
                live: modron_protocol::LiveState::default(),
            },
        )
    }

    #[test]
    fn the_first_session_a_frame_names_is_adopted() {
        // Share link: no attach was sent, the first snapshot names the session.
        let session = Uuid::new_v4();
        let client = bare_client();
        assert_eq!(client.attached_session(), None);
        fold_frame(&client.shared, snapshot_for(session));
        assert_eq!(client.attached_session(), Some(session));
    }

    #[test]
    fn a_second_session_is_ignored_once_one_is_adopted() {
        let first = Uuid::new_v4();
        let other = Uuid::new_v4();
        let client = bare_client();
        fold_frame(
            &client.shared,
            Frame::event(
                Some(first),
                1,
                Payload::Delta {
                    delta: WireDelta::Text { text: "a".into() },
                },
            ),
        );
        fold_frame(
            &client.shared,
            Frame::event(
                Some(other),
                7,
                Payload::Delta {
                    delta: WireDelta::Text { text: "b".into() },
                },
            ),
        );
        assert_eq!(client.attached_session(), Some(first));
        assert_eq!(client.state().streaming_text, "a");
        assert_eq!(client.last_seq(), 1);
    }

    #[test]
    fn an_explicit_new_session_takes_over_from_the_adopted_one() {
        let first = Uuid::new_v4();
        let next = Uuid::new_v4();
        let client = bare_client();
        fold_frame(&client.shared, snapshot_for(first));
        // No connection, so the send fails; the explicit mark is still set.
        assert!(client.new_session(None).is_err());
        fold_frame(&client.shared, snapshot_for(next));
        assert_eq!(client.attached_session(), Some(next));
    }

    #[test]
    fn a_local_error_lands_in_last_error() {
        let client = bare_client();
        client.note_local_error("send refused");
        assert_eq!(client.state().last_error.as_deref(), Some("send refused"));
    }

    /// Fold several frames, in order, into one fresh shared state.
    fn folded_all(frames: Vec<Frame>) -> ViewModelSnapshot {
        let shared = Shared::new(ConnectOptions::default());
        for frame in frames {
            fold_frame(&shared, frame);
        }
        let st = shared.state.lock().unwrap();
        ViewModelSnapshot::from_vm(&st.vm)
    }

    /// First-run setup: `auth_providers.setup` marks the no-provider state
    /// and the next frame without it clears it.
    #[test]
    fn auth_providers_folds_the_no_provider_setup_mark_and_its_absence_clears_it() {
        let marked = Frame::event(
            None,
            1,
            Payload::AuthProviders {
                rows: Vec::new(),
                setup: Some(modron_protocol::ProviderSetupWire {
                    provider: "anthropic".into(),
                    reason: "anthropic: no API key - add one below".into(),
                    reusable: Vec::new(),
                }),
            },
        );
        let cleared = Frame::event(
            None,
            2,
            Payload::AuthProviders {
                rows: Vec::new(),
                setup: None,
            },
        );
        let snap = folded_all(vec![marked.clone()]);
        assert_eq!(
            snap.provider_setup.map(|s| s.reason).as_deref(),
            Some("anthropic: no API key - add one below")
        );
        assert_eq!(folded_all(vec![marked, cleared]).provider_setup, None);
    }

    #[test]
    fn steer_queue_and_context_frames_fold_into_the_view() {
        let session = Uuid::new_v4();
        let snap = folded_all(vec![
            Frame::event(
                Some(session),
                1,
                Payload::Steered {
                    text: "also check B".into(),
                },
            ),
            Frame::event(
                Some(session),
                2,
                Payload::QueueChanged {
                    queued: vec!["first".into(), "second".into()],
                },
            ),
            Frame::event(
                Some(session),
                3,
                Payload::QueueChanged {
                    queued: vec!["second".into()],
                },
            ),
            Frame::event(
                Some(session),
                4,
                Payload::ContextChanged {
                    used: 74_000,
                    window: 180_000,
                },
            ),
        ]);
        assert_eq!(snap.pending_steers, vec!["also check B".to_string()]);
        // QueueChanged replaces the list rather than appending to it.
        assert_eq!(snap.queued, vec!["second".to_string()]);
        assert_eq!(snap.context_label, "ctx 41% (74k/180k)");
    }

    #[test]
    fn plan_proposed_opens_the_block_and_plan_decided_clears_it() {
        let session = Uuid::new_v4();
        let items = vec![modron_types::PlanItem {
            text: "Add the endpoint".into(),
            done_criteria: "curl returns 200".into(),
            status: "pending".into(),
        }];
        let open = folded_all(vec![Frame::event(
            Some(session),
            1,
            Payload::PlanProposed {
                items: items.clone(),
            },
        )]);
        let plan = open.plan_pending.expect("plan block opens");
        assert_eq!(plan.lines, vec!["○ Add the endpoint - curl returns 200"]);
        assert_eq!(plan.options[0].label, "approve");
        assert_eq!(plan.options[1].label, "revise");

        let cleared = folded_all(vec![
            Frame::event(Some(session), 1, Payload::PlanProposed { items }),
            Frame::event(
                Some(session),
                2,
                Payload::PlanDecided {
                    decision: PlanDecision::Approve,
                },
            ),
        ]);
        assert!(cleared.plan_pending.is_none());
    }

    #[test]
    fn config_changed_context_limit_and_autocompact_fold_into_the_view() {
        let mut vm = SessionViewModel::default();
        apply_config(
            &mut vm,
            &ConfigPatch {
                max_input_tokens: Some(400_000),
                auto_compact: Some(false),
                compact_threshold: Some(0.7),
                ..ConfigPatch::default()
            },
        );
        assert_eq!(vm.context_limit, Some(400_000));
        assert_eq!(vm.auto_compact, Some(false));
        assert_eq!(vm.compact_threshold, Some(0.7));
        // An unrelated patch leaves them alone.
        apply_config(
            &mut vm,
            &ConfigPatch {
                goal: Some("ship".into()),
                ..ConfigPatch::default()
            },
        );
        assert_eq!(vm.context_limit, Some(400_000));
        assert_eq!(vm.auto_compact, Some(false));
    }

    #[test]
    fn config_changed_model_updates_the_status_line_and_confirms_with_a_note() {
        let set = folded_all(vec![Frame::event(
            None,
            0,
            Payload::ConfigChanged {
                patch: ConfigPatch {
                    model: Some("claude-sonnet-5-5".into()),
                    ..ConfigPatch::default()
                },
            },
        )]);
        assert!(
            set.status_line.starts_with("claude-sonnet-5-5"),
            "{}",
            set.status_line
        );
        assert_eq!(
            set.last_note.as_deref(),
            Some("model: claude-sonnet-5-5 (pinned)")
        );
    }

    #[test]
    fn workspace_changed_shows_the_dirty_count_in_the_status_line() {
        let set = folded_all(vec![Frame::event(
            None,
            0,
            Payload::WorkspaceChanged { dirty: 3 },
        )]);
        assert!(
            set.status_line.ends_with(" \u{b7} *3"),
            "{}",
            set.status_line
        );
        let clean = folded_all(vec![Frame::event(
            None,
            0,
            Payload::WorkspaceChanged { dirty: 0 },
        )]);
        assert!(!clean.status_line.contains('*'), "{}", clean.status_line);
    }

    #[test]
    fn config_changed_effort_folds_into_the_status_line() {
        let set = folded_all(vec![Frame::event(
            None,
            0,
            Payload::ConfigChanged {
                patch: ConfigPatch {
                    effort: Some(Effort::High),
                    ..ConfigPatch::default()
                },
            },
        )]);
        assert_eq!(set.effort_label, "high");
        assert!(
            set.status_line.contains(" · effort high"),
            "{}",
            set.status_line
        );

        let cleared = folded_all(vec![
            Frame::event(
                None,
                0,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        effort: Some(Effort::High),
                        ..ConfigPatch::default()
                    },
                },
            ),
            Frame::event(
                None,
                1,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        clear_effort: true,
                        ..ConfigPatch::default()
                    },
                },
            ),
        ]);
        assert_eq!(cleared.effort_label, "");
        assert!(!cleared.status_line.contains("effort"));
    }

    #[test]
    fn config_changed_phase_and_rules_fold_into_labels() {
        let snap = folded_all(vec![Frame::event(
            None,
            0,
            Payload::ConfigChanged {
                patch: ConfigPatch {
                    phase: Some(Phase::Plan),
                    rules: Some(vec![modron_protocol::RuleWire {
                        effect: "ask".into(),
                        spec: "bash(git push*)".into(),
                    }]),
                    ..ConfigPatch::default()
                },
            },
        )]);
        assert_eq!(snap.phase_label, "plan");
        assert!(
            snap.status_line.ends_with(" · plan"),
            "{}",
            snap.status_line
        );
        assert_eq!(snap.rules, vec!["ask bash(git push*)".to_string()]);

        // A patch without phase or rules leaves both alone.
        let snap = folded_all(vec![
            Frame::event(
                None,
                0,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        phase: Some(Phase::Plan),
                        ..ConfigPatch::default()
                    },
                },
            ),
            Frame::event(
                None,
                1,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        model: Some("m2".into()),
                        ..ConfigPatch::default()
                    },
                },
            ),
        ]);
        assert_eq!(snap.phase_label, "plan");
        assert!(snap.rules.is_empty());
    }

    #[test]
    fn reasoning_deltas_gate_on_show_reasoning() {
        let session = Uuid::new_v4();
        let delta = |text: &str, seq: u64| {
            Frame::event(
                Some(session),
                seq,
                Payload::Delta {
                    delta: WireDelta::Reasoning {
                        text: text.to_string(),
                    },
                },
            )
        };
        // Default is off: reasoning deltas never reach the folded state.
        let shared = Shared::new(ConnectOptions::default());
        fold_frame(&shared, delta("step one ", 1));
        fold_frame(&shared, delta("step two", 2));
        {
            let st = shared.state.lock().unwrap();
            assert!(!st.vm.show_reasoning, "show_reasoning defaults off");
            assert_eq!(st.vm.streaming_reasoning, "", "dropped while off");
            assert_eq!(st.vm.last_seq, 2, "the resume cursor still advances");
        }
        // Opt in (the bridge's set_show_reasoning): deltas land.
        let client = RemoteClient {
            shared: Arc::new(shared),
        };
        client.set_show_reasoning(true);
        assert!(client.state().show_reasoning);
        fold_frame(
            &client.shared,
            Frame::event(
                Some(session),
                3,
                Payload::Delta {
                    delta: WireDelta::Reasoning {
                        text: "visible now".into(),
                    },
                },
            ),
        );
        assert_eq!(client.state().streaming_reasoning, "visible now");
        // Off again: the buffer clears (TUI toggle parity) and drops.
        client.set_show_reasoning(false);
        assert_eq!(client.state().streaming_reasoning, "");
        fold_frame(&client.shared, delta("gone", 4));
        assert_eq!(client.state().streaming_reasoning, "");
    }

    #[test]
    fn a_retry_shows_in_place_of_running_until_the_turn_resumes() {
        let session = Uuid::new_v4();
        let client = RemoteClient {
            shared: Arc::new(Shared::new(ConnectOptions::default())),
        };
        let frame =
            |seq: u64, delta: WireDelta| Frame::event(Some(session), seq, Payload::Delta { delta });
        fold_frame(
            &client.shared,
            frame(
                1,
                WireDelta::Retrying {
                    retry: 1,
                    wait_ms: 500,
                    reason: String::new(),
                },
            ),
        );
        let state = client.state();
        assert!(state.running, "a retry means the run is live");
        assert_eq!(state.running_label, "retrying (1), waiting 1s");
        fold_frame(
            &client.shared,
            frame(
                2,
                WireDelta::Retrying {
                    retry: 2,
                    wait_ms: 2_000,
                    reason: "anthropic rate limited (429)".into(),
                },
            ),
        );
        assert_eq!(
            client.state().running_label,
            "retrying (2), waiting 2s: anthropic rate limited (429)"
        );
        fold_frame(
            &client.shared,
            frame(
                3,
                WireDelta::Text {
                    text: "hello".into(),
                },
            ),
        );
        assert_eq!(client.state().running_label, "running");
    }

    #[test]
    fn plain_ws_is_only_accepted_for_loopback_hosts() {
        assert!(validate_ws_url("ws://127.0.0.1:7699", false).is_ok());
        assert!(validate_ws_url("ws://127.8.9.10:7699/", false).is_ok());
        assert!(validate_ws_url("ws://localhost:7699", false).is_ok());
        assert!(validate_ws_url("ws://LOCALHOST:7699", false).is_ok());
        assert!(validate_ws_url("ws://[::1]:7699", false).is_ok());
        assert!(validate_ws_url("ws://example.com", false).is_err());
        assert!(validate_ws_url("ws://example.com:7699/path", false).is_err());
        assert!(validate_ws_url("ws://192.168.1.20:7699", false).is_err());
        assert!(validate_ws_url("ws://[2001:db8::1]:7699", false).is_err());
        // Userinfo cannot make a remote host look loopback.
        assert!(validate_ws_url("ws://127.0.0.1@example.com", false).is_err());
        assert!(validate_ws_url("ws://localhost.example.com", false).is_err());
    }

    #[test]
    fn wss_is_accepted_for_any_host() {
        assert!(validate_ws_url("wss://example.com", false).is_ok());
        assert!(validate_ws_url("wss://192.168.1.20:7699", false).is_ok());
    }

    #[test]
    fn allow_insecure_lets_plain_ws_reach_a_remote_host() {
        assert!(validate_ws_url("ws://example.com", true).is_ok());
        // The flag only relaxes ws://; a malformed URL is still refused.
        assert!(validate_ws_url("ws://", true).is_err());
        assert!(validate_ws_url("http://example.com", true).is_err());
    }
}

#[cfg(test)]
mod shell_input_tests {
    use super::*;

    fn shell(command: &str, private: bool) -> Option<ShellInput> {
        Some(ShellInput {
            command: command.into(),
            private,
        })
    }

    #[test]
    fn single_bang_is_a_shared_command_and_double_bang_is_private() {
        assert_eq!(parse_shell_input("!ls -la"), shell("ls -la", false));
        assert_eq!(parse_shell_input("!!env"), shell("env", true));
        assert_eq!(
            parse_shell_input("!  cargo test  "),
            shell("cargo test", false)
        );
        assert_eq!(parse_shell_input("!! pwd "), shell("pwd", true));
    }

    #[test]
    fn bare_bangs_parse_to_an_empty_command_for_the_usage_line() {
        assert_eq!(parse_shell_input("!"), shell("", false));
        assert_eq!(parse_shell_input("!!"), shell("", true));
        assert_eq!(parse_shell_input("!   "), shell("", false));
    }

    #[test]
    fn anything_else_is_not_shell_input() {
        assert_eq!(parse_shell_input("ls"), None);
        assert_eq!(parse_shell_input(""), None);
        assert_eq!(parse_shell_input(" !ls"), None);
        assert_eq!(parse_shell_input("fix the ! bug"), None);
    }
}
