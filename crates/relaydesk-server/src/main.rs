use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use relaydesk_server::{build_router_with_options, db::Db, serve_http, state::ServerState, tls};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Parser)]
#[command(
    name = "relaydesk-server",
    version,
    about = "RelayDesk VPS relay and auth server"
)]
struct Cli {
    /// Path to SQLite database file.
    #[arg(long, env = "RELAYDESK_DB", default_value = "relaydesk.db", global = true)]
    db: PathBuf,

    /// Log level (`off`, `error`, `warn`, `info`, `debug`, `trace`) or `RUST_LOG` filter expression (overrides `RUST_LOG`).
    #[arg(long, env = "RELAYDESK_LOG_LEVEL", value_name = "LEVEL", global = true)]
    log_level: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start the HTTP + WebSocket relay server (designed to sit behind Caddy on port 443).
    Serve {
        #[arg(long, env = "RELAYDESK_LISTEN", default_value = "127.0.0.1:9000")]
        listen: SocketAddr,

        /// Optional JWT signing secret. If omitted, an auto-generated secret is persisted in SQLite.
        #[arg(long, env = "RELAYDESK_JWT_SECRET")]
        jwt_secret: Option<String>,

        /// Disable the built-in `/admin` WebUI and `/api/admin/*` management routes.
        #[arg(long, env = "RELAYDESK_NO_ADMIN_UI", default_value_t = false)]
        no_admin_ui: bool,

        /// Terminate TLS directly with an auto-generated self-signed certificate persisted in SQLite.
        /// Accepts any client SNI (e.g. `--tls-sni-override www.microsoft.com`) without needing Caddy or a domain.
        #[arg(long, env = "RELAYDESK_TLS_SELF_SIGNED", default_value_t = false)]
        tls_self_signed: bool,

        /// Path to a PEM certificate chain file for direct TLS termination (requires `--tls-key`).
        #[arg(long, env = "RELAYDESK_TLS_CERT")]
        tls_cert: Option<PathBuf>,

        /// Path to a PEM private key file for direct TLS termination (requires `--tls-cert`).
        #[arg(long, env = "RELAYDESK_TLS_KEY")]
        tls_key: Option<PathBuf>,

        /// Trust `X-Real-IP` / `X-Forwarded-For` headers from non-loopback peers
        /// (loopback reverse proxies such as local Caddy are trusted automatically).
        #[arg(long, env = "RELAYDESK_TRUST_PROXY", default_value_t = false)]
        trust_proxy: bool,
    },
    /// Manage user accounts in the local SQLite database.
    User {
        #[command(subcommand)]
        action: UserAction,
    },
}

#[derive(Debug, Subcommand)]
enum UserAction {
    /// Create a user account (pass `--admin` to grant administrator privileges).
    Add {
        username: String,
        password: String,
        #[arg(long, default_value_t = false)]
        admin: bool,
    },
    /// Reset a user's password (immediately revokes existing tokens).
    Passwd { username: String, password: String },
    /// Grant or revoke administrator privileges for an existing user.
    SetAdmin { username: String, enabled: bool },
    /// Enable a previously disabled user account.
    Enable { username: String },
    /// Disable a user account (immediately revokes existing tokens).
    Disable { username: String },
    /// Delete a user account.
    Delete { username: String },
    /// List all user accounts with role and status.
    List,
}

