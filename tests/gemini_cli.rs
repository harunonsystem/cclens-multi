use serde_json::{Value, json};
use std::{
    fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
fn run(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cclens-multi"))
        .args(args)
        .arg("--db")
        .arg(root.join("analysis.db"))
        .output()
        .unwrap()
}
#[test]
fn gemini_usage_preserves_unknowns_and_deduplicates_copied_messages() {
    let root = std::env::temp_dir().join(format!(
        "cclens-gemini-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("chats")).unwrap();
    let msg = json!({"id":"reply-one","type":"gemini","timestamp":"2026-01-01T01:00:00Z","model":"example-model","tokens":{"input":100,"output":20,"cached":60,"thoughts":5,"total":125},"content":"private synthetic content"});
    let doc =
        json!({"sessionId":"session-one","startTime":"2026-01-01T00:00:00Z","messages":[msg]});
    fs::write(root.join("chats/session-one.json"), doc.to_string()).unwrap();
    fs::write(
        root.join("chats/session-copy.jsonl"),
        format!(
            "{}\n{}\n",
            json!({"sessionId":"session-copy","startTime":"2026-01-01T00:00:00Z"}),
            msg
        ),
    )
    .unwrap();
    let chats = root.join("chats");
    let args = [
        "analyze",
        "--agent",
        "gemini",
        "--gemini",
        chats.to_str().unwrap(),
        "--json",
    ];
    let o = run(&root, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let o = run(&root, &["usage", "--agent", "gemini", "--frozen", "--json"]);
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let text = v.to_string();
    assert!(!text.contains("private synthetic content"));
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let payload: String = conn
        .query_row(
            "SELECT payload FROM multi_events WHERE agent='gemini' AND kind='usage'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let e: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(e["tokens"]["input"], 100);
    assert_eq!(e["tokens"]["output"], 25);
    assert_eq!(e["tokens"]["cache_read"], 60);
    assert!(e["tokens"]["cache_write"].is_null());
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM multi_events WHERE agent='gemini' AND kind='usage'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    fs::remove_dir_all(root).unwrap();
}

fn vi(mut n: u64) -> Vec<u8> {
    let mut b = Vec::new();
    while n >= 128 {
        b.push((n as u8) | 128);
        n >>= 7;
    }
    b.push(n as u8);
    b
}
fn scalar(field: u64, n: u64) -> Vec<u8> {
    [vi(field * 8), vi(n)].concat()
}
fn bytes(field: u64, b: &[u8]) -> Vec<u8> {
    [vi(field * 8 + 2), vi(b.len() as u64), b.to_vec()].concat()
}
fn generation(id: &str) -> Vec<u8> {
    let usage = [
        scalar(2, 40),
        scalar(3, 25),
        scalar(4, 10),
        scalar(5, 50),
        scalar(9, 5),
        bytes(11, id.as_bytes()),
    ]
    .concat();
    let chat = [
        bytes(4, &usage),
        bytes(21, b"example-model"),
        bytes(1, b"private synthetic prompt"),
    ]
    .concat();
    [bytes(1, &chat), bytes(2, &vi(1))].concat()
}
#[test]
fn antigravity_reads_wal_deduplicates_and_recovers_from_invalid_metadata() {
    let root = std::env::temp_dir().join(format!(
        "cclens-agy-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("conversations")).unwrap();
    let source = root.join("conversations/session-one.db");
    let conn = rusqlite::Connection::open(&source).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE trajectory_meta(trajectory_id TEXT); INSERT INTO trajectory_meta VALUES('session-one'); CREATE TABLE steps(idx INTEGER,metadata BLOB); CREATE TABLE gen_metadata(idx INTEGER,data BLOB);").unwrap();
    let timestamp = bytes(1, &scalar(1, 1767229200));
    conn.execute("INSERT INTO steps VALUES(1,?1)", [timestamp])
        .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata VALUES(0,?1)",
        [generation("response-one")],
    )
    .unwrap();
    conn.execute("INSERT INTO gen_metadata VALUES(1,?1)", [vec![255u8]])
        .unwrap();
    let chats = root.join("conversations");
    let args = [
        "analyze",
        "--agent",
        "antigravity",
        "--antigravity",
        chats.to_str().unwrap(),
        "--json",
    ];
    let o = run(&root, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let db = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let count = || {
        db.query_row::<i64, _, _>(
            "SELECT count(*) FROM multi_events WHERE kind='usage'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(count(), 1);
    let payload: String = db
        .query_row(
            "SELECT payload FROM multi_events WHERE kind='usage'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let e: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(e["tokens"]["input"], 100);
    assert_eq!(e["tokens"]["output"], 25);
    assert_eq!(e["tokens"]["reasoning"], 5);
    assert_eq!(e["timestamp_ms"], 1767229200000i64);
    assert!(e["api_cost_usd"].is_null());
    assert!(!payload.contains("private synthetic prompt"));
    // Add a generation while the writer holds a live WAL, including a copied response.
    conn.execute(
        "INSERT INTO gen_metadata VALUES(2,?1)",
        [generation("response-two")],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata VALUES(3,?1)",
        [generation("response-one")],
    )
    .unwrap();
    assert!(run(&root, &args).status.success());
    assert_eq!(count(), 2);
    assert!(run(&root, &args).status.success());
    assert_eq!(count(), 2);
    drop(db);
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn gemini_missing_usage_remains_unavailable_after_a_malformed_line() {
    let root = std::env::temp_dir().join(format!(
        "cclens-gemini-gap-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let source = root.join("session-gap.jsonl");
    fs::write(
        &source,
        format!(
            "{}\ninvalid-json\n{}\n",
            json!({"sessionId":"session-one"}),
            json!({"id":"reply-one","type":"gemini","content":"synthetic body"})
        ),
    )
    .unwrap();
    let result = run(
        &root,
        &[
            "analyze",
            "--agent",
            "gemini",
            "--gemini",
            source.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let conn = rusqlite::Connection::open(root.join("analysis.db")).unwrap();
    let payload: String = conn
        .query_row(
            "SELECT payload FROM multi_events WHERE kind='usage'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let e: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(e["measurement"], "unavailable");
    assert_eq!(e["evidence"]["line"], 3);
    assert!(e["timestamp_ms"].is_null());
    assert!(e["tokens"]["input"].is_null());
    assert!(e["tokens"]["output"].is_null());
    assert!(!payload.contains("synthetic body"));
    drop(conn);
    fs::remove_dir_all(root).unwrap();
}
