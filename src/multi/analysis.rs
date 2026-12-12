//! Pure reports over normalized events. No input, database, clock or CLI access.
use super::Event;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug)]
pub enum Period {
    Day,
    Week,
    Month,
    Year,
}

pub type Row = (String, Option<String>, Event);
pub type Rows = [Row];
type UsageKey = (String, Option<String>, Option<String>, Option<String>);
type PromptKey = (String, Option<String>, Option<String>);

#[derive(Default)]
struct UsageTotals {
    events: usize,
    sums: [Option<u64>; 6],
    known: [usize; 6],
    cost: f64,
    known_cost: usize,
    estimated: usize,
    unavailable: usize,
    unknown_timestamp: usize,
}

pub fn usage(
    events: impl IntoIterator<Item = Result<Row>>,
    period: Option<Period>,
) -> Result<Value> {
    let mut groups: BTreeMap<UsageKey, UsageTotals> = BTreeMap::new();
    for row in events {
        let (a, p, e) = row?;
        let bucket = period.and_then(|period| {
            e.timestamp_ms
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|d| match period {
                    Period::Day => d.format("%Y-%m-%d").to_string(),
                    Period::Week => d.format("%G-W%V").to_string(),
                    Period::Month => d.format("%Y-%m").to_string(),
                    Period::Year => d.format("%Y").to_string(),
                })
        });
        let totals = groups.entry((a, p, e.model, bucket)).or_default();
        totals.events += 1;
        for (i, value) in [
            e.tokens.input,
            e.tokens.output,
            e.tokens.cache_read,
            e.tokens.cache_write,
            e.tokens.total,
            e.tokens.reasoning,
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(value) = value {
                totals.sums[i] = if totals.known[i] == 0 {
                    Some(value)
                } else {
                    totals.sums[i].and_then(|sum| sum.checked_add(value))
                };
                totals.known[i] += 1;
            }
        }
        if let Some(cost) = e.api_cost_usd {
            totals.cost += cost;
            totals.known_cost += 1;
        }
        totals.estimated += usize::from(e.measurement == "estimated");
        totals.unavailable += usize::from(e.measurement == "unavailable");
        totals.unknown_timestamp += usize::from(e.timestamp_ms.is_none());
    }
    let rows:Vec<_>=groups.into_iter().map(|((a,p,m,b),totals)|{
        let [i,o,r,w,t,reason] = totals.sums;
        let [ki,ko,kr,kw,kt,k_reason] = totals.known;
        json!({"agent":a,"project":p,"model":m,"bucket":b,"usage_events":totals.events,
            "input_tokens":i,"output_tokens":o,"cache_read_tokens":r,"cache_write_tokens":w,"reasoning_tokens":reason,"total_tokens":t,
            "known_input_events":ki,"known_output_events":ko,"known_cache_read_events":kr,"known_cache_write_events":kw,"known_reasoning_events":k_reason,"known_total_events":kt,
            "reported_api_equivalent_usd":(totals.known_cost>0).then_some(totals.cost),"known_cost_events":totals.known_cost,"actual_payment_usd":null,
            "measurement":if totals.unavailable==totals.events{"unavailable"}else if totals.estimated>0{"estimated"}else{"measured"},
             "estimated_usage_events":totals.estimated,"unavailable_usage_events":totals.unavailable,"cost_measurement":if totals.known_cost==0{"unavailable"}else{"estimated"},"cost_source":"logged_api_equivalent","payment_measurement":"unavailable","unknown_timestamp_events":totals.unknown_timestamp})
    }).collect();
    Ok(
        json!({"rows":rows,"timezone":"UTC","input_includes_cache":true,"reasoning_is_output_subset":true}),
    )
}

