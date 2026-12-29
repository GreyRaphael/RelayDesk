pub mod admin;
pub mod auth;
pub mod db;
pub mod http;
pub mod state;
pub mod tls;
pub mod ws_agent;
pub mod ws_session;

use axum::{
    Router,
    routing::{delete, get, post, put},
};
use state::ServerState;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

pub fn build_router(state: Arc<ServerState>) -> Router {
    build_router_with_options(state, true)
}

/// Serve an Axum [`Router`] over plain HTTP with peer [`axum::extract::ConnectInfo<SocketAddr>`]
/// attached to every request and graceful shutdown.
pub async fn serve_http<F>(
    listener: TcpListener,
    app: Router,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

pub fn build_router_with_options(state: Arc<ServerState>, enable_admin_ui: bool) -> Router {
    let mut router = Router::new()
        .route("/healthz", get(http::healthz))
        .route("/api/login", post(http::login))
        .route("/api/me", get(admin::me))
        .route("/api/me/password", post(admin::change_my_password))
        .route("/api/devices", get(http::list_devices))
        .route("/api/sessions", post(http::create_session))
        .route("/ws/agent", get(ws_agent::ws_agent_handler))
        .route(
            "/ws/session/{session_id}",
            get(ws_session::ws_session_handler),
        );

    if enable_admin_ui {
        router = router
            .route("/admin", get(admin::admin_page))
            .route("/admin/", get(admin::admin_page))
            .route("/api/admin/status", get(admin::status))
            .route("/api/admin/bootstrap", post(admin::bootstrap))
            .route("/api/admin/overview", get(admin::overview))
            .route(
                "/api/admin/users",
                get(admin::list_users).post(admin::create_user),
            )
            .route("/api/admin/users/{username}", delete(admin::delete_user))
            .route(
                "/api/admin/users/{username}/password",
                put(admin::reset_password),
            )
            .route(
                "/api/admin/users/{username}/status",
                put(admin::set_status),
            )
            .route("/api/admin/users/{username}/role", put(admin::set_role))
            .route("/api/admin/devices", get(admin::list_online_devices))
            .route(
                "/api/admin/devices/{username}/{device_id}",
                delete(admin::kick_device),
            );
    }

    router.with_state(state)
}
