use super::*;

fn start_and_update(sid: &str, gap: u64) -> (Value, Value) {
    let deliveries: Value =
        serde_json::from_str(include_str!("../../tests/nights/night0.json")).unwrap();
    let mut start = deliveries["deliveries"][0]["event"].clone();
    start["session_id"] = json!(sid);
    start["config"]["gap_timeout_ms"] = json!(gap);
    let rules = json!({"version": "test-slow", "default": {"decision": "APPROVE", "reason": "NONE"}, "rules": []});
    start["config"]["rules"] = rules.clone();
    start["config"]["rules"]["version"] = json!("test-fast");
    let update = json!({"session_id": sid, "seq": 3, "type": "RULES_UPDATE", "ts": start["ts"],
                       "received_at": start["received_at"], "rules": rules});
    (start, update)
}

async fn post(client: &reqwest::Client, url: &str, event: &Value) -> (StatusCode, String) {
    let r = client.post(url).json(event).send().await.unwrap();
    (r.status(), r.text().await.unwrap())
}

#[tokio::test]
async fn slow_compile_starts_before_gap_and_respects_budget() {
    std::env::set_var("NW_TEST_COMPILE_DELAY_MS", "5200");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/decide", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router()).await.unwrap() });
    let client = reqwest::Client::builder().timeout(Duration::from_secs(14)).build().unwrap();
    let (start, update) = start_and_update("slow", 3500);
    assert_eq!(post(&client, &url, &start).await.0, StatusCode::OK);
    let t0 = Instant::now();
    let (status, _) = post(&client, &url, &update).await;
    std::env::remove_var("NW_TEST_COMPILE_DELAY_MS");
    assert_eq!(status, StatusCode::OK);
    assert!(t0.elapsed() < MAX_WAIT, "compile ran after the gap: {:?}", t0.elapsed());

    std::env::set_var("NW_TEST_COMPILE_DELAY_MS", "9500");
    let (start, mut update) = start_and_update("over-budget", 1500);
    update["seq"] = json!(2);
    assert_eq!(post(&client, &url, &start).await.0, StatusCode::OK);
    let t0 = Instant::now();
    let pending = tokio::spawn({
        let (client, url, update) = (client.clone(), url.clone(), update.clone());
        async move { post(&client, &url, &update).await }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    // The running turn must not hold the session lock: a conflicting duplicate is rejected now.
    let mut conflict = update.clone();
    conflict["rules"]["version"] = json!("conflict");
    let (status, _) = tokio::time::timeout(Duration::from_secs(1), post(&client, &url, &conflict))
        .await.expect("session locked by compiler");
    assert_eq!(status, StatusCode::CONFLICT);
    update["received_at"] = json!("2026-12-10T23:59:59+06:00");
    let duplicate = post(&client, &url, &update).await;
    let first = pending.await.unwrap();
    std::env::remove_var("NW_TEST_COMPILE_DELAY_MS");
    assert_eq!(first, (StatusCode::UNPROCESSABLE_ENTITY, r#"{"error":"COMPILATION_FAILED"}"#.into()));
    assert_eq!(first, duplicate);
    assert!((Duration::from_secs(6)..MAX_WAIT).contains(&t0.elapsed()), "{:?}", t0.elapsed());
    server.abort();
}

#[tokio::test]
async fn eviction_expires_only_sessions_idle_for_at_least_two_hours() {
    let app = Arc::new(App::default());
    for sid in ["expired", "recent"] {
        let (start, _) = start_and_update(sid, 1500);
        assert_eq!(decide(State(app.clone()), start.to_string().into()).await.status(), StatusCode::OK);
    }
    let base = Instant::now();
    {
        let mut sessions = app.sessions.lock().unwrap();
        sessions.get_mut("expired").unwrap().last_seen = base;
        sessions.get_mut("recent").unwrap().last_seen = base + Duration::from_millis(1);
    }
    app.evict_idle(base + Duration::from_secs(7200));
    assert!(!app.sessions.lock().unwrap().contains_key("expired"));
    assert!(app.sessions.lock().unwrap().contains_key("recent"));
}
