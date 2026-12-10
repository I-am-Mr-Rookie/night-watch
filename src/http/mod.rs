//! OWNER: R3a. HTTP layer: validation, session registry, per-session seq ordering, duplicates, gap timeout.
//! Each session = Arc<tokio Mutex<Session>>; its events run strictly in seq order under that lock, sessions run in
//! parallel. The global map is a std Mutex held only for lookup/insert (never across an await).
mod validate;

use crate::{compiler, engine::Night, rules::Ruleset};
use axum::{
    body::Bytes, extract::State, http::{header, StatusCode}, response::{IntoResponse, Response},
    routing::{get, post}, Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap},
    future::Future, pin::Pin, sync::{Arc, Mutex as StdMutex}, time::Duration,
};
use tokio::{sync::{oneshot, Mutex}, time::Instant};

type Reply = (StatusCode, Bytes);
type SessionRef = Arc<Mutex<Session>>;
/// A buffered event never waits longer than this in total (grader timeout is 8 s per request).
const MAX_WAIT: Duration = Duration::from_millis(7000);
const COMPILE_BUDGET: Duration = Duration::from_millis(7000);

#[derive(Clone, Default)]
struct App { sessions: Arc<StdMutex<HashMap<String, SessionRef>>> }

pub fn router() -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/decide", post(decide))
        .with_state(App::default())
}

struct Pending { event: Value, arrived: Instant, waiters: Vec<oneshot::Sender<Reply>> }

struct Session {
    night: Night,
    gap: Duration,
    next: u64,                          // next seq to take its turn
    done: HashMap<u64, (Value, Reply)>, // seq -> (payload sans received_at, stored reply)
    pending: BTreeMap<u64, Pending>,    // later seqs waiting for next
    gap_for: Option<u64>,               // seq whose gap timer is armed
}

fn err(status: StatusCode, code: &str) -> Reply { (status, Bytes::from(format!(r#"{{"error":"{code}"}}"#))) }
fn respond((status, body): Reply) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}
/// Duplicate identity: the payload minus received_at (each copy is delayed differently; PS §7.2 says nothing uses it).
fn key_of(ev: &Value) -> Value {
    let mut k = ev.clone();
    if let Some(o) = k.as_object_mut() { o.remove("received_at"); }
    k
}

async fn decide(State(app): State<App>, body: Bytes) -> Response {
    let ev: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return respond(err(StatusCode::BAD_REQUEST, "MALFORMED_JSON")),
    };
    if let Err(code) = validate::event(ev.as_object().unwrap()) {
        return respond(err(StatusCode::BAD_REQUEST, code));
    }
    let sid = ev["session_id"].as_str().unwrap();
    let seq = ev["seq"].as_u64().unwrap();
    let found = app.sessions.lock().unwrap().get(sid).cloned();
    let sref = match found {
        Some(s) => s,
        None if ev["type"] == "SESSION_START" => {
            let c = &ev["config"];
            let fresh = Arc::new(Mutex::new(Session {
                night: Night::new(c),
                gap: Duration::from_millis(c["gap_timeout_ms"].as_u64().unwrap()),
                next: seq,
                done: HashMap::new(),
                pending: BTreeMap::new(),
                gap_for: None,
            }));
            // a concurrent duplicate SESSION_START may have won the insert: use whichever is in the map
            match app.sessions.lock().unwrap().entry(sid.to_owned()) {
                Entry::Occupied(e) => e.get().clone(),
                Entry::Vacant(e) => e.insert(fresh).clone(),
            }
        }
        None => return respond(err(StatusCode::BAD_REQUEST, "UNKNOWN_SESSION")),
    };
    respond(submit(&sref, seq, ev).await)
}

fn unknown_account(night: &Night, ev: &Value) -> bool {
    let t = ev["type"].as_str().unwrap_or("");
    validate::MONEY.contains(&t)
        && (!night.has_account(ev["account_id"].as_str().unwrap_or(""))
            || (t == "TRANSFER" && ev["rail"] == "INTERNAL"
                && !night.has_account(ev["counterparty"]["account_id"].as_str().unwrap_or(""))))
}

async fn submit(sref: &SessionRef, seq: u64, ev: Value) -> Reply {
    let key = key_of(&ev);
    let rx = {
        let mut s = sref.lock().await;
        if unknown_account(&s.night, &ev) { return err(StatusCode::BAD_REQUEST, "UNKNOWN_ACCOUNT"); }
        if let Some((k, reply)) = s.done.get(&seq) {
            return if *k == key { reply.clone() } else { err(StatusCode::CONFLICT, "PAYLOAD_MISMATCH") };
        }
        if seq < s.next { return err(StatusCode::CONFLICT, "STALE_SEQ"); }
        let (tx, rx) = oneshot::channel();
        match s.pending.get_mut(&seq) {
            Some(p) if key_of(&p.event) != key => return err(StatusCode::CONFLICT, "PAYLOAD_MISMATCH"),
            Some(p) => p.waiters.push(tx),
            None => { s.pending.insert(seq, Pending { event: ev, arrived: Instant::now(), waiters: vec![tx] }); }
        }
        advance(&mut s, sref).await;
        rx
    };
    rx.await.unwrap_or_else(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL"))
}

/// Runs every buffered event whose turn has come; arms the gap timer if later events still wait.
async fn advance(s: &mut Session, sref: &SessionRef) {
    loop {
        let n = s.next;
        let Some(p) = s.pending.remove(&n) else { break };
        let reply = take_turn(&mut s.night, &p.event).await;
        for w in p.waiters { let _ = w.send(reply.clone()); }
        s.done.insert(n, (key_of(&p.event), reply));
        s.next += 1;
    }
    match s.pending.values().map(|p| p.arrived).min() {
        None => s.gap_for = None,
        Some(_) if s.gap_for == Some(s.next) => {} // clock already running for this gap
        Some(oldest) => {
            // gap clock starts when a later event first waits on next; capped so no request exceeds MAX_WAIT
            let deadline = (Instant::now() + s.gap).min(oldest + MAX_WAIT);
            s.gap_for = Some(s.next);
            give_up_later(sref.clone(), s.next, deadline);
        }
    }
}

fn give_up_later(sref: SessionRef, missing: u64, deadline: Instant) {
    let task: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
        tokio::time::sleep_until(deadline).await;
        let mut s = sref.lock().await;
        if s.next == missing && s.gap_for == Some(missing) {
            s.next += 1; // missing seq is given up: a late copy gets STALE_SEQ
            advance(&mut s, &sref).await;
        }
    });
    tokio::spawn(task);
}

/// One event taking its turn: compile for SESSION_START / RULES_UPDATE (Rule Language §1.8), then the engine.
async fn take_turn(night: &mut Night, ev: &Value) -> Reply {
    let start = ev["type"] == "SESSION_START";
    let rules = if start { Some(&ev["config"]["rules"]) } else if ev["type"] == "RULES_UPDATE" { Some(&ev["rules"]) } else { None };
    let mut failed = false;
    if let Some(r) = rules {
        match tokio::time::timeout(COMPILE_BUDGET, compiler::compile(r)).await {
            Ok(Ok(rs)) => night.set_ruleset(rs),
            _ => {
                failed = true;
                if start { night.set_ruleset(Ruleset::default_only(r)); } // failed RULES_UPDATE keeps previous
            }
        }
    }
    let body = night.process(ev); // every turn enters the engine (history), even a 422
    if failed { err(StatusCode::UNPROCESSABLE_ENTITY, "COMPILATION_FAILED") } else { (StatusCode::OK, Bytes::from(body.to_string())) }
}
