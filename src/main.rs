#[allow(dead_code)]
mod compiler;
#[allow(dead_code)]
mod engine;
mod http;
#[allow(dead_code)]
mod rules;

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    axum::serve(listener, http::router()).await.unwrap();
}