fn evidence(a: &str, e: &Event) -> Value {
    json!({"agent":a,"id":e.id,"session_id":e.session_id,"timestamp_ms":e.timestamp_ms,"source":e.evidence})
}
pub fn failures(events: impl IntoIterator<Item = Result<Row>>, min: u32) -> Result<Value> {
    let mut groups: BTreeMap<UsageKey, (usize, Vec<Value>)> = BTreeMap::new();
    for row in events {
        let (a, p, e) = row?;
        let (count, examples) = groups
            .entry((a.clone(), p, e.tool.clone(), e.category.clone()))
            .or_default();
        *count += 1;
        if examples.len() < 3 {
            examples.push(evidence(&a, &e));
        }
    }
    let mut rows:Vec<_>=groups.into_iter().filter(|(_,(count,_))|*count>=min as usize).map(|((a,p,t,c),(count,examples))|json!({"agent":a,"project":p,"tool":t,"category":c,
        "count":count,"failure_measurement":"measured","category_measurement":"estimated","examples":examples})).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r["count"].as_u64().unwrap_or(0)));
    Ok(json!({"rows":rows}))
}
pub fn stuck(events: &Rows, gap: u32, min: u32) -> Value {
    let mut edits = Vec::new();
    let mut timeline: HashMap<_, Vec<(i64, &Event)>> = HashMap::new();
    let mut unknown = 0;
    for (agent, project, event) in events {
        let Some(ms) = event.timestamp_ms else {
            unknown += 1usize;
            continue;
        };
        let Some(path) = event.target.as_deref() else {
            continue;
        };
        let epoch = ms.div_euclid(1000);
        timeline
            .entry((agent.as_str(), event.session_id.as_str(), path))
            .or_default()
            .push((epoch, event));
        edits.push(crate::core::thrash::FileEdit {
            session_id: format!("{agent}:{}", event.session_id),
            project: project.clone().unwrap_or_default(),
            path: path.to_owned(),
            epoch,
        });
    }
    for entries in timeline.values_mut() {
        entries.sort_by_key(|(epoch, _)| *epoch);
    }
    let episodes = crate::core::thrash::detect_thrash(&edits, i64::from(gap), min);
    let rows: Vec<_> = episodes.iter().map(|ep| {
        let (agent, session) = ep.session_id.split_once(':').unwrap();
        let entries = &timeline[&(agent, session, ep.path.as_str())];
        let start = entries.partition_point(|(epoch, _)| *epoch < ep.start_epoch);
        let examples: Vec<_> = entries[start..].iter()
            .take_while(|(epoch, _)| *epoch <= ep.end_epoch)
            .take(3).map(|(_, e)| evidence(agent, e)).collect();
        json!({
            "agent":agent, "session_id":session, "project":(!ep.project.is_empty()).then_some(&ep.project),
            "path":ep.path, "edits":ep.edits, "start_epoch":ep.start_epoch,
            "end_epoch":ep.end_epoch, "measurement":"estimated", "examples":examples
        })
    }).collect();
    json!({"rows":rows,"signal":"edit_density","proves_failed_repair":false,
        "unknown_timestamp_edits":unknown,"gap_seconds":gap,"min_edits":min})
}

pub fn prompts(events: impl IntoIterator<Item = Result<Row>>) -> Result<Value> {
    let mut groups: BTreeMap<PromptKey, (usize, Vec<Value>)> = BTreeMap::new();
    for row in events {
        let (a, p, e) = row?;
        let (count, examples) = groups
            .entry((a.clone(), p, e.category.clone()))
            .or_default();
        *count += 1;
        if examples.len() < 3 {
            examples.push(evidence(&a, &e));
        }
    }
    let rows: Vec<_> = groups
        .into_iter()
        .map(|((a, p, c), (count, examples))| {
            json!({"agent":a,"project":p,"classification":c,"count":count,"measurement":"estimated",
        "examples":examples})
        })
        .collect();
    Ok(json!({"rows":rows}))
}
#[derive(Default, Clone, Copy)]
struct TraceCounts {
    reads: usize,
    invocations: usize,
}

pub fn inventory(rows: Vec<Value>, traces: &Rows, project: Option<&str>) -> Value {
    let mut catalog = Inventory::new(rows, project);
    for (agent, project, event) in traces {
        catalog.observe(agent, project.as_deref(), event);
    }
    catalog.finish()
}

pub(super) struct Inventory {
    rows: Vec<Value>,
    counts: HashMap<(String, String, Option<String>), TraceCounts>,
    traces: usize,
}

fn skill_key(row: &Value) -> Option<(String, String, Option<String>)> {
    if row["kind"] != "skill" {
        return None;
    }
    Some((
        row["agent"].as_str()?.to_owned(),
        row["id"].as_str()?.to_owned(),
        row["project"].as_str().map(str::to_owned),
    ))
}

impl Inventory {
    pub(super) fn new(mut rows: Vec<Value>, project: Option<&str>) -> Self {
        rows.retain(|r| project.is_none_or(|p| r["project"].as_str() == Some(p)));
        let counts = rows
            .iter()
            .filter_map(skill_key)
            .map(|key| (key, TraceCounts::default()))
            .collect();
        Self {
            rows,
            counts,
            traces: 0,
        }
    }

