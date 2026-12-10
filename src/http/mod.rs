//! OWNER: R3a. HTTP layer: validation, session registry, per-session seq ordering, duplicates, gap timeout.
//! Each session applies its events in seq order under its lock. Compilation starts at admission and is awaited
//! outside that lock. The registry lock is never held across an await.
mod validate;

use crate::{compiler, engine::Night, rules::Ruleset};
use axum::{
    body::Bytes, extract::State, http::{header, StatusCode}, response::{IntoResponse, Response},
    routing::{get, post}, Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap},
    sync::{Arc, Mutex as StdMutex}, time::Duration,
};
use tokio::{sync::{oneshot, Mutex}, task::JoinHandle, time::Instant};

type Reply = (StatusCode, Bytes);
type SessionRef = Arc<Mutex<Session>>;
/// A buffered event never waits longer than this in total (grader timeout is 8 s per request).
const MAX_WAIT: Duration = Duration::from_millis(7000);
const COMPILE_BUDGET: Duration = Duration::from_millis(6000);
const IDLE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Default)]
struct App { sessions: StdMutex<HashMap<String, SessionEntry>> }

struct SessionEntry { session: SessionRef, last_seen: Instant }

impl SessionEntry {
    fn touch(&mut self) -> SessionRef {
        self.last_seen = Instant::now();
        self.session.clone()
    }
}

impl App {
    fn evict_idle(&self, now: Instant) {
        self.sessions.lock().unwrap().retain(|_, e| now.duration_since(e.last_seen) < IDLE_TTL);
    }
}

pub fn router() -> Router {
    let app = Arc::new(App::default());
    let weak = Arc::downgrade(&app);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let Some(app) = weak.upgrade() else { break };
            app.evict_idle(Instant::now());
        }
    });
    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/decide", post(decide))
        .with_state(app)
}

struct Pending {
    event: Value,
    arrived: Instant,
    waiters: Vec<oneshot::Sender<Reply>>,
    compilation: Option<JoinHandle<Result<Ruleset, ()>>>,
}

struct Session {
    night: Night,
    gap: Duration,
    next: u64,                          // next seq to take its turn
    done: HashMap<u64, (Value, Reply)>, // seq -> (payload sans received_at, stored reply)
    pending: BTreeMap<u64, Pending>,    // later seqs waiting for next
    gap_for: Option<u64>,               // seq whose gap timer is armed
    waiting_on_compile: bool,          // next remains pending so duplicates can attach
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

async fn decide(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let mut ev: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return respond(err(StatusCode::BAD_REQUEST, "MALFORMED_JSON")),
    };
    if let Err(code) = validate::event(ev.as_object().unwrap()) {
        return respond(err(StatusCode::BAD_REQUEST, code));
    }
    validate::strip_extensions(ev.as_object_mut().unwrap());
    let sid = ev["session_id"].as_str().unwrap();
    let seq = ev["seq"].as_u64().unwrap();
    let found = app.sessions.lock().unwrap().get_mut(sid).map(SessionEntry::touch);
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
                waiting_on_compile: false,
            }));
            // a concurrent duplicate SESSION_START may have won the insert: use whichever is in the map
            match app.sessions.lock().unwrap().entry(sid.to_owned()) {
                Entry::Occupied(mut e) => e.get_mut().touch(),
                Entry::Vacant(e) => {
                    e.insert(SessionEntry { session: fresh.clone(), last_seen: Instant::now() });
                    fresh
                }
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
            None => {
                let arrived = Instant::now();
                let compilation = rules_in(&ev).map(|rules| {
                    let rules = rules.clone();
                    tokio::spawn(async move {
                        let deadline = arrived + COMPILE_BUDGET;
                        let result = tokio::time::timeout_at(deadline, compile(&rules)).await;
                        if Instant::now() > deadline { return Err(()); }
                        result.unwrap_or(Err(()))
                    })
                });
                s.pending.insert(seq, Pending { event: ev, arrived, waiters: vec![tx], compilation });
            }
        }
        advance(&mut s, sref);
        rx
    };
    rx.await.unwrap_or_else(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL"))
}

/// Apply ready events, or pause behind the current compilation or missing seq.
fn advance(s: &mut Session, sref: &SessionRef) {
    if s.waiting_on_compile { return; }
    while let Some(p) = s.pending.get_mut(&s.next) {
        s.gap_for = None; // an existing gap timer must not skip this now-admitted seq
        if let Some(mut job) = p.compilation.take() {
            let deadline = queue_deadline(s).unwrap();
            s.waiting_on_compile = true;
            let sref = sref.clone();
            tokio::spawn(async move {
                let result = match tokio::time::timeout_at(deadline, &mut job).await {
                    Ok(result) => result.unwrap_or(Err(())),
                    Err(_) => { job.abort(); Err(()) }
                };
                let mut s = sref.lock().await;
                s.waiting_on_compile = false;
                finish_turn(&mut s, Some(result));
                advance(&mut s, &sref);
            });
            return;
        }
        finish_turn(s, None);
    }
    if s.gap_for == Some(s.next) { return; }
    if let Some(deadline) = queue_deadline(s) {
        let deadline = (Instant::now() + s.gap.min(MAX_WAIT)).min(deadline);
        let missing = s.next;
        s.gap_for = Some(missing);
        let sref = sref.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let mut s = sref.lock().await;
            if s.next == missing && s.gap_for == Some(missing) {
                if s.gap.is_zero() || queue_deadline(&s).is_some_and(|cap| cap <= Instant::now()) {
                    // With no wait left, skip the whole gap rather than spawning per missing seq.
                    s.next = *s.pending.first_key_value().unwrap().0;
                } else {
                    s.next += 1;
                }
                advance(&mut s, &sref);
            }
        });
    } else {
        s.gap_for = None;
    }
}

fn queue_deadline(s: &Session) -> Option<Instant> {
    s.pending.values().map(|p| p.arrived).min().map(|oldest| oldest + MAX_WAIT)
}

fn rules_in(ev: &Value) -> Option<&Value> {
    match ev["type"].as_str()? {
        "SESSION_START" => Some(&ev["config"]["rules"]),
        "RULES_UPDATE" => Some(&ev["rules"]),
        _ => None,
    }
}

/// Apply the compilation (RL §1.8) and record the event even if the reply is a 422.
fn finish_turn(s: &mut Session, compiled: Option<Result<Ruleset, ()>>) {
    let p = s.pending.remove(&s.next).unwrap();
    let ev = &p.event;
    let failed = matches!(&compiled, Some(Err(())));
    match compiled {
        Some(Ok(rs)) => s.night.set_ruleset(rs),
        Some(Err(())) if ev["type"] == "SESSION_START" => {
            s.night.set_ruleset(Ruleset::default_only(&ev["config"]["rules"]));
        }
        _ => {}
    }
    let body = s.night.process(ev);
    let reply = if failed { err(StatusCode::UNPROCESSABLE_ENTITY, "COMPILATION_FAILED") }
                else { (StatusCode::OK, Bytes::from(body.to_string())) };
    for w in p.waiters { let _ = w.send(reply.clone()); }
    s.done.insert(s.next, (key_of(ev), reply));
    s.next += 1;
}

async fn compile(rules: &Value) -> Result<Ruleset, ()> {
    #[cfg(test)]
    if rules["version"] == "test-slow" {
        if let Ok(ms) = std::env::var("NW_TEST_COMPILE_DELAY_MS") {
            tokio::time::sleep(Duration::from_millis(ms.parse().unwrap())).await;
        }
    }
    compiler::compile(rules).await
}

#[cfg(test)]
mod tests;
