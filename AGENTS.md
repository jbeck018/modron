# AGENTS.md — operating rules for coding agents working on Modron

Modron is a terminal-first Rust coding agent (8+ crate workspace, single
`modron` binary). Architecture and phase history live in PLAN.md and
LEDGER.md; frozen cross-crate contracts live in crates/modron-core/src/lib.rs.

## Engineering gates (every increment, no exceptions)

1. `cargo fmt --all` before any commit.
2. `cargo clippy --workspace --all-targets -- -D warnings` clean.
3. `cargo test --workspace` green. Never ship a suite regression.
4. Before committing a change that adds modules: `git status --short | grep "^??"`
   — an untracked .rs file fails CI fmt ("does not exist") even though local
   tests passed.
5. Never `git add -A` in a multi-agent workspace; add only your own paths.
6. Internal path dependencies carry inline versions
   (`modron-core = { path = "../modron-core", version = "0.1.0" }`) —
   cargo-deny's wildcard ban rejects version-less path deps.
7. Docs and commit messages in plain ASCII.

## UI/UX parity contract (terminal target <-> web target)

Status 2026-11-16 (Program U, PLAN.md section 10): the old terminal UI
(crates/modron-tui) is deleted. There is ONE interactive client, the NSH app
under `app/`, with two targets: a terminal binary (`modron-app-tui`, started
by `modron tui`, by bare `modron` on a terminal, or by `modron app`) and a web
bundle (`app/src/web.rs`). Shared logic lives in crates/modron-view (grouped
tool activity, transcript replay, microcopy), crates/modron-protocol (wire
vocabulary) and mobile/rust-core (client core: state, connection, attach).
`mobile/app` (TSX) is frozen: no new features, shared logic only, and it is not
a parity target. New protocol frames follow docs/PROTOCOL_V2.md.

Where the two targets CAN match, they MUST match. Agents keep them in sync by
rule, not by memory.

### Shared invariants (identical in both targets)

1. **Copy and microcopy.** Labels, hints and formatted strings come from
   modron-view or mobile/rust-core: tool summary lines, per-event rows, swarm
   rows, byte formatting, the interrupt affordance, approval decisions (allow
   once / allow all / allow <tool> for session / deny), mode names (ask / yolo / deny). Grep the constants;
   do not retype them.
2. **Grouping and replay.** Tool activity is grouped by modron-view's
   ActivityTracker (one summary line per turn, plus an expandable detail
   panel). Transcripts render replay() / TranscriptEntry order. No target
   reimplements grouping or replay.
3. **Interaction semantics.** Submit sends the task; interrupt aborts the
   active run; approvals resolve on four decisions (allow once, allow all,
   allow <tool> for session, deny), with allow-all sticky for the rest of the
   run and allow-tool sticky for the session; text typed while an approval
   is pending denies it and steers the model; Esc backs out one screen; type-to-filter filters,
   and Esc clears the filter before closing; a model switch pins the model AND
   follows the provider; config changes apply to future turns only.
4. **Status surface.** These facts are visible at all times: connection state,
   current model and provider, cumulative tokens (and cache %), turn and tool
   counts, approval mode, running or idle.
5. **Streaming.** Assistant text streams into a visible in-flight buffer;
   reasoning streams only when the user opted in; buffers commit to history at
   TurnDone and clear on abort.
6. **State mapping.** Every protocol event has one defined effect, as documented
   in modron-protocol (Snapshot resets, Delta appends, Tool updates the tracker,
   ApprovalRequested blocks on a decision, ConfigChanged updates labels).

### Normative divergence table (terminal target vs web target)

