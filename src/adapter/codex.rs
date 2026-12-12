//! Codex rollout adapter. Explicit response usage wins over cumulative snapshots.
use super::multi as common;
use crate::multi::{Batch, Session, Tokens};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub fn parse(text: &str, path: &str) -> Batch {
    let mut batch = Batch::default();
    let rows = common::lines(text, &mut batch);
    let meta = rows
        .iter()
        .find(|(_, v)| v["type"] == "session_meta")
        .map(|(_, v)| &v["payload"]);
    let id = meta
        .and_then(|v| common::string(&v["id"]))
        .unwrap_or_else(|| path.into());
    batch.sessions.push(Session {
        id: id.clone(),
        project: meta.and_then(|v| common::string(&v["cwd"])),
        parent_id: meta
            .and_then(|v| common::string(&v["forked_from_id"]))
            .or_else(|| meta.and_then(|v| common::string(&v["parent_thread_id"]))),
        started_ms: meta.and_then(|v| common::timestamp(&v["timestamp"])),
    });
    // Child threads and unusable responses cannot replace the rollout's own counters.
    let mut first_line = None;
    let mut first_time = None;
    let mut usable_responses = HashSet::new();
    for (line, row) in &rows {
        if row["type"] != "token_usage_record" {
            continue;
        }
        let payload = &row["payload"];
        let Some(response) = common::string(&payload["response_id"]) else {
            continue;
        };
        if tokens(&payload["usage"]) == Tokens::default() {
            continue;
        }
        usable_responses.insert(response);
        if payload["thread_id"]
            .as_str()
            .is_some_and(|thread| !thread.is_empty() && thread != id)
        {
            continue;
        }
        let ts = common::timestamp(&row["timestamp"]);
        if first_line.is_none() {
            first_line = Some(*line);
            first_time = ts;
        } else if let (Some(previous), Some(time)) = (first_time, ts) {
            first_time = Some(previous.min(time));
        }
    }
    let lifecycle_calls: HashSet<_> = rows
        .iter()
        .filter(|(_, v)| {
            v["type"] == "event_msg"
                && v["payload"]["type"] == "item_completed"
                && v["payload"]["item"]["type"] == "CommandExecution"
        })
        .filter_map(|(_, v)| common::string(&v["payload"]["item"]["id"]))
        .collect();
    let mut model = None;
    let mut models = HashMap::new();
    let mut seen = HashSet::new();
    let mut cumulative: Option<Tokens> = None;
    let mut undated_snapshots = 0usize;
    let mut calls = HashMap::new();
    for (line, v) in rows {
        let p = &v["payload"];
        let ts = common::timestamp(&v["timestamp"]);
        match v["type"].as_str() {
            Some("session_meta") => {}
            Some("turn_context") => {
                model = common::string(&p["model"]);
                if let Some(turn) = common::string(&p["turn_id"]) {
                    models.insert(turn, model.clone());
                }
            }
            Some("token_usage_record") => {
                let Some(response) = common::string(&p["response_id"]) else {
                    batch
                        .warnings
                        .push(format!("usage without response identity at line {line}"));
                    continue;
                };
                let usage = tokens(&p["usage"]);
                if usage == Tokens::default() {
                    batch
                        .warnings
                        .push(format!("missing response usage at line {line}"));
                    if usable_responses.contains(&response) {
                        continue;
                    }
                }
                let key = format!("response:{response}");
                if !seen.insert(key.clone()) {
                    continue;
                }
                let session_id = common::string(&p["thread_id"]).unwrap_or_else(|| id.clone());
                if !batch.sessions.iter().any(|s| s.id == session_id) {
                    batch.sessions.push(Session {
                        id: session_id.clone(),
                        parent_id: Some(id.clone()),
                        ..Default::default()
                    });
                }
                let mut e = common::event(key, &session_id, "usage", ts, path, line);
                e.tokens = usage;
                e.model = common::string(&p["model"])
                    .or_else(|| {
                        p["turn_id"]
                            .as_str()
                            .and_then(|t| models.get(t))
                            .cloned()
                            .flatten()
                    })
                    .or_else(|| (session_id == id).then(|| model.clone()).flatten());
                if e.tokens == Tokens::default() {
                    e.measurement = "unavailable".into();
                }
                batch.events.push(e);
            }
            Some("event_msg") if p["type"] == "token_count" => {
                if ts.zip(first_time).map_or_else(
                    || first_line.is_some_and(|start| line >= start),
                    |(time, start)| time >= start,
                ) {
                    continue;
                }
                let current = tokens(&p["info"]["total_token_usage"]);
                if current == Tokens::default() {
                    continue;
                }
                let last = tokens(&p["info"]["last_token_usage"]);
                if cumulative.as_ref() == Some(&current) {
                    continue;
                }
                if ts.is_none() {
                    undated_snapshots += 1;
                }
                // Without a timestamp, equal counters alone cannot identify a copied boundary.
                let boundary = serde_json::to_string(&current).unwrap();
                let key = if ts.is_some() {
                    format!("cumulative:{ts:?}:{boundary}")
                } else {
                    format!("cumulative:undated:{id}:{undated_snapshots}:{boundary}")
                };
                let delta = if let Some(prev) = &cumulative {
                    if current.total.zip(prev.total).map_or_else(
                        || {
                            [
                                current.input.zip(prev.input),
                                current.output.zip(prev.output),
                            ]
                            .into_iter()
                            .flatten()
                            .any(|(now, old)| now < old)
                        },
                        |(now, old)| now < old,
                    ) {
                        batch
                            .warnings
                            .push(format!("cumulative usage reset at line {line}"));
                        if last == Tokens::default() {
                            current.clone()
                        } else {
                            last
                        }
                    } else {
                        subtract(&current, prev)
                    }
                } else if last != Tokens::default() {
                    if last != current {
                        batch.warnings.push(format!("unobserved cumulative prefix at line {line}; counted last response only"));
                    }
                    last
                } else if batch.sessions[0].parent_id.is_some() {
                    cumulative = Some(current);
                    let mut e = common::event(key, &id, "usage-baseline", ts, path, line);
                    e.tokens = Tokens::default();
                    e.model = model.clone();
                    e.measurement = "unavailable".into();
                    batch.events.push(e);
                    continue;
                } else {
                    current.clone()
                };
                cumulative = Some(current);
                let mut e = common::event(key, &id, "usage", ts, path, line);
                e.tokens = delta;
                e.model = model.clone();
                e.measurement = "estimated".into();
                batch.events.push(e);
            }
            Some("event_msg") if p["type"] == "item_completed" => {
                let item = &p["item"];
                let Some(item_id) = common::string(&item["id"]) else {
                    continue;
                };
                if item["type"] == "FileChange" && item["status"] == "completed" {
                    if let Some(changes) = item["changes"].as_object() {
                        for target in changes.keys() {
                            let key = format!("file-change:{item_id}:{target}");
                            if !seen.insert(key.clone()) {
                                continue;
                            }
                            let mut e = common::event(key, &id, "edit", ts, path, line);
                            e.tool = Some("apply_patch".into());
                            e.target = Some(target.clone());
                            batch.events.push(e);
                        }
                    }
                } else if item["type"] == "CommandExecution"
                    && (item["status"] == "failed"
                        || item["exit_code"].as_i64().is_some_and(|c| c != 0))
                    && !is_search_no_match(item)
                {
                    let key = format!("command:{item_id}");
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    let mut e = common::event(key, &id, "failure", ts, path, line);
                    e.tool = Some("exec".into());
                    common::failure(&mut e, &common::text(&item["aggregated_output"]));
                    if e.category.as_deref() == Some("other") {
                        e.category = Some("command-failed".into());
                    }
                    batch.events.push(e);
                }
            }
            Some("response_item") => {
                let kind = p["type"].as_str().unwrap_or("");
                if kind == "message"
                    && p["role"] == "user"
                    && v["metadata"]["client_authored"] != false
                {
                    let content = common::text(&p["content"]);
                    if content.is_empty() {
                        continue;
                    }
                    let key = common::string(&p["id"])
                        .map(|s| format!("prompt:{s}"))
                        .unwrap_or_else(|| {
                            format!("prompt:{ts:?}:{}", common::fingerprint(&content))
                        });
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    let e = common::event(key, &id, "prompt", ts, path, line);
                    batch.events.extend(common::prompt(e, &content));
                } else if matches!(kind, "function_call" | "custom_tool_call") {
                    if let Some(call) = common::string(&p["call_id"]) {
                        let name = common::string(&p["name"]).unwrap_or_else(|| "unknown".into());
                        calls.insert(call, name);
                    }
                } else if matches!(kind, "function_call_output" | "custom_tool_call_output") {
                    // Older rollouts have no lifecycle events. Only a structural
                    // error flag or the tool's exit-code marker establishes failure.
                    let output = common::text(&p["output"]);
                    if p["is_error"] == true || output.lines().any(common::nonzero_exit) {
                        let call = p["call_id"].as_str().unwrap_or("");
                        if lifecycle_calls.contains(call) {
                            continue;
                        }
                        let key = format!("result:{call}:{ts:?}");
                        if !seen.insert(key.clone()) {
                            continue;
                        }
                        let mut e = common::event(key, &id, "failure", ts, path, line);
                        e.tool = calls.get(call).cloned();
                        common::failure(&mut e, &output);
                        batch.events.push(e);
                    }
                }
            }
            Some("compacted") => {
                let key = format!("compaction:{}", p["window_id"]);
                let e = common::event(key, &id, "compaction", ts, path, line);
                batch.events.push(e);
            }
            Some("event_msg" | "world_state" | "inter_agent_communication_metadata") => {}
            _ => batch.unknown_records += 1,
        }
    }
    batch
}

