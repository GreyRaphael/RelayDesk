use anyhow::{Context, Result, bail};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db at {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory sqlite db")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS users (
                username TEXT PRIMARY KEY NOT NULL,
                password_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            ",
        )
        .context("failed to initialize sqlite schema")?;
        Ok(Self { conn })
    }

    pub fn load_or_create_jwt_secret(&self) -> Result<Vec<u8>> {
        if let Some(existing) = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'jwt_secret'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            return Ok(existing.into_bytes());
        }

        // Generate a random 64-char secret using two v4 UUIDs (256 bits of OS randomness).
        let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('jwt_secret', ?1)",
            params![&secret],
        )?;
        Ok(secret.into_bytes())
    }

    pub fn create_user(&self, username: &str, password: &str) -> Result<()> {
        validate_credentials(username, password)?;
        let hash = hash_password(password)?;
        let now = unix_secs();
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO users (username, password_hash, created_at) VALUES (?1, ?2, ?3)",
            params![username, hash, now],
        )?;
        if inserted == 0 {
            bail!("user '{username}' already exists");
        }
        Ok(())
    }

    pub fn update_password(&self, username: &str, password: &str) -> Result<()> {
        validate_credentials(username, password)?;
        let hash = hash_password(password)?;
        let updated = self.conn.execute(
            "UPDATE users SET password_hash = ?2 WHERE username = ?1",
            params![username, hash],
        )?;
        if updated == 0 {
            bail!("user '{username}' does not exist");
        }
        Ok(())
    }

    pub fn delete_user(&self, username: &str) -> Result<bool> {
        let deleted = self
            .conn
            .execute("DELETE FROM users WHERE username = ?1", params![username])?;
        Ok(deleted > 0)
    }

    pub fn list_users(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT username FROM users ORDER BY username ASC")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn verify_user(&self, username: &str, password: &str) -> Result<bool> {
        let Some(stored_hash) = self
            .conn
            .query_row(
                "SELECT password_hash FROM users WHERE username = ?1",
                params![username],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };

        let parsed = PasswordHash::new(&stored_hash)
            .map_err(|e| anyhow::anyhow!("corrupted password hash: {e}"))?;
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok())
    }
}

fn validate_credentials(username: &str, password: &str) -> Result<()> {
    if username.trim().is_empty() || username.len() > 64 {
        bail!("username must be 1..=64 non-empty characters");
    }
    if password.len() < 4 {
        bail!("password must be at least 4 characters");
    }
    Ok(())
}

fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("argon2 hash error: {e}"))?
        .to_string();
    Ok(hash)
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
