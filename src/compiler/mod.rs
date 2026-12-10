//! OWNER: R4. CONTRACT: `compile` turns a ruleset JSON (Rule Language §1.1 "what you receive") into a Ruleset.
//! Err => caller answers 422 COMPILATION_FAILED. Must finish well inside the 8 s request budget.
//! Current body = fixture-only stub so R3a/R3b can test before R4 lands: env NW_FIXTURES = path to a JSON
//! object mapping rule text -> {"when":..,"then":..,"stop":..}. R4 keeps this lookup as a first-tier cache.
use crate::rules::{Rule, Ruleset};
use serde_json::Value;

pub async fn compile(rules_json: &Value) -> Result<Ruleset, ()> {
    let fixtures: Value = std::env::var("NW_FIXTURES").ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let mut rs = Ruleset::default_only(rules_json);
    for r in rules_json["rules"].as_array().ok_or(())? {
        let c = fixtures.get(r["text"].as_str().ok_or(())?).ok_or(())?;
        rs.rules.push(Rule {
            id: r["id"].as_str().ok_or(())?.into(),
            priority: r["priority"].as_i64().ok_or(())?,
            enabled: r["enabled"].as_bool().ok_or(())?,
            when: serde_json::from_value(c["when"].clone()).map_err(|_| ())?,
            then: serde_json::from_value(c["then"].clone()).map_err(|_| ())?,
            stop: c["stop"].as_bool().ok_or(())?,
        });
    }
    rs.sort();
    Ok(rs)
}