fn is_search_no_match(item: &Value) -> bool {
    if item["exit_code"].as_i64() != Some(1)
        || item["aggregated_output"].as_str().map(str::trim) != Some("")
    {
        return false;
    }
    let Some(args) = item["command"].as_array() else {
        return false;
    };
    let Some(executable) = args.first().and_then(Value::as_str) else {
        return false;
    };
    let name = std::path::Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str());
    if name == Some("rg") {
        return args.iter().all(Value::is_string);
    }
    let [_, flag, script] = args.as_slice() else {
        return false;
    };
    if !matches!(name, Some("sh" | "bash" | "zsh")) || !matches!(flag.as_str(), Some("-c" | "-lc"))
    {
        return false;
    }
    let Some(script) = script
        .as_str()
        .and_then(|s| s.strip_prefix("rg"))
        .filter(|s| s.starts_with(' ') || s.starts_with('\t'))
    else {
        return false;
    };
    // Reject shell composition and expansion rather than hiding another command's failure.
    let mut quote = None;
    for c in script.chars() {
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' if quote.is_none() => quote = Some(c),
            '"' => quote = if quote.is_some() { None } else { Some(c) },
            '$' | '`' | '\\' => return false,
            '#' | '|' | '&' | ';' | '<' | '>' | '(' | ')' | '\n' | '\r' if quote.is_none() => {
                return false;
            }
            _ => {}
        }
    }
    quote.is_none()
}

