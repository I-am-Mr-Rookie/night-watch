use super::*;
use crate::rules::{Cond, Op, Then};

const NIGHT0: &str = include_str!("night0.json");

fn ts(hms: &str) -> String { format!("2026-12-10T{hms}+06:00") }
fn cust() -> Value { json!({"id": "C-1", "segment": "SALARIED", "age_band": "26-35", "account_age_days": 100,
    "last_active_days": 1, "avg_monthly_out": 30000, "home_geo": "Rajshahi"}) }
fn night(bal: i64, cap: i64) -> Night {
    Night::new(&json!({"hold_capacity_per_hour": cap, "accounts": [
        {"account_id": "A-1", "customer_id": "C-1", "balance": bal},
        {"account_id": "A-2", "customer_id": "C-2", "balance": 0}]}))
}
fn tr(seq: i64, t: &str, amt: i64, payee: &str) -> Value {
    json!({"seq": seq, "type": "TRANSFER", "ts": ts(t), "customer": cust(), "account_id": "A-1", "amount": amt,
           "rail": "NPSB", "device_id": "D-1", "geo": "Dhaka",
           "counterparty": {"account_id": payee, "bank": "B", "name": "N", "first_seen": null}})
}
fn ev(seq: i64, ty: &str, t: &str, extra: Value) -> Value {
    let mut e = json!({"seq": seq, "type": ty, "ts": ts(t), "customer": cust()});
    for (k, v) in extra.as_object().unwrap() { e[k] = v.clone(); }
    e
}
fn leaf(fact: &str, op: Op, value: Value) -> Cond { Cond::Leaf { fact: fact.into(), op, value } }
fn rule(id: &str, prio: i64, when: Cond, d: &str, reason: &str, freeze: bool, stop: bool) -> Rule {
    Rule { id: id.into(), priority: prio, enabled: true, when, then: Then { decision: d.into(), reason: reason.into(), freeze }, stop }
}
fn rs(rules: Vec<Rule>) -> Ruleset {
    Ruleset { version: "t".into(), default: Default { decision: "APPROVE".into(), reason: "NONE".into() }, rules }
}
/// Fact name for cur after processing past (balance fixed at 7).
fn fact_after(past: &[Value], cur: &Value, name: &str) -> Option<Value> {
    let mut n = night(1_000_000, 5);
    for e in past { n.process(e); }
    let ctx = facts::Ctx { ev: cur, ts: parse_ts(&cur["ts"]).unwrap(), hist: &n.history, balance: 7, fraud: &n.fraud_payees };
    facts::fact(&ctx, name)
}

#[test]
fn ops_strict_typing() {
    let t = json!(true);
    assert!(!eval::leaf(Some(&t), Op::Eq, &json!(1)));
    assert!(!eval::leaf(Some(&t), Op::Neq, &json!(1)));
    assert!(eval::leaf(Some(&t), Op::Eq, &json!(true)));
    assert!(!eval::leaf(None, Op::Neq, &json!(1)));
    assert!(!eval::leaf(None, Op::NotIn, &json!([])));
    assert!(eval::leaf(None, Op::IsMissing, &Value::Null));
    assert!(eval::leaf(Some(&Value::Null), Op::IsMissing, &Value::Null));
    assert!(!eval::leaf(Some(&json!("")), Op::IsMissing, &Value::Null));
    assert!(!eval::leaf(Some(&t), Op::Gt, &json!(0)));
    assert!(eval::leaf(Some(&json!(5_000_000_000i64)), Op::Gte, &json!(5_000_000_000i64)));
    assert!(!eval::leaf(Some(&json!(7000)), Op::Eq, &json!("7000")));
    assert!(eval::leaf(Some(&json!(7000)), Op::In, &json!(["7000", 7000])));
    assert!(!eval::leaf(Some(&json!(7000)), Op::In, &json!(["7000"])));
    assert!(eval::leaf(Some(&json!(7000)), Op::NotIn, &json!(["7000"])));
    assert!(!eval::leaf(Some(&json!("a")), Op::In, &json!([])));
    assert!(eval::leaf(Some(&json!("a")), Op::NotIn, &json!([])));
    assert!(eval::leaf(Some(&json!("Visit CAFE\u{0301} now")), Op::ContainsAny, &json!(["caf\u{e9}"])));
    assert!(eval::leaf(Some(&json!("x")), Op::ContainsAny, &json!([""])));
    assert!(!eval::leaf(Some(&json!("x")), Op::ContainsAny, &json!([])));
    assert!(!eval::leaf(Some(&json!(5)), Op::ContainsAny, &json!([""])));
    let mut get = |_: &str| None;
    assert!(eval::cond(&Cond::Not { not: Box::new(leaf("x", Op::Eq, json!(1))) }, &mut get));
    assert!(eval::cond(&Cond::All { all: vec![] }, &mut get));
    assert!(!eval::cond(&Cond::Any { any: vec![] }, &mut get));
}

