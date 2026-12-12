//! Shared normalized SQLite storage, including source-level atomic replacement.
use super::{Batch, Event, analysis::Row};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

pub const VERSION: &str = "multi-12";

pub fn initialize(conn: &Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS multi_sources (
        agent TEXT NOT NULL, path TEXT NOT NULL, fingerprint TEXT, version TEXT,
        status TEXT NOT NULL, warnings TEXT NOT NULL, unknown_records INTEGER NOT NULL,
        analyzed_at TEXT NOT NULL, PRIMARY KEY(agent,path));
        CREATE TABLE IF NOT EXISTS multi_sessions (
        agent TEXT NOT NULL, source TEXT NOT NULL, id TEXT NOT NULL, project TEXT,
        parent_id TEXT, started_ms INTEGER, PRIMARY KEY(agent,source,id));
        CREATE TABLE IF NOT EXISTS multi_observations (
        agent TEXT NOT NULL, source TEXT NOT NULL, id TEXT NOT NULL, session_id TEXT NOT NULL,
        timestamp_ms INTEGER, kind TEXT NOT NULL, model TEXT, payload TEXT NOT NULL,
        PRIMARY KEY(agent,source,id));
        CREATE INDEX IF NOT EXISTS multi_event_filter ON multi_observations(agent,kind,timestamp_ms);
        CREATE INDEX IF NOT EXISTS multi_identity ON multi_observations(agent,id,source);
        CREATE VIEW IF NOT EXISTS multi_events AS
        SELECT e.*,s.project,s.parent_id FROM multi_observations e
        LEFT JOIN multi_sessions s ON s.agent=e.agent AND s.source=e.source AND s.id=e.session_id
        WHERE e.source=(SELECT MIN(d.source) FROM multi_observations d WHERE d.agent=e.agent AND d.id=e.id);
        CREATE TABLE IF NOT EXISTS multi_inventory (
        agent TEXT NOT NULL,path TEXT NOT NULL,kind TEXT NOT NULL,id TEXT NOT NULL,
        payload TEXT NOT NULL,PRIMARY KEY(agent,path,kind,id));")?;
    Ok(())
}

pub fn unchanged(conn: &Connection, agent: &str, path: &str, fingerprint: &str) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT 1 FROM multi_sources WHERE agent=?1 AND path=?2
         AND fingerprint=?3 AND version=?4 AND status='available'",
    )?;
    Ok(stmt.exists(params![agent, path, fingerprint, VERSION])?)
}

pub fn replace(
    conn: &Connection,
    agent: &str,
    path: &str,
    fingerprint: &str,
    batch: &Batch,
) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM multi_observations WHERE agent=?1 AND source=?2",
        params![agent, path],
    )?;
    tx.execute(
        "DELETE FROM multi_sessions WHERE agent=?1 AND source=?2",
        params![agent, path],
    )?;
    {
        let mut stmt =
            tx.prepare("INSERT OR REPLACE INTO multi_sessions VALUES(?1,?2,?3,?4,?5,?6)")?;
        for s in &batch.sessions {
            stmt.execute(params![
                agent,
                path,
                s.id,
                s.project,
                s.parent_id,
                s.started_ms
            ])?;
        }
        let mut stmt = tx
            .prepare("INSERT OR REPLACE INTO multi_observations VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?;
        for e in &batch.events {
            stmt.execute(params![
                agent,
                path,
                e.id,
                e.session_id,
                e.timestamp_ms,
                e.kind,
                e.model,
                serde_json::to_string(e)?
            ])?;
        }
    }
    reconcile_legacy_codex_cumulative(&tx, agent, batch)?;
    source(
        &tx,
        agent,
        path,
        Some(fingerprint),
        "available",
        &batch.warnings,
        batch.unknown_records,
    )?;
    tx.commit()?;
    Ok(())
}

struct CumulativeRow {
    source: String,
    id: String,
    session_id: String,
    payload: String,
    line: Option<u64>,
    timestamp_ms: Option<i64>,
    prefix: String,
    boundary: String,
    undated: bool,
    identity: Option<String>,
}

#[derive(Clone)]
struct CumulativePoint {
    boundary: String,
    timestamp_ms: Option<i64>,
    undated_sequence: u64,
}

struct CumulativeId {
    prefix: String,
    boundary: String,
    undated: bool,
    identity: Option<String>,
}

