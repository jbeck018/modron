//! Prompt-cache hit rate of the Anthropic wire body, measured offline.
//!
//! A small model of Anthropic's prompt cache replays the bodies a scripted
//! tool loop sends and counts how much input each turn reads from cache:
//!
//! - the prompt is one sequence of blocks: tools, then system, then each
//!   message's content blocks (the role is part of a block);
//! - a request writes a cache entry for the prefix ending at each
//!   `cache_control` block (when it is at least `MIN_CACHEABLE` tokens);
//! - a request reads the longest earlier entry found at a block boundary
//!   at or up to 20 blocks before one of its own breakpoints.
//!
//! Tokens are estimated at 4 bytes each. The run is shaped like the coding
//! tasks of the Dec 18 modron vs oh-my-pi comparison: a ~6k-token prompt
//! and tools, one task, then six tool turns. No network, no model.
//!
//! `cargo test -p modron-providers --test prompt_cache -- --nocapture`
//! prints the table.

use modron_core::{Message, ToolCall, ToolOutcome, ToolSpec, TurnRequest};
use modron_providers::anthropic::build_body;
use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// Sonnet's smallest cacheable prefix, in tokens.
const MIN_CACHEABLE: u64 = 1024;
/// How far before a breakpoint the cache looks for an earlier entry.
const LOOKBACK_BLOCKS: usize = 20;

#[derive(Default)]
struct Cache {
    entries: HashSet<u64>,
    /// A cache that remembers every prefix: the most any breakpoint
    /// placement could read (new input is never cached).
    perfect: bool,
}

struct Read {
    input: u64,
    cached: u64,
}

impl Cache {
    fn send(&mut self, body: &Value) -> Read {
        let blocks = prompt_blocks(body);
        // Running prefix hash and token count at each block.
        let mut hashes = Vec::with_capacity(blocks.len());
        let mut tokens = Vec::with_capacity(blocks.len());
        let mut hasher = DefaultHasher::new();
        let mut total = 0u64;
        for (block, _) in &blocks {
            block.hash(&mut hasher);
            hashes.push(hasher.finish());
            total += (block.len() as u64).div_ceil(4);
            tokens.push(total);
        }
        let breakpoints: Vec<usize> = blocks
            .iter()
            .enumerate()
            .filter(|(_, (_, marked))| *marked)
            .map(|(i, _)| i)
            .collect();
        let mut cached = 0;
        if self.perfect {
            let hit = (0..blocks.len())
                .rev()
                .find(|&i| self.entries.contains(&hashes[i]));
            self.entries.extend(hashes.iter().copied());
            return Read {
                input: total,
                cached: hit.map_or(0, |i| tokens[i]),
            };
        }
        for &bp in &breakpoints {
            let floor = bp.saturating_sub(LOOKBACK_BLOCKS);
            if let Some(hit) = (floor..=bp)
                .rev()
                .find(|&i| self.entries.contains(&hashes[i]))
            {
                cached = cached.max(tokens[hit]);
            }
        }
        for &bp in &breakpoints {
            if tokens[bp] >= MIN_CACHEABLE {
                self.entries.insert(hashes[bp]);
            }
        }
        Read {
            input: total,
            cached,
        }
    }
}

/// The prompt as `(block text without cache_control, marked)` in cache
/// order: tools, system, then message blocks tagged with their role.
fn prompt_blocks(body: &Value) -> Vec<(String, bool)> {
    let strip = |block: &Value| {
        let mut block = block.clone();
        let marked = block
            .as_object_mut()
            .and_then(|o| o.remove("cache_control"))
            .is_some();
        (block, marked)
    };
    let mut out = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        let (block, marked) = strip(tool);
        out.push((format!("tool:{block}"), marked));
    }
    for system in body["system"].as_array().into_iter().flatten() {
        let (block, marked) = strip(system);
        out.push((format!("system:{block}"), marked));
    }
    for message in body["messages"].as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or("");
        for content in message["content"].as_array().into_iter().flatten() {
            let (block, marked) = strip(content);
            out.push((format!("{role}:{block}"), marked));
        }
    }
    out
}

fn words(n: usize, seed: &str) -> String {
    (0..n).map(|i| format!("{seed}{i} ")).collect()
}

fn tools() -> Vec<ToolSpec> {
    ["bash", "edit", "glob", "grep", "plan", "read", "write"]
        .iter()
        .map(|name| ToolSpec {
            name: (*name).into(),
            description: words(120, name),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        })
        .collect()
}

