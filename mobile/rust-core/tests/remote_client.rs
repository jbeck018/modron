//! Integration tests: a scripted in-process WebSocket server on
//! 127.0.0.1:0 drives the client through the whole protocol surface —
//! handshake, attach/snapshot folding, live streaming + commit, approval,
//! interrupt, disconnect/reconnect resume.

use futures_util::{SinkExt, StreamExt};
use modron_mobile_core::{ClientError, ConnectOptions, KeepaliveConfig, RemoteClient};
use modron_protocol::{
    ConfigPatch, Decision, Frame, LiveState, Payload, PlanDecision, WireDelta, WireToolActivity,
    PROTOCOL_VERSION,
};
use modron_view::{ToolEvent, TranscriptEntry};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{accept_async, WebSocketStream};
use uuid::Uuid;

type Ws = WebSocketStream<TcpStream>;

async fn bind_server() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.expect("bind")
}

async fn url_of(listener: &TcpListener) -> String {
    format!("ws://{}", listener.local_addr().expect("addr"))
}

async fn accept_ws(listener: &TcpListener) -> Ws {
    let (stream, _) = listener.accept().await.expect("accept");
    accept_async(stream).await.expect("ws accept")
}

/// Read the next text frame (skipping ping/pong control frames).
async fn read_frame(ws: &mut Ws) -> Frame {
    loop {
        let msg = ws.next().await.expect("server: socket closed mid-script");
        match msg.expect("server: read error") {
            WsMessage::Text(json) => {
                return serde_json::from_str(&json).expect("server: bad frame json")
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            other => panic!("server: unexpected non-text frame: {other:?}"),
        }
    }
}

async fn send_frame(ws: &mut Ws, frame: &Frame) {
    let json = serde_json::to_string(frame).expect("server: encode");
    ws.send(WsMessage::Text(json.into()))
        .await
        .expect("server: send");
}

/// Server-side handshake: read hello, verify protocol, send welcome.
async fn greet(ws: &mut Ws) {
    greet_with_version(ws, "0.1.2").await;
}

/// [`greet`] with a chosen server version in the welcome.
async fn greet_with_version(ws: &mut Ws, version: &str) {
    let hello = read_frame(ws).await;
    match hello.payload {
        Payload::Hello {
            client,
            protocol,
            token,
        } => {
            assert_eq!(client, "modron-mobile");
            assert_eq!(protocol, PROTOCOL_VERSION);
            assert_eq!(token, None);
        }
        other => panic!("expected hello, got {other:?}"),
    }
    send_frame(
        ws,
        &Frame::event(
            None,
            0,
            Payload::Welcome {
                server_version: version.into(),
                protocol: PROTOCOL_VERSION,
                commands: Vec::new(),
            },
        ),
    )
    .await;
}

fn session_id() -> Uuid {
    Uuid::new_v4()
}

fn text_delta(text: &str, seq: u64, session: Uuid) -> Frame {
    Frame::event(
        Some(session),
        seq,
        Payload::Delta {
            delta: WireDelta::Text {
                text: text.to_string(),
            },
        },
    )
}

fn snapshot_frame(
    session: Uuid,
    last_seq: u64,
    events: Vec<modron_types::SessionEvent>,
    live: LiveState,
) -> Frame {
    Frame::event(
        Some(session),
        last_seq,
        Payload::Snapshot {
            session_id: session,
            last_seq,
            events,
            live,
        },
    )
}

fn entry_texts(client: &RemoteClient) -> Vec<String> {
    client
        .state()
        .history
        .iter()
        .map(|row| row.lines.join("\n"))
        .collect()
}

async fn wait_for(
    client: &RemoteClient,
    cond: impl Fn(&modron_mobile_core::ViewModelSnapshot) -> bool,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let snap = client.state();
        if cond(&snap) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting; last error: {:?}, last note: {:?}, turns: {}, tools: {}, undecodable: {}, running: {}, tool_lines: {:?}, tool_detail: {:?}",
            snap.last_error,
            snap.last_note,
            snap.turns_completed,
            snap.tool_calls_total,
            client.undecodable_frames(),
            snap.running,
            snap.tool_lines,
            snap.tool_detail
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Connect is fire-and-forget: wait for the background handshake.
async fn wait_connected(client: &RemoteClient) {
    wait_for(client, |snap| snap.connection_label == "connected").await;
}

/// Attach is fire-and-forget: wait for the snapshot fold to land.
async fn wait_attached(client: &RemoteClient, session: Uuid) {
    wait_for(client, |snap| snap.session_id == Some(session)).await;
}

async fn connect_client(url: &str) -> RemoteClient {
    let client = RemoteClient::connect(url, None).expect("connect accepted");
    wait_connected(&client).await;
    client
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn handshake_attach_snapshot_folds_the_full_state() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let events = vec![modron_types::SessionEvent::Task {
        text: "read a.rs".into(),
    }];

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let attach = read_frame(&mut ws).await;
        match attach.payload {
            Payload::Attach {
                session_id: id,
                last_seq,
            } => {
                assert_eq!(id, session);
                assert_eq!(last_seq, 0, "first attach wants the full replay");
            }
            other => panic!("expected attach, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                3,
                events.clone(),
                LiveState {
                    running: true,
                    streaming_text: "partial".into(),
                    streaming_reasoning: "thinking".into(),
                    model: "gpt-5.6-sol".into(),
                    provider: "openai-compat".into(),
                    ..LiveState::default()
                },
            ),
        )
        .await;
        // Phase 2 (after the client opts in and sends the flush marker):
        // a fresh snapshot whose live reasoning buffer now seeds.
        let marker = read_frame(&mut ws).await;
        assert!(matches!(marker.payload, Payload::SetConfig { .. }));
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                4,
                events,
                LiveState {
                    running: true,
                    streaming_text: "partial".into(),
                    streaming_reasoning: "thinking".into(),
                    model: "gpt-5.6-sol".into(),
                    provider: "openai-compat".into(),
                    ..LiveState::default()
                },
            ),
        )
        .await;
        // Hold the socket open until the client finishes.
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    assert!(client.is_connected());
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    let snap = client.state();
    assert_eq!(snap.session_id, Some(session));
    assert_eq!(snap.connection_label, "connected");
    assert_eq!(snap.server_version, "0.1.2");
    assert!(snap.running);
    assert_eq!(snap.running_label, "running");
    assert_eq!(snap.streaming_text, "partial");
    // Reasoning is opt-in (invariant 5): the snapshot's live reasoning
    // buffer stays hidden while the user is opted out.
    assert!(!snap.show_reasoning);
    assert_eq!(snap.streaming_reasoning, "");
    assert_eq!(snap.model, "gpt-5.6-sol");
    assert_eq!(snap.provider, "openai-compat");
    assert_eq!(snap.status_line, "gpt-5.6-sol · 0 tok · ask");
    // Snapshot replay became history + one drained batch.
    let entries = client.take_new_entries();
    assert_eq!(entries.len(), 1, "the task echo row");
    assert!(matches!(entries[0], TranscriptEntry::Task { .. }));
    assert_eq!(entry_texts(&client), vec!["❯ read a.rs"]);
    assert_eq!(snap.last_seq, 3);

    // Opt in, signal the server (an empty patch doubles as the marker),
    // and the next snapshot's reasoning buffer seeds.
    client.set_show_reasoning(true);
    client
        .set_config(ConfigPatch::default())
        .expect("send the flush marker");
    wait_for(&client, |snap| !snap.streaming_reasoning.is_empty()).await;
    let snap = client.state();
    assert!(snap.show_reasoning);
    assert_eq!(snap.streaming_reasoning, "thinking");
    assert_eq!(snap.streaming_text, "partial");

    server.abort();
}

