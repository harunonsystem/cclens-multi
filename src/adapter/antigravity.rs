//! Local Antigravity conversation metadata. Prompt bodies are never retained.
//! Field numbers follow the Cortex descriptors embedded in the installed CLI.
use super::multi;
use crate::multi::{Batch, Session, Tokens};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::Path,
};

// Decode only wire framing; consumers explicitly select metadata fields.
// Lengths and varints are checked because conversation databases are external input.
#[derive(Clone, Copy)]
enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}
fn varint(data: &[u8], pos: &mut usize) -> Result<u64> {
    let mut n = 0;
    for shift in (0..70).step_by(7) {
        let b = *data.get(*pos).context("truncated protobuf varint")?;
        *pos += 1;
        if shift == 63 && b > 1 {
            bail!("overflowing protobuf varint");
        }
        n |= u64::from(b & 127) << shift;
        if b & 128 == 0 {
            return Ok(n);
        }
    }
    bail!("invalid protobuf varint")
}
fn fields(data: &[u8]) -> Result<Vec<(u64, Field<'_>)>> {
    let mut result = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let key = varint(data, &mut pos)?;
        if key >> 3 == 0 {
            bail!("invalid protobuf field");
        }
        let value = match key & 7 {
            0 => Field::Number(varint(data, &mut pos)?),
            wire @ (1 | 2 | 5) => {
                let len = match wire {
                    1 => 8,
                    5 => 4,
                    _ => usize::try_from(varint(data, &mut pos)?)?,
                };
                let end = pos.checked_add(len).context("protobuf length overflow")?;
                let bytes = data.get(pos..end).context("truncated protobuf field")?;
                pos = end;
                if wire == 2 {
                    Field::Bytes(bytes)
                } else {
                    Field::Fixed
                }
            }
            _ => bail!("unsupported protobuf wire type"),
        };
        result.push((key >> 3, value));
    }
    Ok(result)
}
fn bytes<'a>(fields: &[(u64, Field<'a>)], key: u64) -> Option<&'a [u8]> {
    fields.iter().rev().find_map(|(k, v)| match v {
        Field::Bytes(b) if *k == key => Some(*b),
        _ => None,
    })
}
fn number(fields: &[(u64, Field<'_>)], key: u64) -> u64 {
    fields
        .iter()
        .rev()
        .find_map(|(k, v)| match v {
            Field::Number(n) if *k == key => Some(*n),
            _ => None,
        })
        .unwrap_or(0)
}
fn text(fields: &[(u64, Field<'_>)], key: u64) -> Option<String> {
    bytes(fields, key)
        .and_then(|b| std::str::from_utf8(b).ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
fn step_timestamp(data: &[u8]) -> Result<Option<i64>> {
    let outer = fields(data)?;
    let Some(ts) = bytes(&outer, 1) else {
        return Ok(None);
    };
    let ts = fields(ts)?;
    let seconds = i64::try_from(number(&ts, 1))?;
    Ok(seconds
        .checked_mul(1000)
        .and_then(|v| v.checked_add((number(&ts, 2) / 1_000_000) as i64)))
}
fn generation(
    data: &[u8],
    sid: &str,
    idx: i64,
    path: &str,
    steps: &HashMap<u64, i64>,
) -> Result<Option<crate::multi::Event>> {
    let outer = fields(data)?;
    let Some(chat) = bytes(&outer, 1) else {
        return Ok(None);
    };
    let chat = fields(chat)?;
    let Some(usage) = bytes(&chat, 4) else {
        return Ok(None);
    };
    let usage = fields(usage)?;
    let mut indices = Vec::new();
    for (key, value) in &outer {
        if *key != 2 {
            continue;
        }
        match value {
            Field::Number(n) => indices.push(*n),
            Field::Bytes(b) => {
                let mut pos = 0;
                while pos < b.len() {
                    indices.push(varint(b, &mut pos)?);
                }
            }
            _ => {}
        }
    }
    let ts = indices.iter().filter_map(|i| steps.get(i)).min().copied();
    let id = text(&usage, 11)
        .or_else(|| text(&usage, 7))
        .unwrap_or_else(|| format!("{sid}:{idx}"));
    let mut e = multi::event(id, sid, "usage", ts, path, 0);
    e.evidence.line = None;
    e.evidence.table = Some("gen_metadata".into());
    e.evidence.row_id = Some(idx.to_string());
    e.model = text(&chat, 21).or_else(|| text(&chat, 19));
    let read = number(&usage, 5);
    let write = number(&usage, 4);
    let input = number(&usage, 2)
        .checked_add(read)
        .and_then(|n| n.checked_add(write))
        .context("input counter overflow")?;
    let output = number(&usage, 3);
    e.tokens = Tokens {
        input: Some(input),
        output: Some(output),
        cache_read: Some(read),
        cache_write: Some(write),
        reasoning: Some(number(&usage, 9)),
        total: input.checked_add(output),
    };
    Ok(Some(e))
}

pub fn read_if_changed(
    path: &Path,
    unchanged: impl FnOnce(&str) -> Result<bool>,
) -> Result<Option<(String, Batch)>> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open Antigravity database {}", path.display()))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let sid: String = tx.query_row(
        "SELECT trajectory_id FROM trajectory_meta LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    sid.hash(&mut hash);
    let mut batch = Batch::default();
    let mut steps = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT idx,metadata FROM steps ORDER BY idx")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, u64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        for row in rows {
            let (idx, data) = row?;
            idx.hash(&mut hash);
            data.hash(&mut hash);
            if let Some(data) = data {
                match step_timestamp(&data) {
                    Ok(Some(ts)) => {
                        steps.insert(idx, ts);
                    }
                    Ok(None) => {}
                    Err(_) => batch
                        .warnings
                        .push(format!("invalid step metadata at row {idx}")),
                }
            }
        }
    }
    batch.sessions.push(Session {
        id: sid.clone(),
        started_ms: steps.values().min().copied(),
        ..Default::default()
    });
    {
        let mut stmt = tx.prepare("SELECT idx,data FROM gen_metadata ORDER BY idx")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (idx, data) = row?;
            idx.hash(&mut hash);
            data.hash(&mut hash);
            match generation(&data, &sid, idx, &path.display().to_string(), &steps) {
                Ok(Some(e)) => batch.events.push(e),
                Ok(None) => {
                    batch.unknown_records += 1;
                    batch
                        .warnings
                        .push(format!("no generation usage at row {idx}"));
                }
                Err(_) => {
                    batch.unknown_records += 1;
                    batch
                        .warnings
                        .push(format!("invalid generation metadata at row {idx}"));
                }
            }
        }
    }
    let fingerprint = format!("{:016x}", hash.finish());
    tx.commit()?;
    if unchanged(&fingerprint)? {
        Ok(None)
    } else {
        Ok(Some((fingerprint, batch)))
    }
}
