use axum::{routing::{get, post}, Json, Router};
use serde_json::json;

#[allow(dead_code)]
mod compiler;
#[allow(dead_code)]
mod engine;
#[allow(dead_code)]
mod rules;

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        // placeholder: replaced by the real decision engine in later runs
        .route("/decide", post(|| async {
            Json(json!({"decision": "ACK", "reason_codes": ["NONE"], "matched_rules": [], "actions": []}))
        }));
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
