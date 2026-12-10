//! R4 compiler vs R1b corpus. Held-out split fixed before tuning: FNV-1a(id) % 4 == 0 (never tuned on).
//! Deterministic tier must never be wrong-but-valid on any case; OpenAI tier runs only when OPENAI_API_KEY is set.
#[allow(dead_code)]
#[path = "../src/rules.rs"]
mod rules;
#[allow(dead_code)]
#[path = "../src/compiler/mod.rs"]
mod compiler;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn fnv(s: &str) -> u64 { s.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) }
fn corpus() -> Vec<(String, String, compiler::Compiled, bool)> {
    let v: Vec<Value> = serde_json::from_str(include_str!("compiler_corpus.json")).unwrap();
    v.iter().map(|c| {
        let id = c["id"].as_str().unwrap().to_string();
        let exp = compiler::from_json(&c["expected"]).unwrap_or_else(|| panic!("{id}: validator rejects expected"));
        let held = fnv(&id) % 4 == 0;
        (id, c["text"].as_str().unwrap().to_string(), exp, held)
    }).collect()
}

#[test]
fn validator_accepts_corpus_and_rejects_junk() {
    assert_eq!(include_str!("../src/compiler/compiled.json").trim(), include_str!("fixtures/compiled.json").trim(),
        "src/compiler/compiled.json must mirror tests/fixtures/compiled.json");
    assert!(corpus().len() >= 100);
    let ungrounded: Vec<_> = corpus().into_iter().filter(|c| !compiler::grounded(&c.2.when, &c.1)).map(|c| c.0).collect();
    assert!(ungrounded.is_empty(), "grounding check rejects correct ASTs: {ungrounded:?}");
    let bad = [
        json!({"when": {"fact": "event.nope", "op": "eq", "value": 1}, "then": {"decision": "HOLD", "reason": "NONE", "freeze": false}, "stop": false}),
        json!({"when": {"fact": "event.amount", "op": "gt", "value": "5"}, "then": {"decision": "HOLD", "reason": "NONE", "freeze": false}, "stop": false}),
        json!({"when": {"all": []}, "then": {"decision": "HOLD", "reason": "NONE", "freeze": true}, "stop": false}),
        json!({"when": {"all": []}, "then": {"decision": "BLOCK", "reason": "NONE", "freeze": false}, "stop": false}),
        json!({"when": {"fact": "f.out_count_45m", "op": "gt", "value": 1}, "then": {"decision": "HOLD", "reason": "NONE", "freeze": false}, "stop": false}),
        json!({"when": {"not": {"not": {"not": {"not": {"not": {"not": {"all": []}}}}}}}, "then": {"decision": "HOLD", "reason": "NONE", "freeze": false}, "stop": false}),
    ];
    for b in bad { assert!(compiler::from_json(&b).is_none(), "accepted {b}"); }
}

#[test]
fn deterministic_tier_exact_or_abstain() {
    let (mut n, mut exact, mut abstain, mut wrong) = ([0; 2], [0; 2], [0; 2], vec![]);
    let mut no_outcome = 0;
    for (id, text, exp, held) in corpus() {
        let k = held as usize;
        n[k] += 1;
        match compiler::outcome(&text) {
            None => no_outcome += 1,
            Some((t, s)) => if t != exp.then || s != exp.stop { wrong.push(format!("{id}: outcome {t:?} {s}")) },
        }
        match compiler::deterministic(&text) {
            None => abstain[k] += 1,
            Some(c) if c == exp => exact[k] += 1,
            Some(c) => wrong.push(format!("{id}: {c:?}")),
        }
    }
    println!("deterministic dev: {}/{} exact, {} abstain | held-out: {}/{} exact, {} abstain | wrong-but-valid: {} | outcome abstain {no_outcome}",
        exact[0], n[0], abstain[0], exact[1], n[1], abstain[1], wrong.len());
    assert!(wrong.is_empty(), "wrong-but-valid: {wrong:#?}");
}

/// Embedded fixtures alone (no NW_FIXTURES, no key) must compile every ruleset of Night 0.
#[tokio::test]
async fn embedded_fixtures_compile_night0_without_provider() {
    let night: Value = serde_json::from_str(include_str!("nights/night0.json")).unwrap();
    fn walk<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
        if v.get("type") == Some(&json!("SESSION_START")) || v.get("type") == Some(&json!("RULES_UPDATE")) {
            if let Some(r) = v.get("rules") { out.push(r); }
        }
        match v { Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                  Value::Object(o) => o.values().for_each(|x| walk(x, out)), _ => {} }
    }
    let mut sets = vec![];
    walk(&night, &mut sets);
    assert!(!sets.is_empty(), "no rulesets in night0");
    for r in sets { assert!(compiler::compile(r).await.is_ok(), "fixture compile failed"); }
}

