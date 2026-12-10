//! Replay harness: sends test nights (Night 0 format) to a Night Watch service like the grader and diffs answers.
//! Usage: cargo run --release --bin replay -- <base_url> <night.json>...
//! Delivery extensions beyond Night 0: "raw" (string body sent verbatim instead of "event"), "delay_ms" (sleep
//! before sending, e.g. a late copy of a dropped seq), "dim" (scoring dimension; else night "dim"; else "unlabeled").
//! Waves: "seq" deliveries go one at a time; consecutive "ooo" deliveries with the same "block" are sent
//! concurrently in waves[block].order, staggered by waves[block].stagger_ms (default 50, grader max 100).
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Default, Clone, Copy)]
struct Tally { ok: usize, total: usize }

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 { eprintln!("usage: replay <base_url> <night.json>..."); std::process::exit(2); }
    let base = args[0].trim_end_matches('/').to_string();
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let mut dims: BTreeMap<String, Tally> = BTreeMap::new();
    let mut failed = false;
    for path in &args[1..] {
        let night: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("read night")).expect("night json");
        let mut nt = Tally::default();
        let mut latencies = vec![];
        let ds = night["deliveries"].as_array().expect("deliveries");
        let mut i = 0;
        while i < ds.len() {
            // one batch = a seq delivery, or a run of ooo deliveries sharing a block
            let mut j = i + 1;
            if ds[i]["wave"] == "ooo" { while j < ds.len() && ds[j]["wave"] == "ooo" && ds[j]["block"] == ds[i]["block"] { j += 1; } }
            let batch = order_batch(&ds[i..j], &night);
            let stagger = night["waves"].get(ds[i]["block"].as_u64().unwrap_or(0) as usize)
                .and_then(|w| w["stagger_ms"].as_u64()).unwrap_or(50);
            let mut handles = vec![];
            for (k, d) in batch.iter().enumerate() {
                let (c, url, d) = (client.clone(), format!("{base}/decide"), (*d).clone());
                let wait = d["delay_ms"].as_u64().unwrap_or(0) + if j - i > 1 { k as u64 * stagger } else { 0 };
                let body = match d.get("raw") {
                    Some(r) => r.as_str().unwrap_or("").to_string(),
                    None => rewrite_session(&d["event"], run).to_string(),
                };
                handles.push(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    let request = c.post(url).header("content-type", "application/json").body(body);
                    let sent = Instant::now();
                    let r = request.send().await;
                    let got = match r {
                        Ok(r) => {
                            let status = r.status().as_u16();
                            match r.text().await {
                                Ok(body) => (status, body),
                                Err(e) => (0, format!("body read error (HTTP {status}): {e}")),
                            }
                        }
                        Err(e) => (0, format!("transport error: {e}")),
                    };
                    (d, got, sent.elapsed())
                }));
            }
            for h in handles {
                let (d, (status, text), elapsed) = h.await.unwrap();
                latencies.push(elapsed);
                let dim = d["dim"].as_str().or(night["dim"].as_str()).unwrap_or("unlabeled").to_string();
                let seq = d["event"]["seq"].clone();
                let diffs = compare(&d, status, &text);
                let t = dims.entry(dim.clone()).or_default();
                for (_, ok) in &diffs { t.total += 1; nt.total += 1; if *ok { t.ok += 1; nt.ok += 1; } }
                let bad: Vec<_> = diffs.iter().filter(|(_, ok)| !ok).map(|(m, _)| m.as_str()).collect();
                if !bad.is_empty() {
                    failed = true;
                    println!("  MISMATCH {} seq={} [{}]\n    {}\n    got {} {}", path, seq, dim, bad.join("\n    "), status, text);
                }
            }
            i = j;
        }
        println!("{} ({}): {}/{} checks", path, night["night"].as_str().unwrap_or("?"), nt.ok, nt.total);
        latencies.sort_unstable();
        if !latencies.is_empty() {
            println!("  latency n={} p50={:.2} ms p95={:.2} ms max={:.2} ms", latencies.len(),
                percentile_ms(&latencies, 50), percentile_ms(&latencies, 95), percentile_ms(&latencies, 100));
        }
    }
    println!("--- per dimension ---");
    for (d, t) in &dims { println!("{d:<14} {}/{}", t.ok, t.total); }
    if failed { std::process::exit(1); }
}

fn percentile_ms(sorted: &[Duration], p: usize) -> f64 {
    sorted[(sorted.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.0
}

#[cfg(test)]
#[test]
fn latency_uses_nearest_rank() {
    let sorted: Vec<_> = (1..=20).map(Duration::from_millis).collect();
    assert_eq!(percentile_ms(&sorted, 50), 10.0);
    assert_eq!(percentile_ms(&sorted, 95), 19.0);
    assert_eq!(percentile_ms(&sorted[..1], 100), 1.0);
}

/// Send order inside an ooo wave: waves[block].order lists seqs; each entry takes the next unsent delivery of that seq.
fn order_batch<'a>(batch: &'a [Value], night: &Value) -> Vec<&'a Value> {
    if batch.len() < 2 { return batch.iter().collect(); }
    let order = night["waves"][batch[0]["block"].as_u64().unwrap_or(0) as usize]["order"].as_array().cloned().unwrap_or_default();
    let mut used = vec![false; batch.len()];
    let mut out = vec![];
    for s in order {
        if let Some(k) = (0..batch.len()).find(|&k| !used[k] && batch[k]["event"]["seq"] == s) { used[k] = true; out.push(&batch[k]); }
    }
    out.extend((0..batch.len()).filter(|&k| !used[k]).map(|k| &batch[k]));
    out
}

/// Unique session ids per run so the live URL can be hit repeatedly.
fn rewrite_session(ev: &Value, run: u128) -> Value {
    let mut ev = ev.clone();
    if let Some(s) = ev.get("session_id").and_then(|s| s.as_str()).map(|s| format!("{s}-r{run}")) { ev["session_id"] = json!(s); }
    ev
}

/// One (message, ok) per graded check: status/error, decision, reason_codes, matched_rules, actions, balance_after, each fact.
fn compare(d: &Value, status: u16, text: &str) -> Vec<(String, bool)> {
    let want = &d["body"];
    let want_status = d["status"].as_u64().unwrap_or(200) as u16;
    let got: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let mut out = vec![];
    let mut chk = |name: &str, w: &Value, g: &Value| out.push((format!("{name}: want {w} got {g}"), w == g));
    if want_status != 200 {
        chk("status", &json!(want_status), &json!(status));
        chk("error", &want["error"], &got["error"]);
        return out;
    }
    chk("status", &json!(200), &json!(status));
    for f in ["decision", "reason_codes", "matched_rules", "actions"] { chk(f, &want[f], &got[f]); }
    // balance_after: graded on money events (expected present); absent and null are the same otherwise
    if !want["balance_after"].is_null() { chk("balance_after", &want["balance_after"], &got["balance_after"]); }
    if let Some(wf) = want["facts"].as_object() {
        for (k, v) in wf {
            // a keyword fact must be present; null stands for missing (PS §8.2)
            let g = got["facts"].get(k).cloned().unwrap_or(json!("<absent>"));
            chk(&format!("facts.{k}"), v, &g);
        }
    }
    out
}
