//! R4c: partial compile (planner-approved). Unresolved rules are dropped, never guessed; Err only when none compile.
#[allow(dead_code)]
#[path = "../src/rules.rs"]
mod rules;
#[allow(dead_code)]
#[path = "../src/compiler/mod.rs"]
mod compiler;
use serde_json::json;

const GOOD: &str = "If the amount is more than 100000 Taka, hold it for the analysts with no fraud reason and keep checking the rest.";
const JUNK: &str = "zqx flurb wibble the moon is cheese";

#[tokio::test]
async fn drops_only_unresolved_rules() {
    std::env::remove_var("OPENAI_API_KEY"); // offline: JUNK can only stay unresolved
    let r = |id: &str, t: &str| json!({"id": id, "priority": 10, "enabled": true, "text": t});
    let rs = compiler::compile(&json!({"rules": [r("R1", GOOD), r("R2", JUNK)]})).await.expect("partial compile");
    assert_eq!(rs.rules.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["R1"]);
    assert!(compiler::compile(&json!({"rules": [r("R2", JUNK)]})).await.is_err(), "nothing compiled => Err");
    assert!(compiler::compile(&json!({"rules": []})).await.is_ok(), "empty ruleset is fine");
    assert!(compiler::compile(&json!({"rules": [{"id": "R3", "text": JUNK}]})).await.is_err(), "malformed => Err");
}
