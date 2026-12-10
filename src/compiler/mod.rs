//! OWNER: R4. CONTRACT: `compile` turns a ruleset JSON (Rule Language §1.1 "what you receive") into a Ruleset.
//! Err => caller answers 422 COMPILATION_FAILED. Must finish well inside the 8 s request budget.
//! Partial compile (planner-approved, R4c; PS §8 expects ACK to SESSION_START/RULES_UPDATE): a rule still
//! unresolved after all tiers is dropped (never guessed) and its id logged; Err only if the ruleset is
//! malformed or it had rules and none compiled.
//! Tiers per rule text: cache (embedded tests/fixtures/compiled.json + optional NW_FIXTURES + every text compiled
//! this process) -> deterministic exact-or-abstain parser -> one batched OpenAI strict-JSON call. Every tier's
//! output passes `validate`.
use crate::rules::{Cond, Op, Rule, Ruleset, Then};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// when/then/stop of one rule text.
#[derive(Clone, Debug, PartialEq)]
pub struct Compiled { pub when: Cond, pub then: Then, pub stop: bool }

const DEADLINE: Duration = Duration::from_millis(5500);
/// A duplicate provider request goes out if the first has not answered by then.
const HEDGE: Duration = Duration::from_millis(2000);
/// The high-effort call may outlive the compile; a late answer only fills the cache.
const HIGH_TIMEOUT: Duration = Duration::from_secs(90);

pub async fn compile(rules_json: &Value) -> Result<Ruleset, ()> {
    let t0 = Instant::now();
    let rules = rules_json["rules"].as_array().ok_or(())?;
    let texts: Vec<&str> = rules.iter().map(|r| r["text"].as_str().ok_or(())).collect::<Result<_, _>>()?;
    let mut got: Vec<Option<Compiled>> = texts.iter().map(|t| cache_get(t).or_else(|| deterministic(t))).collect();
    let mut pending: Vec<usize> = (0..texts.len()).filter(|&i| got[i].is_none()).collect();
    if decision_on() && !pending.is_empty() {
        let hs: Vec<_> = pending.iter().map(|&i| tokio::spawn(decision(texts[i].to_string()))).collect();
        for (h, &i) in hs.into_iter().zip(&pending) { got[i] = h.await.ok().flatten(); }
        pending.retain(|&i| got[i].is_none());
    }
    if !pending.is_empty() {
        let ask: Vec<&str> = pending.iter().map(|&i| texts[i]).collect();
        let ans = openai(&ask, t0 + DEADLINE).await;
        for (k, &i) in pending.iter().enumerate() { got[i] = ans.get(k).cloned().flatten(); }
    }
    let mut rs = Ruleset::default_only(rules_json);
    let mut dropped = Vec::new();
    for (r, (t, c)) in rules.iter().zip(texts.iter().zip(got)) {
        let id = r["id"].as_str().ok_or(())?;
        let (priority, enabled) = (r["priority"].as_i64().ok_or(())?, r["enabled"].as_bool().ok_or(())?);
        let Some(c) = c else { dropped.push(id.to_string()); continue };
        cache_put(t, &c);
        rs.rules.push(Rule { id: id.into(), priority, enabled, when: c.when, then: c.then, stop: c.stop });
    }
    if !dropped.is_empty() { eprintln!("compiler: dropped unresolved rules {dropped:?}"); }
    if rs.rules.is_empty() && !rules.is_empty() { return Err(()); }
    rs.sort();
    Ok(rs)
}

// ---------------- cache tier ----------------

fn cache() -> &'static Mutex<HashMap<String, Compiled>> {
    static C: OnceLock<Mutex<HashMap<String, Compiled>>> = OnceLock::new();
    C.get_or_init(|| {
        let mut m = HashMap::new();
        let env = std::env::var("NW_FIXTURES").ok().and_then(|p| std::fs::read_to_string(p).ok());
        // Copy of tests/fixtures/compiled.json: the Docker build context has only src/ (test guards equality).
        for src in [Some(include_str!("compiled.json").to_string()), env].into_iter().flatten() {
            if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(&src) {
                for (t, v) in o { if let Some(c) = from_json(&v) { m.insert(t, c); } }
            }
        }
        Mutex::new(m)
    })
}
fn cache_get(t: &str) -> Option<Compiled> { cache().lock().ok()?.get(t).cloned() }
fn cache_put(t: &str, c: &Compiled) { if let Ok(mut m) = cache().lock() { m.insert(t.into(), c.clone()); } }

