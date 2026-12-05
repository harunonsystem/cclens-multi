//! Gemini CLI chat recordings; bodies are parsed only transiently, never stored.
use super::multi::{event, string, timestamp};
use crate::multi::{Batch, Session, Tokens};
use serde_json::Value;

pub fn parse(text: &str, path: &str) -> Batch {
    let mut batch = Batch::default();
    let records: Vec<(usize, Value)> = match serde_json::from_str::<Value>(text) {
        Ok(doc) => vec![(1, doc)],
        Err(_) => super::multi::lines(text, &mut batch),
    };
    let Some(header) = records
        .iter()
        .map(|(_, v)| v)
        .find(|v| v["sessionId"].is_string())
    else {
        batch
            .warnings
            .push("missing Gemini session metadata".into());
        return batch;
    };
    let Some(id) = string(&header["sessionId"]) else {
        return batch;
    };
    batch.sessions.push(Session {
        id: id.clone(),
        started_ms: timestamp(&header["startTime"]),
        ..Default::default()
    });
    for (row, record) in &records {
        let messages: Vec<&Value> = if let Some(messages) = record["messages"].as_array() {
            messages.iter().collect()
        } else if let Some(messages) = record["$set"]["messages"].as_array() {
            messages.iter().collect()
        } else {
            vec![record]
        };
        for m in messages {
            if m["type"] != "gemini" {
                continue;
            }
            let Some(mid) = string(&m["id"]) else {
                batch.unknown_records += 1;
                continue;
            };
            let mut e = event(mid, &id, "usage", timestamp(&m["timestamp"]), path, *row);
            if records.len() == 1 && record["messages"].is_array() {
                e.evidence.line = None;
                e.evidence.row_id = string(&m["id"]);
            }
            e.model = string(&m["model"]);
            let t = &m["tokens"];
            let output = t["output"].as_u64().and_then(|n| {
                if t["thoughts"].is_null() {
                    Some(n)
                } else {
                    n.checked_add(t["thoughts"].as_u64()?)
                }
            });
            e.tokens = Tokens {
                input: t["input"].as_u64(),
                output,
                cache_read: t["cached"].as_u64(),
                reasoning: t["thoughts"].as_u64(),
                total: t["total"].as_u64(),
                ..Default::default()
            };
            if e.tokens == Tokens::default() {
                e.measurement = "unavailable".into();
            }
            if e.tokens.input.is_none() || e.tokens.output.is_none() {
                batch
                    .warnings
                    .push(format!("missing Gemini token counters at message {row}"));
            }
            batch.events.push(e);
        }
    }
    batch
}