#[tokio::test]
async fn live_streaming_commits_on_turn_done() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                0,
                vec![],
                LiveState {
                    running: true,
                    ..LiveState::default()
                },
            ),
        )
        .await;
        // A live run: task echo, tool activity, streaming text, usage.
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::Event {
                    event: modron_types::SessionEvent::Task {
                        text: "count the files".into(),
                    },
                },
            ),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                2,
                Payload::Tool {
                    activity: WireToolActivity::Start {
                        name: "glob".into(),
                        call_id: None,
                    },
                },
            ),
        )
        .await;
        send_frame(&mut ws, &text_delta("There are ", 3, session)).await;
        send_frame(&mut ws, &text_delta("42 files.", 4, session)).await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                5,
                Payload::Tool {
                    activity: WireToolActivity::Done {
                        name: "glob".into(),
                        is_error: false,
                        bytes: 2150,
                        call_id: None,
                    },
                },
            ),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                6,
                Payload::Event {
                    event: modron_types::SessionEvent::Usage {
                        model: "m".into(),
                        usage: modron_types::Usage {
                            input_tokens: 75,
                            output_tokens: 25,
                            cached_input_tokens: 50,
                        },
                    },
                },
            ),
        )
        .await;
        // Wait for a client frame (the detach signal) before ending the
        // turn, so the mid-run assertions are deterministic.
        let _signal = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                7,
                Payload::TurnDone {
                    summary: modron_protocol::WireRunSummary {
                        session_id: session,
                        answer: "There are 42 files.".into(),
                        turns: 1,
                        tool_calls: 1,
                        usage: modron_types::Usage::default(),
                        models_used: vec!["m".into()],
                    },
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    client.take_new_entries(); // drain the empty snapshot

    // Mid-run, fully deterministic: the task row committed, the tool is
    // done, and the answer is still streaming.
    loop {
        let snap = client.state();
        if snap.streaming_text == "There are 42 files."
            && snap.tool_lines.len() == 1
            && snap.tool_lines[0].starts_with("✓ glob — 2.1 KB")
        {
            break;
        }
        client.take_new_entries();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mid = client.state();
    assert_eq!(
        mid.turn_summary_line.as_deref(),
        Some("⏺ 1 tool · glob"),
        "the live strip's collapsed line, pre-commit"
    );
    assert!(mid.running);
    client
        .detach()
        .expect("detach doubles as the end-turn signal");

    // After TurnDone: text committed exactly once, tool summary landed,
    // view idle.
    loop {
        if !client.state().running {
            break;
        }
        client.take_new_entries();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let mut texts: Vec<String> = entry_texts(&client);
    // The turn footer closes the turn; its time is the live wall clock.
    let footer = texts.pop().expect("a footer row");
    assert!(
        footer.ends_with("100 tok \u{b7} cache 67% this turn"),
        "one footer per user turn: {footer}"
    );
    assert_eq!(
        texts,
        vec![
            "❯ count the files",
            "⏺ 1 tool · glob",
            "There are 42 files.",
        ],
        "task echo, grouped tool strip at turn end, committed answer"
    );
    let done = client.state();
    assert_eq!(done.streaming_text, "", "buffer cleared at commit");
    assert!(done.tool_lines.is_empty(), "strip cleared at turn end");
    assert_eq!(done.turns_completed, 1);
    assert_eq!(done.tool_calls_total, 1);
    assert_eq!(done.cumulative_tokens, 100);
    assert_eq!(done.session_cache_pct.map(|p| p.round()), Some(67.0));
    assert_eq!(done.running_label, "idle");

    server.abort();
}

#[tokio::test]
async fn approval_pending_then_resolved() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::ApprovalRequested {
                    request_id: "req-9".into(),
                    call: modron_types::ToolCall {
                        id: "c1".into(),
                        name: "edit".into(),
                        arguments: serde_json::json!({"path": "a.rs", "change": "fix"}),
                    },
                    agent: None,
                    deadline_ms: None,
                },
            ),
        )
        .await;
        let approve = read_frame(&mut ws).await;
        match approve.payload {
            Payload::Approve {
                request_id,
                decision,
            } => {
                assert_eq!(request_id, "req-9");
                assert_eq!(decision, Decision::AllowOnce);
            }
            other => panic!("expected approve, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                2,
                Payload::ApprovalResolved {
                    request_id: "req-9".into(),
                    decision: Decision::AllowOnce,
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    // The approval surfaces with the shared labels and a one-line summary.
    loop {
        if client.state().pending_approval.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let snap = client.state();
    let approval = snap.pending_approval.as_ref().expect("pending");
    assert_eq!(approval.request_id, "req-9");
    assert_eq!(approval.tool, "edit");
    assert!(approval.args_summary.contains("a.rs"));
    let labels: Vec<String> = approval.options.iter().map(|o| o.label.clone()).collect();
    assert_eq!(
        labels,
        vec!["allow once", "allow all", "allow edit for session", "deny"]
    );

    let taken = client.take_pending_approval().expect("take drains");
    assert_eq!(taken.request_id, "req-9");
    assert!(
        client.take_pending_approval().is_none(),
        "second take is empty"
    );

    // Approve: the wire echo clears the rest of the state.
    client
        .approve("req-9", Decision::AllowOnce)
        .expect("send approve");
    while let Some(a) = client.state().pending_approval {
        assert_eq!(a.request_id, "req-9");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(client.state().pending_approval.is_none());

    server.abort();
}

/// A run that started while this client was attached: its first live frame
/// is an approval request, with no delta and no snapshot saying it runs. The
/// session is still running (it waits on the approval), so a message must be
/// a steer, not a submit (which the server refuses as busy).
#[tokio::test]
async fn approval_wait_without_a_delta_still_steers() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::ApprovalRequested {
                    request_id: "req-7".into(),
                    call: modron_types::ToolCall {
                        id: "c7".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "ls"}),
                    },
                    agent: None,
                    deadline_ms: None,
                },
            ),
        )
        .await;
        let sent = read_frame(&mut ws).await;
        match sent.payload {
            Payload::Steer { session_id, text } => {
                assert_eq!(session_id, session);
                assert_eq!(text, "use the staging db");
            }
            other => panic!("expected steer, got {other:?}"),
        }
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    loop {
        if client.state().pending_approval.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        client.state().running,
        "an approval wait is a running session"
    );
    client
        .send_message("use the staging db")
        .expect("send_message");
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the server saw the frame")
        .expect("server task");
}