fn tokens(v: &Value) -> Tokens {
    Tokens {
        input: v["input_tokens"].as_u64(),
        output: v["output_tokens"].as_u64(),
        cache_read: v["cached_input_tokens"].as_u64(),
        cache_write: v["cache_write_input_tokens"].as_u64(),
        reasoning: v["reasoning_output_tokens"].as_u64(),
        total: v["total_tokens"].as_u64(),
    }
}
fn subtract(a: &Tokens, b: &Tokens) -> Tokens {
    let d = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a.saturating_sub(b));
    Tokens {
        input: d(a.input, b.input),
        output: d(a.output, b.output),
        cache_read: d(a.cache_read, b.cache_read),
        cache_write: d(a.cache_write, b.cache_write),
        reasoning: d(a.reasoning, b.reasoning),
        total: d(a.total, b.total),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_usable_same_thread_responses_end_the_legacy_prefix() {
        let batch = parse(
            r#"{"type":"session_meta","payload":{"id":"parent"}}
{"type":"token_usage_record","timestamp":1,"payload":{"response_id":"child-reply","thread_id":"child","usage":{"total_tokens":7}}}
{"type":"token_usage_record","timestamp":2,"payload":{"usage":{"total_tokens":100}}}
{"type":"token_usage_record","timestamp":3,"payload":{"response_id":"missing","usage":{}}}
{"type":"event_msg","timestamp":4,"payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":10}}}}
{"type":"token_usage_record","timestamp":6,"payload":{"response_id":"later","usage":{"total_tokens":5}}}
{"type":"event_msg","timestamp":5,"payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":12}}}}"#,
            "synthetic",
        );
        assert_eq!(
            batch
                .events
                .iter()
                .filter_map(|e| e.tokens.total)
                .sum::<u64>(),
            24
        );
        assert_eq!(batch.warnings.len(), 2);
    }

    #[test]
    fn missing_timestamps_use_line_order_and_component_resets_keep_usage() {
        let batch = parse(
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20,"output_tokens":3}}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":4,"output_tokens":1}}}}
{"type":"token_usage_record","payload":{"response_id":"r","usage":{"input_tokens":2,"output_tokens":1}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":6,"output_tokens":2}}}}"#,
            "synthetic",
        );
        assert_eq!(
            batch
                .events
                .iter()
                .filter_map(|e| e.tokens.input)
                .sum::<u64>(),
            26
        );
        assert_eq!(batch.warnings.len(), 1);
    }

    #[test]
    fn a_missing_timestamp_at_the_transition_falls_back_to_record_order() {
        let batch = parse(
            r#"{"type":"token_usage_record","payload":{"response_id":"r1","usage":{"total_tokens":10}}}
{"type":"event_msg","timestamp":1,"payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":10}}}}
{"type":"token_usage_record","timestamp":2,"payload":{"response_id":"r2","usage":{"total_tokens":5}}}"#,
            "synthetic",
        );
        assert_eq!(
            batch
                .events
                .iter()
                .filter_map(|e| e.tokens.total)
                .sum::<u64>(),
            15
        );
    }

    #[test]
    fn retains_legacy_prefix_and_counts_exec_errors_once() {
        let records = [
            serde_json::json!({"type":"session_meta","payload":{"id":"s","cwd":"/work"}}),
            serde_json::json!({"type":"event_msg","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12},"last_token_usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}}}),
            serde_json::json!({"type":"token_usage_record","timestamp":"2026-01-01T00:00:02Z","payload":{"response_id":"r","usage":{"input_tokens":30,"output_tokens":5,"total_tokens":35}}}),
            serde_json::json!({"type":"event_msg","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":40,"output_tokens":7,"total_tokens":47}}}}),
            serde_json::json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"old","arguments":"{}"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"old","output":"Process exited with code 1"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"modern","output":"Process exited with code 1"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"modern","status":"failed","exit_code":1}}}),
        ];
        let text = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let batch = parse(&text, "synthetic");
        assert_eq!(
            batch
                .events
                .iter()
                .filter_map(|e| e.tokens.total)
                .sum::<u64>(),
            47
        );
        assert_eq!(
            batch.events.iter().filter(|e| e.kind == "failure").count(),
            2
        );
        assert!(
            batch
                .events
                .iter()
                .any(|e| e.kind == "usage" && e.measurement == "estimated")
        );
    }

    #[test]
    fn harness_injected_user_messages_are_not_prompts() {
        let records = [
            serde_json::json!({"type":"session_meta","payload":{"id":"s","cwd":"/work"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /work\n\n<INSTRUCTIONS>\nnope\n</INSTRUCTIONS>"}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/work</cwd>\n</environment_context>"}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<recommended_plugins>\n</recommended_plugins>"}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<turn_aborted>\n</turn_aborted>"}]}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"いや、戻して?"}]}}),
        ];
        let text = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let batch = parse(&text, "synthetic");
        let prompts: Vec<_> = batch.events.iter().filter(|e| e.kind == "prompt").collect();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].category.as_deref(), Some("correct"));
    }

    #[test]
    fn cumulative_repeats_and_resets_are_not_added_twice() {
        let b = parse(
            concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"s\"}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"output_tokens\":5,\"total_tokens\":15}}}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-01-01T00:00:02Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"output_tokens\":5,\"total_tokens\":15}}}}\n",
                "{\"type\":\"event_msg\",\"timestamp\":\"2026-01-01T00:00:03Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}}\n"
            ),
            "synthetic.jsonl",
        );
        assert_eq!(b.events.len(), 2);
        assert_eq!(
            b.events.iter().filter_map(|e| e.tokens.total).sum::<u64>(),
            20
        );
        assert_eq!(b.warnings.len(), 1);
    }
}