/// Which body the run sends. The bodies are `build_body`'s, with the
/// message breakpoints reduced to what each earlier version placed.
#[derive(Clone, Copy)]
enum Variant {
    /// main before PR #46: breakpoints on system and tools only.
    NoMessageBreakpoint,
    /// PR #46: breakpoint on the last block of the request.
    LastBlock,
    /// PR #48: breakpoint on the last block the next turn repeats (one
    /// message breakpoint).
    LastRepeatedBlock,
    /// Now: that breakpoint plus a second on the previous user turn.
    Rolling,
    /// Every repeated token read back: the ceiling.
    Perfect,
}

/// `(message, block)` of every message block that carries a marker.
fn message_markers(body: &Value) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (m, message) in body["messages"].as_array().unwrap().iter().enumerate() {
        for (b, block) in message["content"].as_array().unwrap().iter().enumerate() {
            if block.get("cache_control").is_some() {
                out.push((m, b));
            }
        }
    }
    out
}

fn unmark(body: &mut Value, at: (usize, usize)) {
    body["messages"][at.0]["content"][at.1]
        .as_object_mut()
        .unwrap()
        .remove("cache_control");
}

/// Sends a six-turn tool loop (`fan` parallel tool calls per turn) and
/// returns the share of input read from cache, over all turns.
fn run(variant: Variant, with_plan: bool, fan: usize) -> f64 {
    let mut cache = Cache {
        perfect: matches!(variant, Variant::Perfect),
        ..Cache::default()
    };
    let mut transcript = vec![Message::user(format!(
        "Implement parseDuration in src/duration.js. {}",
        words(150, "task")
    ))];
    let (mut input, mut cached) = (0u64, 0u64);
    for turn in 0..6 {
        let mut messages = transcript.clone();
        let mut uncached_tail = 0;
        if with_plan {
            // The engine's per-turn plan message: it changes as items finish.
            let done = turn.min(3);
            messages.push(Message::user(format!(
                "Current plan:\n{}",
                (0..3)
                    .map(|i| format!("[{}] step {i}", if i < done { "done" } else { "todo" }))
                    .collect::<Vec<_>>()
                    .join("\n")
            )));
            uncached_tail = 1;
        }
        let req = TurnRequest {
            model: "claude-sonnet-5-5".into(),
            system: words(4_000, "sys"),
            messages,
            tools: tools(),
            max_tokens: 8192,
            effort: None,
            reasoning_summary: false,
            uncached_tail: match variant {
                Variant::NoMessageBreakpoint | Variant::LastBlock => 0,
                _ => uncached_tail,
            },
        };
        let mut body = build_body(&req);
        let marked = message_markers(&body);
        match variant {
            Variant::NoMessageBreakpoint => marked.iter().for_each(|m| unmark(&mut body, *m)),
            // The newest marker is the last repeated block (the last block
            // of the request when nothing is request-only).
            Variant::LastRepeatedBlock => {
                marked[..marked.len().saturating_sub(1)]
                    .iter()
                    .for_each(|m| unmark(&mut body, *m));
            }
            Variant::LastBlock => {
                marked.iter().for_each(|m| unmark(&mut body, *m));
                let last = body["messages"].as_array().unwrap().len() - 1;
                let block = body["messages"][last]["content"].as_array().unwrap().len() - 1;
                body["messages"][last]["content"][block]["cache_control"] =
                    json!({"type": "ephemeral"});
            }
            Variant::Rolling | Variant::Perfect => {}
        }
        let read = cache.send(&body);
        input += read.input;
        cached += read.cached;

        // The model calls `fan` tools at once; their results join the
        // transcript (and merge into one user message on the wire).
        let tag = |i: usize| {
            if fan == 1 {
                String::new()
            } else {
                format!("_{i}")
            }
        };
        let ids: Vec<String> = (0..fan)
            .map(|i| format!("toolu_{turn}{}", tag(i)))
            .collect();
        transcript.push(Message {
            tool_calls: ids
                .iter()
                .enumerate()
                .map(|(i, id)| ToolCall {
                    id: id.clone(),
                    name: "read".into(),
                    arguments: json!({"path": format!("src/file{turn}{}.js", tag(i))}),
                })
                .collect(),
            ..Message::assistant(words(30, "thought"))
        });
        for (i, id) in ids.into_iter().enumerate() {
            transcript.push(Message::tool_result(
                id,
                &ToolOutcome::ok(words(1_200 / fan, &format!("out{turn}{}_", tag(i)))),
            ));
        }
    }
    cached as f64 / input as f64
}

