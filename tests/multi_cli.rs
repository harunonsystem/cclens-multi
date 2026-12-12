use serde_json::{Value, json};
use std::{
    fs,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn synthetic_home(label: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "cclens-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    root.canonicalize().unwrap()
}

fn cli(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cclens-multi"))
        .current_dir(std::env::temp_dir())
        .env("HOME", root)
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("XDG_DATA_HOME")
        .args(args)
        .arg("--db")
        .arg(root.join("analysis.db"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

fn rewrite_undated_rows_as_legacy(conn: &rusqlite::Connection) {
    let mut stmt = conn
        .prepare("SELECT source,id,payload FROM multi_observations WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:%'")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(stmt);
    for (source, id, payload) in rows {
        let boundary = id.splitn(6, ':').nth(5).unwrap();
        let legacy = format!("usage:cumulative:None:{boundary}");
        let mut payload: Value = serde_json::from_str(&payload).unwrap();
        payload["id"] = json!(legacy.clone());
        conn.execute(
            "UPDATE multi_observations SET id=?1,payload=?2 WHERE agent='codex' AND source=?3 AND id=?4",
            rusqlite::params![legacy, payload.to_string(), source, id],
        )
        .unwrap();
    }
}

#[test]
fn codex_search_no_matches_are_not_reported_as_failures() {
    let root = synthetic_home("search-no-match");
    fs::create_dir_all(root.join("codex")).unwrap();
    let commands = [
        // An empty search result is not an execution error.
        (
            json!(["/bin/zsh", "-lc", "rg -n 'alpha|beta' /work/file"]),
            json!(1),
            json!(""),
            false,
        ),
        (
            json!(["/bin/bash", "-c", "rg -n \"alpha|beta\" /work/file"]),
            json!(1),
            json!(" \n"),
            false,
        ),
        (
            json!(["rg", "alpha", "/work/file"]),
            json!(1),
            json!(""),
            false,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg -n 'alpha#beta' /work/file"]),
            json!(1),
            json!(""),
            false,
        ),
        // Genuine errors, compound commands, and unknown records stay visible.
        (
            json!(["/bin/sh", "-c", "rg -q alpha /work/file # '\nfalse # '"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /missing"]),
            json!(2),
            json!("No such file or directory"),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file"]),
            json!(1),
            json!("permission denied"),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file && false"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file; false"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file | false"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg \"$(false)\" /work/file"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file 2>/dev/null"]),
            json!(1),
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file"]),
            Value::Null,
            json!(""),
            true,
        ),
        (
            json!(["/bin/zsh", "-lc", "rg alpha /work/file"]),
            json!(1),
            Value::Null,
            true,
        ),
        (Value::Null, json!(1), json!(""), true),
        (
            json!(["/bin/zsh", "-lc", "false"]),
            json!(1),
            json!(""),
            true,
        ),
    ];
    let mut records =
        vec![json!({"type":"session_meta","payload":{"id":"search-session","cwd":"/work"}})];
    for (i, (command, code, output, _)) in commands.iter().enumerate() {
        records.push(
            json!({"type":"event_msg","timestamp":"2026-01-01T00:00:01Z",
            "payload":{"type":"item_completed","item":{"type":"CommandExecution",
                "id":format!("command-{i}"),"status":"failed","command":command,
                "exit_code":code,"aggregated_output":output}}}),
        );
    }
    fs::write(
        root.join("codex/session.jsonl"),
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let home = root.to_string_lossy();
    let codex_root = root.join("codex");
    let args = [
        "failures",
        "--home",
        &home,
        "--agent",
        "codex",
        "--codex",
        codex_root.to_str().unwrap(),
        "--min-count",
        "1",
        "--json",
    ];
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let failure_count: u64 = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["count"].as_u64().unwrap())
        .sum();
    assert_eq!(
        failure_count,
        commands.iter().filter(|(_, _, _, failed)| *failed).count() as u64
    );
    for row in report["rows"].as_array().unwrap() {
        for example in row["examples"].as_array().unwrap() {
            let id = example["id"].as_str().unwrap();
            let index: usize = id.rsplit('-').next().unwrap().parse().unwrap();
            assert!(
                commands[index].3,
                "no-match search appeared in failures: {id}"
            );
        }
    }
    // An older cached extraction must be rebuilt even when its input is unchanged.
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute("DELETE FROM multi_observations WHERE agent='codex'", [])
        .unwrap();
    conn.execute(
        "UPDATE multi_sources SET version='multi-5' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);
    let retry = cli(&root, &args);
    assert!(retry.status.success());
    let retried: Value = serde_json::from_slice(&retry.stdout).unwrap();
    assert_eq!(retried["rows"], report["rows"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pi_codemode_failures_use_script_error_without_misclassifying_output() {
    let root = synthetic_home("pi-script-error");
    fs::create_dir_all(root.join("pi")).unwrap();
    let mut records = vec![json!({"type":"session","id":"synthetic-session","cwd":"/tmp/demo"})];
    let cases = [
        (
            "codemode",
            "Error: Offset 210 is beyond end of file (174 lines total)",
            "modern",
            false,
        ),
        (
            "codemode",
            "Error: Offset 210 is beyond end of file (174 lines total)",
            "legacy",
            true,
        ),
        (
            "codemode",
            "Script execution timed out after 120 seconds",
            "modern",
            true,
        ),
        ("read", "", "ordinary", true),
        (
            "codemode",
            "Error: Unexpected script result",
            "unknown",
            true,
        ),
    ];
    for (index, (tool, error, shape, has_call)) in cases.iter().enumerate() {
        let call_id = format!("call-{index}");
        let timestamp = |offset| format!("2026-01-01T00:00:{:02}Z", index * 2 + offset);
        if *has_call {
            records.push(json!({
                "type":"message","id":format!("assistant-{index}"),"timestamp":timestamp(1),
                "message":{"role":"assistant","content":[{"type":"toolCall","id":call_id,"name":tool,"arguments":{}}]}
            }));
        }
        let (content, details) = match *shape {
            "modern" => (
                json!([
                    {"type":"text","text":format!("Script error: {error}")},
                    {"type":"text","text":"const timeoutSeconds = 120;"}
                ]),
                json!({"codeMode":true,"scriptError":error,"calls":[{"id":"trace-1","name":"read","args":{},"status":"error","durationMs":1,"error":error}]}),
            ),
            "legacy" => (
                json!([{"type":"text","text":format!("Script failed\nWall time 0.0 seconds\nOutput:\nconst timeoutSeconds = 120;\n\nScript error:\nExample timeout in documentation\nScript error:\n{error}\n\nTool calls made before the failure (they are not undone): read (ok), read (error)")}]),
                json!({"calls":[{"id":"trace-1","name":"read","args":{},"status":"error","durationMs":1,"error":error}]}),
            ),
            "ordinary" => (
                json!([{"type":"text","text":"Script error: timeoutSeconds is an argument\nordinary tool error"}]),
                json!({}),
            ),
            _ => (
                json!([{"type":"text","text":"Script failed\nOutput:\nconst timeoutSeconds = 120;\nError summary:\nError: unknown envelope"}]),
                json!({"codeMode":true}),
            ),
        };
        records.push(json!({
            "type":"message","id":format!("result-{index}"),"timestamp":timestamp(2),
            "message":{"role":"toolResult","toolCallId":call_id,"isError":true,"content":content,"details":details}
        }));
    }
    fs::write(
        root.join("pi/session.jsonl"),
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let home = root.to_string_lossy();
    let output = cli(
        &root,
        &[
            "failures",
            "--home",
            &home,
            "--agent",
            "pi",
            "--pi",
            root.join("pi").to_str().unwrap(),
            "--min-count",
            "1",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut rows: Vec<_> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["tool"].as_str().map(str::to_owned),
                row["category"].as_str().unwrap().to_owned(),
                row["count"].as_u64().unwrap(),
            )
        })
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        vec![
            (None, "other".into(), 1),
            (Some("codemode".into()), "other".into(), 1),
            (Some("codemode".into()), "timeout".into(), 2),
            (Some("read".into()), "timeout".into(), 1),
        ]
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn inventory_preserves_startup_and_body_costs_without_guessing_other_runtimes() {
    let root = synthetic_home("inventory-cost");
    let content = "---\ndescription: abcd\n---\nsynthetic private body";
    for agent in ["claude", "codex"] {
        let dir = root.join(format!(".{agent}"));
        fs::create_dir_all(dir.join("skills/review")).unwrap();
        fs::write(dir.join("skills/review/SKILL.md"), content).unwrap();
    }
    fs::create_dir_all(root.join(".claude/projects")).unwrap();
    fs::write(root.join(".claude/projects/session.jsonl"),
        r#"{"type":"assistant","uuid":"synthetic","sessionId":"synthetic-session","message":{"id":"synthetic-message","usage":{"input_tokens":1,"output_tokens":1}}}"#
    ).unwrap();
    fs::create_dir_all(root.join(".codex/sessions")).unwrap();
    fs::write(
        root.join(".codex/sessions/session.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"synthetic-codex"}}"#,
    )
    .unwrap();
    let home = root.to_string_lossy();
    let refreshed = cli(&root, &["inventory", "--home", &home, "--json"]);
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    let frozen = cli(&root, &["inventory", "--frozen", "--json"]);
    assert!(frozen.status.success());
    let report: Value = serde_json::from_slice(&frozen.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    let claude = rows
        .iter()
        .find(|r| r["agent"] == "claude" && r["id"] == "review")
        .unwrap();
    assert_eq!(claude["startup_tokens"], 1);
    assert_eq!(claude["static_tokens"], 12);
    assert_eq!(claude["load_mode"], "startup_description");
    assert_eq!(claude["startup_measurement"], "estimated");
    assert_eq!(claude["on_demand_tokens"], 12);
    let codex = rows
        .iter()
        .find(|r| r["agent"] == "codex" && r["id"] == "review")
        .unwrap();
    for field in ["startup_tokens", "on_demand_tokens", "load_mode"] {
        assert!(codex.get(field).unwrap().is_null());
    }
    assert_eq!(codex["startup_measurement"], "unavailable");
    assert!(!report.to_string().contains("synthetic private body"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn four_agent_cli_is_idempotent_and_keeps_missing_counters_unknown() {
    let root = synthetic_home("multi-test");
    for agent in ["claude", "codex", "pi"] {
        fs::create_dir_all(root.join(agent)).unwrap();
    }
    fs::write(root.join("claude/session.jsonl"), concat!(
        "{\"type\":\"assistant\",\"uuid\":\"u1\",\"sessionId\":\"s1\",\"cwd\":\"/tmp/demo\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"message\":{\"id\":\"m1\",\"model\":\"claude-demo\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":3,\"cache_creation_input_tokens\":2,\"output_tokens\":5}}}\n",
        "{\"type\":\"assistant\",\"uuid\":\"u2\",\"sessionId\":\"s1\",\"cwd\":\"/tmp/demo\",\"timestamp\":\"2026-01-01T00:00:02Z\",\"message\":{\"id\":\"m1\",\"model\":\"claude-demo\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":3,\"cache_creation_input_tokens\":2,\"output_tokens\":5}}}\n"
    )).unwrap();
    let codex = [
        json!({"type":"session_meta","payload":{"id":"s2","cwd":"/tmp/demo"}}),
        json!({"type":"turn_context","payload":{"model":"codex-demo"}}),
        json!({"type":"token_usage_record","timestamp":"2026-01-01T00:00:02Z","payload":{"session_id":"s2","thread_id":"s2","turn_id":"t1","response_id":"r1","usage":{"input_tokens":20,"cached_input_tokens":4,"output_tokens":6,"total_tokens":26}}}),
    ];
    fs::write(
        root.join("codex/session.jsonl"),
        codex
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    fs::write(root.join("pi/session.jsonl"), [
        json!({"type":"session","id":"s3","cwd":"/tmp/demo","version":3}),
        json!({"type":"message","id":"p1","timestamp":"2026-01-01T00:00:03Z","message":{"role":"assistant","model":"pi-demo","usage":{"input":30,"cacheRead":0,"cacheWrite":0,"output":7,"totalTokens":37}}}),
        json!({"type":"message","id":"p2","timestamp":"2026-01-01T00:00:04Z","message":{"role":"assistant","model":"pi-demo"}}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    // Short pi IDs may collide across sessions, while copied prefixes keep timestamp too.
    fs::write(root.join("pi/independent.jsonl"), [
        json!({"type":"session","id":"independent","cwd":"/tmp/demo","version":3}),
        json!({"type":"message","id":"p1","timestamp":"2026-01-01T00:00:05Z","message":{"role":"assistant","model":"pi-demo","usage":{"input":1,"cacheRead":0,"cacheWrite":0,"output":8,"totalTokens":9}}}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    fs::copy(root.join("pi/session.jsonl"), root.join("pi/copy.jsonl")).unwrap();
    let conn = rusqlite::Connection::open(root.join("opencode.db")).unwrap();
    conn.execute_batch("CREATE TABLE session(id TEXT, directory TEXT, parent_id TEXT,time_created INTEGER); CREATE TABLE message(id TEXT,session_id TEXT,data TEXT); CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,data TEXT);").unwrap();
    conn.execute(
        "INSERT INTO session VALUES('s4','/tmp/demo',NULL,1767225600000)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO message VALUES('o1','s4',?1)", [json!({"role":"assistant","modelID":"oc-demo","providerID":"demo","time":{"created":1767225604000_i64},"tokens":{"input":40,"output":8,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.01}).to_string()]).unwrap();
    for i in 0..3 {
        conn.execute(
            "INSERT INTO message VALUES(?1,'s4',?2)",
            rusqlite::params![
                format!("user{i}"),
                json!({"role":"user","time":{"created":1767225605000_i64+i}}).to_string()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES(?1,?2,'s4',?3)",
            rusqlite::params![
                format!("text{i}"),
                format!("user{i}"),
                json!({"type":"text","text":"synthetic instruction"}).to_string()
            ],
        )
        .unwrap();
    }
    drop(conn);
    // Own paths so args never borrow temporary PathBuf values.
    let paths: Vec<_> = ["claude", "codex", "pi", "opencode.db"]
        .iter()
        .map(|p| root.join(p).to_string_lossy().into_owned())
        .collect();
    let home = root.to_string_lossy();
    let args = vec![
        "analyze",
        "--json",
        "--home",
        &home,
        "--claude",
        &paths[0],
        "--codex",
        &paths[1],
        "--pi",
        &paths[2],
        "--opencode",
        &paths[3],
    ];
    let mut preview_args = args.clone();
    preview_args.push("--dry-run");
    let preview = cli(&root, &preview_args);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let _: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert!(!root.join("analysis.db").exists());
    let mut coverage = None;
    for attempt in 0..3 {
        let out = cli(&root, &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let analysis: Value = serde_json::from_slice(&out.stdout).unwrap();
        if attempt > 0 {
            assert_eq!(analysis["parsed_sources"], 0);
            assert_eq!(coverage.as_ref(), Some(&analysis["sources_with_gaps"]));
        }
        coverage = Some(analysis["sources_with_gaps"].clone());
    }
    let out = cli(&root, &["usage", "--frozen", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter()
            .map(|r| r["output_tokens"].as_u64().unwrap())
            .sum::<u64>(),
        34
    );
    assert!(
        rows.iter()
            .any(|r| r["agent"] == "pi" && r["usage_events"] == 3 && r["known_output_events"] == 2)
    );
    assert!(rows.iter().all(|r| r["actual_payment_usd"].is_null()));
    let limited = cli(&root, &["usage", "--frozen", "--limit", "1", "--json"]);
    assert!(limited.status.success());
    let limited: Value = serde_json::from_slice(&limited.stdout).unwrap();
    assert_eq!(limited["total_rows"], 4);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["rows"], json!([rows[0]]));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn copied_rollouts_diagnostics_and_closed_stdin_errors_are_safe() {
    let root = synthetic_home("evidence-test");
    fs::create_dir_all(root.join(".codex/sessions")).unwrap();
    let mut records = vec![
        json!({"type":"session_meta","payload":{"id":"thread","cwd":"/tmp/demo"}}),
        json!({"type":"turn_context","payload":{"model":"demo-model"}}),
        json!({"type":"response_item","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"message","role":"user","id":"u1","content":[{"type":"input_text","text":"continue"}]}}),
        json!({"type":"response_item","timestamp":"2026-01-01T00:00:01Z","metadata":{"client_authored":false},"payload":{"type":"message","role":"user","id":"injected","content":[{"text":"PROMPT_SECRET"}]}}),
        json!({"type":"event_msg","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}}}}),
        json!({"type":"token_usage_record","timestamp":"2026-01-01T00:00:02Z","payload":{"response_id":"response","thread_id":"thread","usage":{"input_tokens":100,"output_tokens":5,"total_tokens":105}}}),
    ];
    for i in 0..3 {
        records.push(json!({"type":"event_msg","timestamp":format!("2026-01-01T00:00:{:02}Z",10+i),"payload":{"type":"item_completed","item":{"type":"FileChange","id":format!("edit{i}"),"status":"completed","changes":{"src/main.rs":{"type":"update","content":"SOURCE_SECRET"}}}}}));
    }
    for i in 0..2 {
        records.push(json!({"type":"event_msg","timestamp":format!("2026-01-01T00:00:{:02}Z",20+i),"payload":{"type":"item_completed","item":{"type":"CommandExecution","id":format!("command{i}"),"status":"failed","exit_code":1,"command":"SECRET_COMMAND","aggregated_output":"command not found: demo"}}}));
    }
    let text = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        root.join(".codex/sessions/parent.jsonl"),
        format!("{text}\ninvalid tail"),
    )
    .unwrap();
    fs::write(root.join(".codex/sessions/copy.jsonl"), &text).unwrap();
    let home = root.to_string_lossy();
    let out = cli(
        &root,
        &["analyze", "--agent", "codex", "--home", &home, "--json"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let usage: Value =
        serde_json::from_slice(&cli(&root, &["usage", "--frozen", "--json"]).stdout).unwrap();
    assert_eq!(usage["rows"][0]["output_tokens"], 5);
    let fail: Value =
        serde_json::from_slice(&cli(&root, &["failures", "--frozen", "--json"]).stdout).unwrap();
    assert_eq!(fail["rows"][0]["count"], 2);
    let id = fail["rows"][0]["examples"][0]["id"].as_str().unwrap();
    let get = cli(
        &root,
        &["get", id, "--agent", "codex", "--frozen", "--json"],
    );
    assert!(get.status.success());
    let event: Value = serde_json::from_slice(&get.stdout).unwrap();
    assert_eq!(event["event"]["evidence"]["line"], 10);
    let stuck: Value =
        serde_json::from_slice(&cli(&root, &["stuck", "--frozen", "--json"]).stdout).unwrap();
    assert_eq!(stuck["rows"][0]["edits"], 3);
    assert_eq!(stuck["rows"][0]["path"], "/tmp/demo/src/main.rs");
    let prompts: Value =
        serde_json::from_slice(&cli(&root, &["prompts", "--frozen", "--json"]).stdout).unwrap();
    assert_eq!(prompts["rows"][0]["classification"], "steer");
    assert_eq!(prompts["rows"][0]["count"], 1);
    let doctor = cli(&root, &["doctor", "--frozen", "--json"]);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    for (kind, report) in [
        ("usage", &usage),
        ("failures", &fail),
        ("stuck", &stuck),
        ("prompts", &prompts),
    ] {
        assert_eq!(doctor[kind]["rows"], report["rows"]);
    }
    let bytes = fs::read(root.join("analysis.db")).unwrap();
    for secret in ["PROMPT_SECRET", "SOURCE_SECRET", "SECRET_COMMAND"] {
        assert!(!String::from_utf8_lossy(&bytes).contains(secret));
    }
    for arguments in [
        vec!["get", "missing", "--json"],
        vec![
            "usage",
            "--since",
            "2026-01-02",
            "--until",
            "2026-01-01",
            "--json",
        ],
    ] {
        let invalid = cli(&root, &arguments);
        assert_eq!(invalid.status.code(), Some(2));
        assert!(invalid.stdout.is_empty());
        assert_eq!(fs::read(root.join("analysis.db")).unwrap(), bytes);
    }
    let invalid = cli(&root, &["usage", "--since", "wrong", "--json"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    let protected = Command::new(env!("CARGO_BIN_EXE_cclens-multi"))
        .args(["analyze", "--agent", "codex", "--home", &home, "--db"])
        .arg(root.join(".codex/sessions/parent.jsonl"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(protected.status.code(), Some(1));
    assert_eq!(fs::read(root.join("analysis.db")).unwrap(), bytes);
    fs::write(root.join(".codex/sessions/parent.jsonl"), &text).unwrap();
    let out = cli(&root, &["analyze", "--agent", "codex", "--json"]);
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["sources_with_gaps"], 0);
    let filtered = cli(
        &root,
        &["usage", "--since", "2026-01-02", "--frozen", "--json"],
    );
    let filtered: Value = serde_json::from_slice(&filtered.stdout).unwrap();
    assert!(filtered["rows"].as_array().unwrap().is_empty());
    fs::remove_file(root.join(".codex/sessions/parent.jsonl")).unwrap();
    let result = cli(&root, &["analyze", "--agent", "codex", "--json"]);
    assert!(result.status.success());
    let analysis: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(analysis["sources_with_gaps"], 1);
    assert!(
        analysis["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["status"] == "unavailable")
    );
    let retained: Value =
        serde_json::from_slice(&cli(&root, &["usage", "--frozen", "--json"]).stdout).unwrap();
    assert_eq!(retained["rows"][0]["output_tokens"], 5);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn omp_usage_is_separate_idempotent_and_keeps_reasoning_and_credentials_safe() {
    let root = synthetic_home("omp");
    let sessions = root.join(".omp/agent/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join("session.jsonl"), [
        json!({"type":"session","id":"omp-synthetic","cwd":"/tmp/example","version":3}),
        json!({"type":"credential_pin","id":"pin","credential":"synthetic-secret"}),
        json!({"type":"title_change","id":"title","title":"synthetic"}),
        json!({"type":"message","id":"developer-context","message":{"role":"developer","content":"synthetic developer context"}}),
        json!({"type":"message","id":"usage","timestamp":"2026-01-01T00:00:00Z","message":{"role":"assistant","model":"synthetic-model","usage":{"input":10,"cacheRead":3,"cacheWrite":2,"output":7,"reasoningTokens":4,"totalTokens":22}}})
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    let before = fs::read(sessions.join("session.jsonl")).unwrap();
    let home = root.to_string_lossy();
    for _ in 0..2 {
        let result = cli(
            &root,
            &["usage", "--home", &home, "--agent", "omp", "--json"],
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let data: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(data["rows"].as_array().unwrap().len(), 1);
        let row = &data["rows"][0];
        assert_eq!(row["agent"], "omp");
        assert_eq!(row["usage_events"], 1);
        assert_eq!(row["input_tokens"], 15);
        assert_eq!(row["output_tokens"], 7);
        assert_eq!(row["reasoning_tokens"], 4);
        assert_eq!(data["sources"][0]["unknown_records"], 0);
        let evidence = cli(
            &root,
            &[
                "get",
                "usage:usage:1767225600000",
                "--agent",
                "omp",
                "--frozen",
                "--json",
            ],
        );
        assert!(
            evidence.status.success(),
            "{}",
            String::from_utf8_lossy(&evidence.stderr)
        );
    }
    assert_eq!(before, fs::read(sessions.join("session.jsonl")).unwrap());
    assert!(
        !String::from_utf8_lossy(&fs::read(root.join("analysis.db")).unwrap())
            .contains("synthetic-secret")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn old_roots_refresh_invalidates_pi_cache_and_discovers_omp_separately() {
    let root = synthetic_home("old-roots");
    let session = [
        json!({"type":"session","id":"synthetic-session","cwd":"/tmp/example","version":3}),
        json!({"type":"message","id":"a","timestamp":"2026-01-01T00:00:00Z","message":{"role":"assistant","model":"synthetic-model","usage":{"input":10,"cacheRead":3,"cacheWrite":2,"output":7,"reasoningTokens":4,"totalTokens":22}}}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    let pi = root.join(".pi/agent/sessions");
    fs::create_dir_all(&pi).unwrap();
    fs::write(pi.join("session.jsonl"), &session).unwrap();
    let initial = cli(
        &root,
        &[
            "analyze",
            "--home",
            &root.to_string_lossy(),
            "--agent",
            "pi",
            "--json",
        ],
    );
    assert!(initial.status.success());
    {
        let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
        conn.execute_batch(
            "UPDATE multi_sources SET version='multi-4', unknown_records=1;
            UPDATE multi_observations SET payload=json_set(payload,'$.tokens.reasoning',NULL);
            UPDATE meta SET value=json_remove(value,'$.omp') WHERE key='multi_roots';",
        )
        .unwrap();
    }
    let omp = root.join(".omp/agent");
    fs::create_dir_all(omp.join("sessions")).unwrap();
    fs::write(omp.join("sessions/session.jsonl"), session).unwrap();
    fs::create_dir_all(omp.join("skills/review")).unwrap();
    fs::write(
        omp.join("skills/review/SKILL.md"),
        "---\ndescription: synthetic\n---\nPrivate synthetic skill body",
    )
    .unwrap();
    let refreshed = cli(&root, &["analyze", "--json"]);
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );
    let refreshed: Value = serde_json::from_slice(&refreshed.stdout).unwrap();
    assert_eq!(refreshed["parsed_sources"], 2);
    let report = cli(&root, &["usage", "--frozen", "--json"]);
    assert!(report.status.success());
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for agent in ["pi", "omp"] {
        let row = rows.iter().find(|row| row["agent"] == agent).unwrap();
        assert_eq!(row["usage_events"], 1);
        assert_eq!(row["input_tokens"], 15);
        assert_eq!(row["reasoning_tokens"], 4);
    }
    let inventory = cli(
        &root,
        &["inventory", "--agent", "omp", "--frozen", "--json"],
    );
    assert!(inventory.status.success());
    let inventory: Value = serde_json::from_slice(&inventory.stdout).unwrap();
    assert!(
        inventory["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["agent"] == "omp" && row["id"] == "review")
    );
    assert!(
        !inventory
            .to_string()
            .contains("Private synthetic skill body")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn devin_atif_discovers_transcript_and_counts_only_step_usage() {
    let root = synthetic_home("devin");
    let dir = root.join(".local/share/devin/cli/transcripts");
    fs::create_dir_all(&dir).unwrap();
    let transcript = json!({
        "schema_version":"ATIF-v1.7", "session_id":"synthetic",
        "agent":{"name":"devin","model_name":"default-model"},
        "steps":[
            {"step_id":1,"source":"system","message":"system context"},
            {"step_id":2,"source":"user","message":"Please fix SYNTHETIC_PRIVATE_PROMPT."},
            {"step_id":3,"source":"agent","model_name":"step-model",
             "timestamp":"2026-01-01T00:00:00Z",
             "metrics":{"prompt_tokens":10,"cached_tokens":4,"completion_tokens":3}}
        ],
        "final_metrics":{"total_prompt_tokens":10,"total_completion_tokens":3}
    });
    fs::write(dir.join("session.json"), transcript.to_string()).unwrap();
    fs::write(dir.join("ignore.jsonl"), "not a Devin transcript").unwrap();
    for _ in 0..2 {
        let result = cli(
            &root,
            &[
                "usage",
                "--home",
                root.to_str().unwrap(),
                "--agent",
                "devin",
                "--json",
            ],
        );
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
        let row = &report["rows"][0];
        assert_eq!(row["model"], "step-model");
        assert_eq!(row["usage_events"], 1);
        assert_eq!(row["input_tokens"], 10);
        assert_eq!(row["cache_read_tokens"], 4);
        assert_eq!(row["output_tokens"], 3);
        assert_eq!(row["total_tokens"], 13);
        assert_eq!(report["sources"].as_array().unwrap().len(), 1);
        assert_eq!(report["sources"][0]["unknown_records"], 0);
    }
    let result = cli(
        &root,
        &["prompts", "--agent", "devin", "--frozen", "--json"],
    );
    assert!(result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["rows"][0]["count"], 1);
    assert!(
        !String::from_utf8_lossy(&fs::read(root.join("analysis.db")).unwrap())
            .contains("SYNTHETIC_PRIVATE_PROMPT")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn undated_snapshots_distinguish_sessions_and_resets_but_not_copies() {
    let root = synthetic_home("undated");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    for id in ["first", "second"] {
        let mut lines = vec![json!({"type":"session_meta","payload":{"id":id}}).to_string()];
        for total in [10, 10, 4, 10] {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(format!("{id}.jsonl")), lines.join("\n")).unwrap();
    }
    fs::copy(sessions.join("first.jsonl"), sessions.join("copy.jsonl")).unwrap();
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 40);
    assert_eq!(report["rows"][0]["usage_events"], 6);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_undated_copies_keeps_missing_source_history_deduplicated() {
    let root = synthetic_home("legacy-undated-copy");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let lines = [
        json!({"type":"session_meta","payload":{"id":"same"}}).to_string(),
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":10}
        }}})
        .to_string(),
    ]
    .join("\n");
    fs::write(sessions.join("original.jsonl"), &lines).unwrap();
    fs::write(sessions.join("copy.jsonl"), &lines).unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("original.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 10);
    assert_eq!(report["rows"][0]["usage_events"], 1);
    let sources: Value =
        serde_json::from_slice(&cli(&root, &["sources", "--frozen", "--json"]).stdout).unwrap();
    assert!(
        sources["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["status"] == "unavailable")
    );
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let retained: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM multi_observations WHERE agent='codex' AND source=?1",
            [sessions.join("original.jsonl").display().to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 1);
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn undated_fork_prefixes_share_parent_identity_without_merging_unrelated_sessions() {
    let root = synthetic_home("undated-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![meta.to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "parent.jsonl",
        json!({"type":"session_meta","payload":{"id":"parent"}}),
        &[10, 14],
    );
    write(
        "fork.jsonl",
        json!({"type":"session_meta","payload":{"id":"child","parent_thread_id":"parent"}}),
        &[10, 14, 16],
    );
    write(
        "unrelated.jsonl",
        json!({"type":"session_meta","payload":{"id":"unrelated"}}),
        &[10, 14],
    );
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 30);
    assert_eq!(report["rows"][0]["usage_events"], 5);
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let ids: Vec<String> = conn
        .prepare("SELECT id FROM multi_observations WHERE agent='codex'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with("usage:cumulative:undated:parent:2:"))
            .count(),
        2
    );
    assert!(
        ids.iter()
            .any(|id| id.starts_with("usage:cumulative:undated:child:3:"))
    );
    assert!(
        ids.iter()
            .any(|id| id.starts_with("usage:cumulative:undated:unrelated:1:"))
    );
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_fork_history_uses_verified_parent_identity() {
    let root = synthetic_home("legacy-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, id: &str, totals: &[u64]| {
        let mut lines = vec![json!({"type":"session_meta","payload":{"id":id}}).to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write("parent.jsonl", "legacy-parent", &[10, 14]);
    write("fork.jsonl", "legacy-child", &[10, 14, 16]);
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    let fork = sessions.join("fork.jsonl");
    let text = fs::read_to_string(&fork).unwrap();
    fs::write(
        &fork,
        text.replacen(
            "\"id\":\"legacy-child\"",
            "\"id\":\"legacy-child\",\"parent_thread_id\":\"legacy-parent\"",
            1,
        ),
    )
    .unwrap();
    fs::remove_file(sessions.join("parent.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 16);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let copied: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM multi_observations
             WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-parent:2:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copied, 2);
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_divergent_fork_baselines_do_not_merge_independent_usage() {
    let root = synthetic_home("legacy-divergent-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, id: &str, totals: &[u64]| {
        let mut lines = vec![json!({"type":"session_meta","payload":{"id":id}}).to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write("parent.jsonl", "legacy-divergent-parent", &[10, 20]);
    write("fork.jsonl", "legacy-divergent-child", &[15, 20]);
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    let fork = sessions.join("fork.jsonl");
    let text = fs::read_to_string(&fork).unwrap();
    fs::write(
        &fork,
        text.replacen(
            "\"id\":\"legacy-divergent-child\"",
            "\"id\":\"legacy-divergent-child\",\"parent_thread_id\":\"legacy-divergent-parent\"",
            1,
        ),
    )
    .unwrap();
    fs::remove_file(sessions.join("parent.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 25);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_fork_chain_tolerates_missing_parent_baseline() {
    let root = synthetic_home("legacy-fork-baseline");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![json!({"type":"session_meta","payload":meta}).to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "grandparent.jsonl",
        json!({"id":"legacy-baseline-grandparent"}),
        &[10],
    );
    write(
        "parent.jsonl",
        json!({"id":"legacy-baseline-parent","parent_thread_id":"legacy-baseline-grandparent"}),
        &[10, 14],
    );
    write(
        "child.jsonl",
        json!({"id":"legacy-baseline-child","parent_thread_id":"legacy-baseline-parent"}),
        &[10, 14, 16],
    );
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations WHERE agent='codex' AND id LIKE 'usage-baseline:cumulative:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("parent.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 16);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_short_copy_does_not_absorb_reset_usage() {
    let root = synthetic_home("legacy-short-copy-reset");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let meta = json!({"type":"session_meta","payload":{"id":"legacy-short-reset"}}).to_string();
    fs::write(
        sessions.join("original.jsonl"),
        [meta.clone(), token(10), token(14), token(10)].join("\n"),
    )
    .unwrap();
    fs::write(sessions.join("copy.jsonl"), [meta, token(10)].join("\n")).unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations
         WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-short-reset:1:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("original.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 24);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_fork_shift_compares_usage_intervals_not_only_endpoints() {
    let root = synthetic_home("legacy-endpoint-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![json!({"type":"session_meta","payload":meta}).to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "grandparent.jsonl",
        json!({"id":"legacy-endpoint-grandparent"}),
        &[10],
    );
    write(
        "parent.jsonl",
        json!({"id":"legacy-endpoint-parent","parent_thread_id":"legacy-endpoint-grandparent"}),
        &[10, 14],
    );
    write(
        "child.jsonl",
        json!({"id":"legacy-endpoint-child","parent_thread_id":"legacy-endpoint-parent"}),
        &[11, 14],
    );
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations WHERE agent='codex' AND id LIKE 'usage-baseline:cumulative:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("parent.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 17);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_missing_baseline_shift_applies_to_multiple_child_forks() {
    let root = synthetic_home("legacy-two-child-forks");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![json!({"type":"session_meta","payload":meta}).to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "grandparent.jsonl",
        json!({"id":"legacy-shared-grandparent"}),
        &[10],
    );
    write(
        "parent.jsonl",
        json!({"id":"legacy-shared-parent","parent_thread_id":"legacy-shared-grandparent"}),
        &[10, 14],
    );
    write(
        "child-one.jsonl",
        json!({"id":"legacy-shared-child-one","parent_thread_id":"legacy-shared-parent"}),
        &[10, 14, 16],
    );
    write(
        "child-two.jsonl",
        json!({"id":"legacy-shared-child-two","parent_thread_id":"legacy-shared-parent"}),
        &[10, 14, 18],
    );
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations WHERE agent='codex' AND id LIKE 'usage-baseline:cumulative:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("parent.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 20);
    assert_eq!(report["rows"][0]["usage_events"], 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_duplicate_surviving_copies_are_not_ambiguous() {
    let root = synthetic_home("legacy-two-surviving-copies");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let lines = [
        json!({"type":"session_meta","payload":{"id":"legacy-duplicate-copy"}}).to_string(),
        token(10),
        token(14),
    ]
    .join("\n");
    for name in ["removed.jsonl", "copy-one.jsonl", "copy-two.jsonl"] {
        fs::write(sessions.join(name), &lines).unwrap();
    }
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("removed.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 14);
    assert_eq!(report["rows"][0]["usage_events"], 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_reset_after_timestamped_boundary_matches() {
    let root = synthetic_home("legacy-timestamped-reset");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let lines = [
        json!({"type":"session_meta","payload":{"id":"legacy-time-reset"}}).to_string(),
        json!({"type":"event_msg","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":100,"output_tokens":50}
        }}})
        .to_string(),
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":10,"output_tokens":60}
        }}})
        .to_string(),
    ]
    .join("\n");
    fs::write(sessions.join("a-original.jsonl"), &lines).unwrap();
    fs::write(sessions.join("z-copy.jsonl"), &lines).unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT source,id,payload FROM multi_observations WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-time-reset:1:%'")
        .unwrap();
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    drop(stmt);
    for (source, id, payload) in rows {
        let mut payload: Value = serde_json::from_str(&payload).unwrap();
        payload["tokens"]["input"] = json!(0);
        payload["tokens"]["output"] = json!(10);
        conn.execute(
            "UPDATE multi_observations SET payload=?1 WHERE agent='codex' AND source=?2 AND id=?3",
            rusqlite::params![payload.to_string(), source, id],
        )
        .unwrap();
    }
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("a-original.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["input_tokens"], 110);
    assert_eq!(report["rows"][0]["output_tokens"], 110);
    assert_eq!(report["rows"][0]["usage_events"], 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_shifted_short_copy_preserves_ambiguous_reset_history() {
    let root = synthetic_home("legacy-shifted-short-copy");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let reset = json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "total_token_usage":{"total_tokens":10},
        "last_token_usage":{"total_tokens":3}
    }}})
    .to_string();
    let meta = json!({"type":"session_meta","payload":{"id":"legacy-shifted-reset"}}).to_string();
    fs::write(
        sessions.join("full.jsonl"),
        [meta.clone(), token(10), token(14), reset].join("\n"),
    )
    .unwrap();
    fs::write(
        sessions.join("short.jsonl"),
        [meta, "".into(), "".into(), token(10)].join("\n"),
    )
    .unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations
         WHERE agent='codex' AND source LIKE '%full.jsonl'
         AND id LIKE 'usage:cumulative:undated:legacy-shifted-reset:1:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("short.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 27);
    assert_eq!(report["rows"][0]["usage_events"], 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_reset_checks_timestamped_previous_boundary() {
    let root = synthetic_home("legacy-reset-periods");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let timed = |total, timestamp| {
        json!({"type":"event_msg","timestamp":timestamp,"payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let reset = json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "total_token_usage":{"total_tokens":10},
        "last_token_usage":{"total_tokens":3}
    }}})
    .to_string();
    let meta = json!({"type":"session_meta","payload":{"id":"legacy-reset-periods"}}).to_string();
    fs::write(
        sessions.join("full.jsonl"),
        [
            meta.clone(),
            timed(14, "2026-01-01T00:00:01Z"),
            reset.clone(),
            timed(14, "2026-01-01T00:00:02Z"),
            reset.clone(),
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        sessions.join("copy.jsonl"),
        [meta, timed(14, "2026-01-01T00:00:01Z"), reset].join("\n"),
    )
    .unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations
         WHERE agent='codex' AND source LIKE '%full.jsonl'
         AND id LIKE 'usage:cumulative:undated:legacy-reset-periods:1:%'",
        [],
    )
    .unwrap();
    let mut stmt = conn
        .prepare("SELECT source,id,payload FROM multi_observations WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-reset-periods:%'")
        .unwrap();
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    drop(stmt);
    for (source, id, payload) in rows {
        let mut payload: Value = serde_json::from_str(&payload).unwrap();
        payload["tokens"]["total"] = json!(0);
        conn.execute(
            "UPDATE multi_observations SET payload=?1 WHERE agent='codex' AND source=?2 AND id=?3",
            rusqlite::params![payload.to_string(), source, id],
        )
        .unwrap();
    }
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("full.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 21);
    assert_eq!(report["rows"][0]["usage_events"], 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_input_output_reset_matches_despite_old_delta() {
    let root = synthetic_home("legacy-input-output-reset");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |input, output| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":input,"output_tokens":output}
        }}})
        .to_string()
    };
    let lines = [
        json!({"type":"session_meta","payload":{"id":"legacy-io-reset"}}).to_string(),
        token(100, 50),
        token(10, 5),
        token(20, 10),
    ]
    .join("\n");
    fs::write(sessions.join("a-original.jsonl"), &lines).unwrap();
    fs::write(sessions.join("z-copy.jsonl"), &lines).unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT source,id,payload FROM multi_observations WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-io-reset:2:%'")
        .unwrap();
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(|row| row.unwrap())
        .collect();
    drop(stmt);
    for (source, id, payload) in rows {
        let mut payload: Value = serde_json::from_str(&payload).unwrap();
        payload["tokens"]["input"] = json!(0);
        payload["tokens"]["output"] = json!(0);
        conn.execute(
            "UPDATE multi_observations SET payload=?1 WHERE agent='codex' AND source=?2 AND id=?3",
            rusqlite::params![payload.to_string(), source, id],
        )
        .unwrap();
    }
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("a-original.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["input_tokens"], 120);
    assert_eq!(report["rows"][0]["output_tokens"], 60);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_reset_overwrites_preserve_ambiguous_copy_history() {
    let root = synthetic_home("legacy-reset-copy");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let timed = json!({"type":"event_msg","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"token_count","info":{
        "total_token_usage":{"total_tokens":5}
    }}})
    .to_string();
    let lines = [
        json!({"type":"session_meta","payload":{"id":"legacy-reset-copy"}}).to_string(),
        timed,
        token(10),
        token(14),
        token(10),
        token(16),
    ]
    .join("\n");
    fs::write(sessions.join("original.jsonl"), &lines).unwrap();
    fs::write(sessions.join("copy.jsonl"), &lines).unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    conn.execute(
        "DELETE FROM multi_observations
         WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:legacy-reset-copy:1:%'",
        [],
    )
    .unwrap();
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("original.jsonl")).unwrap();
    let copy = sessions.join("copy.jsonl");
    let text = fs::read_to_string(&copy).unwrap();
    fs::write(&copy, text.replacen('\n', "\n\n", 1)).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 44);
    assert_eq!(report["rows"][0]["usage_events"], 7);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn upgrading_legacy_timestamped_reset_overwrite_does_not_merge_distinct_usage() {
    let root = synthetic_home("legacy-overwrite-periods");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let timed = |total, timestamp| {
        json!({"type":"event_msg","timestamp":timestamp,"payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let meta =
        json!({"type":"session_meta","payload":{"id":"legacy-overwrite-periods"}}).to_string();
    fs::write(
        sessions.join("full.jsonl"),
        [
            meta.clone(),
            timed(5, "2026-01-01T00:00:01Z"),
            token(10),
            token(14),
            timed(10, "2026-01-01T00:00:02Z"),
            token(14),
            token(10),
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        sessions.join("copy.jsonl"),
        [meta, timed(5, "2026-01-01T00:00:01Z"), token(10), token(14)].join("\n"),
    )
    .unwrap();
    let args = ["usage", "--agent", "codex", "--json"];
    assert!(cli(&root, &args).status.success());

    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    for sequence in [1, 2] {
        conn.execute(
            "DELETE FROM multi_observations
             WHERE agent='codex' AND source LIKE '%full.jsonl'
             AND id LIKE ?1",
            [format!(
                "usage:cumulative:undated:legacy-overwrite-periods:{sequence}:%"
            )],
        )
        .unwrap();
    }
    rewrite_undated_rows_as_legacy(&conn);
    conn.execute(
        "UPDATE multi_sources SET version='multi-10' WHERE agent='codex'",
        [],
    )
    .unwrap();
    drop(conn);

    fs::remove_file(sessions.join("full.jsonl")).unwrap();
    let output = cli(&root, &args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 38);
    assert_eq!(report["rows"][0]["usage_events"], 6);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn fork_matching_tolerates_blank_line_offsets_between_parent_copies() {
    let root = synthetic_home("fork-blank-lines");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let token = |total| {
        json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{"total_tokens":total}
        }}})
        .to_string()
    };
    let parent_meta = json!({"type":"session_meta","payload":{"id":"blank-parent"}}).to_string();
    fs::write(
        sessions.join("parent.jsonl"),
        [parent_meta.clone(), token(10), token(14)].join("\n"),
    )
    .unwrap();
    fs::write(
        sessions.join("copy.jsonl"),
        [parent_meta, String::new(), token(10), token(14)].join("\n"),
    )
    .unwrap();
    let child_meta = json!({"type":"session_meta","payload":{"id":"blank-child","parent_thread_id":"blank-parent"}});
    fs::write(
        sessions.join("fork.jsonl"),
        [child_meta.to_string(), token(10), token(14), token(16)].join("\n"),
    )
    .unwrap();
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 16);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn fork_chains_keep_grandparent_history_on_the_original_identity() {
    let root = synthetic_home("fork-chain");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![meta.to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "grandparent.jsonl",
        json!({"type":"session_meta","payload":{"id":"grandparent"}}),
        &[10, 14],
    );
    write(
        "parent.jsonl",
        json!({"type":"session_meta","payload":{"id":"chain-parent","parent_thread_id":"grandparent"}}),
        &[10, 14, 16],
    );
    write(
        "child.jsonl",
        json!({"type":"session_meta","payload":{"id":"chain-child","parent_thread_id":"chain-parent"}}),
        &[10, 14, 16, 19],
    );
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 19);
    assert_eq!(report["rows"][0]["usage_events"], 4);
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let copied: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM multi_observations
             WHERE agent='codex' AND id LIKE 'usage:cumulative:undated:grandparent:2:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(copied, 3);
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn mixed_timestamp_fork_prefixes_do_not_interrupt_copy_matching() {
    let root = synthetic_home("mixed-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let entries: [(u64, Option<&str>); 4] = [
        (10, None),
        (14, None),
        (16, Some("2026-01-01T00:00:03Z")),
        (19, None),
    ];
    let write = |name: &str, meta: Value| {
        let mut lines = vec![meta.to_string()];
        for (total, timestamp) in entries {
            let mut row = json!({"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":{"total_tokens":total}
            }}});
            if let Some(timestamp) = timestamp {
                row["timestamp"] = json!(timestamp);
            }
            lines.push(row.to_string());
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "parent.jsonl",
        json!({"type":"session_meta","payload":{"id":"mixed-parent"}}),
    );
    write(
        "fork.jsonl",
        json!({"type":"session_meta","payload":{"id":"mixed-child","parent_thread_id":"mixed-parent"}}),
    );
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 19);
    assert_eq!(report["rows"][0]["usage_events"], 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn divergent_fork_baselines_keep_independent_usage_separate() {
    let root = synthetic_home("divergent-fork");
    let sessions = root.join(".codex/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let write = |name: &str, meta: Value, totals: &[u64]| {
        let mut lines = vec![meta.to_string()];
        for total in totals {
            lines.push(
                json!({"type":"event_msg","payload":{"type":"token_count","info":{
                    "total_token_usage":{"total_tokens":total}
                }}})
                .to_string(),
            );
        }
        fs::write(sessions.join(name), lines.join("\n")).unwrap();
    };
    write(
        "parent.jsonl",
        json!({"type":"session_meta","payload":{"id":"divergent-parent"}}),
        &[10, 20],
    );
    write(
        "fork.jsonl",
        json!({"type":"session_meta","payload":{"id":"divergent-child","parent_thread_id":"divergent-parent"}}),
        &[15, 20],
    );
    let output = cli(&root, &["usage", "--agent", "codex", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rows"][0]["total_tokens"], 25);
    assert_eq!(report["rows"][0]["usage_events"], 3);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn preview_reuses_persisted_roots_without_writes() {
    let root = synthetic_home("preview");
    let input = root.join("custom");
    fs::create_dir(&input).unwrap();
    fs::write(
        input.join("session.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"example"}}"#,
    )
    .unwrap();
    let output = cli(
        &root,
        &[
            "analyze",
            "--home",
            root.to_str().unwrap(),
            "--agent",
            "codex",
            "--codex",
            input.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let before = fs::read(root.join("analysis.db")).unwrap();
    let preview = cli(&root, &["analyze", "--agent", "codex", "--dry-run"]);
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["rows"][0]["path"], input.to_str().unwrap());
    assert_eq!(report["rows"][0]["files"], 1);
    let reset = cli(
        &root,
        &[
            "analyze",
            "--agent",
            "codex",
            "--dry-run",
            "--home",
            root.to_str().unwrap(),
        ],
    );
    let report: Value = serde_json::from_slice(&reset.stdout).unwrap();
    assert_eq!(
        report["rows"][0]["path"],
        root.join(".codex/sessions").to_str().unwrap()
    );
    assert!(report["rows"][0]["files"].is_null());
    assert_eq!(fs::read(root.join("analysis.db")).unwrap(), before);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn frozen_preview_is_a_usage_error_before_writes() {
    let root = synthetic_home("frozen-preview");
    let output = cli(
        &root,
        &[
            "analyze",
            "--home",
            root.to_str().unwrap(),
            "--dry-run",
            "--frozen",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(!root.join("analysis.db").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_input_directories_cannot_be_created_by_the_output_database() {
    let root = synthetic_home("absent");
    let sessions = root.join(".codex/sessions");
    let output = cli(
        &sessions,
        &[
            "analyze",
            "--home",
            root.to_str().unwrap(),
            "--agent",
            "codex",
        ],
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("--db must be outside"));
    assert!(!sessions.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovered_directories_drop_only_their_placeholder_and_keep_missing_files() {
    let root = synthetic_home("recovered");
    let sessions = root.join(".codex/sessions");
    let args = [
        "analyze",
        "--agent",
        "codex",
        "--home",
        root.to_str().unwrap(),
    ];
    assert!(!cli(&root, &args).status.success());
    fs::create_dir_all(&sessions).unwrap();
    assert!(!cli(&root, &args).status.success());
    fs::write(
        sessions.join("first.jsonl"),
        r#"{"type":"session_meta","payload":{"id":"first"}}"#,
    )
    .unwrap();
    let result: Value = serde_json::from_slice(&cli(&root, &args).stdout).unwrap();
    assert_eq!(result["sources_with_gaps"], 0);
    fs::rename(sessions.join("first.jsonl"), sessions.join("second.jsonl")).unwrap();
    let result: Value = serde_json::from_slice(&cli(&root, &args).stdout).unwrap();
    assert_eq!(result["sources_with_gaps"], 1);
    let details: Value =
        serde_json::from_slice(&cli(&root, &["sources", "--frozen"]).stdout).unwrap();
    let page: Value = serde_json::from_slice(
        &cli(
            &root,
            &["sources", "--agent", "codex", "--frozen", "--limit", "1"],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(page["total_rows"], 2);
    assert_eq!(page["truncated"], true);
    assert_eq!(page["rows"][0], details["rows"][0]);
    assert_eq!(details["total_rows"], 2);
    assert_eq!(details["rows"][0]["status"], "unavailable");
    fs::remove_dir_all(root).unwrap();
}
