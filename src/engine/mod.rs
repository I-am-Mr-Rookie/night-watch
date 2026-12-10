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
use crate::rules::Ruleset;
use serde_json::{json, Value};

pub struct Night {
    pub ruleset: Option<Ruleset>,
}

impl Night {
    pub fn new(_config: &Value) -> Night { Night { ruleset: None } }
    pub fn set_ruleset(&mut self, rs: Ruleset) { self.ruleset = Some(rs); }
    pub fn has_account(&self, _id: &str) -> bool { true }
    pub fn process(&mut self, _event: &Value) -> Value {
        json!({"decision": "ACK", "reason_codes": ["NONE"], "matched_rules": [], "actions": []})
    }
}