// ---------------- decision tier (NW_DECISION=1, OpenRouter liquid/d1.3-ultra) ----------------

static DECIDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DECISION_NANO_USD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [rules resolved by the decision tier, cost in nano-USD].
pub fn decision_stats() -> [u64; 2] { [&DECIDED, &DECISION_NANO_USD].map(|a| a.load(std::sync::atomic::Ordering::Relaxed)) }
pub fn decision_on() -> bool { std::env::var("NW_DECISION").as_deref() == Ok("1") }

/// Closed-list choices (shape, fact, op) with probability >= NW_DECISION_P (default 0.9); value and outcome come
/// from the text deterministically; result must pass validate + grounded. Anything else: None (OpenAI tier).
/// shortcut: single-leaf rules with exactly one integer in the text only; widen after dev eval if it pays off.
pub async fn decision(text: String) -> Option<Compiled> {
    use std::sync::atomic::Ordering::Relaxed;
    if !decision_on() { return None; }
    let (then, stop) = outcome(&text)?;
    let nums: Vec<i64> = text.split_whitespace()
        .filter_map(|w| w.trim_matches(|c: char| !c.is_ascii_digit()).replace(',', "").parse().ok()).collect();
    let [n] = nums[..] else { return None };
    let min: f64 = std::env::var("NW_DECISION_P").ok().and_then(|p| p.parse().ok()).unwrap_or(0.9);
    let key = std::env::var("OPENROUTER_API_KEY").ok()?;
    let mut facts = all_facts();
    facts.push(UNDEFINED.into());
    let crit: serde_json::Map<String, Value> = facts.iter().enumerate().map(|(i, f)| (format!("k{i}"), json!(f))).collect();
    let body = json!({"model": "liquid/d1.3-ultra", "state": {"rule_text": text}, "questions": {
        "shape": {"type": "choice", "instructions": "How many comparisons does the rule's condition contain? Ignore the outcome (decision, reason, freeze, stop).",
            "criteria": {"one": "exactly one comparison of one field against one number",
                         "many": "two or more comparisons, a list of values, a text value, or a missing/null test"}},
        "fact": {"type": "choice", "instructions": "Which data field does the rule condition test? Options are field keys of a fraud-rules engine.", "criteria": crit},
        "op": {"type": "choice", "instructions": "Which comparison does the condition use?",
            "criteria": {"eq": "equal to / exactly", "neq": "not equal to / other than", "gt": "more than", "gte": "at least / or more",
                         "lt": "less than", "lte": "no more than / or less"}}}});
    let resp = client().post("https://openrouter.ai/api/alpha/decisions").bearer_auth(key)
        .timeout(Duration::from_millis(1500)).json(&body).send().await;
    let v: Value = match resp {
        Ok(r) if r.status().is_success() => r.json().await.ok()?,
        Ok(r) => { eprintln!("compiler: decision HTTP {}", r.status()); return None; }
        Err(e) => { eprintln!("compiler: decision error: {e}"); return None; }
    };
    DECISION_NANO_USD.fetch_add((v["usage"]["cost"].as_f64().unwrap_or(0.0) * 1e9) as u64, Relaxed);
    let pick = |q: &str| -> Option<String> {
        let a = &v["answers"][q];
        let c = a["choice"].as_str()?;
        (a["probabilities"][c].as_f64()? >= min).then(|| c.to_string())
    };
    if pick("shape")? != "one" { return None; }
    let fact = facts.get(pick("fact")?.strip_prefix('k')?.parse::<usize>().ok()?)?.clone();
    let op: Op = serde_json::from_value(json!(pick("op")?)).ok()?;
    let c = Compiled { when: Cond::Leaf { fact, op, value: json!(n) }, then, stop };
    (validate(&c) && grounded(&c.when, &text)).then(|| { DECIDED.fetch_add(1, Relaxed); c })
}

/// {"when","then","stop"} -> validated Compiled.
pub fn from_json(v: &Value) -> Option<Compiled> {
    let c = Compiled {
        when: serde_json::from_value(v.get("when")?.clone()).ok()?,
        then: serde_json::from_value(v.get("then")?.clone()).ok()?,
        stop: v.get("stop")?.as_bool()?,
    };
    validate(&c).then_some(c)
}

// ---------------- validator (keyword table, Rule Language §1.3-§2) ----------------