fn cumulative_parts(id: &str) -> Option<CumulativeId> {
    for prefix in ["usage-baseline:cumulative:", "usage:cumulative:"] {
        let Some(rest) = id.strip_prefix(prefix) else {
            continue;
        };
        if let Some(rest) = rest.strip_prefix("undated:") {
            let (identity, rest) = rest.split_once(':')?;
            let (_, boundary) = rest.split_once(':')?;
            return Some(CumulativeId {
                prefix: prefix.to_string(),
                boundary: boundary.to_string(),
                undated: true,
                identity: Some(identity.to_string()),
            });
        }
        let (timestamp, boundary) = rest.split_once(':')?;
        return Some(CumulativeId {
            prefix: prefix.to_string(),
            boundary: boundary.to_string(),
            undated: timestamp == "None",
            identity: None,
        });
    }
    None
}

type CumulativeLine = Option<(String, bool, Option<i64>)>;
type CumulativeSequences = HashMap<String, Vec<Option<CumulativePoint>>>;
type CumulativePositions = HashMap<(String, u64), usize>;

fn ordered_cumulative(rows: &[CumulativeRow]) -> (CumulativeSequences, CumulativePositions) {
    let mut lines: HashMap<String, BTreeMap<u64, CumulativeLine>> = HashMap::new();
    for row in rows {
        let Some(line) = row.line else {
            continue;
        };
        let entry = lines
            .entry(row.session_id.clone())
            .or_default()
            .entry(line)
            .or_insert_with(|| Some((row.boundary.clone(), row.undated, row.timestamp_ms)));
        if entry.as_ref() != Some(&(row.boundary.clone(), row.undated, row.timestamp_ms)) {
            *entry = None;
        }
    }

    let mut sequences = HashMap::new();
    let mut positions = HashMap::new();
    for (session, line_points) in lines {
        let mut sequence = Vec::new();
        let mut undated_sequence = 0;
        for (line, point) in line_points {
            positions.insert((session.clone(), line), sequence.len());
            sequence.push(point.map(|(boundary, undated, timestamp_ms)| {
                let point_sequence = if undated {
                    undated_sequence += 1;
                    undated_sequence
                } else {
                    0
                };
                CumulativePoint {
                    boundary,
                    timestamp_ms,
                    undated_sequence: point_sequence,
                }
            }));
        }
        sequences.insert(session, sequence);
    }
    (sequences, positions)
}

pub fn reconcile_codex_fork_copies(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id,parent_id FROM multi_sessions
         WHERE agent='codex' AND parent_id IS NOT NULL",
    )?;
    let relations: HashSet<(String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    if relations.is_empty() {
        return Ok(());
    }

    let mut stmt = conn.prepare(
        "SELECT source,id,session_id,payload,timestamp_ms,json_extract(payload,'$.evidence.line')
         FROM multi_observations
         WHERE agent='codex' AND (
             id LIKE 'usage:cumulative:%' OR id LIKE 'usage-baseline:cumulative:%'
         )",
    )?;
    let mut rows: Vec<_> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<u64>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(source, id, session_id, payload, timestamp_ms, line)| {
            cumulative_parts(&id).map(|parts| CumulativeRow {
                source,
                id,
                session_id,
                payload,
                line,
                timestamp_ms,
                prefix: parts.prefix,
                boundary: parts.boundary,
                undated: parts.undated,
                identity: parts.identity,
            })
        })
        .collect();
    drop(stmt);
    if rows.is_empty() {
        return Ok(());
    }
    let (sequences, positions) = ordered_cumulative(&rows);
    let mut rows_by_position: HashMap<(String, usize), Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(line) = row.line else {
            continue;
        };
        let Some(ordinal) = positions.get(&(row.session_id.clone(), line)) else {
            continue;
        };
        rows_by_position
            .entry((row.session_id.clone(), *ordinal))
            .or_default()
            .push(index);
    }
    let parent_by_child: HashMap<_, _> = relations.iter().cloned().collect();
    let mut relations: Vec<_> = relations.into_iter().collect();
    relations.sort_by_key(|(child, _)| {
        let mut depth = 0;
        let mut current = child.clone();
        let mut seen = HashSet::new();
        while seen.insert(current.clone()) {
            let Some(parent) = parent_by_child.get(&current) else {
                break;
            };
            depth += 1;
            current = parent.clone();
        }
        depth
    });

    for (child, parent) in relations {
        let (Some(child_sequence), Some(parent_sequence)) =
            (sequences.get(&child), sequences.get(&parent))
        else {
            continue;
        };
        let mut copied = HashSet::new();
        for (index, child_point) in child_sequence.iter().enumerate() {
            let Some(child_point) = child_point.as_ref() else {
                break;
            };
            let Some(Some(parent_point)) = parent_sequence.get(index) else {
                break;
            };
            if child_point.boundary != parent_point.boundary
                || child_point.timestamp_ms != parent_point.timestamp_ms
            {
                break;
            }
            copied.insert(index);
        }
        if copied.is_empty() {
            continue;
        }
        let mut updates = Vec::new();
        for (row_index, row) in rows.iter().enumerate() {
            if row.session_id != child && row.session_id != parent {
                continue;
            }
            let Some(line) = row.line else {
                continue;
            };
            let Some(ordinal) = positions.get(&(row.session_id.clone(), line)) else {
                continue;
            };
            if !copied.contains(ordinal) || !row.undated {
                continue;
            }
            let sequence = if row.session_id == child {
                child_sequence
            } else {
                parent_sequence
            };
            let Some(point) = sequence.get(*ordinal).and_then(Option::as_ref) else {
                continue;
            };
            if point.undated_sequence == 0 {
                continue;
            }
            let target_identity = rows_by_position
                .get(&(parent.clone(), *ordinal))
                .and_then(|indices| {
                    indices
                        .iter()
                        .find_map(|index| rows[*index].identity.clone())
                })
                .unwrap_or_else(|| parent.clone());
            let target = format!(
                "{}undated:{}:{}:{}",
                row.prefix, target_identity, point.undated_sequence, row.boundary
            );
            if row.id == target {
                continue;
            }
            updates.push((row_index, target, target_identity));
        }
        for (row_index, target, target_identity) in updates {
            let row = &rows[row_index];
            let source = row.source.clone();
            let old_id = row.id.clone();
            let mut payload: Value = serde_json::from_str(&row.payload)?;
            payload["id"] = Value::String(target.clone());
            let payload_text = payload.to_string();
            conn.execute(
                "UPDATE multi_observations SET id=?1,payload=?2
                 WHERE agent='codex' AND source=?3 AND id=?4",
                params![target, payload_text, source, old_id],
            )?;
            let row = &mut rows[row_index];
            row.id = target;
            row.payload = payload_text;
            row.identity = Some(target_identity);
        }
    }
    Ok(())
}