/// "Type to deny and steer": the pending approval is denied, then the text
/// goes to the model as a steer, in that order.
#[tokio::test]
async fn deny_and_steer_denies_the_pending_approval_then_steers() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::ApprovalRequested {
                    request_id: "req-5".into(),
                    call: modron_types::ToolCall {
                        id: "c5".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "rm -rf build"}),
                    },
                    agent: None,
                    deadline_ms: None,
                },
            ),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Approve {
                request_id,
                decision,
            } => {
                assert_eq!(request_id, "req-5");
                assert_eq!(decision, Decision::Deny);
            }
            other => panic!("expected the deny first, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::Steer { session_id, text } => {
                assert_eq!(session_id, session);
                assert_eq!(text, "keep build/, clean dist/ instead");
            }
            other => panic!("expected the steer second, got {other:?}"),
        }
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    loop {
        if client.state().pending_approval.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    client
        .deny_and_steer("keep build/, clean dist/ instead")
        .expect("deny and steer");
    assert!(
        client.state().pending_approval.is_none(),
        "the denial clears the strip at once"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the server saw both frames")
        .expect("server task");
}

#[tokio::test]
async fn interrupt_aborts_and_discards_the_buffer() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                0,
                vec![],
                LiveState {
                    running: true,
                    ..LiveState::default()
                },
            ),
        )
        .await;
        send_frame(&mut ws, &text_delta("half a thought", 1, session)).await;
        let interrupt = read_frame(&mut ws).await;
        match interrupt.payload {
            Payload::Interrupt { session_id: id } => assert_eq!(id, session),
            other => panic!("expected interrupt, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::event(Some(session), 2, Payload::TurnAborted {}),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    assert!(client.state().running);

    loop {
        if client.state().streaming_text == "half a thought" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    client.interrupt(session).expect("send interrupt");
    loop {
        if !client.state().running {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let snap = client.state();
    assert_eq!(snap.streaming_text, "", "aborted buffer discards");
    assert!(snap.last_error.is_none(), "a clean abort is not an error");
    let committed: Vec<String> = entry_texts(&client);
    assert!(
        !committed.iter().any(|t| t.contains("half a thought")),
        "aborted streaming text never commits"
    );

    server.abort();
}

#[tokio::test]
async fn disconnect_then_reconnect_resumes_from_last_seq() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let persisted = vec![
        modron_types::SessionEvent::Task {
            text: "deploy the thing".into(),
        },
        modron_types::SessionEvent::Usage {
            model: "m".into(),
            usage: modron_types::Usage {
                input_tokens: 1000,
                output_tokens: 100,
                cached_input_tokens: 500,
            },
        },
    ];

    let server = tokio::spawn(async move {
        // First connection: handshake, attach, snapshot(seq 2), then drop.
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                2,
                persisted.clone(),
                LiveState {
                    cumulative_usage: modron_types::Usage {
                        input_tokens: 1000,
                        output_tokens: 100,
                        cached_input_tokens: 500,
                    },
                    ..LiveState::default()
                },
            ),
        )
        .await;
        // The client waits for the close; drop the socket abruptly.
        drop(ws);

        // Second connection: the client re-attaches from its last seq and
        // receives the full replayable log (persisted + missed events).
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let attach = read_frame(&mut ws).await;
        match attach.payload {
            Payload::Attach { last_seq, .. } => {
                assert_eq!(last_seq, 2, "resume from the seq seen before the drop");
            }
            other => panic!("expected attach, got {other:?}"),
        }
        let mut full_log = persisted;
        full_log.push(modron_types::SessionEvent::Task {
            text: "again".into(),
        });
        full_log.push(modron_types::SessionEvent::Usage {
            model: "m".into(),
            usage: modron_types::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: 0,
            },
        });
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                5,
                full_log,
                LiveState {
                    cumulative_usage: modron_types::Usage {
                        input_tokens: 1010,
                        output_tokens: 105,
                        cached_input_tokens: 500,
                    },
                    ..LiveState::default()
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("first attach");
    wait_attached(&client, session).await;
    assert_eq!(client.state().cumulative_tokens, 1100);
    assert_eq!(
        client.take_new_entries().len(),
        2,
        "task + turn footer rows"
    );

    client.disconnect();
    client.wait_closed().await;
    let snap = client.state();
    assert_eq!(snap.connection_label, "disconnected");
    assert_eq!(snap.last_seq, 2, "seq advanced past the snapshot");

    client.reconnect(&url, session, None).expect("reconnect");
    wait_connected(&client).await;
    wait_attached(&client, session).await;
    assert_eq!(client.state().connection_label, "connected");
    assert_eq!(client.state().cumulative_tokens, 1115, "no double count");
    let texts = entry_texts(&client);
    assert_eq!(texts.len(), 4, "snapshot replay rebuilt the transcript");
    assert_eq!(client.take_new_entries().len(), 4, "full replay batch");
    assert!(
        texts[3].starts_with("15 tok"),
        "missed usage note: {texts:?}"
    );

    server.abort();
}

#[tokio::test]
async fn protocol_mismatch_fails_the_handshake() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _hello = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &Frame::event(
                None,
                0,
                Payload::Welcome {
                    server_version: "future".into(),
                    protocol: PROTOCOL_VERSION + 1,
                    commands: Vec::new(),
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    // The mismatch surfaces asynchronously now: the background handshake
    // fails into the state instead of the connect call.
    let client = RemoteClient::connect(&url, None).expect("connect accepted");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let snap = client.state();
        if let Some(err) = &snap.last_error {
            assert!(err.contains("protocol mismatch"), "{err}");
            assert!(err.contains("server v2, client v1"), "{err}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the mismatch"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    server.abort();
}

#[tokio::test]
async fn config_changed_updates_labels_and_list_sessions_folds() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        // Answer list_sessions with two rows.
        let list = read_frame(&mut ws).await;
        match list.payload {
            Payload::ListSessions {} => {}
            other => panic!("expected list_sessions, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::request(
                list.id.expect("correlated reply carries the id"),
                Payload::Sessions {
                    sessions: vec![modron_protocol::SessionMetaWire {
                        forked_from: None,
                        task_branch: None,
                        task_state: None,
                        working_dir: None,
                        id: session,
                        title: "deploy the thing".into(),
                        created_at: "2026-11-09T00:00:00Z".into(),
                        updated_at: "2026-11-09T01:00:00Z".into(),
                        message_count: 4,
                    }],
                },
            ),
        )
        .await;
        // Model switch parity: the patch sends the model only; the server
        // follows the provider through the catalog (2026-11-12 audit fix).
        let set_config = read_frame(&mut ws).await;
        match set_config.payload {
            Payload::SetConfig { patch } => {
                assert_eq!(patch.model.as_deref(), Some("claude-opus-5"));
                assert_eq!(
                    patch.provider, None,
                    "the client must not pin the stale provider"
                );
            }
            other => panic!("expected set_config, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::event(
                None,
                0,
                Payload::ConfigChanged {
                    patch: ConfigPatch {
                        model: Some("claude-opus-5".into()),
                        provider: Some("anthropic".into()),
                        approval_mode: Some(modron_protocol::ApprovalModeWire::ApproveAll),
                        ..ConfigPatch::default()
                    },
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    client.list_sessions().expect("send list");
    wait_for(&client, |snap| !snap.sessions.is_empty()).await;
    let sessions = client.state().sessions;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title, "deploy the thing");

    client
        .select_model("claude-opus-5")
        .expect("send select_model");
    loop {
        if client.state().model == "claude-opus-5" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let snap = client.state();
    assert_eq!(snap.provider, "anthropic");
    assert_eq!(snap.approval_mode_label, "yolo");
    assert!(snap.status_line.ends_with(" · yolo"));

    server.abort();
}

#[tokio::test]
async fn commands_after_disconnect_fail_with_closed() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        // Let the client finish its background handshake before the drop:
        // an instant RST can otherwise outrun the welcome read.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(ws); // close abruptly: the run loop sees the reset
    });

    let client = connect_client(&url).await;
    client.wait_closed().await;
    let err = client.submit(Some(session), "hi").expect_err("closed");
    assert!(matches!(err, ClientError::Closed), "{err}");
    let cause = client.state().last_error.expect("cause recorded");
    assert!(
        cause.contains("closed") || cause.contains("reset"),
        "cause recorded: {cause}"
    );
    server.abort();
}

#[tokio::test]
async fn snapshot_seeds_live_tools_and_subagents() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                1,
                vec![],
                LiveState {
                    running: true,
                    turn_tools: vec![ToolEvent {
                        name: "read".into(),
                        bytes: Some(64),
                        is_error: false,
                        done: true,
                        call_id: None,
                        ..Default::default()
                    }],
                    subagents: vec![modron_protocol::WireSwarmRow {
                        id: "a1".into(),
                        label: "explore".into(),
                        turns: 2,
                        tokens: 500,
                        last_tool: Some("grep".into()),
                        done: None,
                        state: modron_types::AgentState::Running,
                        agent: None,
                        parent_id: None,
                        session_id: None,
                        task: None,
                    }],
                    ..LiveState::default()
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    let snap = client.state();
    assert_eq!(snap.tool_lines, vec!["✓ read — 64 B"]);
    assert_eq!(
        snap.subagent_rows,
        vec!["⏵ explore · 2 turns · 500 tok · now grep"]
    );
    assert_eq!(snap.turn_summary_line.as_deref(), Some("⏺ 1 tool · read"));

    server.abort();
}

// The share URL surfaces in the note (desktop parity): the TSX renders
// last_note in the chat scrollback, so /remote-control can show it.
#[tokio::test]
async fn remote_control_started_lands_in_the_note() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let share_url = "https://bridge.example.com/s/xyz";
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::RemoteControlStarted {
                    url: share_url.into(),
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    wait_for(&client, |snap| snap.last_note.is_some()).await;
    let note = client.state().last_note.expect("note");
    assert!(
        note.contains("remote-control live")
            && note.contains(share_url)
            && note.contains("open on any device"),
        "note names the share URL: {note}"
    );

    server.abort();
}

/// `auth_remove` puts the provider on the wire; the correlated note and the
/// refreshed auth rows fold into the snapshot (the row returns to
/// "not configured").
#[tokio::test]
async fn auth_remove_sends_the_provider_and_folds_the_refreshed_rows() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let request = read_frame(&mut ws).await;
        match &request.payload {
            Payload::AuthRemove {
                session_id,
                provider,
            } => {
                assert_eq!(*session_id, session, "the frame names the session");
                assert_eq!(provider, "anthropic", "the frame names the provider");
            }
            _ => panic!("expected an auth_remove frame"),
        }
        send_frame(
            &mut ws,
            &Frame {
                id: request.id,
                session: None,
                seq: 0,
                role: None,
                payload: Payload::Note {
                    text: "Anthropic (Claude): sign-in tokens removed".into(),
                },
            },
        )
        .await;
        send_frame(
            &mut ws,
            &Frame {
                id: None,
                session: None,
                seq: 0,
                role: None,
                payload: Payload::AuthProviders {
                    rows: vec![modron_protocol::AuthProviderWire {
                        id: "anthropic".into(),
                        label: "Anthropic (Claude)".into(),
                        status: "not configured".into(),
                        oauth_capable: true,
                    }],
                    setup: None,
                },
            },
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client
        .auth_remove(session, "anthropic")
        .expect("auth_remove sent");
    wait_for(&client, |snap| {
        snap.last_note.is_some() && !snap.providers.is_empty()
    })
    .await;
    let snap = client.state();
    let note = snap.last_note.expect("note");
    assert!(note.contains("sign-in tokens removed"), "note: {note}");
    let row = snap
        .providers
        .iter()
        .find(|row| row.id == "anthropic")
        .expect("anthropic row folded");
    assert_eq!(row.status, "not configured");

    server.abort();
}

// Parity invariant 5 end to end: reasoning deltas are dropped while
// show_reasoning is off (the default) and stream once opted in; the
// snapshot-seeded live reasoning buffer follows the same gate.
#[tokio::test]
async fn reasoning_deltas_stream_only_when_opted_in() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        // A live half already carrying reasoning: must NOT surface while
        // the user is opted out.
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                0,
                vec![],
                LiveState {
                    running: true,
                    streaming_reasoning: "seeded thought".into(),
                    ..LiveState::default()
                },
            ),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::Delta {
                    delta: WireDelta::Reasoning {
                        text: "dropped ".into(),
                    },
                },
            ),
        )
        .await;
        // Wait for the opt-in to apply before streaming more, so the
        // assertions are deterministic.
        loop {
            let frame = read_frame(&mut ws).await;
            if matches!(frame.payload, Payload::SetConfig { .. }) {
                break;
            }
        }
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                2,
                Payload::Delta {
                    delta: WireDelta::Reasoning {
                        text: "kept".into(),
                    },
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    // Give the dropped delta time to arrive (it must not surface).
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let snap = client.state();
    assert!(!snap.show_reasoning, "default off");
    assert_eq!(
        snap.streaming_reasoning, "",
        "snapshot seed and live deltas stay hidden while opted out"
    );

    // Opt in (no wire payload for it — a local preference), the live
    // buffer is still empty because the earlier delta was dropped.
    client.set_show_reasoning(true);
    // An empty config patch doubles as the flush marker: it tells the
    // scripted server the opt-in above has applied (the pattern the
    // detach-as-signal test uses), so the next delta must land.
    client
        .set_config(ConfigPatch::default())
        .expect("send the flush marker");
    loop {
        if client.state().streaming_reasoning == "kept" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(client.state().show_reasoning);

    server.abort();
}

/// Wait up to 2s for the server side of a socket to observe the client's
/// close (a close frame, end of stream, or a reset). Text frames sent
/// before the close are skipped.
async fn expect_closed(ws: &mut Ws, who: &str) {
    let deadline = std::time::Duration::from_secs(2);
    let observed = tokio::time::timeout(deadline, async {
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(_) | WsMessage::Ping(_) | WsMessage::Pong(_))) => continue,
                _ => return,
            }
        }
    })
    .await;
    assert!(observed.is_ok(), "{who}: socket still open after 2s");
}

