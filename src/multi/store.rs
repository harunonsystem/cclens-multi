//! Shared normalized SQLite storage, including source-level atomic replacement.
use super::{Batch, Event, Tokens, analysis::Row};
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
    tokens: Tokens,
    undated: bool,
    identity: Option<String>,
}

#[derive(Clone, PartialEq)]
struct CumulativeEvidence {
    prefix: String,
    boundary: String,
    tokens: Tokens,
    undated: bool,
    timestamp_ms: Option<i64>,
}

#[derive(Clone)]
struct CumulativePoint {
    prefix: String,
    boundary: String,
    tokens: Tokens,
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

type CumulativeLine = Option<CumulativeEvidence>;
type CumulativeSequences = HashMap<String, Vec<Option<CumulativePoint>>>;
type CumulativePositions = HashMap<(String, String, u64), usize>;

fn ordered_cumulative(rows: &[CumulativeRow]) -> (CumulativeSequences, CumulativePositions) {
    let mut lines: HashMap<(String, String), BTreeMap<u64, CumulativeLine>> = HashMap::new();
    for row in rows {
        let Some(line) = row.line else {
            continue;
        };
        let evidence = CumulativeEvidence {
            prefix: row.prefix.clone(),
            boundary: row.boundary.clone(),
            tokens: row.tokens.clone(),
            undated: row.undated,
            timestamp_ms: row.timestamp_ms,
        };
        let entry = lines
            .entry((row.session_id.clone(), row.source.clone()))
            .or_default()
            .entry(line)
            .or_insert_with(|| Some(evidence.clone()));
        if entry.as_ref() != Some(&evidence) {
            *entry = None;
        }
    }

    let mut per_session: HashMap<String, Vec<Vec<CumulativeLine>>> = HashMap::new();
    let mut positions = HashMap::new();
    for ((session, source), line_points) in lines {
        let mut sequence = Vec::new();
        for (line, point) in line_points {
            positions.insert((session.clone(), source.clone(), line), sequence.len());
            sequence.push(point);
        }
        per_session.entry(session).or_default().push(sequence);
    }

    let mut sequences = HashMap::new();
    for (session, sources) in per_session {
        let len = sources.iter().map(Vec::len).max().unwrap_or(0);
        let mut sequence = Vec::new();
        let mut undated_sequence = 0;
        for index in 0..len {
            let mut consensus = None;
            let mut found = false;
            let mut conflict = false;
            for source in &sources {
                let Some(point) = source.get(index) else {
                    continue;
                };
                let Some(point) = point.as_ref() else {
                    conflict = true;
                    break;
                };
                if !found {
                    consensus = Some(point.clone());
                    found = true;
                } else if consensus.as_ref() != Some(point) {
                    conflict = true;
                    break;
                }
            }
            if conflict || !found {
                sequence.push(None);
                continue;
            }
            let Some(evidence) = consensus else {
                continue;
            };
            let point_sequence = if evidence.undated {
                undated_sequence += 1;
                undated_sequence
            } else {
                0
            };
            sequence.push(Some(CumulativePoint {
                prefix: evidence.prefix,
                boundary: evidence.boundary,
                tokens: evidence.tokens,
                timestamp_ms: evidence.timestamp_ms,
                undated_sequence: point_sequence,
            }));
        }
        sequences.insert(session, sequence);
    }
    (sequences, positions)
}

fn payload_tokens(payload: &str) -> Tokens {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|payload| serde_json::from_value(payload["tokens"].clone()).ok())
        .unwrap_or_default()
}

fn migration_key(row: &CumulativeRow) -> (String, Option<i64>, String) {
    (row.boundary.clone(), row.timestamp_ms, row.prefix.clone())
}