#[test]
fn event_and_builtin_facts() {
    let mut cur = tr(9, "23:20:00", 15000, "X-1");
    cur["memo"] = json!("");
    assert_eq!(fact_after(&[], &cur, "event.memo"), Some(json!("")));
    assert_eq!(fact_after(&[], &cur, "event.customer.home_geo"), Some(json!("Rajshahi")));
    assert_eq!(fact_after(&[], &cur, "event.received_at"), None); // not a keyword
    assert_eq!(fact_after(&[], &cur, "event.counterparty.first_seen"), None); // null => missing
    assert_eq!(fact_after(&[], &cur, "account.balance"), Some(json!(7)));
    assert_eq!(fact_after(&[], &cur, "txn.hour"), Some(json!(23)));
    assert_eq!(fact_after(&[], &cur, "txn.geo_is_home"), Some(json!(false)));
    assert_eq!(fact_after(&[], &cur, "txn.amount_pct_of_monthly_avg"), Some(json!(50)));
    assert_eq!(fact_after(&[], &cur, "counterparty.is_new"), Some(json!(true)));
    assert_eq!(fact_after(&[], &cur, "counterparty.first_seen_days"), None);
    assert_eq!(fact_after(&[], &cur, "counterparty.confirmed_fraud"), Some(json!(false)));
    assert_eq!(fact_after(&[], &cur, "counterparty.mins_since_beneficiary_add"), None);
    cur["counterparty"]["first_seen"] = json!("2026-12-08");
    assert_eq!(fact_after(&[], &cur, "counterparty.first_seen_days"), Some(json!(2)));
    let ben = ev(1, "BENEFICIARY_ADD", "22:58:30", json!({"beneficiary": {"account_id": "X-1", "bank": "B", "name": "N"}}));
    assert_eq!(fact_after(&[ben], &cur, "counterparty.mins_since_beneficiary_add"), Some(json!(21)));
    let bill = ev(9, "BILL_PAY", "00:30:00", json!({"account_id": "A-1", "amount": 10, "biller_category": "GAS"}));
    assert_eq!(fact_after(&[], &bill, "txn.hour"), Some(json!(0)));
    assert_eq!(fact_after(&[], &bill, "txn.geo_is_home"), None);
    assert_eq!(fact_after(&[], &bill, "counterparty.is_new"), None);
}