#[tokio::test]
async fn disconnect_closes_the_socket_on_the_server() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        expect_closed(&mut ws, "after disconnect").await;
    });

    let client = connect_client(&url).await;
    client.disconnect();
    client.wait_closed().await;
    assert_eq!(client.state().connection_label, "disconnected");
    server.await.expect("server task");
}

#[tokio::test]
async fn connecting_again_tears_down_the_previous_connection() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut first = accept_ws(&listener).await;
        greet(&mut first).await;
        // The second connect must retire the first socket by itself.
        let mut second = accept_ws(&listener).await;
        greet(&mut second).await;
        expect_closed(&mut first, "superseded connection").await;
        // Exactly one live connection: the second carries the attach.
        let attach = read_frame(&mut second).await;
        assert!(matches!(attach.payload, Payload::Attach { .. }));
        // Keep the second socket open until the client has checked.
        let _ = done_rx.await;
    });

    let client = connect_client(&url).await;
    client
        .reconnect(&url, session, None)
        .expect("second connect");
    wait_connected(&client).await;
    assert_eq!(client.state().connection_label, "connected");
    let _ = done_tx.send(());
    server.await.expect("server task");
}

#[tokio::test]
async fn stale_handshake_cannot_replace_the_newer_connection() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (stale_go_tx, stale_go_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        // Stale socket: accepted, but its welcome is held back.
        let mut stale = accept_ws(&listener).await;
        let _ = ready_tx.send(());
        // Fresh socket: greeted straight away.
        let mut fresh = accept_ws(&listener).await;
        greet_with_version(&mut fresh, "fresh").await;
        // Once the client is connected on the fresh socket, the late
        // welcome lands on the stale one.
        stale_go_rx.await.expect("client signal");
        send_frame(
            &mut stale,
            &Frame::event(
                None,
                0,
                Payload::Welcome {
                    server_version: "stale".into(),
                    protocol: PROTOCOL_VERSION,
                    commands: Vec::new(),
                },
            ),
        )
        .await;
        expect_closed(&mut stale, "stale handshake").await;
        // Keep the fresh socket open until the client has checked.
        let _ = done_rx.await;
    });

    let client = RemoteClient::connect(&url, None).expect("connect accepted");
    ready_rx.await.expect("stale socket accepted");
    client
        .reconnect(&url, session, None)
        .expect("reconnect supersedes the stale handshake");
    wait_connected(&client).await;
    assert_eq!(client.state().server_version, "fresh");
    stale_go_tx.send(()).expect("server signal");

    // Give the stale handshake time to complete; it must change nothing.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let snap = client.state();
    assert_eq!(snap.connection_label, "connected");
    assert_eq!(snap.server_version, "fresh");
    let _ = done_tx.send(());
    server.await.expect("server task");
}

// ---------------------------------------------------------------------------
// LJ: connect deadline, keepalive, counters, undecodable frames, approval
// queue, insecure toggle.
// ---------------------------------------------------------------------------

