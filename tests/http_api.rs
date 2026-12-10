//! Black-box tests of the HTTP layer (R3a): spawn the real binary, talk to it over HTTP.
use serde_json::{json, Value};
use std::time::{Duration, Instant};

struct Server { child: std::process::Child, base: String }
impl Drop for Server { fn drop(&mut self) { let _ = self.child.kill(); } }

async fn server() -> Server {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_night-watch"))
        .env("PORT", port.to_string()).env_remove("NW_FIXTURES").env_remove("OPENAI_API_KEY").spawn().unwrap();
    let s = Server { child, base: format!("http://127.0.0.1:{port}") };
    for _ in 0..100 {
        if reqwest::get(format!("{}/health", s.base)).await.is_ok() { return s; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("server did not start");
}

async fn post_text(s: &Server, body: String) -> (u16, String) {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().unwrap();
    let r = client.post(format!("{}/decide", s.base))
        .header("content-type", "application/json").body(body).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}
// grading is field by field, so compare parsed JSON (key order is not significant)
async fn post_raw(s: &Server, body: String) -> (u16, Value) {
    let (st, b) = post_text(s, body).await;
    (st, serde_json::from_str(&b).unwrap())
}
async fn post(s: &Server, v: &Value) -> (u16, Value) { post_raw(s, v.to_string()).await }
fn error(code: &str) -> Value { json!({"error": code}) }
fn ack() -> Value { json!({"decision": "ACK", "reason_codes": ["NONE"], "matched_rules": [], "actions": []}) }

fn start(sid: &str, gap: u64, rules: Value) -> Value {
    json!({"session_id": sid, "seq": 1, "type": "SESSION_START", "ts": "2026-12-10T22:30:00+06:00",
        "received_at": "2026-12-10T22:30:01+06:00",
        "config": {"night_start": "2026-12-10T22:30:00+06:00", "night_end": "2026-12-11T04:00:00+06:00",
            "hold_capacity_per_hour": 5, "gap_timeout_ms": gap,
            "accounts": [{"account_id": "A-113", "customer_id": "C-113", "balance": 80000}],
            "rules": rules}})
}
fn empty_rules() -> Value { json!({"version": "R-0", "default": {"decision": "APPROVE", "reason": "NONE"}, "rules": []}) }
fn customer() -> Value {
    json!({"id": "C-113", "segment": "SALARIED", "age_band": "26-35", "account_age_days": 1460,
        "last_active_days": 1, "avg_monthly_out": 30000, "home_geo": "Rajshahi"})
}
fn login(sid: &str, seq: u64) -> Value {
    json!({"session_id": sid, "seq": seq, "type": "LOGIN", "ts": format!("2026-12-10T23:{:02}:00+06:00", seq),
        "received_at": format!("2026-12-10T23:{:02}:05+06:00", seq), "customer": customer(),
        "device_id": "D-1", "geo": "Dhaka", "success": true})
}
fn transfer(sid: &str, seq: u64) -> Value {
    json!({"session_id": sid, "seq": seq, "type": "TRANSFER", "ts": "2026-12-10T23:20:00+06:00",
        "received_at": "2026-12-10T23:20:03+06:00", "customer": customer(), "account_id": "A-113", "amount": 15000,
        "rail": "NPSB", "device_id": "D-ff02", "geo": "Dhaka",
        "counterparty": {"account_id": "X-771", "bank": "Eastern Bank", "name": "Rakib Traders", "first_seen": null},
        "memo": "invest bonus"})
}

#[tokio::test]
async fn validation_codes() {
    let s = server().await;
    assert_eq!(post_raw(&s, "{not json".into()).await, (400, error("MALFORMED_JSON")));
    assert_eq!(post_raw(&s, "[1,2]".into()).await, (400, error("MALFORMED_JSON")));
    assert_eq!(post(&s, &login("V", 2)).await, (400, error("UNKNOWN_SESSION")));
    assert_eq!(post(&s, &start("V", 1500, empty_rules())).await, (200, ack()));

    let mut t = transfer("V", 2);
    t["memo"] = Value::Null; // memo optional / null
    assert_eq!(post(&s, &t).await.0, 200);

    let cases: Vec<(&str, fn(&mut Value))> = vec![
        ("MISSING_FIELD", |e| { e.as_object_mut().unwrap().remove("amount"); }),
        ("MISSING_FIELD", |e| e["amount"] = Value::Null),
        ("MISSING_FIELD", |e| { e["counterparty"].as_object_mut().unwrap().remove("first_seen"); }),
        ("MISSING_FIELD", |e| { e["customer"].as_object_mut().unwrap().remove("home_geo"); }),
        ("MISSING_FIELD", |e| { e.as_object_mut().unwrap().remove("received_at"); }),
        ("INVALID_FIELD", |e| e["amount"] = json!(0)),
        ("INVALID_FIELD", |e| e["amount"] = json!(-5)),
        ("INVALID_FIELD", |e| e["amount"] = json!(15000.5)),
        ("INVALID_FIELD", |e| e["amount"] = json!("15000")),
        ("INVALID_FIELD", |e| e["rail"] = json!("SWIFT")),
        ("INVALID_FIELD", |e| e["ts"] = json!("2026-02-30T23:20:00+06:00")),
        ("INVALID_FIELD", |e| e["ts"] = json!("2026-12-10T23:20:00Z")),
        ("INVALID_FIELD", |e| e["seq"] = json!(0)),
        ("INVALID_FIELD", |e| e["customer"]["segment"] = json!("PIRATE")),
        ("INVALID_FIELD", |e| e["counterparty"]["first_seen"] = json!("yesterday")),
        ("INVALID_FIELD", |e| e["memo"] = json!(5)),
        ("UNKNOWN_TYPE", |e| e["type"] = json!("WIRE")),
        ("UNKNOWN_SESSION", |e| e["session_id"] = json!("nope")),
    ];
    for (code, f) in cases {
        let mut e = transfer("V", 3);
        f(&mut e);
        assert_eq!(post(&s, &e).await, (400, error(code)), "{e}");
    }
    // invalid events took no turn: seq 3 still processes normally
    assert_eq!(post(&s, &transfer("V", 3)).await.0, 200);
    let mut bad = start("V2", 1500, empty_rules());
    bad["config"]["gap_timeout_ms"] = json!("fast");
    assert_eq!(post(&s, &bad).await, (400, error("INVALID_FIELD")));
}

#[tokio::test]
async fn unknown_account() {
    let s = server().await;
    post(&s, &start("UA", 1500, empty_rules())).await;
    let mut t = transfer("UA", 2);
    t["account_id"] = json!("A-999");
    assert_eq!(post(&s, &t).await, (400, error("UNKNOWN_ACCOUNT")));
    let mut t = transfer("UA", 2);
    t["rail"] = json!("INTERNAL");
    t["counterparty"]["account_id"] = json!("A-404");
    assert_eq!(post(&s, &t).await, (400, error("UNKNOWN_ACCOUNT")));
}

#[tokio::test]
async fn extra_config_field_cannot_shadow_accounts() {
    let s = server().await;
    let mut st = start("EXTRA", 1500, empty_rules());
    st["config"]["config"] = json!({"accounts": [], "hold_capacity_per_hour": 0});
    assert_eq!(post(&s, &st).await, (200, ack()));
    let (status, body) = post(&s, &transfer("EXTRA", 2)).await;
    assert_eq!((status, &body["balance_after"]), (200, &json!(65000)));
}

#[tokio::test]
async fn duplicates_mismatch_and_compile_failure() {
    let s = server().await;
    let bad_rules = json!({"version": "R-1", "default": {"decision": "HOLD", "reason": "NONE"},
        "rules": [{"id": "R-1", "priority": 1, "enabled": true, "text": "no fixture for this text"}]});
    let st = start("D", 1500, bad_rules.clone());
    let failed = post_text(&s, st.to_string()).await;
    assert_eq!(failed, (422, r#"{"error":"COMPILATION_FAILED"}"#.into()));
    let mut st_dup = st;
    st_dup["received_at"] = json!("2026-12-10T23:59:59+06:00");
    assert_eq!(post_text(&s, st_dup.to_string()).await, failed);
    let first = post_text(&s, login("D", 2).to_string()).await;
    assert_eq!(serde_json::from_str::<Value>(&first.1).unwrap(), ack());
    let mut dup = login("D", 2);
    dup["received_at"] = json!("2026-12-10T23:59:59+06:00"); // received_at excluded from payload identity
    assert_eq!(post_text(&s, dup.to_string()).await, first); // byte-identical replay
    let mut other = login("D", 2);
    other["geo"] = json!("Khulna");
    assert_eq!(post(&s, &other).await, (409, error("PAYLOAD_MISMATCH")));
    let (status, body) = post(&s, &transfer("D", 3)).await;
    assert_eq!((status, &body["decision"], &body["balance_after"]), (200, &json!("HOLD"), &json!(65000)));
    assert_eq!(post(&s, &update("D", 4, empty_rules())).await, (200, ack()));
    assert_eq!(post(&s, &update("D", 5, bad_rules)).await, (422, error("COMPILATION_FAILED")));
    let (status, body) = post(&s, &transfer("D", 6)).await;
    assert_eq!((status, &body["decision"], &body["balance_after"]), (200, &json!("APPROVE"), &json!(50000)));
}

fn update(sid: &str, seq: u64, rules: Value) -> Value {
    json!({"session_id": sid, "seq": seq, "type": "RULES_UPDATE",
        "ts": "2026-12-10T23:02:00+06:00", "received_at": "2026-12-10T23:03:00+06:00", "rules": rules})
}

#[tokio::test]
async fn update_with_missing_predecessor_and_twenty_queued_events() {
    let s = std::sync::Arc::new(server().await);
    assert_eq!(post(&s, &start("BURST", 1500, empty_rules())).await, (200, ack()));
    let mut rules = empty_rules();
    rules["default"]["decision"] = json!("DECLINE");
    let update_event = update("BURST", 3, rules);
    let mut sent = vec![];
    for ev in std::iter::once(update_event).chain((4..24).map(|seq| transfer("BURST", seq))) {
        let s = s.clone();
        sent.push(tokio::spawn(async move {
            let t0 = Instant::now();
            let reply = post(&s, &ev).await;
            assert!(t0.elapsed() < Duration::from_secs(8), "seq {}: {:?}", ev["seq"], t0.elapsed());
            reply
        }));
        if sent.len() == 1 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(!sent[0].is_finished(), "seq 3 must wait for missing seq 2");
        }
    }
    for (i, response) in sent.into_iter().enumerate() {
        let (status, body) = response.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["decision"], if i == 0 { "ACK" } else { "DECLINE" });
    }
    assert_eq!(post(&s, &login("BURST", 2)).await, (409, error("STALE_SEQ")));
}

#[tokio::test]
async fn no_wait_gap_skips_directly_to_next_buffered_event() {
    let s = server().await;
    assert_eq!(post(&s, &start("JUMP", 0, empty_rules())).await, (200, ack()));
    assert_eq!(post(&s, &transfer("JUMP", 1_000_000)).await.0, 200);
    assert_eq!(post(&s, &login("JUMP", 2)).await, (409, error("STALE_SEQ")));
}

#[tokio::test]
async fn out_of_order_reassembly() {
    let s = std::sync::Arc::new(server().await);
    post(&s, &start("O", 1500, empty_rules())).await;
    let t0 = Instant::now();
    let s2 = s.clone();
    let later = tokio::spawn(async move { post(&s2, &login("O", 3)).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!later.is_finished(), "seq 3 must wait for seq 2");
    assert_eq!(post(&s, &login("O", 2)).await, (200, ack()));
    assert_eq!(later.await.unwrap(), (200, ack()));
    assert!(t0.elapsed() < Duration::from_millis(1200), "released by seq 2, not by the gap timeout");
    // duplicate of a still-buffered seq waits with it and gets the same answer
    let (a, b) = (s.clone(), s.clone());
    let w1 = tokio::spawn(async move { post(&a, &login("O", 5)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let w2 = tokio::spawn(async move { post(&b, &login("O", 5)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(post(&s, &login("O", 4)).await.0, 200);
    assert_eq!(w1.await.unwrap(), w2.await.unwrap());
}

#[tokio::test]
async fn gap_give_up_then_stale_and_parallel_sessions() {
    let s = std::sync::Arc::new(server().await);
    post(&s, &start("G", 400, empty_rules())).await;
    post(&s, &start("P", 1500, empty_rules())).await;
    let t0 = Instant::now();
    let s2 = s.clone();
    let waiting = tokio::spawn(async move { post(&s2, &login("G", 3)).await });
    // another session is not blocked by G's wait
    tokio::time::sleep(Duration::from_millis(50)).await;
    let tp = Instant::now();
    assert_eq!(post(&s, &login("P", 2)).await.0, 200);
    assert!(tp.elapsed() < Duration::from_millis(200));
    assert_eq!(waiting.await.unwrap(), (200, ack()));
    let waited = t0.elapsed();
    assert!(waited >= Duration::from_millis(380) && waited < Duration::from_millis(1000), "{waited:?}");
    assert_eq!(post(&s, &login("G", 2)).await, (409, error("STALE_SEQ")));
    assert_eq!(post(&s, &login("G", 4)).await, (200, ack()));
}

