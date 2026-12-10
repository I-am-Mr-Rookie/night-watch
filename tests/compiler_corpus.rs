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

/// Live provider accuracy + latency. Skips without a key.
#[tokio::test(flavor = "multi_thread")]
async fn openai_tier_held_out() {
    if std::env::var("OPENAI_API_KEY").is_err() { println!("skip: no OPENAI_API_KEY"); return; }
    let cases: Vec<_> = corpus().into_iter().filter(|c| c.3).collect();
    let (mut exact, mut abstain, mut wrong, mut det_exact) = (0, 0, vec![], 0);
    for chunk in cases.chunks(5) {
        let pend: Vec<&(String, String, compiler::Compiled, bool)> = chunk.iter().collect();
        let texts: Vec<&str> = pend.iter().map(|c| c.1.as_str()).collect();
        let det: Vec<_> = texts.iter().map(|t| compiler::deterministic(t)).collect();
        let ask: Vec<&str> = texts.iter().zip(&det).filter(|(_, d)| d.is_none()).map(|(t, _)| *t).collect();
        let t0 = Instant::now();
        let mut ans = compiler::openai(&ask, t0 + Duration::from_millis(5500)).await.into_iter();
        println!("batch of {} via openai: {:?}", ask.len(), t0.elapsed());
        for (c, d) in pend.iter().zip(det) {
            let got = match d { Some(d) => { det_exact += (d == c.2) as usize; Some(d) } None => ans.next().flatten() };
            match got { None => abstain += 1, Some(g) if g == c.2 => exact += 1, Some(g) => wrong.push(format!("{}: {g:?}", c.0)) }
        }
    }
    println!("held-out det+openai: {exact}/{} exact ({det_exact} by det), {abstain} unresolved, {} wrong-but-valid: {wrong:#?}",
        cases.len(), wrong.len());
}