fn lj_options(connect_ms: u64, ping_ms: u64, idle_ms: u64) -> ConnectOptions {
    ConnectOptions {
        allow_insecure: false,
        connect_timeout: std::time::Duration::from_millis(connect_ms),
        keepalive: KeepaliveConfig {
            ping_every: std::time::Duration::from_millis(ping_ms),
            idle_timeout: std::time::Duration::from_millis(idle_ms),
        },
    }
}

fn lj_call(id: &str, name: &str, path: &str) -> modron_types::ToolCall {
    modron_types::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: serde_json::json!({ "path": path }),
    }
}

#[tokio::test]
async fn connect_deadline_reports_a_clear_error_when_no_welcome_arrives() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;

    // Accept, read the hello, then go silent: no welcome ever.
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _hello = read_frame(&mut ws).await;
        let _ = ws.next().await;
    });

    let client = RemoteClient::connect_with_options(&url, None, lj_options(200, 30_000, 90_000))
        .expect("connect accepted");
    wait_for(&client, |snap| snap.last_error.is_some()).await;
    let snap = client.state();
    assert_eq!(snap.connection_label, "disconnected");
    let error = snap.last_error.expect("error");
    assert!(error.contains("timed out"), "clear timeout error: {error}");
    server.abort();
}

#[tokio::test]
async fn silent_connection_is_dropped_after_the_idle_timeout() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        // Pings arrive and go unanswered; the client then closes the socket.
        let mut saw_ping = false;
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(json))) => {
                    let frame: Frame = serde_json::from_str(&json).expect("frame");
                    if matches!(frame.payload, Payload::Ping {}) {
                        saw_ping = true;
                    }
                }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
        assert!(saw_ping, "keepalive ping must be sent while connected");
    });

    let client = RemoteClient::connect_with_options(&url, None, lj_options(5_000, 50, 300))
        .expect("connect accepted");
    wait_connected(&client).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    wait_for(&client, |snap| snap.connection_label == "disconnected").await;
    let error = client.state().last_error.expect("drop reason");
    assert!(error.contains("no frames"), "drop reason: {error}");
    assert!(
        client.attach(session, 0).is_err(),
        "commands fail once dropped"
    );
    server.await.expect("server script");
}

#[tokio::test]
async fn answered_keepalive_pings_keep_a_quiet_connection_alive() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        // Answer every ping with a pong (what the real server does).
        loop {
            let frame = read_frame(&mut ws).await;
            if let Payload::Ping {} = frame.payload {
                send_frame(
                    &mut ws,
                    &Frame {
                        id: frame.id,
                        session: None,
                        seq: 0,
                        role: None,
                        payload: Payload::Pong {},
                    },
                )
                .await;
            }
        }
    });

    let client = RemoteClient::connect_with_options(&url, None, lj_options(5_000, 50, 300))
        .expect("connect accepted");
    wait_connected(&client).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    // Three idle windows pass; the pongs keep the connection up.
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    assert_eq!(client.state().connection_label, "connected");
    assert!(client.state().last_error.is_none());
    server.abort();
}

#[tokio::test]
async fn snapshot_resets_turn_and_tool_counters_from_the_log() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let trace = |verifier: Option<&str>, failure_label: Option<&str>| {
        modron_types::SessionEvent::TurnTrace {
            turn: 1,
            harness_version: "test".into(),
            provider: "p".into(),
            model: "m".into(),
            prompt_hash: None,
            latency_ms: None,
            cost_usd: None,
            usage: None,
            verifier: verifier.map(Into::into),
            failure_label: failure_label.map(Into::into),
        }
    };
    let tool_result = |id: &str| modron_types::SessionEvent::ToolResult {
        call_id: id.into(),
        outcome: modron_types::ToolOutcome::ok("done"),
    };

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        // A finished run: the live counters move.
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::TurnDone {
                    summary: modron_protocol::WireRunSummary {
                        session_id: session,
                        answer: String::new(),
                        turns: 5,
                        tool_calls: 7,
                        usage: modron_types::Usage::default(),
                        models_used: vec![],
                    },
                },
            ),
        )
        .await;
        // Let the client observe the live counters before the reattach.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        // A reattach: the log holds 2 model turns (the verifier record and the
        // terminal stop record are not turns) and 3 tool results. The counters
        // reset to exactly that instead of accumulating.
        let events = vec![
            trace(None, None),
            tool_result("a"),
            trace(None, None),
            trace(Some("pass"), None),
            tool_result("b"),
            tool_result("c"),
            trace(None, Some("end_turn")),
        ];
        send_frame(
            &mut ws,
            &snapshot_frame(session, 1, events, LiveState::default()),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_for(&client, |snap| snap.turns_completed == 5).await;
    assert_eq!(client.state().tool_calls_total, 7);
    wait_for(&client, |snap| snap.turns_completed == 2).await;
    assert_eq!(client.state().tool_calls_total, 3, "reset, not accumulated");
    server.abort();
}

const LJ_UNDECODABLE_NOTE: &str =
    "received a frame this client version cannot read - some updates may be missing; upgrade modron";

#[tokio::test]
async fn undecodable_frames_surface_one_note_per_connection() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let note = move |seq: u64, text: &str| {
        Frame::event(
            Some(session),
            seq,
            Payload::Note {
                text: text.to_string(),
            },
        )
    };
    let unknown = r#"{"type":"from_a_future_server"}"#;

    let server = tokio::spawn(async move {
        // Connection one: an unknown frame, a pause the client observes the
        // note in, then a marker; a second unknown frame must not re-note.
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        ws.send(WsMessage::Text(unknown.into()))
            .await
            .expect("send");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        send_frame(&mut ws, &note(1, "first marker")).await;
        ws.send(WsMessage::Text(unknown.into()))
            .await
            .expect("send");
        send_frame(&mut ws, &note(2, "second marker")).await;
        drop(ws);

        // Connection two (after a reconnect): the note fires once more.
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 2, vec![], LiveState::default()),
        )
        .await;
        ws.send(WsMessage::Text(unknown.into()))
            .await
            .expect("send");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        send_frame(&mut ws, &note(3, "after reconnect")).await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    wait_for(&client, |snap| {
        snap.last_note.as_deref() == Some(LJ_UNDECODABLE_NOTE)
    })
    .await;
    wait_for(&client, |snap| {
        snap.last_note.as_deref() == Some("second marker")
    })
    .await;
    assert_eq!(client.undecodable_frames(), 2);

    client.reconnect(&url, session, None).expect("reconnect");
    wait_for(&client, |snap| {
        snap.last_note.as_deref() == Some(LJ_UNDECODABLE_NOTE)
    })
    .await;
    wait_for(&client, |snap| {
        snap.last_note.as_deref() == Some("after reconnect")
    })
    .await;
    assert_eq!(client.undecodable_frames(), 3);
    server.abort();
}

#[tokio::test]
async fn approvals_queue_fifo_and_resolve_by_id() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        for (seq, id) in [(1, "req-1"), (2, "req-2"), (3, "req-3")] {
            send_frame(
                &mut ws,
                &Frame::event(
                    Some(session),
                    seq,
                    Payload::ApprovalRequested {
                        request_id: id.into(),
                        call: lj_call(id, "edit", "a.rs"),
                        agent: None,
                        deadline_ms: None,
                    },
                ),
            )
            .await;
        }
        // The middle request resolves on the wire while it is still queued.
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                4,
                Payload::ApprovalResolved {
                    request_id: "req-2".into(),
                    decision: Decision::Deny,
                },
            ),
        )
        .await;
        let first = read_frame(&mut ws).await;
        match first.payload {
            Payload::Approve {
                request_id,
                decision,
            } => {
                assert_eq!(request_id, "req-1");
                assert_eq!(decision, Decision::AllowOnce);
            }
            other => panic!("expected approve req-1, got {other:?}"),
        }
        let second = read_frame(&mut ws).await;
        match second.payload {
            Payload::Approve {
                request_id,
                decision,
            } => {
                assert_eq!(request_id, "req-3");
                assert_eq!(decision, Decision::Deny);
            }
            other => panic!("expected approve req-3, got {other:?}"),
        }
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    wait_for(&client, |snap| {
        snap.pending_approval
            .as_ref()
            .map(|p| p.request_id.as_str())
            == Some("req-1")
    })
    .await;
    client
        .approve("req-1", Decision::AllowOnce)
        .expect("approve front");
    // The next request shows; the resolved middle one was skipped.
    wait_for(&client, |snap| {
        snap.pending_approval
            .as_ref()
            .map(|p| p.request_id.as_str())
            == Some("req-3")
    })
    .await;
    client.approve("req-3", Decision::Deny).expect("approve");
    wait_for(&client, |snap| snap.pending_approval.is_none()).await;
    server.abort();
}