const EVENT: &[&str] = &["type", "amount", "account_id", "customer.id", "customer.segment", "customer.age_band",
    "customer.account_age_days", "customer.last_active_days", "customer.avg_monthly_out", "customer.home_geo", "geo",
    "device_id", "rail", "memo", "counterparty.account_id", "counterparty.bank", "counterparty.name",
    "counterparty.first_seen", "agent_id", "card_id", "merchant.id", "merchant.category", "merchant.country",
    "entry_mode", "biller_category", "source", "source_country", "success", "old_device_id", "new_device_id", "method",
    "beneficiary.account_id", "beneficiary.bank", "beneficiary.name", "ref_seq", "verdict"];
const BUILTIN: &[&str] = &["account.balance", "txn.hour", "txn.geo_is_home", "txn.amount_pct_of_monthly_avg",
    "counterparty.is_new", "counterparty.first_seen_days", "counterparty.confirmed_fraud",
    "counterparty.mins_since_beneficiary_add"];
const FEAT: &[&str] = &["agents_90m", "bills_20m", "card_30m", "card_cnt_5m", "card_count_10m", "card_max_120m",
    "card_max_30m", "card_txn_15m", "cash_count_60m", "cash_max_45m", "cashouts_10m", "cp_senders_30m", "cust_amt_60m",
    "dev_big_60m", "dev_fail_30m", "dev_people_60m", "devices_60m", "failed_25m", "failed_logins_20m",
    "failed_logins_30m", "failed_logins_45m", "failed_logins_60m", "last_memo", "last_out_memo", "last_reset_method",
    "mins_since_device_change", "mins_since_fail", "mins_since_login", "mins_since_out", "mins_since_reset",
    "mins_since_sim_swap", "new_device", "out_cnt_60m", "out_count_10m", "out_count_15m", "out_count_20m",
    "out_count_25m", "out_count_30m", "out_new_sum_90m", "out_sum_30m_inc", "out_sum_15m", "out_sum_30m",
    "out_sum_60m", "out_sum_90m", "payers_60m", "senders_15m", "senders_to_cp_60m", "small_card_10m", "tr_max_60m"];
/// Reserved fact for anything the keyword table does not define: always missing at runtime (RL §1.4).
pub const UNDEFINED: &str = "x.undefined";
const DECISIONS: &[&str] = &["APPROVE", "HOLD", "DECLINE"];
const REASONS: &[&str] = &["ACCOUNT_TAKEOVER", "MULE_ACTIVITY", "SOCIAL_ENGINEERING_SCAM", "CARD_TESTING",
    "DORMANT_REACTIVATION", "NONE"];

pub fn all_facts() -> Vec<String> {
    EVENT.iter().map(|f| format!("event.{f}")).chain(BUILTIN.iter().map(|f| f.to_string()))
        .chain(FEAT.iter().map(|f| format!("f.{f}"))).chain([UNDEFINED.to_string()]).collect()
}

pub fn validate(c: &Compiled) -> bool {
    fn int(v: &Value) -> bool { v.is_i64() || v.is_u64() }
    fn scalar(v: &Value) -> bool { !v.is_array() && !v.is_object() && !v.is_f64() }
    fn ok(c: &Cond, depth: usize) -> bool {
        match c {
            Cond::All { all: v } | Cond::Any { any: v } => depth < 5 && v.iter().all(|c| ok(c, depth + 1)),
            Cond::Not { not } => depth < 5 && ok(not, depth + 1),
            Cond::Leaf { fact, op, value } => {
                let known = fact == UNDEFINED || BUILTIN.contains(&fact.as_str())
                    || fact.strip_prefix("event.").is_some_and(|p| EVENT.contains(&p))
                    || fact.strip_prefix("f.").is_some_and(|p| FEAT.contains(&p));
                known && match op {
                    Op::Gt | Op::Gte | Op::Lt | Op::Lte => int(value),
                    Op::In | Op::NotIn => value.as_array().is_some_and(|a| a.iter().all(scalar)),
                    Op::ContainsAny => value.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    Op::IsMissing => true,
                    Op::Eq | Op::Neq => scalar(value),
                }
            }
        }
    }
    ok(&c.when, 0) && DECISIONS.contains(&c.then.decision.as_str()) && REASONS.contains(&c.then.reason.as_str())
        && (!c.then.freeze || c.then.decision == "DECLINE")
}

