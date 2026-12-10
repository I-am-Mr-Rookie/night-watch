//! Facts (Rule Language §1.5) and features (§1.6 + keyword table §2). None = missing.
use super::{Hist, OFF};
use serde_json::{json, Value};
use std::collections::HashSet;

pub struct Ctx<'a> { pub ev: &'a Value, pub ts: i64, pub hist: &'a [Hist], pub balance: i64, pub fraud: &'a HashSet<Value> }

/// event.* keywords of the table; anything else counts as missing.
const EVENT_FIELDS: &[&str] = &["type", "amount", "account_id", "customer.id", "customer.segment", "customer.age_band",
    "customer.account_age_days", "customer.last_active_days", "customer.avg_monthly_out", "customer.home_geo", "geo",
    "device_id", "rail", "memo", "counterparty.account_id", "counterparty.bank", "counterparty.name",
    "counterparty.first_seen", "agent_id", "card_id", "merchant.id", "merchant.category", "merchant.country",
    "entry_mode", "biller_category", "source", "source_country", "success", "old_device_id", "new_device_id", "method",
    "beneficiary.account_id", "beneficiary.bank", "beneficiary.name", "ref_seq", "verdict"];

/// Dotted path; absent, null or through a non-object => None.
pub fn path<'a>(v: &'a Value, p: &str) -> Option<&'a Value> {
    p.split('.').try_fold(v, |v, k| v.as_object()?.get(k)).filter(|v| !v.is_null())
}

pub fn fact(c: &Ctx, name: &str) -> Option<Value> {
    if let Some(p) = name.strip_prefix("event.") {
        return if EVENT_FIELDS.contains(&p) { path(c.ev, p).cloned() } else { None };
    }
    if let Some(f) = name.strip_prefix("f.") { return feature(c, f); }
    let ty = c.ev["type"].as_str().unwrap_or("");
    let out = OUT.contains(&ty);
    let tr = ty == "TRANSFER";
    let cp = &c.ev["counterparty"];
    match name {
        "account.balance" if out => Some(json!(c.balance)),
        "txn.hour" if out => Some(json!((c.ts + OFF).div_euclid(3600).rem_euclid(24))),
        "txn.geo_is_home" if out => { let g = path(c.ev, "geo")?; Some(json!(Some(g) == path(c.ev, "customer.home_geo"))) }
        "txn.amount_pct_of_monthly_avg" if out => {
            let a = c.ev["amount"].as_i64()? as i128;
            let m = c.ev["customer"]["avg_monthly_out"].as_i64()?.max(1) as i128;
            Some(json!((a * 100).div_euclid(m) as i64))
        }
        "counterparty.is_new" if tr && cp.is_object() => Some(json!(cp["first_seen"].is_null())),
        "counterparty.first_seen_days" if tr => {
            let d = chrono::NaiveDate::parse_from_str(cp["first_seen"].as_str()?, "%Y-%m-%d").ok()?;
            let epoch = chrono::NaiveDate::from_ymd_opt(1970, 1, 1)?;
            Some(json!((c.ts + OFF).div_euclid(86400) - (d - epoch).num_days()))
        }
        "counterparty.confirmed_fraud" if tr => Some(json!(c.fraud.contains(path(cp, "account_id")?))),
        "counterparty.mins_since_beneficiary_add" if tr => {
            let (p, cust) = (path(cp, "account_id")?, path(c.ev, "customer.id")?);
            c.hist.iter().rev().find(|h| h.ev["type"] == "BENEFICIARY_ADD" && path(&h.ev, "customer.id") == Some(cust)
                && path(&h.ev, "beneficiary.account_id") == Some(p)).map(|h| json!((c.ts - h.ts).div_euclid(60)))
        }
        _ => None,
    }
}

const OUT: &[&str] = &["TRANSFER", "MFS_CASHOUT", "CARD_TXN", "BILL_PAY"];
const TR: &[&str] = &["TRANSFER"];
const MFS: &[&str] = &["MFS_CASHOUT"];
const CARD: &[&str] = &["CARD_TXN"];
const LOGIN: &[&str] = &["LOGIN"];
const RESET: &[&str] = &["PASSWORD_RESET"];
const DEVCH: &[&str] = &["DEVICE_CHANGE"];
const ACC: &str = "account_id";
const CUST: &str = "customer.id";
const CARDK: &str = "card_id";
const DEV: &str = "device_id";
const PAYEE: &str = "counterparty.account_id";

enum Agg { Count, Distinct(&'static str), Sum, Max, Last(&'static str), Since }

fn any(_: &Value) -> bool { true }
fn fail(e: &Value) -> bool { e["success"] == false }
fn ok(e: &Value) -> bool { e["success"] == true }
fn big(e: &Value) -> bool { e["amount"].as_i64().is_some_and(|a| a >= 10000) }
fn small(e: &Value) -> bool { e["amount"].as_i64().is_some_and(|a| a <= 100) }
fn new_payee(e: &Value) -> bool { e["counterparty"]["first_seen"].is_null() }

/// (event types, key, window minutes (None = whole night), current event counts, filter, aggregation)
type Spec = (&'static [&'static str], &'static str, Option<i64>, bool, fn(&Value) -> bool, Agg);