#[tokio::test]
async fn snapshot_replaces_the_approval_queue_and_disconnect_clears_it() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        for (seq, id) in [(1, "stale-a"), (2, "stale-b")] {
            send_frame(
                &mut ws,
                &Frame::event(
                    Some(session),
                    seq,
                    Payload::ApprovalRequested {
                        request_id: id.into(),
                        call: lj_call(id, "bash", "x"),
                        agent: None,
                        deadline_ms: None,
                    },
                ),
            )
            .await;
        }
        // A fresh snapshot carries exactly one pending approval: it replaces
        // the queue.
        let live = LiveState {
            pending_approval: Some(modron_protocol::PendingApproval {
                request_id: "from-snapshot".into(),
                call: lj_call("s", "edit", "b.rs"),
                agent: None,
                deadline_ms: None,
            }),
            ..LiveState::default()
        };
        send_frame(&mut ws, &snapshot_frame(session, 3, vec![], live)).await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_for(&client, |snap| {
        snap.pending_approval
            .as_ref()
            .map(|p| p.request_id.as_str())
            == Some("from-snapshot")
    })
    .await;
    // Only the snapshot's approval exists: answering it leaves nothing.
    client
        .approve("from-snapshot", Decision::AllowOnce)
        .expect("approve");
    assert!(client.state().pending_approval.is_none(), "stale ones gone");

    // Disconnect clears whatever is queued.
    client.disconnect();
    assert!(client.state().pending_approval.is_none());
    server.abort();
}

#[tokio::test]
async fn send_message_submits_when_idle_and_steers_when_running() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        // Idle: the composer sends a submit for the attached session.
        match read_frame(&mut ws).await.payload {
            Payload::Submit {
                session_id,
                task,
                attachments,
            } => {
                assert_eq!(session_id, Some(session));
                assert_eq!(task, "first");
                assert!(attachments.is_empty());
            }
            other => panic!("expected submit while idle, got {other:?}"),
        }
        // The session starts running; the next composer send is a steer.
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                0,
                vec![],
                LiveState {
                    running: true,
                    ..LiveState::default()
                },
            ),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Steer { session_id, text } => {
                assert_eq!(session_id, session);
                assert_eq!(text, "second");
            }
            other => panic!("expected steer while running, got {other:?}"),
        }
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    client.send_message("first").expect("submit");
    // The server flips the session to running only after it saw the submit.
    wait_for(&client, |snap| snap.running).await;
    client.send_message("second").expect("steer while running");
    server.await.expect("server script ran to the end");
    client.disconnect();
}

#[tokio::test]
async fn queue_plan_and_compact_frames_carry_the_attached_session() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Enqueue { session_id, text } => {
                assert_eq!(session_id, session);
                assert_eq!(text, "later");
            }
            other => panic!("expected enqueue, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::Dequeue { session_id, index } => {
                assert_eq!(session_id, session);
                assert_eq!(index, 2);
            }
            other => panic!("expected dequeue, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::DecidePlan {
                session_id,
                decision,
                note,
            } => {
                assert_eq!(session_id, session);
                assert_eq!(decision, PlanDecision::Revise);
                assert_eq!(note.as_deref(), Some("tighter"));
            }
            other => panic!("expected decide_plan, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::Compact { session_id } => assert_eq!(session_id, session),
            other => panic!("expected compact, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::SetConfig { patch } => {
                assert_eq!(patch.phase, Some(modron_types::Phase::Plan));
                assert_eq!(patch.model, None, "set_phase sends only the phase");
            }
            other => panic!("expected set_config, got {other:?}"),
        }
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    client.enqueue("later").expect("enqueue");
    client.dequeue(2).expect("dequeue");
    client
        .decide_plan(PlanDecision::Revise, Some("tighter".into()))
        .expect("decide plan");
    client.compact().expect("compact");
    client.set_phase(modron_types::Phase::Plan).expect("phase");
    server.await.expect("server script ran to the end");
}

#[tokio::test]
async fn session_scoped_commands_need_an_attached_session() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    // Nothing attached: the composer's steer and the plan answer refuse
    // locally instead of sending a frame with no session.
    assert!(matches!(client.steer("x"), Err(ClientError::Request(_))));
    assert!(matches!(client.compact(), Err(ClientError::Request(_))));
    // send_message with no attached session starts a new session.
    client.send_message("hi").expect("submit without session");
    client.disconnect();
    server.abort();
}

#[tokio::test]
async fn non_loopback_plain_ws_needs_the_insecure_opt_in() {
    let refused = RemoteClient::connect_with_options(
        "ws://192.168.1.20:7699",
        None,
        ConnectOptions::default(),
    );
    assert!(matches!(refused, Err(ClientError::Connect(_))));

    // The LAN opt-in lets the same URL through validation (the connect itself
    // runs in the background and is not awaited here).
    let allowed = RemoteClient::connect_with_options(
        "ws://192.168.1.20:7699",
        None,
        ConnectOptions {
            allow_insecure: true,
            ..ConnectOptions::default()
        },
    )
    .expect("insecure opt-in accepted");
    allowed.disconnect();
}