#[test]
fn the_conversation_is_read_from_cache_with_or_without_a_plan() {
    let rows = [
        ("main (system + tools only)", Variant::NoMessageBreakpoint),
        ("PR #46 (last block)", Variant::LastBlock),
        ("PR #48 (last repeated block)", Variant::LastRepeatedBlock),
        ("now (+ previous user turn)", Variant::Rolling),
        ("ceiling (every repeated token)", Variant::Perfect),
    ];
    println!(
        "{:<36} {:>10} {:>10} {:>10}",
        "breakpoints", "no plan", "with plan", "12 at once"
    );
    let mut results = Vec::new();
    for (name, variant) in rows {
        let plain = run(variant, false, 1);
        let planned = run(variant, true, 1);
        let wide = run(variant, true, 12);
        println!(
            "{name:<36} {:>9.0}% {:>9.0}% {:>9.0}%",
            plain * 100.0,
            planned * 100.0,
            wide * 100.0
        );
        results.push((plain, planned, wide));
    }
    let (main_plain, main_plan, _) = results[0];
    let (pr46_plain, pr46_plan, _) = results[1];
    let (pr48_plain, pr48_plan, pr48_wide) = results[2];
    let (new_plain, new_plan, new_wide) = results[3];
    let (best_plain, best_plan, best_wide) = results[4];

    // Without a message breakpoint only the prompt and tools are cached.
    assert!(main_plain < 0.6 && main_plan < 0.6, "{results:?}");
    // PR #46 reads back everything a turn repeats when no plan message
    // follows it (each turn's new tool output is the uncached rest)...
    assert!((pr46_plain - best_plain).abs() < 0.01, "{results:?}");
    // ...but a per-turn plan message takes the breakpoint, so nothing past
    // the prompt is ever read back.
    assert!((pr46_plan - main_plan).abs() < 0.01, "{results:?}");
    // Keeping the breakpoint before the plan message reads the
    // conversation back in both cases (PR #48), and the second breakpoint
    // does not cost that anything.
    assert_eq!(pr48_plain, pr46_plain);
    assert!((pr48_plan - best_plan).abs() < 0.01, "{results:?}");
    assert!((new_plain - pr48_plain).abs() < 1e-9, "{results:?}");
    assert!((new_plan - pr48_plan).abs() < 1e-9, "{results:?}");
    // A turn of 12 parallel calls is 25 blocks past the last breakpoint:
    // beyond the 20-block lookback, the one breakpoint falls back to the
    // prompt alone. The previous-user-turn breakpoint still sits within
    // reach of an entry and reads the conversation back.
    assert!(pr48_wide < 0.6, "{results:?}");
    assert!((new_wide - best_wide).abs() < 0.01, "{results:?}");
}

#[test]
fn the_breakpoint_sits_on_the_last_repeated_block() {
    let req = TurnRequest {
        model: "claude-sonnet-5-5".into(),
        system: "s".into(),
        messages: vec![
            Message::user("task"),
            Message {
                tool_calls: vec![ToolCall {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: json!({}),
                }],
                ..Message::assistant("")
            },
            Message::tool_result("toolu_1", &ToolOutcome::ok("file")),
            Message::user("Current plan:\n[todo] step"),
        ],
        tools: Vec::new(),
        max_tokens: 10,
        effort: None,
        reasoning_summary: false,
        uncached_tail: 1,
    };
    let body = build_body(&req);
    // The tool result and the plan share one user message on the wire.
    let last = body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(last.len(), 2);
    assert_eq!(last[0]["type"], "tool_result");
    assert_eq!(last[0]["cache_control"]["type"], "ephemeral");
    assert!(last[1].get("cache_control").is_none());
    // The second rolling breakpoint is the previous user turn (the task);
    // the plan message carries none.
    assert_eq!(message_markers(&body), vec![(0, 0), (2, 0)]);
    // Plus the system block's.
    assert_eq!(body.to_string().matches("cache_control").count(), 3);
}

#[test]
fn an_all_request_only_tail_has_no_message_breakpoint() {
    let req = TurnRequest {
        model: "claude-sonnet-5-5".into(),
        system: String::new(),
        messages: vec![Message::user("only the plan")],
        tools: Vec::new(),
        max_tokens: 10,
        effort: None,
        reasoning_summary: false,
        uncached_tail: 1,
    };
    assert_eq!(
        build_body(&req)
            .to_string()
            .matches("cache_control")
            .count(),
        0
    );
}