// ---------------- deterministic tier: exact or abstain ----------------

/// Outcome words are fixed (RL §1.7): exactly one decision, one reason, one stop phrase, else abstain.
pub fn outcome(text: &str) -> Option<(Then, bool)> {
    let t = unquoted(text).to_lowercase().replace('’', "'");
    let one = |opts: &[(&str, &'static str)]| -> Option<&'static str> {
        let hits: Vec<_> = opts.iter().filter(|(w, _)| t.contains(w)).collect();
        (hits.len() == 1 && t.matches(hits[0].0).count() == 1).then(|| hits[0].1)
    };
    let decision = one(&[("approve it", "APPROVE"), ("hold it", "HOLD"), ("decline it", "DECLINE")])?;
    let reason = one(&[("as an account takeover", "ACCOUNT_TAKEOVER"), ("as mule activity", "MULE_ACTIVITY"),
        ("as a social engineering scam", "SOCIAL_ENGINEERING_SCAM"), ("as card testing", "CARD_TESTING"),
        ("as a dormant reactivation", "DORMANT_REACTIVATION"), ("with no fraud reason", "NONE")])?;
    let stop = one(&[("don't check any further rules", "y"), ("keep checking the rest", "n")])? == "y";
    let freeze = t.contains("freeze the account");
    if freeze && decision != "DECLINE" { return None; }
    Some((Then { decision: decision.into(), reason: reason.into(), freeze }, stop))
}

/// Text with quoted spans blanked (same byte offsets), so values never look like outcome words.
fn unquoted(s: &str) -> String {
    let mut q = false;
    s.chars().map(|c| if c == '"' { q = !q; c.to_string() } else if q { " ".repeat(c.len_utf8()) } else { c.to_string() }).collect()
}

/// Single-leaf rules only: "If <fact> <op> <value>, <outcome>" or "<outcome> when|if <fact> <op> <value>[,.] ...".
/// shortcut: tiny fact-phrase table; grows only with phrases proven exact on the dev split.
pub fn deterministic(text: &str) -> Option<Compiled> {
    let (then, stop) = outcome(text)?;
    let t = text.trim();
    let cond = if let Some(rest) = t.strip_prefix("If ") {
        let low = unquoted(rest);
        let end = [", hold it", ", decline it", ", approve it", ", then "].iter().filter_map(|m| low.find(m)).min()?;
        &rest[..end]
    } else {
        let low = unquoted(t);
        let start = [" when ", " if "].iter().filter_map(|m| low.find(m).map(|i| i + m.len())).min()?;
        let rest = &t[start..];
        let lowr = unquoted(rest);
        let end = [", and keep", ", and don't", ". Then", ", keep", "."].iter().filter_map(|m| lowr.find(m)).min()?;
        &rest[..end]
    };
    let u = unquoted(cond);
    if u.contains(" and ") || u.contains(';') || u.contains(" not the case")
        || u.contains(" or ") && !u.ends_with(" or more") && !u.ends_with(" or less") && !u.ends_with(" missing or null") {
        return None;
    }
    let when = leaf(cond)?;
    let c = Compiled { when, then, stop };
    validate(&c).then_some(c)
}

const BOOL_PHRASES: &[(&str, &str)] = &[
    ("it's a transfer to a payee this customer has never paid before", "counterparty.is_new"),
    ("the payee has been confirmed by the bank's analysts as a fraudster", "counterparty.confirmed_fraud"),
];
const FACT_PHRASES: &[(&str, &str)] = &[
    ("the amount", "event.amount"), ("the transfer rail", "event.rail"), ("the merchant's country", "event.merchant.country"),
    ("the memo", "event.memo"), ("the hour a clock in Dhaka showed when it happened", "txn.hour"),
    ("what the customer could still spend from the account just before this event", "account.balance"),
    ("the payee's bank", "event.counterparty.bank"), ("the payee's account", "event.counterparty.account_id"),
    ("the kind of bill", "event.biller_category"), ("the place this event was made", "event.geo"),
    ("the card used", "event.card_id"), ("whether the payee is new", "counterparty.is_new"),
    ("whether the payee has been confirmed as a fraudster by the bank's analysts", "counterparty.confirmed_fraud"),
    ("whether the login worked", "event.success"),
    ("whether this event was made exactly in the customer's home city or district", "txn.geo_is_home"),
];

fn leaf(cond: &str) -> Option<Cond> {
    let c = cond.replace('’', "'");
    if let Some((_, f)) = BOOL_PHRASES.iter().find(|(p, _)| c == *p) {
        return Some(Cond::Leaf { fact: f.to_string(), op: Op::Eq, value: Value::Bool(true) });
    }
    let (p, f) = FACT_PHRASES.iter().find(|(p, _)| c.starts_with(&format!("{p} ")))?;
    let rest = &c[p.len() + 1..];
    let lf = |op, value| Some(Cond::Leaf { fact: f.to_string(), op, value });
    if rest == "is missing or null" { return lf(Op::IsMissing, Value::Null); }
    let empty: &[(&str, Op)] = &[("is one of an empty list of values, which is never true", Op::In),
        ("is none of an empty list of values, which is always true", Op::NotIn),
        ("contains any of an empty list of values, ignoring case, which is never true", Op::ContainsAny)];
    if let Some((_, op)) = empty.iter().find(|(p, _)| rest == *p) { return lf(*op, json!([])); }
    let lists: &[(&str, Op)] = &[("is one of these: ", Op::In), ("is none of these: ", Op::NotIn),
        ("contains any of these, ignoring case: ", Op::ContainsAny)];
    for (pre, op) in lists {
        let Some(items) = rest.strip_prefix(pre) else { continue };
        let vals = split_list(items)?.into_iter().map(|v| value(v, f)).collect::<Option<Vec<_>>>()?;
        return lf(*op, Value::Array(vals));
    }
    // Longest/most specific operator phrases first.
    let ops: &[(&str, &str, Op)] = &[
        ("is not equal to ", "", Op::Neq), ("is something other than ", "", Op::Neq), ("is more than ", "", Op::Gt),
        ("is at least ", "", Op::Gte), ("is less than ", "", Op::Lt), ("is no more than ", "", Op::Lte),
        ("is equal to ", "", Op::Eq), ("is exactly ", "", Op::Eq), ("equals ", "", Op::Eq),
        ("is ", " or more", Op::Gte), ("is ", " or less", Op::Lte), ("is ", "", Op::Eq),
    ];
    for (pre, suf, op) in ops {
        let Some(v) = rest.strip_prefix(pre) else { continue };
        let v = v.strip_suffix(" Taka").unwrap_or(v);
        let Some(v) = (if suf.is_empty() { Some(v) } else { v.strip_suffix(suf) }) else { continue };
        let v = v.strip_suffix(" Taka").unwrap_or(v);
        let value = value(v, f)?;
        if matches!(op, Op::Gt | Op::Gte | Op::Lt | Op::Lte) && !value.is_number() { return None; }
        return lf(*op, value);
    }
    None
}

/// Quote-aware split on ", "; None on unbalanced quotes.
fn split_list(s: &str) -> Option<Vec<&str>> {
    let (mut out, mut q, mut start) = (vec![], false, 0);
    for (i, ch) in s.char_indices() {
        if ch == '"' { q = !q } else if !q && s[i..].starts_with(", ") { out.push(&s[start..i]); start = i + 2; }
    }
    if q { return None; }
    out.push(&s[start..]);
    Some(out)
}

fn value(v: &str, fact: &str) -> Option<Value> {
    match v { "true" => return Some(json!(true)), "false" => return Some(json!(false)), "null" => return Some(Value::Null), _ => {} }
    if let Some(n) = v.strip_prefix("the number ") { return value(n, "").filter(Value::is_number); }
    if let Some(s) = v.strip_prefix("the string ") { return value(s, "").filter(Value::is_string); }
    if let Some(s) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return (!s.contains('"')).then(|| Value::String(s.into()));
    }
    if let Ok(i) = v.parse::<i64>() { return Some(json!(i)); }
    if let Ok(u) = v.parse::<u64>() { return Some(json!(u)); }
    // Published rail enum said bare (RL keyword table).
    (fact == "event.rail" && ["RTGS", "NPSB", "BEFTN", "INTERNAL"].contains(&v)).then(|| Value::String(v.into()))
}

// ---------------- OpenAI tier ----------------

const SPEC: &str = include_str!("spec.txt");
const PROMPT: &str = "You translate a bank fraud desk's English rules into compiled Rule Language JSON, exactly as \
specified below. The user message is one rule text; return its {when,then,stop}.\n\
- Facts: only keywords of the Keyword Table: event.<path>, the built-ins, f.<feature> (exact name incl. window). \
Every phrase is a paraphrase of one table meaning: match by meaning (what is counted/summed/measured, which \
payments are included, keyed by what, the exact window in minutes), not by wording. Use fact \"x.undefined\" ONLY \
when no table entry has that meaning (an unknown field such as a score, or a window/key/inclusion that no entry \
has); then keep the operator and value as said. Never round to a nearby keyword, and never use x.undefined for a \
phrase that some entry defines.\n\
- A single condition is a bare leaf (no one-child group). Keep children in spoken order. 'both'/'all of these' -> all, \
'either'/'any one of these' -> any, 'it is not the case that' -> not over what follows; 'is not equal to'/'is something \
other than' -> neq (never not+eq).\n\
- Values: copy quoted text byte-exact as a string (even if it looks numeric). Numbers are integers written exactly \
(drop units like Taka/minutes/days). 'the number 1' -> 1, 'the string \"7\"' -> \"7\". true/false/null as JSON. \
For is_missing put value null. Plain-English enum words map to the published enum values. Phrases with 'or more'/\
'at least' -> gte, 'more than' -> gt, 'or less'/'no more than' -> lte, 'less than' -> lt.\n\
- then.decision APPROVE|HOLD|DECLINE, then.reason the fraud family or NONE ('with no fraud reason'), \
freeze true only if told to freeze the account. stop true iff told not to check any further rules.\n\n\
Examples (text => when):\n\
If the payee's account is one of these: \"AC-1001\", the number 77, null, decline it as mule activity and freeze the account, and don't check any further rules.\n\
=> {\"fact\":\"event.counterparty.account_id\",\"op\":\"in\",\"value\":[\"AC-1001\",77,null]}\n\
If whether this event was made exactly in the customer's home city or district is not equal to true, hold it as an account takeover and keep checking the rest.\n\
=> {\"fact\":\"txn.geo_is_home\",\"op\":\"neq\",\"value\":true}\n\
If the customer's SIM was swapped 60 minutes ago or less, and it's a transfer to a payee they have never paid before, and on top of both of those either the amount is 50000 Taka or more or the account has already sent 1 or more outgoing payments (transfers, MFS cash-outs, card payments or bill payments) in the 10 minutes before this one, then decline it as an account takeover, freeze the account, and don't check any further rules.\n\
=> {\"all\":[{\"fact\":\"f.mins_since_sim_swap\",\"op\":\"lte\",\"value\":60},{\"fact\":\"counterparty.is_new\",\"op\":\"eq\",\"value\":true},{\"any\":[{\"fact\":\"event.amount\",\"op\":\"gte\",\"value\":50000},{\"fact\":\"f.out_count_10m\",\"op\":\"gte\",\"value\":1}]}]}\n\
Decline it as mule activity and freeze the account, and don't check any further rules, when both of these hold. First: the amount is 1000 Taka or more. Second: either the payee's bank is \"City Bank\", or it is not the case that both, on one side, either the transfer was sent by BEFTN or the transfer was sent by NPSB, and, on the other side, the customer is a student.\n\
=> {\"all\":[{\"fact\":\"event.amount\",\"op\":\"gte\",\"value\":1000},{\"any\":[{\"fact\":\"event.counterparty.bank\",\"op\":\"eq\",\"value\":\"City Bank\"},{\"not\":{\"all\":[{\"any\":[{\"fact\":\"event.rail\",\"op\":\"eq\",\"value\":\"BEFTN\"},{\"fact\":\"event.rail\",\"op\":\"eq\",\"value\":\"NPSB\"}]},{\"fact\":\"event.customer.segment\",\"op\":\"eq\",\"value\":\"STUDENT\"}]}}]}]}\n\
Decline it as an account takeover and don't check any further rules when both the total amount of outgoing payments (transfers, MFS cash-outs, card payments or bill payments) from the same account in the 90 minutes before this one is at least 200000 Taka and the total amount of transfers from the same account to payees never paid before, in the 90 minutes before this one, is at least 150000 Taka.\n\
=> {\"all\":[{\"fact\":\"f.out_sum_90m\",\"op\":\"gte\",\"value\":200000},{\"fact\":\"f.out_new_sum_90m\",\"op\":\"gte\",\"value\":150000}]}\n\
Hold it as a social engineering scam and keep checking the rest when either the memo of the account's latest earlier transfer contains any of these, ignoring case: \"OTP\", \"পিন\", or the memo of the account's latest earlier transfer or MFS cash-out is \"Urgent\".\n\
=> {\"any\":[{\"fact\":\"f.last_memo\",\"op\":\"contains_any\",\"value\":[\"OTP\",\"পিন\"]},{\"fact\":\"f.last_out_memo\",\"op\":\"eq\",\"value\":\"Urgent\"}]}\n\
Hold it as an account takeover and keep checking the rest when both the total amount of outgoing payments (transfers, MFS cash-outs, card payments or bill payments) from the same account in the 45 minutes before this one is at least 60000 Taka and the transfer was sent by NPSB.\n\
=> {\"all\":[{\"fact\":\"x.undefined\",\"op\":\"gte\",\"value\":60000},{\"fact\":\"event.rail\",\"op\":\"eq\",\"value\":\"NPSB\"}]}\n\
(no outgoing-sum feature has a 45-minute window, so only that leaf is x.undefined)\n\n";
/// Corpus ids used as few-shot examples above (all from the dev split; excluded from dev scoring).
pub const FEW_SHOT_IDS: &[&str] = &["C014", "C063", "C022", "C026", "C072", "C092", "C105"];

fn schema() -> Value {
    let scalar = json!({"anyOf": [{"type": "string"}, {"type": "integer"}, {"type": "boolean"}, {"type": "null"}]});
    let ops = ["eq", "neq", "gt", "gte", "lt", "lte", "in", "not_in", "contains_any", "is_missing"];
    json!({
        "type": "object", "additionalProperties": false, "required": ["when", "then", "stop"],
        "properties": {
            "when": {"$ref": "#/$defs/cond"}, "stop": {"type": "boolean"},
            "then": {"type": "object", "additionalProperties": false, "required": ["decision", "reason", "freeze"],
                "properties": {"decision": {"enum": DECISIONS}, "reason": {"enum": REASONS}, "freeze": {"type": "boolean"}}}
        },
        "$defs": {"cond": {"anyOf": [
            {"type": "object", "additionalProperties": false, "required": ["all"],
                "properties": {"all": {"type": "array", "items": {"$ref": "#/$defs/cond"}}}},
            {"type": "object", "additionalProperties": false, "required": ["any"],
                "properties": {"any": {"type": "array", "items": {"$ref": "#/$defs/cond"}}}},
            {"type": "object", "additionalProperties": false, "required": ["not"],
                "properties": {"not": {"$ref": "#/$defs/cond"}}},
            {"type": "object", "additionalProperties": false, "required": ["fact", "op", "value"],
                "properties": {"fact": {"enum": all_facts()}, "op": {"enum": ops},
                    "value": {"anyOf": [scalar.clone(), {"type": "array", "items": scalar}]}}}
        ]}}
    })
}

fn client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(reqwest::Client::new)
}