fn spec(name: &str) -> Option<Spec> {
    use Agg::*;
    let n = |w: i64| Some(w);
    Some(match name {
        "agents_90m" => (MFS, ACC, n(90), true, any, Distinct("agent_id")),
        "bills_20m" => (&["BILL_PAY"], ACC, n(20), false, any, Count),
        "card_30m" => (CARD, CARDK, n(30), false, any, Count),
        "card_cnt_5m" => (CARD, CARDK, n(5), false, any, Count),
        "card_count_10m" => (CARD, CARDK, n(10), false, any, Count),
        "card_max_120m" => (CARD, CARDK, n(120), true, any, Max),
        "card_max_30m" => (CARD, CARDK, n(30), false, any, Max),
        "card_txn_15m" => (CARD, CARDK, n(15), false, any, Count),
        "cash_count_60m" => (MFS, CUST, n(60), false, any, Count),
        "cash_max_45m" => (MFS, ACC, n(45), false, any, Max),
        "cashouts_10m" => (MFS, ACC, n(10), false, any, Count),
        "cp_senders_30m" => (TR, PAYEE, n(30), true, any, Distinct("account_id")),
        "cust_amt_60m" => (&["TRANSFER", "LOGIN"], CUST, n(60), false, any, Sum),
        "dev_big_60m" => (&["TRANSFER", "MFS_CASHOUT"], DEV, n(60), false, big, Count),
        "dev_fail_30m" => (LOGIN, DEV, n(30), false, fail, Count),
        "dev_people_60m" => (&["LOGIN", "TRANSFER"], DEV, n(60), false, any, Distinct("customer.id")),
        "devices_60m" => (LOGIN, CUST, n(60), false, any, Distinct("device_id")),
        "failed_25m" | "failed_logins_20m" | "failed_logins_30m" | "failed_logins_45m" | "failed_logins_60m" =>
            (LOGIN, CUST, window(name), false, fail, Count),
        "last_memo" => (TR, ACC, None, false, any, Last("memo")),
        "last_out_memo" => (&["TRANSFER", "MFS_CASHOUT"], ACC, None, false, any, Last("memo")),
        "last_reset_method" => (RESET, CUST, None, false, any, Last("method")),
        "mins_since_device_change" => (DEVCH, CUST, None, false, any, Since),
        "mins_since_fail" => (LOGIN, CUST, None, false, fail, Since),
        "mins_since_login" => (LOGIN, CUST, None, false, ok, Since),
        "mins_since_out" => (OUT, ACC, None, false, any, Since),
        "mins_since_reset" => (RESET, CUST, None, false, any, Since),
        "mins_since_sim_swap" => (&["SIM_SWAP"], CUST, None, false, any, Since),
        "new_device" => (DEVCH, CUST, None, false, any, Last("new_device_id")),
        "out_cnt_60m" | "out_count_10m" | "out_count_15m" | "out_count_20m" | "out_count_25m" | "out_count_30m" =>
            (OUT, ACC, window(name), false, any, Count),
        "out_new_sum_90m" => (TR, ACC, n(90), false, new_payee, Sum),
        "out_sum_30m_inc" => (OUT, ACC, n(30), true, any, Sum),
        "out_sum_15m" | "out_sum_30m" | "out_sum_60m" | "out_sum_90m" => (OUT, ACC, window(name), false, any, Sum),
        "payers_60m" => (TR, PAYEE, n(60), false, any, Distinct("account_id")),
        "senders_15m" => (TR, PAYEE, n(15), true, any, Distinct("account_id")),
        "senders_to_cp_60m" => (TR, PAYEE, n(60), true, any, Distinct("account_id")),
        "small_card_10m" => (CARD, CARDK, n(10), false, small, Count),
        "tr_max_60m" => (TR, ACC, n(60), false, any, Max),
        _ => return None,
    })
}

/// "x_45m" -> 45
fn window(name: &str) -> Option<i64> { name.rsplit('_').next()?.strip_suffix('m')?.parse().ok() }

pub fn feature(c: &Ctx, name: &str) -> Option<Value> {
    let (types, key, win, cur, filt, agg) = spec(name)?;
    let k = path(c.ev, key)?;
    let from = win.map_or(i64::MIN, |w| c.ts - w * 60);
    let qual = |e: &Value| types.contains(&e["type"].as_str().unwrap_or("")) && path(e, key) == Some(k) && filt(e);
    // history is in seq order and ts increases with seq: walk back until the window ends
    let mut evs: Vec<(i64, &Value)> = c.hist.iter().rev().take_while(|h| h.ts >= from)
        .filter(|h| qual(&h.ev)).map(|h| (h.ts, &h.ev)).collect();
    if cur && qual(c.ev) { evs.insert(0, (c.ts, c.ev)); }
    let amounts = || evs.iter().filter_map(|(_, e)| e["amount"].as_i64());
    match agg {
        Agg::Count => Some(json!(evs.len())),
        Agg::Distinct(f) => {
            let mut seen: Vec<&Value> = vec![];
            for v in evs.iter().filter_map(|(_, e)| path(e, f)) { if !seen.contains(&v) { seen.push(v); } }
            Some(json!(seen.len()))
        }
        Agg::Sum => Some(json!(amounts().sum::<i64>())),
        Agg::Max => amounts().max().map(|m| json!(m)),
        Agg::Last(f) => path(evs.first()?.1, f).cloned(),
        Agg::Since => evs.first().map(|(t, _)| json!((c.ts - t).div_euclid(60))),
    }
}