fn reconcile_legacy_codex_cumulative(conn: &Connection, agent: &str, batch: &Batch) -> Result<()> {
    if agent != "codex"
        || !batch
            .events
            .iter()
            .any(|event| event.id.starts_with("usage:cumulative:undated:"))
    {
        return Ok(());
    }
    let legacy = "usage:cumulative:None:";
    let mut stmt = conn.prepare(
        "SELECT source,id,session_id,payload,json_extract(payload,'$.evidence.line')
         FROM multi_observations
         WHERE agent='codex' AND id LIKE 'usage:cumulative:None:%'",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<u64>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    if rows.is_empty() {
        return Ok(());
    }

    for event in batch
        .events
        .iter()
        .filter(|event| event.id.starts_with("usage:cumulative:undated:"))
    {
        for (source, id, session, payload, line) in &rows {
            let Some(boundary) = id.strip_prefix(legacy) else {
                continue;
            };
            if event.session_id != *session
                || !event.id.ends_with(boundary)
                || event.evidence.line.map(|event_line| event_line as u64) != *line
            {
                continue;
            }
            let mut payload: Value = serde_json::from_str(payload)?;
            payload["id"] = Value::String(event.id.clone());
            conn.execute(
                "UPDATE multi_observations SET id=?1,payload=?2
                 WHERE agent='codex' AND source=?3 AND id=?4",
                params![event.id, payload.to_string(), source, id],
            )?;
        }
    }
    Ok(())
}

/// A recovered directory is represented by its files. Keep any historical file facts.
pub fn clear_directory_gap(conn: &Connection, agent: &str, root: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM multi_sources WHERE agent=?1 AND path=?2 AND status IN ('empty','unavailable')
         AND NOT EXISTS (SELECT 1 FROM multi_sessions WHERE agent=?1 AND source=?2)
         AND NOT EXISTS (SELECT 1 FROM multi_observations WHERE agent=?1 AND source=?2)",
        params![agent, root],
    )?;
    Ok(())
}

pub fn source(
    conn: &Connection,
    agent: &str,
    path: &str,
    fingerprint: Option<&str>,
    status: &str,
    warnings: &[String],
    unknown: usize,
) -> Result<()> {
    conn.execute("INSERT INTO multi_sources VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
        ON CONFLICT(agent,path) DO UPDATE SET fingerprint=excluded.fingerprint,version=excluded.version,
        status=excluded.status,warnings=excluded.warnings,unknown_records=excluded.unknown_records,analyzed_at=excluded.analyzed_at",
        params![agent,path,fingerprint,VERSION,status,serde_json::to_string(warnings)?,unknown,chrono::Utc::now().to_rfc3339()])?;
    Ok(())
}