/// Provider tokens used by this process: (input, cached input, output). For spend estimates.
static USAGE: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
pub fn usage() -> [u64; 3] { USAGE.each_ref().map(|u| u.load(Relaxed)) }

/// Per text, in parallel: a fast hedged call and a high-effort call, both fired at once. The high answer wins
/// if valid by the deadline, else the fast one. Answers aligned with `texts`, None = unresolved/invalid.
pub async fn openai(texts: &[&str], deadline: Instant) -> Vec<Option<Compiled>> {
    if std::env::var("OPENAI_API_KEY").is_err() { return vec![None; texts.len()]; }
    let hs: Vec<_> = texts.iter().map(|t| tokio::spawn(both(t.to_string(), deadline))).collect();
    let mut out = Vec::with_capacity(hs.len());
    for h in hs { out.push(h.await.ok().flatten()); }
    out
}

async fn both(text: String, deadline: Instant) -> Option<Compiled> {
    let high = tokio::spawn(high(text.clone())); // detached: keeps running past the deadline
    let fast = fast(text, deadline).await;
    match tokio::time::timeout_at(deadline.into(), high).await { Ok(Ok(Some(c))) => Some(c), _ => fast }
}

/// High-effort call (NW_OPENAI_MODEL_HIGH, NW_OPENAI_EFFORT_HIGH); a valid answer is cached whenever it lands.
pub async fn high(text: String) -> Option<Compiled> {
    let model = std::env::var("NW_OPENAI_MODEL_HIGH").unwrap_or_else(|_| "gpt-6-luna".into());
    let effort = std::env::var("NW_OPENAI_EFFORT_HIGH").unwrap_or_else(|_| "high".into());
    let c = ask(&text, &model, Some(&effort), Instant::now() + HIGH_TIMEOUT).await?;
    cache_put(&text, &c);
    Some(c)
}