fn saturating_tokens(current: &Tokens, previous: &Tokens) -> Tokens {
    let delta = |current: Option<u64>, previous: Option<u64>| {
        current
            .zip(previous)
            .map(|(current, previous)| current.saturating_sub(previous))
    };
    Tokens {
        input: delta(current.input, previous.input),
        output: delta(current.output, previous.output),
        cache_read: delta(current.cache_read, previous.cache_read),
        cache_write: delta(current.cache_write, previous.cache_write),
        reasoning: delta(current.reasoning, previous.reasoning),
        total: delta(current.total, previous.total),
    }
}

fn counters_reset(current: &Tokens, previous: &Tokens) -> bool {
    current.total.zip(previous.total).map_or_else(
        || {
            [
                current.input.zip(previous.input),
                current.output.zip(previous.output),
            ]
            .into_iter()
            .flatten()
            .any(|(current, previous)| current < previous)
        },
        |(current, previous)| current < previous,
    )
}

fn previous_cumulative<'a>(
    rows: &'a [CumulativeRow],
    row: &CumulativeRow,
) -> Option<&'a CumulativeRow> {
    let line = row.line?;
    rows.iter()
        .filter(|candidate| {
            candidate.session_id == row.session_id
                && candidate.source == row.source
                && candidate
                    .line
                    .is_some_and(|candidate_line| candidate_line < line)
        })
        .max_by_key(|candidate| candidate.line)
}

fn overwritten_gap_compatible(
    rows: &[CumulativeRow],
    legacy_row: &CumulativeRow,
    donor_previous: &CumulativeRow,
) -> bool {
    donor_previous.undated
        && rows.iter().any(|row| {
            row.session_id == legacy_row.session_id
                && row.source == legacy_row.source
                && row.line.is_some_and(|line| {
                    legacy_row
                        .line
                        .is_some_and(|legacy_line| line > legacy_line)
                })
                && row.prefix == donor_previous.prefix
                && row.boundary == donor_previous.boundary
        })
}

fn previous_evidence_compatible(
    rows: &[CumulativeRow],
    legacy_row: &CumulativeRow,
    donor_row: &CumulativeRow,
    repeated_boundary: bool,
) -> bool {
    match (
        previous_cumulative(rows, legacy_row),
        previous_cumulative(rows, donor_row),
    ) {
        (Some(legacy_previous), Some(donor_previous)) => {
            (legacy_previous.prefix == donor_previous.prefix
                && legacy_previous.boundary == donor_previous.boundary
                && legacy_previous.timestamp_ms == donor_previous.timestamp_ms)
                || overwritten_gap_compatible(rows, legacy_row, donor_previous)
        }
        (None, None) => true,
        _ => !repeated_boundary,
    }
}

fn migration_tokens_compatible(
    legacy_row: &CumulativeRow,
    donor_row: &CumulativeRow,
    rows: &[CumulativeRow],
    repeated_boundary: bool,
) -> bool {
    if !previous_evidence_compatible(rows, legacy_row, donor_row, repeated_boundary) {
        return false;
    }
    if legacy_row.tokens == donor_row.tokens {
        return true;
    }
    let (Some(legacy_previous), Some(donor_previous)) = (
        previous_cumulative(rows, legacy_row),
        previous_cumulative(rows, donor_row),
    ) else {
        return false;
    };
    if legacy_previous.boundary != donor_previous.boundary {
        return false;
    }
    let (Ok(current), Ok(donor_previous), Ok(legacy_previous)) = (
        serde_json::from_str::<Tokens>(&donor_row.boundary),
        serde_json::from_str::<Tokens>(&donor_previous.boundary),
        serde_json::from_str::<Tokens>(&legacy_previous.boundary),
    ) else {
        return false;
    };
    counters_reset(&current, &donor_previous)
        && legacy_row.tokens == saturating_tokens(&current, &legacy_previous)
}