#[derive(Default)]
pub struct Filter<'a> {
    pub agent: Option<&'a str>,
    pub project: Option<&'a str>,
    pub model: Option<&'a str>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

pub fn events(
    conn: &Connection,
    filter: &Filter<'_>,
    kind: Option<&str>,
) -> Result<Vec<(String, Option<String>, Event)>> {
    with_events(conn, filter, kind, |events| events.collect())
}

pub fn with_events<T>(
    conn: &Connection,
    filter: &Filter<'_>,
    kind: Option<&str>,
    report: impl FnOnce(&mut dyn Iterator<Item = Result<Row>>) -> Result<T>,
) -> Result<T> {
    let mut stmt = conn.prepare(
        "SELECT agent,project,payload FROM multi_events
        WHERE (?1 IS NULL OR agent=?1) AND (?2 IS NULL OR project=?2)
        AND (?3 IS NULL OR model=?3) AND (?4 IS NULL OR timestamp_ms>=?4)
        AND (?5 IS NULL OR timestamp_ms<?5) AND (?6 IS NULL OR kind=?6)
        ORDER BY timestamp_ms,id,agent",
    )?;
    let rows = stmt.query_map(
        params![
            filter.agent,
            filter.project,
            filter.model,
            filter.since,
            filter.until,
            kind
        ],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut events = rows.map(|r| {
        let (a, p, e) = r?;
        Ok((a, p, serde_json::from_str(&e)?))
    });
    report(&mut events)
}

pub fn sources(conn: &Connection, agent: Option<&str>) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare("SELECT agent,status,COUNT(*),SUM(unknown_records),SUM(json_array_length(warnings)),MAX(analyzed_at)
        FROM multi_sources WHERE (?1 IS NULL OR agent=?1) GROUP BY agent,status ORDER BY agent,status")?;
    let rows=stmt.query_map([agent],|r| Ok(serde_json::json!({"agent":r.get::<_,String>(0)?,"status":r.get::<_,String>(1)?,
        "sources":r.get::<_,u64>(2)?,"unknown_records":r.get::<_,u64>(3)?,"warnings":r.get::<_,u64>(4)?,"analyzed_at":r.get::<_,String>(5)?})))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn source_details(conn: &Connection, agent: Option<&str>) -> Result<Vec<Value>> {
    source_page(conn, agent, -1)
}

pub(super) fn source_page(
    conn: &Connection,
    agent: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT agent,path,status,warnings,unknown_records,analyzed_at
         FROM multi_sources WHERE (?1 IS NULL OR agent=?1) ORDER BY agent,path LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![agent, limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, u64>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    rows.map(|row| {
        let (agent, path, status, raw, unknown, analyzed_at) = row?;
        let mut warnings: Vec<String> = serde_json::from_str(&raw)?;
        let count = warnings.len();
        warnings.truncate(3);
        Ok(serde_json::json!({
            "agent": agent, "path": path, "status": status, "unknown_records": unknown,
            "warning_count": count, "warnings": warnings, "analyzed_at": analyzed_at,
        }))
    })
    .collect()
}

pub fn event_by_id(
    conn: &Connection,
    agent: &str,
    id: &str,
) -> Result<Option<(String, Option<String>, Event)>> {
    let row = conn
        .query_row(
            "SELECT project,payload FROM multi_events WHERE agent=?1 AND id=?2",
            params![agent, id],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    row.map(|(p, e)| Ok((agent.to_owned(), p, serde_json::from_str(&e)?)))
        .transpose()
}

pub fn save_inventory(conn: &Connection, agent: &str, rows: &[Value]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM multi_inventory WHERE agent=?1", [agent])?;
    {
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO multi_inventory VALUES(?1,?2,?3,?4,?5)")?;
        for row in rows {
            insert.execute(params![
                agent,
                row["path"].as_str(),
                row["kind"].as_str(),
                row["id"].as_str(),
                row.to_string()
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn inventory(conn: &Connection, agent: Option<&str>) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT payload FROM multi_inventory WHERE (?1 IS NULL OR agent=?1) ORDER BY agent,path",
    )?;
    let rows = stmt.query_map([agent], |r| r.get::<_, String>(0))?;
    rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_several_configuration_items_in_one_file() {
        let conn = Connection::open_in_memory().unwrap();
        initialize(&conn).unwrap();
        let rows = vec![
            serde_json::json!({"path":"/tmp/demo/mcp.json","kind":"mcp_server","id":"a"}),
            serde_json::json!({"path":"/tmp/demo/mcp.json","kind":"mcp_server","id":"b"}),
        ];
        save_inventory(&conn, "claude", &rows).unwrap();
        assert_eq!(inventory(&conn, Some("claude")).unwrap(), rows);
    }
}