    pub(super) fn observe(&mut self, agent: &str, project: Option<&str>, event: &Event) {
        self.traces += 1;
        let Some(target) = &event.target else { return };
        let mut key = (agent.to_owned(), target.clone(), project.map(str::to_owned));
        // Project skills shadow the global skill only within their own project.
        if key.2.is_some() && !self.counts.contains_key(&key) {
            key.2 = None;
        }
        if let Some(counts) = self.counts.get_mut(&key) {
            if event.category.as_deref() == Some("read") {
                counts.reads += 1;
            } else {
                counts.invocations += 1;
            }
        }
    }

    pub(super) fn finish(mut self) -> Value {
        for row in &mut self.rows {
            let counts = skill_key(row)
                .map(|key| self.counts[&key])
                .unwrap_or_default();
            row["observed_invocations"] =
                json!((counts.invocations > 0).then_some(counts.invocations));
            row["observed_reads"] = json!((counts.reads > 0).then_some(counts.reads));
            row["usage_status"] = json!(if counts.invocations + counts.reads == 0 {
                "unavailable"
            } else {
                "observed_trace"
            });
            row["uses"] = Value::Null;
            row["loaded"] = Value::Null;
        }
        json!({"rows":self.rows,"observed_skill_traces":self.traces,"note":"Observed trace counts are lower bounds. Installed or read does not prove loaded; absent traces do not prove unused."})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_usage_keeps_unknowns_coverage_and_unsigned_overflow() {
        let events = [
            Event {
                tokens: super::super::Tokens {
                    input: Some(u64::MAX),
                    output: Some(3),
                    ..Default::default()
                },
                measurement: "estimated".into(),
                ..Default::default()
            },
            Event {
                tokens: super::super::Tokens {
                    input: Some(1),
                    ..Default::default()
                },
                measurement: "measured".into(),
                ..Default::default()
            },
            Event {
                measurement: "unavailable".into(),
                ..Default::default()
            },
        ]
        .into_iter()
        .map(|e| Ok(("claude".into(), None, e)));
        let report = usage(events, None).unwrap();
        let row = &report["rows"][0];
        assert_eq!(row["usage_events"], 3);
        assert!(row["input_tokens"].is_null());
        assert_eq!(row["known_input_events"], 2);
        assert_eq!(row["output_tokens"], 3);
        assert_eq!(row["known_output_events"], 1);
        assert!(row["cache_read_tokens"].is_null());
        assert_eq!(row["known_cache_read_events"], 0);
        assert_eq!(row["measurement"], "estimated");
        assert_eq!(row["unavailable_usage_events"], 1);
        assert_eq!(row["unknown_timestamp_events"], 3);
        assert!(usage(std::iter::once(Err(anyhow::anyhow!("read error"))), None).is_err());
    }

    #[test]
    fn edit_evidence_is_scoped_to_each_burst_and_uses_floor_seconds() {
        let rows: Vec<Row> = [-1500, -100, 10000, 11000, 12000, 13000]
            .into_iter()
            .enumerate()
            .map(|(i, t)| {
                (
                    "codex".into(),
                    None,
                    Event {
                        id: i.to_string(),
                        session_id: "s:1".into(),
                        target: Some("src/example.rs".into()),
                        timestamp_ms: Some(t),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let report = stuck(&rows, 1, 2);
        assert_eq!(report["rows"][1]["start_epoch"], -2);
        assert_eq!(report["rows"][1]["end_epoch"], -1);
        assert_eq!(report["rows"][0]["examples"][0]["id"], "2");
        assert_eq!(report["rows"][0]["examples"].as_array().unwrap().len(), 3);
        assert_eq!(report["rows"][1]["examples"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn inventory_attributes_traces_to_project_overrides_without_double_counting() {
        let catalog = vec![
            json!({"agent":"claude","kind":"skill","id":"review","project":null}),
            json!({"agent":"claude","kind":"skill","id":"review","project":"/tmp/example"}),
            json!({"agent":"claude","kind":"rule","id":"review","project":null}),
        ];
        let trace = |project: &str, category: &str| {
            (
                "claude".into(),
                Some(project.into()),
                Event {
                    kind: "skill".into(),
                    target: Some("review".into()),
                    category: Some(category.into()),
                    ..Default::default()
                },
            )
        };
        let traces = vec![trace("/tmp/example", "invoke"), trace("/tmp/other", "read")];
        let report = inventory(catalog, &traces, None);
        assert!(report["rows"][0]["observed_invocations"].is_null());
        assert_eq!(report["rows"][0]["observed_reads"], 1);
        assert_eq!(report["rows"][1]["observed_invocations"], 1);
        assert!(report["rows"][1]["observed_reads"].is_null());
        assert_eq!(report["rows"][2]["usage_status"], "unavailable");
    }
}
