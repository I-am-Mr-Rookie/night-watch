//! CONTRACT (planner-owned). Shared types between compiler (R4), engine (R3b) and http (R3a).
//! Compiled-rule JSON is exactly Rule Language §1.1, so fixtures and model output deserialize directly.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Cond {
    All { all: Vec<Cond> },
    Any { any: Vec<Cond> },
    Not { not: Box<Cond> },
    Leaf { fact: String, op: Op, #[serde(default)] value: Value },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op { Eq, Neq, Gt, Gte, Lt, Lte, In, NotIn, ContainsAny, IsMissing }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Then {
    pub decision: String, // APPROVE | HOLD | DECLINE
    pub reason: String,   // fraud family or NONE
    #[serde(default)]
    pub freeze: bool,
}

/// One compiled rule: id/priority/enabled come from the ruleset JSON, when/then/stop from the English text.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Rule {
    pub id: String,
    pub priority: i64,
    pub enabled: bool,
    pub when: Cond,
    pub then: Then,
    pub stop: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Default { pub decision: String, pub reason: String }

/// A live ruleset. `rules` is sorted by (priority, id codepoint order); disabled rules are kept but skipped by the engine.
#[derive(Clone, Debug, PartialEq)]
pub struct Ruleset { pub version: String, pub default: Default, pub rules: Vec<Rule> }

impl Ruleset {
    /// After a failed SESSION_START compile (Rule Language §1.8): the night has the default but no rules.
    pub fn default_only(rules_json: &Value) -> Ruleset {
        let default = serde_json::from_value(rules_json["default"].clone())
            .unwrap_or(Default { decision: "APPROVE".into(), reason: "NONE".into() });
        Ruleset { version: rules_json["version"].as_str().unwrap_or("").into(), default, rules: vec![] }
    }
    pub fn sort(&mut self) { self.rules.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id))); }
}