fn build_log_filter(log_level: Option<&str>) -> Result<tracing_subscriber::EnvFilter> {
    if let Some(raw) = log_level {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("--log-level cannot be empty");
        }
        let directive = if !trimmed.contains('=') && !trimmed.contains(',') {
            let lower = trimmed.to_ascii_lowercase();
            match lower.as_str() {
                "off" | "error" | "warn" | "info" | "debug" | "trace" => {
                    format!("relaydesk_server={lower}")
                }
                _ => bail!(
                    "invalid --log-level '{raw}': expected off, error, warn, info, debug, trace, or a RUST_LOG filter expression (e.g. 'relaydesk_server=debug,warn')"
                ),
            }
        } else {
            trimmed.to_owned()
        };
        return tracing_subscriber::EnvFilter::try_new(&directive)
            .map_err(|e| anyhow::anyhow!("invalid --log-level '{raw}': {e}"));
    }

    Ok(tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("relaydesk_server=info")))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(build_log_filter(cli.log_level.as_deref())?)
        .init();

    let mut db = Db::open(&cli.db)?;

    match cli.command {
        Commands::User { action } => match action {
            UserAction::Add {
                username,
                password,
                admin,
            } => {
                db.create_user_with_role(&username, &password, admin)?;
                if admin {
                    println!("Admin user '{username}' created.");
                } else {
                    println!("User '{username}' created.");
                }
            }
            UserAction::Passwd { username, password } => {
                db.update_password(&username, &password)?;
                println!("Password updated for '{username}' (existing tokens revoked).");
            }
            UserAction::SetAdmin { username, enabled } => {
                db.set_user_admin(&username, enabled)?;
                println!("User '{username}' admin={enabled}.");
            }
            UserAction::Enable { username } => {
                db.set_user_disabled(&username, false)?;
                println!("User '{username}' enabled.");
            }
            UserAction::Disable { username } => {
                db.set_user_disabled(&username, true)?;
                println!("User '{username}' disabled.");
            }
            UserAction::Delete { username } => {
                if db.delete_user(&username)? {
                    println!("User '{username}' deleted.");
                } else {
                    println!("User '{username}' not found.");
                }
            }
            UserAction::List => {
                for u in db.list_user_records()? {
                    let role = if u.is_admin { "admin" } else { "user" };
                    let status = if u.disabled { "disabled" } else { "active" };
                    println!("{}\t[{role}]\t[{status}]", u.username);
                }
            }
        },
        Commands::Serve {
            listen,
            jwt_secret,
            no_admin_ui,
            tls_self_signed,
            tls_cert,
            tls_key,
            trust_proxy,
        } => {
            let tls_material = match (tls_cert, tls_key, tls_self_signed) {
                (Some(cert), Some(key), _) => Some(tls::load_from_pem_files(&cert, &key)?),
                (Some(_), None, _) | (None, Some(_), _) => {
                    bail!("--tls-cert and --tls-key must be provided together");
                }
                (None, None, true) => Some(tls::load_or_create_self_signed(&db)?),
                (None, None, false) => None,
            };

            let secret = match jwt_secret {
                Some(s) if !s.is_empty() => s.into_bytes(),
                _ => db.load_or_create_jwt_secret()?,
            };
            let state = Arc::new(ServerState::new(db, secret).with_trust_proxy(trust_proxy));
            let app = build_router_with_options(state, !no_admin_ui);

            let listener = tokio::net::TcpListener::bind(listen).await?;
            if let Some(mat) = tls_material {
                info!(
                    %listen,
                    db = %cli.db.display(),
                    admin_ui = !no_admin_ui,
                    trust_proxy,
                    tls_sha256 = %mat.sha256_hex,
                    "relaydesk-server listening with native TLS (accepts any SNI)"
                );
                info!(
                    "Client TLS Cert SHA-256 Pin: {}",
                    mat.sha256_colon
                );
                tls::serve_tls(listener, mat.acceptor, app, shutdown_signal()).await?;
            } else {
                info!(
                    %listen,
                    db = %cli.db.display(),
                    admin_ui = !no_admin_ui,
                    trust_proxy,
                    "relaydesk-server listening (plain HTTP; place behind Caddy/Nginx for TLS)"
                );
                serve_http(listener, app, shutdown_signal()).await?;
            }
            info!("relaydesk-server stopped cleanly");
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("received SIGINT, shutting down"),
        _ = terminate => info!("received SIGTERM, shutting down"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_accepts_global_log_level_before_and_after_subcommand() {
        let a = Cli::try_parse_from(["relaydesk-server", "--log-level", "debug", "serve"])
            .expect("global --log-level before subcommand should parse");
        assert_eq!(a.log_level.as_deref(), Some("debug"));

        let b = Cli::try_parse_from(["relaydesk-server", "serve", "--log-level", "trace"])
            .expect("global --log-level after subcommand should parse");
        assert_eq!(b.log_level.as_deref(), Some("trace"));
    }

    #[test]
    fn server_log_filter_expands_bare_level_and_rejects_typo() {
        let debug = build_log_filter(Some("DEBUG"))
            .expect("bare debug should expand")
            .to_string();
        assert!(debug.contains("relaydesk_server=debug"), "got: {debug}");

        let custom = build_log_filter(Some("relaydesk_server=trace,tower_http=debug"))
            .expect("custom expression should parse")
            .to_string();
        assert!(custom.contains("relaydesk_server=trace"), "got: {custom}");

        assert!(build_log_filter(Some("")).is_err());
        assert!(build_log_filter(Some("debg")).is_err());
    }
}