#[test]
fn window_and_current_event_features() {
    let past = [tr(1, "23:00:00", 100, "X-1"), tr(2, "23:09:59", 200, "X-1"), tr(3, "23:10:00", 300, "X-2")];
    let cur = tr(4, "23:20:00", 400, "X-1");
    assert_eq!(fact_after(&past, &cur, "f.out_count_10m"), Some(json!(1))); // [t-10m, t] inclusive
    assert_eq!(fact_after(&past, &cur, "f.out_count_20m"), Some(json!(3)));
    assert_eq!(fact_after(&past, &cur, "f.out_sum_30m"), Some(json!(600)));
    assert_eq!(fact_after(&past, &cur, "f.out_sum_30m_inc"), Some(json!(1000)));
    assert_eq!(fact_after(&past, &cur, "f.tr_max_60m"), Some(json!(300)));
    assert_eq!(fact_after(&[], &cur, "f.tr_max_60m"), None);
    assert_eq!(fact_after(&past, &cur, "f.mins_since_out"), Some(json!(10)));
    assert_eq!(fact_after(&past, &cur, "f.senders_15m"), Some(json!(1)));
    assert_eq!(fact_after(&[], &cur, "f.senders_15m"), Some(json!(1))); // current counts
    assert_eq!(fact_after(&[], &cur, "f.payers_60m"), Some(json!(0)));
    assert_eq!(fact_after(&past, &cur, "f.out_new_sum_90m"), Some(json!(600)));
    assert_eq!(fact_after(&past, &cur, "f.out_count_11m"), None); // undefined window
    assert_eq!(fact_after(&past, &cur, "f.risk_score"), None);
    assert_eq!(fact_after(&past, &cur, "f.card_30m"), None); // transfer has no card_id key
    assert_eq!(fact_after(&past, &cur, "f.last_memo"), None); // latest has no memo
    let mut m = tr(5, "23:15:00", 1, "X-9"); m["memo"] = json!("gift");
    assert_eq!(fact_after(&[m], &cur, "f.last_memo"), Some(json!("gift")));
}

#[test]
fn login_card_mfs_features() {
    let login = |s, t: &str, ok: bool, dev: &str| ev(s, "LOGIN", t, json!({"device_id": dev, "geo": "Dhaka", "success": ok}));
    let past = [login(1, "22:30:00", false, "D-1"), login(2, "22:40:00", false, "D-2"), login(3, "22:50:30", true, "D-2"),
                ev(4, "SIM_SWAP", "23:05:00", json!({}))];
    let cur = tr(5, "23:20:00", 400, "X-1");
    assert_eq!(fact_after(&past, &cur, "f.failed_logins_45m"), Some(json!(1)));
    assert_eq!(fact_after(&past, &cur, "f.failed_logins_60m"), Some(json!(2)));
    assert_eq!(fact_after(&past, &cur, "f.mins_since_fail"), Some(json!(40)));
    assert_eq!(fact_after(&past, &cur, "f.mins_since_login"), Some(json!(29))); // 29.5 floors
    assert_eq!(fact_after(&past, &cur, "f.mins_since_sim_swap"), Some(json!(15)));
    assert_eq!(fact_after(&past, &cur, "f.devices_60m"), Some(json!(2)));
    assert_eq!(fact_after(&past, &cur, "f.dev_fail_30m"), Some(json!(0)));
    assert_eq!(fact_after(&past, &cur, "f.mins_since_reset"), None);
    let card = |s, t: &str, a: i64| ev(s, "CARD_TXN", t, json!({"account_id": "A-1", "amount": a, "card_id": "K-1",
        "merchant": {"id": "M", "category": "GROCERY", "country": "BD"}, "entry_mode": "ONLINE"}));
    let past = [card(1, "23:00:00", 50), card(2, "23:05:00", 500)];
    let cur = card(3, "23:10:00", 900);
    assert_eq!(fact_after(&past, &cur, "f.small_card_10m"), Some(json!(1)));
    assert_eq!(fact_after(&past, &cur, "f.card_max_30m"), Some(json!(500)));
    assert_eq!(fact_after(&past, &cur, "f.card_max_120m"), Some(json!(900)));
    assert_eq!(fact_after(&past, &cur, "f.card_cnt_5m"), Some(json!(1)));
    let mfs = |s, t: &str, ag: &str| ev(s, "MFS_CASHOUT", t, json!({"account_id": "A-1", "amount": 100, "agent_id": ag, "geo": "Dhaka"}));
    let past = [mfs(1, "21:39:59", "G-1"), mfs(2, "23:00:00", "G-2")]; // first is 90m+1s before: outside
    assert_eq!(fact_after(&past, &mfs(3, "23:10:00", "G-2"), "f.agents_90m"), Some(json!(1)));
    assert_eq!(fact_after(&past, &mfs(3, "23:10:00", "G-3"), "f.agents_90m"), Some(json!(2)));
    assert_eq!(fact_after(&past, &mfs(3, "23:10:00", "G-3"), "f.cash_count_60m"), Some(json!(1)));
}

