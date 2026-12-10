//! Request validation (PS §7, §8.4). Precedence, first failure wins (each grader event has exactly one problem):
//! envelope session_id, seq, type (UNKNOWN_TYPE for an unlisted string), ts, received_at; then the type's fields in
//! spec order, nested blocks field by field. MISSING_FIELD = absent or null; INVALID_FIELD = wrong JSON type or
//! impossible value. UNKNOWN_SESSION / UNKNOWN_ACCOUNT need session state and are checked later in http::mod.
use serde_json::{Map, Value};

type Obj = Map<String, Value>;
type R<T = ()> = Result<T, &'static str>;
const MISSING: &str = "MISSING_FIELD";
const INVALID: &str = "INVALID_FIELD";

const TYPES: &[&str] = &[
    "ANALYST_VERDICT", "BENEFICIARY_ADD", "BILL_PAY", "CARD_TXN", "DEVICE_CHANGE", "LOGIN", "MFS_CASHOUT",
    "PASSWORD_RESET", "REMITTANCE_IN", "RULES_UPDATE", "SALARY_CREDIT", "SESSION_END", "SESSION_START", "SIM_SWAP",
    "TRANSFER",
];
pub const MONEY: &[&str] = &["BILL_PAY", "CARD_TXN", "MFS_CASHOUT", "REMITTANCE_IN", "SALARY_CREDIT", "TRANSFER"];
const DECISIONS: &[&str] = &["APPROVE", "HOLD", "DECLINE"];
const REASONS: &[&str] = &[
    "ACCOUNT_TAKEOVER", "MULE_ACTIVITY", "SOCIAL_ENGINEERING_SCAM", "CARD_TESTING", "DORMANT_REACTIVATION", "NONE",
];

fn get<'a>(o: &'a Obj, k: &str) -> R<&'a Value> {
    match o.get(k) { None | Some(Value::Null) => Err(MISSING), Some(v) => Ok(v) }
}
fn obj<'a>(o: &'a Obj, k: &str) -> R<&'a Obj> { get(o, k)?.as_object().ok_or(INVALID) }
fn string<'a>(o: &'a Obj, k: &str) -> R<&'a str> { get(o, k)?.as_str().ok_or(INVALID) }
fn strs(o: &Obj, ks: &[&str]) -> R { ks.iter().try_for_each(|k| string(o, k).map(drop)) }
fn int(o: &Obj, k: &str, min: i64) -> R {
    // as_i64 is None for floats (1.5, 1.0) and out-of-range numbers: both are INVALID
    match get(o, k)?.as_i64() { Some(v) if v >= min => Ok(()), _ => Err(INVALID) }
}
fn boolean(o: &Obj, k: &str) -> R { get(o, k)?.as_bool().map(drop).ok_or(INVALID) }
fn one_of(o: &Obj, k: &str, allowed: &[&str]) -> R {
    if allowed.contains(&string(o, k)?) { Ok(()) } else { Err(INVALID) }
}
fn ts(o: &Obj, k: &str) -> R { if is_ts(string(o, k)?) { Ok(()) } else { Err(INVALID) } }
fn memo(o: &Obj) -> R {
    match o.get("memo") { None | Some(Value::Null | Value::String(_)) => Ok(()), _ => Err(INVALID) }
}