// ---------------------------------------------------------------------------
// Tool detail panel (TUI ctrl+t parity): rows, title, and the boundaries.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_detail_shows_the_live_turn_then_the_last_committed_group() {
    use modron_protocol::WireRunSummary;
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, Vec::new(), LiveState::default()),
        )
        .await;
        let tool = |seq: u64, activity: WireToolActivity| {
            Frame::event(Some(session), seq, Payload::Tool { activity })
        };
        let start = |name: &str| WireToolActivity::Start {
            name: name.into(),
            call_id: None,
        };
        send_frame(&mut ws, &tool(1, start("glob"))).await;
        send_frame(
            &mut ws,
            &tool(
                2,
                WireToolActivity::Done {
                    name: "glob".into(),
                    is_error: false,
                    bytes: 2150,
                    call_id: None,
                },
            ),
        )
        .await;
        send_frame(&mut ws, &tool(3, start("read"))).await;
        send_frame(
            &mut ws,
            &tool(
                4,
                WireToolActivity::Done {
                    name: "read".into(),
                    is_error: true,
                    bytes: 10,
                    call_id: None,
                },
            ),
        )
        .await;
        let _ = read_frame(&mut ws).await; // signal A: live turn checked
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                5,
                Payload::TurnDone {
                    summary: WireRunSummary {
                        session_id: session,
                        answer: "done".into(),
                        turns: 1,
                        tool_calls: 2,
                        usage: modron_types::Usage::default(),
                        models_used: vec!["m".into()],
                    },
                },
            ),
        )
        .await;
        // Turn two: one tool still running. The client's list_sessions
        // frames (signals A and B) let each checkpoint settle first.
        let _ = read_frame(&mut ws).await; // signal B: post-turn checked
        send_frame(&mut ws, &tool(6, start("bash"))).await;
        // Wait for the client to disconnect (its close ends the stream).
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;

    let glob = ToolEvent {
        name: "glob".into(),
        bytes: Some(2150),
        is_error: false,
        done: true,
        call_id: None,
        ..Default::default()
    };
    let read = ToolEvent {
        name: "read".into(),
        bytes: Some(10),
        is_error: true,
        done: true,
        call_id: None,
        ..Default::default()
    };
    // Live turn: every event row, in order, with the TUI panel's formatter.
    wait_for(&client, |snap| snap.tool_lines.len() == 2).await;
    let snap = client.state();
    assert_eq!(snap.tool_detail.len(), 2);
    client.list_sessions().expect("signal A");
    // Rows open with the modron-view summary strings, in order; a live
    // call's measured time may follow (` \u{b7} 3ms`).
    let timed = |row: &str, event: &ToolEvent| {
        row == event.summary() || row.starts_with(&format!("{} \u{b7} ", event.summary()))
    };
    assert!(timed(&snap.tool_detail[0], &glob), "{:?}", snap.tool_detail);
    assert!(timed(&snap.tool_detail[1], &read), "{:?}", snap.tool_detail);
    assert_eq!(
        snap.tool_detail_title,
        modron_view::tool_summary_line(&[glob.clone(), read.clone()]),
        "title is the turn's collapsed summary line"
    );

    // After TurnDone the live strip is gone, but the panel keeps the
    // committed group (the TUI's tool_log tail) until a new one lands.
    wait_for(&client, |snap| {
        snap.tool_lines.is_empty() && snap.tool_detail.len() == 2
    })
    .await;
    let detail = client.state().tool_detail;
    assert!(
        timed(&detail[0], &glob) && timed(&detail[1], &read),
        "{detail:?}"
    );

    // A new live turn with no finished group yet shows its own rows.
    client.list_sessions().expect("signal B");
    let running_bash = ToolEvent {
        name: "bash".into(),
        bytes: None,
        is_error: false,
        done: false,
        call_id: None,
        ..Default::default()
    };
    wait_for(&client, |snap| {
        snap.tool_lines == vec![running_bash.summary()]
    })
    .await;
    let snap = client.state();
    assert_eq!(snap.tool_detail, vec![running_bash.summary()]);
    assert_eq!(
        snap.tool_detail_title,
        modron_view::tool_summary_line(&[ToolEvent {
            name: "bash".into(),
            bytes: None,
            is_error: false,
            done: false,
            call_id: None,
            ..Default::default()
        }])
    );

    client.disconnect();
    server.await.expect("server task");
}

#[test]
fn tool_detail_is_empty_without_tool_activity() {
    let client =
        RemoteClient::connect_with_options("ws://127.0.0.1:1", None, ConnectOptions::default())
            .expect("loopback accepted");
    let snap = client.state();
    assert!(snap.tool_detail.is_empty());
    assert!(snap.tool_detail_title.is_empty());
    client.disconnect();
}

// ---------------------------------------------------------------------------
// Attachments on submit (PARITY item 10)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn attachments_ride_submit_and_are_refused_while_a_run_is_active() {
    use modron_mobile_core::{attachment_from_bytes, Attachment};
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
    let image = attachment_from_bytes("shot.png", "image/png", &png).expect("png");

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        // Idle, no session: the first message is a submit with its image.
        match read_frame(&mut ws).await.payload {
            Payload::Submit {
                session_id,
                task,
                attachments,
            } => {
                assert_eq!(session_id, None);
                assert_eq!(task, "describe");
                assert_eq!(attachments.len(), 1, "the attachment reaches the wire");
                assert!(matches!(
                    &attachments[0],
                    Attachment::Image { media_type, .. } if media_type == "image/png"
                ));
            }
            other => panic!("expected submit, got {other:?}"),
        }
        // Attach, then a running snapshot: only text may steer.
        let attach = read_frame(&mut ws).await;
        assert!(matches!(attach.payload, Payload::Attach { .. }));
        send_frame(
            &mut ws,
            &snapshot_frame(
                session,
                0,
                Vec::new(),
                LiveState {
                    running: true,
                    ..LiveState::default()
                },
            ),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Steer { session_id, text } => {
                assert_eq!(session_id, session);
                assert_eq!(text, "and also this");
            }
            other => panic!("expected steer (no attachments), got {other:?}"),
        }
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client
        .send_message_with("describe", vec![image.clone()])
        .expect("idle submit with an attachment");
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    wait_for(&client, |snap| snap.running).await;

    match client.send_message_with("with a picture", vec![image]) {
        Err(ClientError::Request(text)) => {
            assert_eq!(
                text,
                "attachments can only be sent when the session is idle"
            )
        }
        other => panic!("expected the refusal, got {other:?}"),
    }
    // Text alone still steers the running turn.
    client
        .send_message_with("and also this", Vec::new())
        .expect("steer");
    server.await.expect("server task");
    client.disconnect();
}

// ---------------------------------------------------------------------------
// Transports and tokens (PARITY items 16 and 17)
// ---------------------------------------------------------------------------

#[test]
fn split_url_token_takes_the_token_out_of_ws_targets_only() {
    use modron_mobile_core::split_url_token;
    assert_eq!(
        split_url_token("ws://10.0.0.5:7699/?token=abc&room=1"),
        (
            "ws://10.0.0.5:7699/?room=1".to_string(),
            Some("abc".to_string())
        )
    );
    assert_eq!(
        split_url_token("wss://host.example/?token=abc"),
        ("wss://host.example/".to_string(), Some("abc".to_string()))
    );
    // An empty value is no token and is still removed from the target.
    assert_eq!(
        split_url_token("ws://127.0.0.1:7699/?token="),
        ("ws://127.0.0.1:7699/".to_string(), None)
    );
    // Unix targets have no query: returned untouched.
    assert_eq!(
        split_url_token("unix:///tmp/serve.sock?token=x"),
        ("unix:///tmp/serve.sock?token=x".to_string(), None)
    );
}