fn ordered_legacy_matches(
    legacy: &[usize],
    donors: &[usize],
    rows: &[CumulativeRow],
) -> Vec<(usize, usize)> {
    let mut positions_by_key: HashMap<(String, Option<i64>, String), Vec<usize>> = HashMap::new();
    for (position, row_index) in donors.iter().enumerate() {
        positions_by_key
            .entry(migration_key(&rows[*row_index]))
            .or_default()
            .push(position);
    }

    let mut cursor = donors.len();
    let mut matches = Vec::new();
    let mut matched = false;
    for legacy_index in legacy.iter().rev() {
        let legacy_row = &rows[*legacy_index];
        let Some(positions) = positions_by_key.get(&migration_key(legacy_row)) else {
            if matched {
                return Vec::new();
            }
            continue;
        };
        let compatible = |position: usize| {
            position < cursor
                && migration_tokens_compatible(
                    legacy_row,
                    &rows[donors[position]],
                    rows,
                    positions.len() > 1,
                )
        };
        let donor_position = positions
            .iter()
            .copied()
            .find(|position| {
                compatible(*position) && rows[donors[*position]].line == legacy_row.line
            })
            .or_else(|| {
                positions
                    .iter()
                    .rev()
                    .copied()
                    .find(|position| compatible(*position))
            });
        let Some(donor_position) = donor_position else {
            if matched {
                return Vec::new();
            }
            continue;
        };
        matched = true;
        cursor = donor_position;
        matches.push((*legacy_index, donors[donor_position]));
    }
    matches.reverse();
    matches
}

fn rewrite_cumulative_rows(
    conn: &Connection,
    rows: &mut [CumulativeRow],
    updates: Vec<(usize, String, String, Option<Tokens>)>,
) -> Result<()> {
    for (row_index, target, target_identity, tokens) in updates {
        let row = &rows[row_index];
        let source = row.source.clone();
        let old_id = row.id.clone();
        let mut payload: Value = serde_json::from_str(&row.payload)?;
        payload["id"] = Value::String(target.clone());
        if let Some(tokens) = &tokens {
            payload["tokens"] = serde_json::to_value(tokens)?;
        }
        let payload_text = payload.to_string();
        conn.execute(
            "UPDATE multi_observations SET id=?1,payload=?2
             WHERE agent='codex' AND source=?3 AND id=?4",
            params![target, payload_text, source, old_id],
        )?;
        let row = &mut rows[row_index];
        row.id = target;
        row.payload = payload_text;
        if let Some(tokens) = tokens {
            row.tokens = tokens;
        }
        row.identity = Some(target_identity);
    }
    Ok(())
}

