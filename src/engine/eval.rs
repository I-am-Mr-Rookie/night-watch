//! Condition evaluation (Rule Language §1.3-1.4) and combining matched rules.
use crate::rules::{Cond, Default, Op, Rule};
use serde_json::Value;
use std::cmp::Ordering;
use unicode_normalization::UnicodeNormalization;

pub fn cond(c: &Cond, get: &mut dyn FnMut(&str) -> Option<Value>) -> bool {
    match c {
        Cond::All { all } => all.iter().all(|c| cond(c, get)),
        Cond::Any { any } => any.iter().any(|c| cond(c, get)),
        Cond::Not { not } => !cond(not, get),
        Cond::Leaf { fact, op, value } => leaf(get(fact).as_ref(), *op, value),
    }
}

pub fn fact_names(c: &Cond, out: &mut Vec<String>) {
    match c {
        Cond::All { all: v } | Cond::Any { any: v } => v.iter().for_each(|c| fact_names(c, out)),
        Cond::Not { not } => fact_names(not, out),
        Cond::Leaf { fact, .. } => if !out.contains(fact) { out.push(fact.clone()) },
    }
}

fn num_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    let int = |v: &Value| v.as_i64().map(i128::from).or_else(|| v.as_u64().map(i128::from));
    match (int(a), int(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// None when the JSON types differ (never equal, and neq is false too).
fn same(a: &Value, b: &Value) -> Option<bool> {
    if std::mem::discriminant(a) != std::mem::discriminant(b) { return None; }
    Some(if a.is_number() { num_cmp(a, b) == Some(Ordering::Equal) } else { a == b })
}

fn norm(s: &str) -> String { s.nfc().collect::<String>().to_lowercase() }

pub fn leaf(f: Option<&Value>, op: Op, v: &Value) -> bool {
    let f = match f { Some(f) if !f.is_null() => f, _ => return op == Op::IsMissing };
    match op {
        Op::IsMissing => false,
        Op::Eq => same(f, v) == Some(true),
        Op::Neq => same(f, v) == Some(false),
        Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
            if !f.is_number() || !v.is_number() { return false; }
            num_cmp(f, v).is_some_and(|o| match op {
                Op::Gt => o.is_gt(), Op::Gte => o.is_ge(), Op::Lt => o.is_lt(), _ => o.is_le() })
        }
        Op::In => v.as_array().is_some_and(|a| a.iter().any(|e| same(f, e) == Some(true))),
        Op::NotIn => v.as_array().is_some_and(|a| a.iter().all(|e| same(f, e) != Some(true))),
        Op::ContainsAny => match (f.as_str(), v.as_array()) {
            (Some(s), Some(a)) => { let s = norm(s); a.iter().filter_map(Value::as_str).any(|e| s.contains(&norm(e))) }
            _ => false,
        },
    }
}

/// Organizer clarification (10 Dec): strictest matched decision wins (DECLINE > HOLD > APPROVE);
/// reasons = only rules whose decision is the winning one, in evaluation order, de-duplicated, NONE dropped unless alone.
pub fn combine(matched: &[&Rule], default: &Default) -> (String, Vec<String>) {
    if matched.is_empty() { return (default.decision.clone(), vec![default.reason.clone()]); }
    let sev = |d: &str| match d { "DECLINE" => 2, "HOLD" => 1, _ => 0 };
    let decision = matched.iter().map(|r| r.then.decision.clone()).max_by_key(|d| sev(d)).unwrap();
    let mut reasons: Vec<String> = vec![];
    for r in matched.iter().filter(|r| r.then.decision == decision) {
        if r.then.reason != "NONE" && !reasons.contains(&r.then.reason) { reasons.push(r.then.reason.clone()); }
    }
    if reasons.is_empty() { reasons.push("NONE".into()); }
    (decision, reasons)
}