/// Live provider accuracy + latency on one split, 5 rules in parallel at a time (a ruleset's worth).
/// Costs money: runs only with NW_EVAL=held|dev and a key. Dev excludes the prompt's few-shot ids.
async fn eval(held: bool) {
    let want = if held { "held" } else { "dev" };
    if std::env::var("NW_EVAL").as_deref() != Ok(want) || std::env::var("OPENAI_API_KEY").is_err() {
        println!("skip: set NW_EVAL={want} and OPENAI_API_KEY"); return;
    }
    let cases: Vec<_> = corpus().into_iter().filter(|c| c.3 == held && !compiler::FEW_SHOT_IDS.contains(&c.0.as_str())).collect();
    let (mut exact, mut abstain, mut wrong, mut det_exact, mut lat) = (0, 0, vec![], 0, vec![]);
    // Per path: [fast, high (any time), high in time]; exact / wrong-but-valid / unresolved.
    let (mut px, mut pw, mut pu, mut hlat) = ([0; 3], [0; 3], [0; 3], vec![]);
    for chunk in cases.chunks(5) {
        let t0 = Instant::now();
        let hs: Vec<_> = chunk.iter().map(|c| { let (t, e) = (c.1.clone(), c.2.clone()); tokio::spawn(async move {
            if let Some(d) = compiler::deterministic(&t) { return (Some(d), true, Duration::ZERO, e, None); }
            let s = Instant::now();
            if let Some(d) = compiler::decision(t.clone()).await { return (Some(d), false, s.elapsed(), e, None); }
            let dl = s + Duration::from_millis(5500);
            let t2 = t.clone();
            let h = tokio::spawn(async move { let s = Instant::now(); let r = compiler::high(t2).await; (r, s.elapsed()) });
            let f = compiler::fast(t, dl).await;
            let fl = s.elapsed();
            let (hr, hl) = h.await.unwrap();
            let g = if hl <= Duration::from_millis(5500) && hr.is_some() { hr.clone() } else { f.clone() };
            (g, false, fl.max(hl.min(Duration::from_millis(5500))), e, Some((f, hr, hl)))
        })}).collect();
        for (c, h) in chunk.iter().zip(hs) {
            let (got, det, el, e, paths) = h.await.unwrap();
            if !det { lat.push(el); }
            if let Some((f, hr, hl)) = paths {
                hlat.push(hl);
                let intime = if hl <= Duration::from_millis(5500) { hr.clone() } else { None };
                for (k, r) in [f, hr, intime].into_iter().enumerate() {
                    match r { None => pu[k] += 1, Some(g) if g == e => px[k] += 1, Some(_) => pw[k] += 1 }
                }
            }
            match got { None => abstain += 1, Some(g) if g == e => { exact += 1; det_exact += det as usize }
                        Some(g) => wrong.push(format!("{}: {}", c.0, serde_json::to_string(&g.when).unwrap())) }
        }
        println!("ruleset of {} compiled in {:?}", chunk.len(), t0.elapsed());
    }
    lat.sort();
    hlat.sort();
    let pct = |p: usize| lat.get((lat.len() * p / 100).min(lat.len().saturating_sub(1))).copied().unwrap_or_default();
    let hp = |p: usize| hlat.get((hlat.len() * p / 100).min(hlat.len().saturating_sub(1))).copied().unwrap_or_default();
    let [i, ci, o] = compiler::usage();
    println!("{want} det+openai: {exact}/{} exact ({det_exact} by det), {abstain} unresolved, {} wrong-but-valid: {wrong:#?}",
        cases.len(), wrong.len());
    println!("provider rules {} | exact/wrong/unresolved fast {}/{}/{} high-any {}/{}/{} high-in-time {}/{}/{}",
        hlat.len(), px[0], pw[0], pu[0], px[1], pw[1], pu[1], px[2], pw[2], pu[2]);
    println!("combined per-rule latency p50 {:?} p95 {:?} max {:?} | high p50 {:?} p95 {:?} max {:?} | tokens in {i} (cached {ci}) out {o}",
        pct(50), pct(95), pct(100), hp(50), hp(95), hp(100));
    let [dn, dc] = compiler::decision_stats();
    println!("decision tier (NW_DECISION={:?}): {dn} rules resolved, cost ${:.6}", std::env::var("NW_DECISION").ok(), dc as f64 / 1e9);
}
#[tokio::test(flavor = "multi_thread")]
async fn openai_tier_held_out() { eval(true).await }
#[tokio::test(flavor = "multi_thread")]
async fn openai_tier_dev() { eval(false).await }