/// First valid answer wins: a duplicate request goes out after HEDGE, or at once if the first fails early.
pub async fn fast(text: String, deadline: Instant) -> Option<Compiled> {
    let model = std::env::var("NW_OPENAI_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let effort = (std::env::var("NW_OPENAI_REASONING").as_deref() != Ok("omit")).then_some("none");
    let ask = |t| ask(t, &model, effort, deadline);
    let a = ask(&text);
    tokio::pin!(a);
    tokio::select! {
        r = &mut a => return match r { Some(c) => Some(c), None => ask(&text).await },
        _ = tokio::time::sleep(HEDGE) => {}
    }
    let b = ask(&text);
    tokio::pin!(b);
    tokio::select! {
        r = &mut a => match r { Some(c) => Some(c), None => b.await },
        r = &mut b => match r { Some(c) => Some(c), None => a.await },
    }
}

/// One request. Outcome words are parsed deterministically when possible and must agree with the model.
async fn ask(text: &str, model: &str, effort: Option<&str>, deadline: Instant) -> Option<Compiled> {
    let key = std::env::var("OPENAI_API_KEY").ok()?;
    // Static system prompt first so the provider's prompt cache covers it; only the rule text varies.
    let mut body = json!({
        "model": model, "store": false, "prompt_cache_key": "night-watch-compiler",
        "input": [{"role": "system", "content": format!("{PROMPT}{SPEC}")},
                  {"role": "user", "content": text}],
        "text": {"format": {"type": "json_schema", "name": "night_watch_compile", "strict": true, "schema": schema()}},
        "max_output_tokens": if effort.is_some_and(|e| e != "none") { 20000 } else { 1500 },
    });
    if let Some(e) = effort { body["reasoning"] = json!({"effort": e}); }
    let left = deadline.checked_duration_since(Instant::now())?;
    let resp = client().post("https://api.openai.com/v1/responses").bearer_auth(key).timeout(left).json(&body).send().await;
    let v: Value = match resp {
        Ok(r) => {
            let st = r.status();
            let v = r.json().await.unwrap_or(Value::Null);
            if !st.is_success() { eprintln!("compiler: openai HTTP {st}: {}", v["error"]["code"]); return None; }
            v
        }
        Err(e) => { eprintln!("compiler: openai error: {e}"); return None; }
    };
    let u = &v["usage"];
    for (i, n) in [&u["input_tokens"], &u["input_tokens_details"]["cached_tokens"], &u["output_tokens"]].iter().enumerate() {
        USAGE[i].fetch_add(n.as_u64().unwrap_or(0), Relaxed);
    }
    if v["status"] != "completed" { eprintln!("compiler: openai status {}", v["status"]); return None; }
    let txt = v["output"].as_array().into_iter().flatten().filter(|o| o["type"] == "message")
        .flat_map(|o| o["content"].as_array().cloned().unwrap_or_default())
        .find(|c| c["type"] == "output_text").and_then(|c| c["text"].as_str().map(String::from));
    let c = from_json(&serde_json::from_str::<Value>(&txt?).ok()?)?;
    let agree = outcome(text).map_or(true, |(t, s)| t == c.then && s == c.stop);
    (agree && grounded(&c.when, text)).then_some(c)
}

/// Every number/quoted string the model emits must appear in the source text (enum words excepted), so a
/// type-valid but invented value is rejected rather than silently compiled.
pub fn grounded(c: &Cond, text: &str) -> bool {
    fn val(v: &Value, t: &str) -> bool {
        match v {
            Value::Number(n) => t.contains(&n.to_string()),
            Value::String(s) => t.contains(&format!("\"{s}\""))
                || !s.is_empty() && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                || ["18-25", "26-35", "36-45", "46-59", "60+"].contains(&s.as_str()),
            Value::Array(a) => a.iter().all(|x| val(x, t)),
            _ => true,
        }
    }
    match c {
        Cond::All { all: v } | Cond::Any { any: v } => v.iter().all(|c| grounded(c, text)),
        Cond::Not { not } => grounded(not, text),
        Cond::Leaf { op: Op::IsMissing, .. } => true,
        Cond::Leaf { value, .. } => val(value, text),
    }
}
