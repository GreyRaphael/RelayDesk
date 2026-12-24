use anyhow::Result;
use clap::{Parser, Subcommand};
use relaydesk_server::{build_router, db::Db, state::ServerState};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Parser)]
#[command(name = "relaydesk-server", about = "RelayDesk VPS relay and auth server")]
struct Cli {
    /// Path to SQLite database file.
    #[arg(long, env = "RELAYDESK_DB", default_value = "relaydesk.db", global = true)]
    db: PathBuf,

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
    },
    /// Manage user accounts in the local SQLite database.
    User {
        #[command(subcommand)]
        action: UserAction,
    },
}

#[derive(Debug, Subcommand)]
enum UserAction {
    Add { username: String, password: String },
    Passwd { username: String, password: String },
    Delete { username: String },
    List,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "relaydesk_server=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let db = Db::open(&cli.db)?;

    match cli.command {
        Commands::User { action } => match action {
            UserAction::Add { username, password } => {
                db.create_user(&username, &password)?;
                println!("User '{username}' created.");
            }
            UserAction::Passwd { username, password } => {
                db.update_password(&username, &password)?;
                println!("Password updated for '{username}'.");
            }
            UserAction::Delete { username } => {
                if db.delete_user(&username)? {
                    println!("User '{username}' deleted.");
                } else {
                    println!("User '{username}' not found.");
                }
            }
            UserAction::List => {
                for u in db.list_users()? {
                    println!("{u}");
                }
            }
        },
        Commands::Serve { listen, jwt_secret } => {
            let secret = match jwt_secret {
                Some(s) if !s.is_empty() => s.into_bytes(),
                _ => db.load_or_create_jwt_secret()?,
            };
            let state = Arc::new(ServerState::new(db, secret));
            let app = build_router(state);

            let listener = tokio::net::TcpListener::bind(listen).await?;
            info!(%listen, db = %cli.db.display(), "relaydesk-server listening");
            axum::serve(listener, app).await?;
        }
    }

    Ok(())
}
