//! R1b corpus self-check: every expected rule deserializes into the planner's `src/rules.rs` types,
//! the typed variant matches the JSON shape (untagged enum guard), and values obey Rule Language §1.2-§1.4.
#[allow(dead_code)]
#[path = "../src/rules.rs"]
mod rules;
use rules::{Cond, Op, Then};
use serde_json::Value;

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

fn known(f: &str) -> bool {
    f == "x.undefined" || BUILTIN.contains(&f)
        || f.strip_prefix("event.").is_some_and(|p| EVENT.contains(&p))
        || f.strip_prefix("f.").is_some_and(|p| FEAT.contains(&p))
}
fn int(v: &Value) -> bool { v.is_i64() || v.is_u64() }

/// Walks JSON and typed tree together; returns group depth (a bare leaf is 0).
fn check(id: &str, j: &Value, c: &Cond, facts: &mut Vec<String>) -> usize {
    let o = j.as_object().unwrap_or_else(|| panic!("{id}: condition not an object"));
    match c {
        Cond::All { all } | Cond::Any { any: all } => {
            let k = if matches!(c, Cond::All { .. }) { "all" } else { "any" };
            assert_eq!(o.len(), 1, "{id}: extra keys beside {k}");
            let a = o[k].as_array().unwrap();
            1 + a.iter().zip(all).map(|(j, c)| check(id, j, c, facts)).max().unwrap_or(0)
        }
        Cond::Not { not } => { assert_eq!(o.len(), 1, "{id}: extra keys beside not"); 1 + check(id, &o["not"], not, facts) }
        Cond::Leaf { fact, op, value } => {
            assert!(o.keys().all(|k| ["fact", "op", "value"].contains(&k.as_str())), "{id}: leaf keys");
            assert!(known(fact), "{id}: unknown fact {fact}");
            facts.push(fact.clone());
            let ok = match op {
                Op::Gt | Op::Gte | Op::Lt | Op::Lte => int(value),
                Op::In | Op::NotIn => value.is_array(),
                Op::ContainsAny => value.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                Op::IsMissing => true,
                Op::Eq | Op::Neq => !value.is_array() && !value.is_object() && !value.is_f64(),
            };
            assert!(ok, "{id}: bad value {value} for {op:?}");
            0
        }
    }
}

#[test]
fn corpus_shape() {
    let corpus: Vec<Value> = serde_json::from_str(include_str!("compiler_corpus.json")).expect("corpus JSON");
    assert!(corpus.len() >= 60);
    let (mut ids, mut texts, mut facts, mut ops) = (vec![], vec![], vec![], std::collections::HashSet::new());
    for case in &corpus {
        let id = case["id"].as_str().expect("id");
        ids.push(id); texts.push(case["text"].as_str().expect("text"));
        let e = &case["expected"];
        assert_eq!(e.as_object().unwrap().len(), 3, "{id}: expected has exactly when/then/stop");
        let when: Cond = serde_json::from_value(e["when"].clone()).unwrap_or_else(|x| panic!("{id}: when: {x}"));
        let then: Then = serde_json::from_value(e["then"].clone()).unwrap_or_else(|x| panic!("{id}: then: {x}"));
        assert!(e["stop"].is_boolean(), "{id}: stop");
        assert!(check(id, &e["when"], &when, &mut facts) <= 5, "{id}: nesting > 5");
        fn ops_of(c: &Cond, s: &mut std::collections::HashSet<String>) { match c {
            Cond::All { all: v } | Cond::Any { any: v } => v.iter().for_each(|c| ops_of(c, s)),
            Cond::Not { not } => ops_of(not, s), Cond::Leaf { op, .. } => { s.insert(format!("{op:?}")); } } }
        ops_of(&when, &mut ops);
        assert!(["APPROVE", "HOLD", "DECLINE"].contains(&then.decision.as_str()), "{id}: decision");
        assert!(["ACCOUNT_TAKEOVER", "MULE_ACTIVITY", "SOCIAL_ENGINEERING_SCAM", "CARD_TESTING", "DORMANT_REACTIVATION",
            "NONE"].contains(&then.reason.as_str()), "{id}: reason");
        assert!(!then.freeze || then.decision == "DECLINE", "{id}: freeze only on DECLINE");
    }
    let n = ids.len();
    ids.sort(); ids.dedup(); texts.sort(); texts.dedup();
    assert_eq!((ids.len(), texts.len()), (n, n), "ids and texts unique");
    assert_eq!(ops.len(), 10, "every operator covered: {ops:?}");
    for f in BUILTIN.iter().map(|s| s.to_string()).chain(FEAT.iter().map(|s| format!("f.{s}"))) {
        assert!(facts.contains(&f), "feature/built-in not covered: {f}");
    }
}