fn layout(s: &str, seps: &[(usize, u8)]) -> bool {
    s.bytes().enumerate().all(|(i, b)| match seps.iter().find(|(j, _)| *j == i) {
        Some((_, sep)) => b == *sep,
        None => b.is_ascii_digit(),
    })
}
/// Exactly YYYY-MM-DDTHH:MM:SS+06:00 and a real calendar date-time (no leap second).
pub fn is_ts(s: &str) -> bool {
    s.len() == 25 && s.ends_with("+06:00")
        && layout(&s[..19], &[(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')])
        && &s[17..19] < "60"
        && chrono::NaiveDateTime::parse_from_str(&s[..19], "%Y-%m-%dT%H:%M:%S").is_ok()
}
fn is_date(s: &str) -> bool {
    s.len() == 10 && layout(s, &[(4, b'-'), (7, b'-')]) && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

fn customer(o: &Obj) -> R {
    let c = obj(o, "customer")?;
    string(c, "id")?;
    one_of(c, "segment", &["STUDENT", "SALARIED", "BUSINESS", "ELDERLY", "EXPAT_FAMILY", "GENERAL"])?;
    one_of(c, "age_band", &["18-25", "26-35", "36-45", "46-59", "60+"])?;
    int(c, "account_age_days", 0)?;
    int(c, "last_active_days", 0)?;
    int(c, "avg_monthly_out", 0)?;
    string(c, "home_geo").map(drop)
}
fn money(o: &Obj) -> R { customer(o)?; string(o, "account_id")?; int(o, "amount", 1) }

fn ruleset(r: &Obj) -> R {
    string(r, "version")?;
    let d = obj(r, "default")?;
    one_of(d, "decision", DECISIONS)?;
    one_of(d, "reason", REASONS)?;
    for rule in get(r, "rules")?.as_array().ok_or(INVALID)? {
        let rule = rule.as_object().ok_or(INVALID)?;
        string(rule, "id")?;
        int(rule, "priority", i64::MIN)?;
        boolean(rule, "enabled")?;
        string(rule, "text")?;
    }
    Ok(())
}
fn config(o: &Obj) -> R {
    let c = obj(o, "config")?;
    ts(c, "night_start")?;
    ts(c, "night_end")?;
    int(c, "hold_capacity_per_hour", 0)?;
    int(c, "gap_timeout_ms", 0)?;
    for a in get(c, "accounts")?.as_array().ok_or(INVALID)? {
        let a = a.as_object().ok_or(INVALID)?;
        strs(a, &["account_id", "customer_id"])?;
        int(a, "balance", 0)?;
    }
    ruleset(obj(c, "rules")?)
}

/// Validates one /decide body (already known to be a JSON object).
pub fn event(o: &Obj) -> R {
    string(o, "session_id")?;
    int(o, "seq", 1)?;
    let t = string(o, "type")?;
    if !TYPES.contains(&t) { return Err("UNKNOWN_TYPE"); }
    ts(o, "ts")?;
    ts(o, "received_at")?;
    match t {
        "ANALYST_VERDICT" => { int(o, "ref_seq", 1)?; one_of(o, "verdict", &["FRAUD", "LEGIT"]) }
        "BENEFICIARY_ADD" => { customer(o)?; strs(obj(o, "beneficiary")?, &["account_id", "bank", "name"]) }
        "BILL_PAY" => { money(o)?; strs(o, &["biller_category"]) }
        "CARD_TXN" => {
            money(o)?;
            string(o, "card_id")?;
            strs(obj(o, "merchant")?, &["id", "category", "country"])?;
            one_of(o, "entry_mode", &["ONLINE", "POS"])
        }
        "DEVICE_CHANGE" => { customer(o)?; strs(o, &["old_device_id", "new_device_id"]) }
        "LOGIN" => { customer(o)?; strs(o, &["device_id", "geo"])?; boolean(o, "success") }
        "MFS_CASHOUT" => { money(o)?; strs(o, &["agent_id", "geo"])?; memo(o) }
        "PASSWORD_RESET" => { customer(o)?; strs(o, &["device_id", "method"]) }
        "REMITTANCE_IN" => { money(o)?; strs(o, &["source_country"]) }
        "RULES_UPDATE" => ruleset(obj(o, "rules")?),
        "SALARY_CREDIT" => { money(o)?; strs(o, &["source"]) }
        "SESSION_START" => config(o),
        "SIM_SWAP" => customer(o),
        "TRANSFER" => {
            money(o)?;
            one_of(o, "rail", &["NPSB", "BEFTN", "RTGS", "INTERNAL"])?;
            strs(o, &["device_id", "geo"])?;
            let c = obj(o, "counterparty")?;
            strs(c, &["account_id", "bank", "name"])?;
            match c.get("first_seen") {
                None => return Err(MISSING), // key required, null allowed
                Some(Value::Null) => {}
                Some(Value::String(d)) if is_date(d) => {}
                Some(_) => return Err(INVALID),
            }
            memo(o)
        }
        _ => Ok(()), // SESSION_END: envelope only
    }
}

fn keep_fields(v: &mut Value, keys: &[&str]) {
    if let Some(o) = v.as_object_mut() { o.retain(|k, _| keys.contains(&k.as_str())); }
}

/// PS §7.2: ignore extensions before evaluating the event or comparing duplicate payloads.
pub fn strip_extensions(o: &mut Obj) {
    let t = o["type"].as_str().unwrap();
    let common: &[&str] = if MONEY.contains(&t) { &["customer", "account_id", "amount"] } else { &[] };
    let fields: &[&str] = match t {
        "ANALYST_VERDICT" => &["ref_seq", "verdict"],
        "BENEFICIARY_ADD" => &["customer", "beneficiary"],
        "BILL_PAY" => &["biller_category"],
        "CARD_TXN" => &["card_id", "merchant", "entry_mode"],
        "DEVICE_CHANGE" => &["customer", "old_device_id", "new_device_id"],
        "LOGIN" => &["customer", "device_id", "geo", "success"],
        "MFS_CASHOUT" => &["agent_id", "geo", "memo"],
        "PASSWORD_RESET" => &["customer", "device_id", "method"],
        "REMITTANCE_IN" => &["source_country"],
        "RULES_UPDATE" => &["rules"],
        "SALARY_CREDIT" => &["source"],
        "SESSION_START" => &["config"],
        "SIM_SWAP" => &["customer"],
        "TRANSFER" => &["rail", "device_id", "geo", "counterparty", "memo"],
        _ => &[], // SESSION_END
    };
    o.retain(|k, _| {
        let k = k.as_str();
        ["session_id", "seq", "type", "ts", "received_at"].contains(&k) || common.contains(&k) || fields.contains(&k)
    });
    for (field, keys) in [
        ("customer", &["id", "segment", "age_band", "account_age_days", "last_active_days", "avg_monthly_out", "home_geo"][..]),
        ("beneficiary", &["account_id", "bank", "name"][..]),
        ("counterparty", &["account_id", "bank", "name", "first_seen"][..]),
        ("merchant", &["id", "category", "country"][..]),
    ] {
        if let Some(v) = o.get_mut(field) { keep_fields(v, keys); }
    }
    let ruleset = if let Some(c) = o.get_mut("config") {
        keep_fields(c, &["night_start", "night_end", "hold_capacity_per_hour", "gap_timeout_ms", "accounts", "rules"]);
        for a in c["accounts"].as_array_mut().unwrap() { keep_fields(a, &["account_id", "customer_id", "balance"]); }
        Some(&mut c["rules"])
    } else { o.get_mut("rules") };
    if let Some(r) = ruleset {
        keep_fields(r, &["version", "default", "rules"]);
        keep_fields(&mut r["default"], &["decision", "reason"]);
        for rule in r["rules"].as_array_mut().unwrap() { keep_fields(rule, &["id", "priority", "enabled", "text"]); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps() {
        assert!(is_ts("2026-12-10T23:20:00+06:00"));
        assert!(is_ts("2024-02-29T00:00:59+06:00"));
        for bad in ["2026-02-30T23:20:00+06:00", "2026-12-10T24:00:00+06:00", "2026-12-10T23:20:60+06:00",
            "2026-12-10 23:20:00+06:00", "2026-12-10T23:20:00Z", "2026-12-10T23:20:00+00:00", "2026-12-10T23:20+06:00",
            "+026-12-10T23:20:00+06:00", "2026-1-10T23:20:00+06:00"] {
            assert!(!is_ts(bad), "{bad}");
        }
        assert!(is_date("2026-01-31") && !is_date("2026-02-31") && !is_date("2026-1-31"));
    }
}