| Concern | Terminal target (`modron-app-tui`) | Web target (`app/src/web.rs`) |
|---|---|---|
| Input | Terminal keys (Esc, Ctrl+T, Shift+Tab, Ctrl+J newline, Ctrl+V image paste, `!` and `!!` shell passthrough) | Mouse and native shortcuts; a stop control instead of Esc; an attach control for images |
| Scrollback and selection | Alt screen; PgUp/PgDn/Home/End scroll; terminal selection; wraps at terminal width | Wheel and native scrolling; reflows with the window (content model stays width-independent) |
| Approval surface | Inline status strip, y / a / s / n keys; typing text and Enter denies and steers | Strip with buttons; the composer steers the same way |
| Live todo list | The newest plan sits over the composer as "Plan n/m" and its items with coloured marks; past six items it folds finished ones into one row and the tail into "N more" (`modron_mobile_core::view::todo_rows`, `app/src/chat.rs` `todo_token`); hidden once every item is done and the run has ended | Not shown; the plan stays in the transcript |
| Committed tool groups | Each call is a titled block (`modron_view::tool_block_title`: mark, tool, what it acted on, nonzero exit, time); bash and failed calls preview three dim output lines with a "more lines" fold, other calls a line count; a bash call that changed files also shows a folded per-file diff under its title (the tool appends a `files changed by this command:` section to its result; `modron_view::fill_tool_output` turns it into the block's change rows); groups over eight calls keep their summary line and show failures and the last three (`app/src/chat.rs` `tool_blocks`) | One collapsed summary row per group |
| Tool detail panel | Ctrl+T panel, Up/Down to move a row | Tap on the turn summary toggles it |
| Theming | ANSI palette, Oculus tokens | System appearance, semantic roles mapped to browser colors |
| Platform chrome | None (fullscreen terminal) | Browser chrome |
| Remote-control registration | `/remote-control <bridge-url>` slash command, prints the share URL | The same command, from the slash popup or the share control |
| Transcript turns | A `●` mark before assistant text (later lines indented under it), a blank line before each task after the first, the task bold on a shaded band, and assistant text that came before tool calls in its turn dim and italic (narration); committed assistant markdown is drawn by `app/src/md.rs` (headings bold, inline bold/italic/code as runs, aligned tables, code lines in the info colour, fences hidden) and wrapped to the terminal width with hanging indents under `●`, bullets, numbers and quote bars; table cells wrap inside their columns, and a table whose columns cannot fit becomes one `Header: value` block per row | A task is a card and assistant text is prose blocks |
| First run | Until a theme is saved, the welcome adds a row naming `/theme` and `/help` | The welcome stays title, tagline and model; Settings holds the theme row |
| Presentation of per-turn meta | One dim footer line after each user turn (`7.3s · 19k tok · cache 55% · $0.08 this turn`), plus a `model:` row only when the model changed; per-call figures are in the Ctrl+T panel | Set by the web view in app/src/chat.rs; the words are the shared ones |
| Chat chrome | Ruled composer with a `>` prompt glyph, drawn plain (no band, reverse or underline on its rows; the cursor shows focus, `app/src/plain.rs`); one segmented colour status bar (live state, model and usage, provider and connection, hint; no server address) and openers docked under it; fallback warnings in bold yellow; Enter sends; `esc to interrupt` hint | Top bar (sessions, title and connection state with a details row, settings, help), status strip above a bordered composer, send / stop / queue / attach buttons; the Esc hint is not shown |
| Connection loss | Status word `reconnecting` while the driver retries; no retry key (Esc leaves) | The same word in a banner with a `retry now` button |
| Confirmations | Inline question with y / n keys | Modal dialog with the same two words as buttons |
| Credentials rows | Enter does the row's default; `k` opens key entry; `d` signs out; the selected row's hint names what each key does on that row; the sign-in panel ends with `esc goes back to the list` while it waits | `sign in` and `api key` buttons on a row that can sign in; no key hints |
| Help | General, Commands and Shortcuts tabs | General and Commands only (the shortcuts are terminal keys) |
| Empty session | Welcome banner lines | One empty-state block with the same title, tagline and model line |
| Push notifications | None (a terminal has no push service) | "notify this device" row in settings, web push through the bridge |
| Cloud runs and vault keys (owner, bridge-served) | None: no Cloud entry, `/cloud` not offered, key entry stays on the session socket | Cloud screen from the portal list and `/cloud`; key rows write to the vault over HTTPS |

Divergence covers PRESENTATION and KEYS only. The words, the states, the
ordering and the semantics do not diverge. A row not listed here must match.

### Process rules for agents

1. When you change user-visible copy, grouping or state mapping, change the
   shared source (modron-view, mobile/rust-core, modron-protocol), then grep
   `app/` for the affected strings or behavior and update both targets in the
   same commit, with tests for both.
2. Never duplicate a format function or grouping rule locally; import it from
   modron-view or mobile/rust-core. If it needs to change, change it there.
3. A new interactive affordance lands in both targets in the same increment,
   or gets an explicit row in the divergence table in the same commit. No
   silent one-sided features.
4. New protocol events get a defined effect documented in modron-protocol's doc
   comment before any target renders them.
5. Regression tests guard the invariants: the app's Rust tests assert AppState
   and terminal-view projections, and `app/web-test.js` checks the web target.
   Add the equivalent wherever a new target lands.
6. Do not add a third client. A new client is a new target of `app/`.
7. Comments in app/ and mobile/rust-core that cite crates/modron-tui paths are
   history references (commit `0ac5423`); do not mass-edit them.