#[test]
fn pipeline_steps() {
    let decl = rule("D", 1, leaf("event.amount", Op::Gte, json!(1000)), "DECLINE", "ACCOUNT_TAKEOVER", true, true);
    let hold = rule("H", 2, leaf("event.amount", Op::Gte, json!(100)), "HOLD", "MULE_ACTIVITY", false, false);
    let mut n = night(5000, 1);
    n.set_ruleset(rs(vec![hold, decl]));
    let r = n.process(&tr(1, "23:00:00", 50, "X-1"));
    assert_eq!((r["decision"].clone(), r["reason_codes"].clone(), r["balance_after"].clone()), (json!("APPROVE"), json!(["NONE"]), json!(4950)));
    assert_eq!(r["facts"], json!({}));
    let r = n.process(&tr(2, "23:01:00", 100, "X-1"));
    assert_eq!((r["decision"].clone(), r["balance_after"].clone()), (json!("HOLD"), json!(4850)));
    let r = n.process(&tr(3, "23:59:59", 100, "X-1")); // same hour, capacity 1 used
    assert_eq!((r["decision"].clone(), r["reason_codes"].clone(), r["matched_rules"].clone()),
               (json!("APPROVE"), json!(["HOLD_CAPACITY_EXCEEDED"]), json!(["H"])));
    assert_eq!(r["balance_after"], json!(4750));
    let r = n.process(&tr(4, "00:00:00", 100, "X-1")); // new Dhaka hour
    assert_eq!(r["decision"], json!("HOLD"));
    let r = n.process(&tr(5, "00:01:00", 99999, "X-1"));
    assert_eq!((r["decision"].clone(), r["reason_codes"].clone(), r["matched_rules"].clone()), (json!("DECLINE"), json!(["INSUFFICIENT_FUNDS"]), json!([])));
    assert!(r.get("facts").is_none());
    let r = n.process(&tr(6, "00:02:00", 1000, "X-1"));
    assert_eq!((r["decision"].clone(), r["matched_rules"].clone()), (json!("DECLINE"), json!(["D"])));
    assert_eq!(r["actions"], json!([{"type": "FREEZE", "account_id": "A-1"}]));
    assert_eq!(r["balance_after"], json!(4650));
    let r = n.process(&tr(7, "00:03:00", 1, "X-1"));
    assert_eq!((r["reason_codes"].clone(), r["balance_after"].clone()), (json!(["ACCOUNT_FROZEN"]), json!(4650)));
    let r = n.process(&ev(8, "SALARY_CREDIT", "00:04:00", json!({"account_id": "A-1", "amount": 10, "source": "X"})));
    assert_eq!((r["decision"].clone(), r["balance_after"].clone()), (json!("APPROVE"), json!(4660)));
    let r = n.process(&ev(9, "LOGIN", "00:05:00", json!({"device_id": "D", "geo": "G", "success": true})));
    assert_eq!(r, json!({"decision":"ACK","reason_codes":["NONE"],"matched_rules":[],"actions":[]}));
}

#[test]
fn combine_most_severe_and_disabled() {
    let a = rule("A", 1, Cond::All { all: vec![] }, "HOLD", "MULE_ACTIVITY", false, false);
    let b = rule("B", 2, Cond::All { all: vec![] }, "DECLINE", "CARD_TESTING", false, false);
    let mut c = rule("C", 0, leaf("account.balance", Op::Gte, json!(0)), "DECLINE", "NONE", true, true);
    c.enabled = false;
    let mut n = night(5000, 5);
    n.set_ruleset(rs(vec![b, a, c]));
    let r = n.process(&tr(1, "23:00:00", 10, "X-1"));
    assert_eq!((r["decision"].clone(), r["reason_codes"].clone(), r["matched_rules"].clone(), r["actions"].clone()),
               (json!("DECLINE"), json!(["MULE_ACTIVITY", "CARD_TESTING"]), json!(["A", "B"]), json!([])));
    assert!(r["facts"].get("account.balance").is_none()); // disabled rule's fact not echoed
}

