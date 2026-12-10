//! OWNER: R3b. CONTRACT with http (R3a):
//! - http owns: JSON parsing, field validation (400s), session registry, seq ordering, duplicates/409s, gap timeout,
//!   per-session serialization, calling compiler::compile for SESSION_START / RULES_UPDATE, 422 handling.
//! - engine owns: everything that happens when a VALID, NEW event takes its turn in seq order:
//!   ledger, pipeline steps 1-7, holds/capacity, verdicts, freeze, history, features, facts, rule evaluation.
//! http calls, in seq order, under the session lock:
//!   Night::new(config) once on SESSION_START (then set_ruleset with compiled or Ruleset::default_only),
//!   night.set_ruleset(rs) on a successfully compiled RULES_UPDATE (failed => not called),
//!   night.process(&event) for EVERY event that takes its turn (incl. SESSION_START/RULES_UPDATE/SESSION_END,
//!   which get the plain ACK and still enter history), returning the HTTP-200 body.
//! night.has_account(id) lets http emit 400 UNKNOWN_ACCOUNT.
use crate::rules::{Default, Rule, Ruleset};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

mod eval;
mod facts;
#[cfg(test)]
mod tests;

/// Dhaka is a fixed UTC+06:00 (no DST), so clock hours/days are plain arithmetic on epoch seconds.
pub(crate) const OFF: i64 = 6 * 3600;

/// One processed event of the night (history is in seq order, so ts is non-decreasing).
pub(crate) struct Hist { pub seq: i64, pub ts: i64, pub ev: Value }

struct Hold { account: String, amount: i64, receiver: Option<String> }

pub struct Night {
    pub ruleset: Option<Ruleset>,
    balances: HashMap<String, i64>, // available balance
    frozen: HashSet<String>,
    holds: HashMap<i64, Hold>,      // open holds by seq (= stored decision HOLD, not yet resolved)
    fraud_payees: HashSet<Value>,
    hold_used: HashMap<i64, i64>,   // final HOLDs per Dhaka clock hour of the event ts
    capacity: i64,
    history: Vec<Hist>,
}

pub(crate) fn parse_ts(v: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|d| d.timestamp())
}

fn resp(decision: &str, reasons: Vec<String>, matched: Vec<String>, actions: Vec<Value>, bal: i64,
        facts: Option<Map<String, Value>>, explanation: String) -> Value {
    let mut r = json!({"decision": decision, "reason_codes": reasons, "matched_rules": matched,
                       "actions": actions, "balance_after": bal, "explanation": explanation});
    if let Some(f) = facts { r["facts"] = Value::Object(f); }
    r
}

impl Night {
    pub fn new(config: &Value) -> Night {
        // accept the config object or (defensively) the whole SESSION_START event
        let c = if config.get("config").is_some() { &config["config"] } else { config };
        let balances = c["accounts"].as_array().map(|a| a.iter()
            .filter_map(|x| Some((x["account_id"].as_str()?.to_string(), x["balance"].as_i64()?))).collect())
            .unwrap_or_default();
        Night { ruleset: None, balances, frozen: HashSet::new(), holds: HashMap::new(), fraud_payees: HashSet::new(),
                hold_used: HashMap::new(), capacity: c["hold_capacity_per_hour"].as_i64().unwrap_or(0), history: vec![] }
    }
    pub fn set_ruleset(&mut self, mut rs: Ruleset) { rs.sort(); self.ruleset = Some(rs); }
    pub fn has_account(&self, id: &str) -> bool { self.balances.contains_key(id) }
    pub fn balance(&self, id: &str) -> Option<i64> { self.balances.get(id).copied() }

    pub fn process(&mut self, ev: &Value) -> Value {
        let ts = parse_ts(&ev["ts"]).unwrap_or(0);
        let seq = ev["seq"].as_i64().unwrap_or(0);
        let r = match ev["type"].as_str().unwrap_or("") {
            "SALARY_CREDIT" | "REMITTANCE_IN" => {
                let acc = ev["account_id"].as_str().unwrap_or("");
                let bal = self.balances.entry(acc.to_string()).or_insert(0);
                *bal += ev["amount"].as_i64().unwrap_or(0);
                resp("APPROVE", vec!["NONE".into()], vec![], vec![], *bal, None,
                     "APPROVE: money coming in is always credited; no rules.".into())
            }
            "TRANSFER" | "MFS_CASHOUT" | "CARD_TXN" | "BILL_PAY" => self.money_out(ev, seq, ts),
            t => {
                if t == "ANALYST_VERDICT" { self.verdict(ev); }
                json!({"decision": "ACK", "reason_codes": ["NONE"], "matched_rules": [], "actions": []})
            }
        };
        self.history.push(Hist { seq, ts, ev: ev.clone() });
        r
    }

