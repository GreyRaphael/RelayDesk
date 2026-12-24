pub mod auth;
pub mod db;
pub mod http;
pub mod state;
pub mod ws_agent;
pub mod ws_session;

use axum::{
    Router,
    routing::{get, post},
};
use state::ServerState;
use std::sync::Arc;

pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/healthz", get(http::healthz))
        .route("/api/login", post(http::login))
        .route("/api/devices", get(http::list_devices))
        .route("/api/sessions", post(http::create_session))
        .route("/ws/agent", get(ws_agent::ws_agent_handler))
        .route("/ws/session/{session_id}", get(ws_session::ws_session_handler))
        .with_state(state)
}