#[tokio::test]
// The handshake callback's Err type is tungstenite's own (large by design).
#[allow(clippy::result_large_err)]
async fn token_in_the_url_is_dialed_away_and_sent_in_the_hello() {
    use std::sync::{Arc, Mutex};
    let listener = bind_server().await;
    let addr = listener.local_addr().expect("addr");
    let seen_uri = Arc::new(Mutex::new(String::new()));
    let seen = seen_uri.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            stream,
            move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                  resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                *seen.lock().unwrap() = req.uri().to_string();
                Ok(resp)
            },
        )
        .await
        .expect("ws accept");
        match read_frame(&mut ws).await.payload {
            Payload::Hello { token, .. } => {
                assert_eq!(
                    token.as_deref(),
                    Some("s3cret"),
                    "the URL token is the hello token"
                )
            }
            other => panic!("expected hello, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::event(
                None,
                0,
                Payload::Welcome {
                    server_version: "0.1.2".into(),
                    protocol: PROTOCOL_VERSION,
                    commands: Vec::new(),
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client =
        RemoteClient::connect(&format!("ws://{addr}/?token=s3cret"), None).expect("accepted");
    wait_connected(&client).await;
    client.disconnect();
    server.await.expect("server task");
    let uri = seen_uri.lock().unwrap().clone();
    assert!(
        !uri.contains("token") && !uri.contains("s3cret"),
        "dialed: {uri}"
    );
}

#[cfg(unix)]
async fn next_line(
    lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
) -> String {
    lines
        .next_line()
        .await
        .expect("read")
        .expect("a line before EOF")
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_target_speaks_the_line_framed_protocol() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    let path = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("mobile-{}.sock", Uuid::new_v4().simple()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind unix socket");
    let session = session_id();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let hello: Frame = serde_json::from_str(&next_line(&mut lines).await).expect("json");
        assert!(matches!(hello.payload, Payload::Hello { .. }));
        let welcome = Frame::event(
            None,
            0,
            Payload::Welcome {
                server_version: "0.1.2".into(),
                protocol: PROTOCOL_VERSION,
                commands: Vec::new(),
            },
        );
        write
            .write_all(format!("{}\n", serde_json::to_string(&welcome).unwrap()).as_bytes())
            .await
            .expect("welcome");
        let attach: Frame = serde_json::from_str(&next_line(&mut lines).await).expect("json");
        assert!(matches!(attach.payload, Payload::Attach { .. }));
        let snapshot = snapshot_frame(session, 0, Vec::new(), LiveState::default());
        write
            .write_all(format!("{}\n", serde_json::to_string(&snapshot).unwrap()).as_bytes())
            .await
            .expect("snapshot");
        // The client's disconnect closes the stream: EOF on our side.
        assert!(lines.next_line().await.expect("read").is_none());
    });

    let client = RemoteClient::connect(&format!("unix://{}", path.display()), None)
        .expect("unix target accepted");
    wait_connected(&client).await;
    assert_eq!(client.state().server_version, "0.1.2");
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    client.disconnect();
    server.await.expect("server task");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn unix_targets_need_a_path_and_insecure_lan_still_needs_the_flag() {
    assert!(matches!(
        RemoteClient::connect("unix:", None),
        Err(ClientError::Connect(_))
    ));
    // allow_insecure is about plain ws to a LAN host, not unix sockets.
    assert!(RemoteClient::connect_with_options(
        "ws://192.168.1.20:7699/?token=t",
        None,
        ConnectOptions::default()
    )
    .is_err());
    assert!(matches!(
        RemoteClient::connect_with_options(
            "ws://192.168.1.20:7699",
            None,
            ConnectOptions::default()
        ),
        Err(ClientError::Connect(_))
    ));
}

#[cfg(unix)]
#[test]
fn default_socket_path_is_under_dot_modron() {
    let path = modron_mobile_core::default_socket_path();
    assert!(path.ends_with(".modron/serve.sock"), "{}", path.display());
}

// ---------------------------------------------------------------------------
// Shell passthrough and startup config (PARITY items 5 and 11)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shell_needs_an_attached_session_and_surfaces_the_server_refusal() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let attach = read_frame(&mut ws).await;
        assert!(matches!(attach.payload, Payload::Attach { .. }));
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, Vec::new(), LiveState::default()),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Shell {
                session_id,
                command,
                private,
            } => {
                assert_eq!(session_id, session);
                assert_eq!(command, "ls -la");
                assert!(!private, "a plain `!` command is shared");
            }
            other => panic!("expected shell, got {other:?}"),
        }
        send_frame(
            &mut ws,
            &Frame::event(
                None,
                0,
                Payload::Error {
                    message: "shell passthrough is not available yet".into(),
                    kind: Some(modron_protocol::ErrorKind::Other),
                },
            ),
        )
        .await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    // Refused locally, nothing sent: no session, and an empty command.
    assert!(matches!(client.shell("ls"), Err(ClientError::Request(_))));
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    assert!(matches!(client.shell("   "), Err(ClientError::Request(_))));

    client.shell("ls -la").expect("shell frame");
    wait_for(&client, |snap| {
        snap.last_error.as_deref() == Some("shell passthrough is not available yet")
    })
    .await;
    server.await.expect("server task");
    client.disconnect();
}

#[tokio::test]
async fn startup_flags_send_their_config_patches() {
    use modron_protocol::ApprovalModeWire;
    use modron_types::SandboxPolicy;
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let mut patches = Vec::new();
        for _ in 0..5 {
            match read_frame(&mut ws).await.payload {
                Payload::SetConfig { patch } => patches.push(patch),
                other => panic!("expected set_config, got {other:?}"),
            }
        }
        patches
    });

    let client = connect_client(&url).await;
    client
        .set_approval_mode(ApprovalModeWire::ApproveAll)
        .expect("yolo");
    client.set_sandbox(SandboxPolicy::Off).expect("sandbox");
    client.set_goal("ship the parity packet").expect("goal");
    client.set_persona("reviewer").expect("agent");
    client
        .set_tool_lists(Some(vec!["bash".into()]), Some(Vec::new()))
        .expect("allow/deny");
    let patches = server.await.expect("server task");
    client.disconnect();

    assert_eq!(patches[0].approval_mode, Some(ApprovalModeWire::ApproveAll));
    assert_eq!(patches[1].sandbox, Some(SandboxPolicy::Off));
    assert_eq!(patches[2].goal.as_deref(), Some("ship the parity packet"));
    assert_eq!(patches[3].persona.as_deref(), Some("reviewer"));
    assert_eq!(patches[4].allow, Some(vec!["bash".to_string()]));
    assert_eq!(patches[4].deny, Some(Vec::new()), "an empty list clears");
    // Each patch carries only its own field.
    assert!(patches[0].goal.is_none() && patches[0].sandbox.is_none());
}

#[tokio::test]
async fn shell_private_and_persist_default_model_send_their_frames() {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let attach = read_frame(&mut ws).await;
        assert!(matches!(attach.payload, Payload::Attach { .. }));
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, Vec::new(), LiveState::default()),
        )
        .await;
        match read_frame(&mut ws).await.payload {
            Payload::Shell {
                session_id,
                command,
                private,
            } => {
                assert_eq!(session_id, session);
                assert_eq!(command, "env");
                assert!(private, "`!!` is sent as a private command");
            }
            other => panic!("expected shell, got {other:?}"),
        }
        match read_frame(&mut ws).await.payload {
            Payload::PersistDefaultModel { model, provider } => {
                assert_eq!(model, "gpt-5.6-sol");
                assert_eq!(provider, "openai");
            }
            other => panic!("expected persist_default_model, got {other:?}"),
        }
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_attached(&client, session).await;
    client.shell_private("env").expect("private shell frame");
    client
        .persist_default_model("gpt-5.6-sol", "openai")
        .expect("persist frame");
    server.await.expect("server task");
    client.disconnect();
}

/// Drives one approval through a server that answers the decision with an
/// `Error` echoing the Approve frame's id, of the given kind.
async fn approval_refused_with(kind: modron_protocol::ErrorKind) -> (bool, Option<String>) {
    let listener = bind_server().await;
    let url = url_of(&listener).await;
    let session = session_id();

    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        greet(&mut ws).await;
        let _attach = read_frame(&mut ws).await;
        send_frame(
            &mut ws,
            &snapshot_frame(session, 0, vec![], LiveState::default()),
        )
        .await;
        send_frame(
            &mut ws,
            &Frame::event(
                Some(session),
                1,
                Payload::ApprovalRequested {
                    request_id: "req-1".into(),
                    call: lj_call("req-1", "bash", "ls"),
                    agent: None,
                    deadline_ms: None,
                },
            ),
        )
        .await;
        let approve = read_frame(&mut ws).await;
        let mut refusal = Frame::event(
            None,
            0,
            Payload::Error {
                message: "refused".into(),
                kind: Some(kind),
            },
        );
        refusal.id = approve.id;
        send_frame(&mut ws, &refusal).await;
        let _ = ws.next().await;
    });

    let client = connect_client(&url).await;
    client.attach(session, 0).expect("attach");
    wait_for(&client, |snap| snap.pending_approval.is_some()).await;
    client
        .approve("req-1", Decision::AllowOnce)
        .expect("approve");
    // The strip goes at once, before any server word.
    assert!(client.state().pending_approval.is_none());
    wait_for(&client, |snap| snap.last_error.is_some()).await;
    let state = client.state();
    server.abort();
    (state.pending_approval.is_some(), state.last_error)
}

#[tokio::test]
async fn a_refused_approval_answer_puts_the_strip_back() {
    let (shown, error) = approval_refused_with(modron_protocol::ErrorKind::Forbidden).await;
    assert!(shown, "the request is still open on the server");
    assert_eq!(error.as_deref(), Some("refused"));
}

#[tokio::test]
async fn an_approval_someone_else_answered_first_stays_gone() {
    let (shown, _) = approval_refused_with(modron_protocol::ErrorKind::NotFound).await;
    assert!(!shown, "already resolved elsewhere: nothing to restore");
}