    fn verdict(&mut self, ev: &Value) {
        let (Some(rs), Some(v)) = (ev["ref_seq"].as_i64(), ev["verdict"].as_str()) else { return };
        if v != "FRAUD" && v != "LEGIT" { return; }
        if let Some(h) = self.holds.remove(&rs) {
            let target = if v == "FRAUD" { Some(h.account) } else { h.receiver }; // FRAUD releases, LEGIT captures
            if let Some(b) = target.and_then(|a| self.balances.get_mut(&a)) { *b += h.amount; }
        }
        if v == "FRAUD" {
            if let Ok(i) = self.history.binary_search_by_key(&rs, |h| h.seq) {
                let e = &self.history[i].ev;
                let payee = &e["counterparty"]["account_id"];
                if e["type"] == "TRANSFER" && !payee.is_null() { self.fraud_payees.insert(payee.clone()); }
            }
        }
    }

    fn money_out(&mut self, ev: &Value, seq: i64, ts: i64) -> Value {
        let acc = ev["account_id"].as_str().unwrap_or("").to_string();
        let amt = ev["amount"].as_i64().unwrap_or(0);
        let bal = self.balances.get(&acc).copied().unwrap_or(0);
        if self.frozen.contains(&acc) {
            return resp("DECLINE", vec!["ACCOUNT_FROZEN".into()], vec![], vec![], bal, None,
                        format!("DECLINE: account {acc} is frozen."));
        }
        if bal < amt {
            return resp("DECLINE", vec!["INSUFFICIENT_FUNDS".into()], vec![], vec![], bal, None,
                        format!("DECLINE: available balance {bal} is lower than amount {amt}."));
        }
        // step 4: rule engine
        let dflt = Default { decision: "APPROVE".into(), reason: "NONE".into() };
        let ctx = facts::Ctx { ev, ts, hist: &self.history, balance: bal, fraud: &self.fraud_payees };
        let mut memo: HashMap<String, Option<Value>> = HashMap::new();
        let mut get = |n: &str| memo.entry(n.to_string()).or_insert_with(|| facts::fact(&ctx, n)).clone();
        let mut matched: Vec<&Rule> = vec![];
        let mut names = vec![];
        if let Some(rs) = &self.ruleset {
            for r in rs.rules.iter().filter(|r| r.enabled) { eval::fact_names(&r.when, &mut names); }
            for r in rs.rules.iter().filter(|r| r.enabled) {
                if eval::cond(&r.when, &mut get) { matched.push(r); if r.stop { break; } }
            }
        }
        let facts: Map<String, Value> = names.iter().filter(|n| !n.starts_with("event."))
            .map(|n| (n.clone(), get(n).unwrap_or(Value::Null))).collect();
        let (mut decision, mut reasons) = eval::combine(&matched, self.ruleset.as_ref().map_or(&dflt, |r| &r.default));
        let ids: Vec<String> = matched.iter().map(|r| r.id.clone()).collect();
        let freeze = decision == "DECLINE" && matched.iter().any(|r| r.then.decision == "DECLINE" && r.then.freeze);
        let mut why = if ids.is_empty() { format!("{decision} by default ({})", reasons.join(", ")) }
                      else { format!("{decision} by {} ({})", ids.join(", "), reasons.join(", ")) };
        // step 5: hold capacity
        if decision == "HOLD" {
            let used = self.hold_used.entry((ts + OFF).div_euclid(3600)).or_insert(0);
            if *used >= self.capacity {
                decision = "APPROVE".into();
                reasons = vec!["HOLD_CAPACITY_EXCEEDED".into()];
                why += "; this hour's hold capacity is used up, so APPROVE";
            } else { *used += 1; }
        }
        // step 6: freeze
        let actions = if freeze {
            self.frozen.insert(acc.clone());
            why += "; account frozen";
            vec![json!({"type": "FREEZE", "account_id": acc})]
        } else { vec![] };
        // step 7: apply
        let receiver = (ev["type"] == "TRANSFER" && ev["rail"] == "INTERNAL")
            .then(|| ev["counterparty"]["account_id"].as_str().map(String::from)).flatten();
        match decision.as_str() {
            "APPROVE" => {
                *self.balances.entry(acc.clone()).or_insert(0) -= amt;
                if let Some(b) = receiver.and_then(|r| self.balances.get_mut(&r)) { *b += amt; }
            }
            "HOLD" => {
                *self.balances.entry(acc.clone()).or_insert(0) -= amt;
                self.holds.insert(seq, Hold { account: acc.clone(), amount: amt, receiver });
            }
            _ => {}
        }
        if !facts.is_empty() {
            why += "; facts: ";
            why += &facts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ");
        }
        let bal = self.balances.get(&acc).copied().unwrap_or(0);
        resp(&decision, reasons, ids, actions, bal, Some(facts), why + ".")
    }
}