#[test]
fn verdicts_and_internal() {
    let hold = rule("H", 1, leaf("event.amount", Op::Gte, json!(100)), "HOLD", "MULE_ACTIVITY", false, false);
    let cf = rule("F", 0, leaf("counterparty.confirmed_fraud", Op::Eq, json!(true)), "DECLINE", "MULE_ACTIVITY", false, true);
    let mut n = night(5000, 9);
    n.set_ruleset(rs(vec![hold, cf]));
    let mut it = tr(1, "23:00:00", 1000, "A-2"); it["rail"] = json!("INTERNAL");
    assert_eq!(n.process(&it)["decision"], json!("HOLD"));
    assert_eq!((n.balance("A-1"), n.balance("A-2")), (Some(4000), Some(0)));
    let v = |s, r, v: &str| ev(s, "ANALYST_VERDICT", "23:05:00", json!({"ref_seq": r, "verdict": v}));
    n.process(&v(2, 1, "LEGIT"));
    assert_eq!((n.balance("A-1"), n.balance("A-2")), (Some(4000), Some(1000)));
    n.process(&v(3, 1, "FRAUD")); // already resolved: no money effect, payee still confirmed
    assert_eq!((n.balance("A-1"), n.balance("A-2")), (Some(4000), Some(1000)));
    let r = n.process(&tr(4, "23:10:00", 10, "A-2"));
    assert_eq!((r["decision"].clone(), r["facts"]["counterparty.confirmed_fraud"].clone()), (json!("DECLINE"), json!(true)));
    assert_eq!(n.process(&tr(5, "23:11:00", 500, "X-5"))["decision"], json!("HOLD"));
    n.process(&v(6, 5, "FRAUD"));
    assert_eq!(n.balance("A-1"), Some(4000)); // released
    let mut it = tr(7, "23:12:00", 50, "X-7"); it["rail"] = json!("INTERNAL");
    it["counterparty"]["account_id"] = json!("A-2");
    let mut n2 = night(5000, 9);
    n2.process(&it); // no ruleset => default APPROVE, internal credit immediate
    assert_eq!((n2.balance("A-1"), n2.balance("A-2")), (Some(4950), Some(50)));
}

#[test]
fn night0_all_bodies() {
    let n0: Value = serde_json::from_str(NIGHT0).unwrap();
    let compiled: Vec<Rule> = serde_json::from_value(json!([
        { "id": "R-ATO-02", "priority": 10, "enabled": true, "when": { "all": [
            { "fact": "f.mins_since_sim_swap", "op": "lte", "value": 60 },
            { "fact": "counterparty.is_new", "op": "eq", "value": true },
            { "any": [ { "fact": "event.amount", "op": "gte", "value": 50000 },
                       { "fact": "f.out_count_10m", "op": "gte", "value": 1 } ] } ] },
          "then": { "decision": "DECLINE", "reason": "ACCOUNT_TAKEOVER", "freeze": true }, "stop": true },
        { "id": "R-ATO-03", "priority": 20, "enabled": true, "when": { "all": [
            { "fact": "f.failed_logins_45m", "op": "gte", "value": 2 },
            { "fact": "f.mins_since_sim_swap", "op": "lte", "value": 60 } ] },
          "then": { "decision": "HOLD", "reason": "ACCOUNT_TAKEOVER" }, "stop": false } ])).unwrap();
    let mut dels: Vec<&Value> = n0["deliveries"].as_array().unwrap().iter().collect();
    dels.sort_by_key(|d| d["event"]["seq"].as_i64());
    let mut n = Night::new(&dels[0]["event"]["config"]);
    n.set_ruleset(rs(vec![compiled[0].clone()]));
    for d in &dels {
        let e = &d["event"];
        if e["type"] == "RULES_UPDATE" { n.set_ruleset(rs(compiled.clone())); }
        let mut got = n.process(e);
        let want = &d["body"];
        assert!(got.get("explanation").map_or(true, Value::is_string));
        if want.get("explanation").is_some() { got["explanation"] = want["explanation"].clone(); }
        assert_eq!(&got, want, "seq {}", e["seq"]);
    }
}