pub fn reconcile_codex_cumulative_identities(conn: &Connection) -> Result<()> {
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
            let tokens = payload_tokens(&payload);
            cumulative_parts(&id).map(|parts| CumulativeRow {
                source,
                id,
                session_id,
                payload,
                line,
                timestamp_ms,
                prefix: parts.prefix,
                boundary: parts.boundary,
                tokens,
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
    let parent_by_child: HashMap<_, _> = relations.iter().cloned().collect();
    let legacy_missing_baselines: HashSet<String> = parent_by_child
        .keys()
        .filter(|session| {
            rows.iter().any(|row| {
                row.session_id == **session && row.id.starts_with("usage:cumulative:None:")
            }) && !rows.iter().any(|row| {
                row.session_id == **session && row.prefix == "usage-baseline:cumulative:"
            })
        })
        .map(|session| session.to_string())
        .collect();
    let mut legacy_groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut donor_groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.line.is_none() || !row.undated {
            continue;
        }
        let key = (row.session_id.clone(), row.source.clone());
        if row.identity.is_some() {
            donor_groups.entry(key).or_default().push(index);
        } else if row.id.starts_with("usage:cumulative:None:") {
            legacy_groups.entry(key).or_default().push(index);
        }
    }
    for group in legacy_groups.values_mut().chain(donor_groups.values_mut()) {
        group.sort_by_key(|index| rows[*index].line);
    }

    let mut legacy_updates = Vec::new();
    for ((session, source), legacy) in &legacy_groups {
        let mut best = 0;
        let mut candidates = Vec::new();
        for ((donor_session, donor_source), donors) in &donor_groups {
            if donor_session != session || donor_source == source {
                continue;
            }
            let matches = ordered_legacy_matches(legacy, donors, &rows);
            if matches.len() > best {
                best = matches.len();
                candidates.clear();
            }
            if matches.len() == best {
                candidates.push(matches);
            }
        }
        let mut targets: HashMap<usize, HashSet<(String, String, String)>> = HashMap::new();
        for matches in candidates {
            for (legacy_index, donor_index) in matches {
                let donor = &rows[donor_index];
                let Some(identity) = donor.identity.clone() else {
                    continue;
                };
                targets.entry(legacy_index).or_default().insert((
                    donor.id.clone(),
                    identity,
                    serde_json::to_string(&donor.tokens).unwrap_or_default(),
                ));
            }
        }
        for (legacy_index, row_targets) in targets {
            if row_targets.len() != 1 {
                continue;
            }
            let (target, identity, token_text) = row_targets.into_iter().next().unwrap();
            let tokens = serde_json::from_str(&token_text).unwrap_or_default();
            legacy_updates.push((legacy_index, target, identity, Some(tokens)));
        }
    }
    rewrite_cumulative_rows(conn, &mut rows, legacy_updates)?;

    let mut rows_by_position: HashMap<(String, usize), Vec<usize>> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(line) = row.line else {
            continue;
        };
        let Some(ordinal) = positions.get(&(row.session_id.clone(), row.source.clone(), line))
        else {
            continue;
        };
        rows_by_position
            .entry((row.session_id.clone(), *ordinal))
            .or_default()
            .push(index);
    }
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
        let parent_missing_legacy_baseline = legacy_missing_baselines.contains(&parent);
        let child_has_baseline = rows
            .iter()
            .any(|row| row.session_id == child && row.prefix == "usage-baseline:cumulative:");
        let shifted_legacy_baseline = parent_missing_legacy_baseline && child_has_baseline;
        let mut copied = HashMap::new();
        for (child_ordinal, child_point) in child_sequence.iter().enumerate() {
            let Some(child_point) = child_point.as_ref() else {
                break;
            };
            let Some(parent_ordinal) = (if shifted_legacy_baseline {
                child_ordinal.checked_sub(1)
            } else {
                Some(child_ordinal)
            }) else {
                continue;
            };
            let Some(Some(parent_point)) = parent_sequence.get(parent_ordinal) else {
                break;
            };
            if child_point.boundary != parent_point.boundary
                || child_point.timestamp_ms != parent_point.timestamp_ms
            {
                break;
            }
            if child_point.prefix == "usage:cumulative:"
                && parent_point.prefix == "usage:cumulative:"
                && child_point.tokens != parent_point.tokens
            {
                break;
            }
            copied.insert(child_ordinal, parent_ordinal);
        }
        if copied.is_empty() {
            continue;
        }
        let copied_parent: HashMap<_, _> = copied
            .iter()
            .map(|(child_ordinal, parent_ordinal)| (*parent_ordinal, *child_ordinal))
            .collect();
        let mut updates = Vec::new();
        for (row_index, row) in rows.iter().enumerate() {
            if row.session_id != child && row.session_id != parent {
                continue;
            }
            let Some(line) = row.line else {
                continue;
            };
            let Some(ordinal) = positions.get(&(row.session_id.clone(), row.source.clone(), line))
            else {
                continue;
            };
            let parent_ordinal = if row.session_id == child {
                copied.get(ordinal).copied()
            } else {
                copied_parent.get(ordinal).map(|_| *ordinal)
            };
            let Some(parent_ordinal) = parent_ordinal else {
                continue;
            };
            if !row.undated {
                continue;
            }
            let Some(point) = parent_sequence.get(parent_ordinal).and_then(Option::as_ref) else {
                continue;
            };
            if point.undated_sequence == 0 {
                continue;
            }
            let target_identity = rows_by_position
                .get(&(parent.clone(), parent_ordinal))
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
            updates.push((row_index, target, target_identity, None));
        }
        rewrite_cumulative_rows(conn, &mut rows, updates)?;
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
