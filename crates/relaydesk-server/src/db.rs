use anyhow::{Context, Result, bail};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UserRecord {
    pub username: String,
    pub is_admin: bool,
    pub disabled: bool,
    pub token_version: u64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    Ok(UserRecord),
    InvalidCredentials,
    Disabled,
}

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
                created_at INTEGER NOT NULL,
                is_admin INTEGER NOT NULL DEFAULT 0,
                disabled INTEGER NOT NULL DEFAULT 0,
                token_version INTEGER NOT NULL DEFAULT 1
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            ",
        )
        .context("failed to initialize sqlite schema")?;

        // Seamlessly migrate databases created by earlier v0.6.x builds.
        let mut cols = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA table_info(users)")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for name in rows {
                cols.insert(name?);
            }
        }
        if !cols.contains("is_admin") {
            conn.execute("ALTER TABLE users ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !cols.contains("disabled") {
            conn.execute("ALTER TABLE users ADD COLUMN disabled INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !cols.contains("token_version") {
            conn.execute(
                "ALTER TABLE users ADD COLUMN token_version INTEGER NOT NULL DEFAULT 1",
                [],
            )?;
        }

        Ok(Self { conn })
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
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
        let secret = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('jwt_secret', ?1)",
            params![&secret],
        )?;
        Ok(secret.into_bytes())
    }

    pub fn user_count(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        Ok(n.max(0) as usize)
    }

    pub fn get_user(&self, username: &str) -> Result<Option<UserRecord>> {
        self.conn
            .query_row(
                "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
                params![username],
                row_to_user_record,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn create_user(&self, username: &str, password: &str) -> Result<()> {
        self.create_user_with_role(username, password, false)
    }

    pub fn create_user_with_role(
        &self,
        username: &str,
        password: &str,
        is_admin: bool,
    ) -> Result<()> {
        validate_credentials(username, password)?;
        let hash = hash_password(password)?;
        self.create_user_with_hash(username, &hash, is_admin)
    }

    /// Inserts a user using an already-computed Argon2 hash (fast SQL-only write; run
    /// [`hash_password`] outside the DB mutex).
    pub fn create_user_with_hash(
        &self,
        username: &str,
        password_hash: &str,
        is_admin: bool,
    ) -> Result<()> {
        let now = unix_secs();
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO users (username, password_hash, created_at, is_admin, disabled, token_version) VALUES (?1, ?2, ?3, ?4, 0, 1)",
            params![username, password_hash, now, i64::from(is_admin)],
        )?;
        if inserted == 0 {
            bail!("user '{username}' already exists");
        }
        Ok(())
    }

    /// Atomically creates the very first administrator account when the database has zero users.
    /// Fails if any user already exists so the bootstrap endpoint can only ever succeed once.
    pub fn bootstrap_first_admin(&mut self, username: &str, password: &str) -> Result<UserRecord> {
        validate_credentials(username, password)?;
        let hash = hash_password(password)?;
        self.bootstrap_first_admin_with_hash(username, &hash)
    }

    /// Atomically creates the first administrator account using a precomputed Argon2 hash.
    pub fn bootstrap_first_admin_with_hash(
        &mut self,
        username: &str,
        password_hash: &str,
    ) -> Result<UserRecord> {
        let now = unix_secs();

        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        if count > 0 {
            bail!("server is already initialized");
        }
        tx.execute(
            "INSERT INTO users (username, password_hash, created_at, is_admin, disabled, token_version) VALUES (?1, ?2, ?3, 1, 0, 1)",
            params![username, password_hash, now],
        )?;
        tx.commit()?;

        Ok(UserRecord {
            username: username.to_string(),
            is_admin: true,
            disabled: false,
            token_version: 1,
            created_at: now,
        })
    }

    /// Updates password and bumps `token_version` so all existing JWTs for this user are revoked.
    pub fn update_password(&self, username: &str, password: &str) -> Result<u64> {
        validate_credentials(username, password)?;
        let hash = hash_password(password)?;
        self.update_password_hash(username, &hash)
    }

    /// Updates password hash and bumps `token_version` (fast SQL-only write; run
    /// [`validate_credentials`] and [`hash_password`] outside the DB mutex).
    pub fn update_password_hash(&self, username: &str, password_hash: &str) -> Result<u64> {
        let updated = self.conn.execute(
            "UPDATE users SET password_hash = ?2, token_version = token_version + 1 WHERE username = ?1",
            params![username, password_hash],
        )?;
        if updated == 0 {
            bail!("user '{username}' does not exist");
        }
        let ver: i64 = self.conn.query_row(
            "SELECT token_version FROM users WHERE username = ?1",
            params![username],
            |row| row.get(0),
        )?;
        Ok(ver.max(1) as u64)
    }

    pub fn set_user_admin(&mut self, username: &str, is_admin: bool) -> Result<UserRecord> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = tx
            .query_row(
                "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
                params![username],
                row_to_user_record,
            )
            .optional()?
        else {
            bail!("user '{username}' does not exist");
        };

        if existing.is_admin && !is_admin && !existing.disabled {
            let active_admins: i64 = tx.query_row(
                "SELECT COUNT(*) FROM users WHERE is_admin != 0 AND disabled = 0",
                [],
                |row| row.get(0),
            )?;
            if active_admins <= 1 {
                bail!("cannot remove admin role from the last active administrator");
            }
        }

        // Bump token_version when revoking admin privileges so old sessions lose admin immediately.
        let bump = i64::from(existing.is_admin && !is_admin);
        tx.execute(
            "UPDATE users SET is_admin = ?2, token_version = token_version + ?3 WHERE username = ?1",
            params![username, i64::from(is_admin), bump],
        )?;
        let updated = tx.query_row(
            "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
            params![username],
            row_to_user_record,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn set_user_disabled(&mut self, username: &str, disabled: bool) -> Result<UserRecord> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = tx
            .query_row(
                "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
                params![username],
                row_to_user_record,
            )
            .optional()?
        else {
            bail!("user '{username}' does not exist");
        };

        if disabled && existing.is_admin && !existing.disabled {
            let active_admins: i64 = tx.query_row(
                "SELECT COUNT(*) FROM users WHERE is_admin != 0 AND disabled = 0",
                [],
                |row| row.get(0),
            )?;
            if active_admins <= 1 {
                bail!("cannot disable the last active administrator");
            }
        }

        let bump = i64::from(disabled);
        tx.execute(
            "UPDATE users SET disabled = ?2, token_version = token_version + ?3 WHERE username = ?1",
            params![username, i64::from(disabled), bump],
        )?;
        let updated = tx.query_row(
            "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
            params![username],
            row_to_user_record,
        )?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn delete_user(&mut self, username: &str) -> Result<bool> {
        let tx = self.conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = tx
            .query_row(
                "SELECT username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
                params![username],
                row_to_user_record,
            )
            .optional()?
        else {
            return Ok(false);
        };

        if existing.is_admin && !existing.disabled {
            let active_admins: i64 = tx.query_row(
                "SELECT COUNT(*) FROM users WHERE is_admin != 0 AND disabled = 0",
                [],
                |row| row.get(0),
            )?;
            if active_admins <= 1 {
                bail!("cannot delete the last active administrator");
            }
        }

        let deleted = tx.execute("DELETE FROM users WHERE username = ?1", params![username])?;
        tx.commit()?;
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

    pub fn list_user_records(&self) -> Result<Vec<UserRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT username, is_admin, disabled, token_version, created_at FROM users ORDER BY is_admin DESC, username ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_user_record)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Fast SQL-only read of a user's stored password hash and metadata so callers can release
    /// the DB mutex before running CPU-intensive Argon2 verification.
    pub fn get_user_with_password_hash(
        &self,
        username: &str,
    ) -> Result<Option<(String, UserRecord)>> {
        self.conn
            .query_row(
                "SELECT password_hash, username, is_admin, disabled, token_version, created_at FROM users WHERE username = ?1",
                params![username],
                |row| {
                    let hash: String = row.get(0)?;
                    let rec = UserRecord {
                        username: row.get(1)?,
                        is_admin: row.get::<_, i64>(2)? != 0,
                        disabled: row.get::<_, i64>(3)? != 0,
                        token_version: row.get::<_, i64>(4)?.max(1) as u64,
                        created_at: row.get(5)?,
                    };
                    Ok((hash, rec))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn verify_user(&self, username: &str, password: &str) -> Result<VerifyOutcome> {
        let Some((stored_hash, rec)) = self.get_user_with_password_hash(username)? else {
            return Ok(VerifyOutcome::InvalidCredentials);
        };
        verify_user_record(&stored_hash, rec, password)
    }
}

/// CPU-bound Argon2 verification of a fetched user record (call outside the DB mutex).
pub fn verify_user_record(
    stored_hash: &str,
    rec: UserRecord,
    password: &str,
) -> Result<VerifyOutcome> {
    let parsed = PasswordHash::new(stored_hash)
        .map_err(|e| anyhow::anyhow!("corrupted password hash: {e}"))?;
    if Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_err()
    {
        return Ok(VerifyOutcome::InvalidCredentials);
    }
    if rec.disabled {
        return Ok(VerifyOutcome::Disabled);
    }
    Ok(VerifyOutcome::Ok(rec))
}

fn row_to_user_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
    Ok(UserRecord {
        username: row.get(0)?,
        is_admin: row.get::<_, i64>(1)? != 0,
        disabled: row.get::<_, i64>(2)? != 0,
        token_version: row.get::<_, i64>(3)?.max(1) as u64,
        created_at: row.get(4)?,
    })
}

pub fn validate_credentials(username: &str, password: &str) -> Result<()> {
    if username.is_empty() || username.len() > 64 {
        bail!("username must be 1..=64 characters");
    }
    if username
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%'))
    {
        bail!("username cannot contain whitespace or URL separator characters");
    }
    if password.chars().count() < 8 {
        bail!("password must be at least 8 characters");
    }
    let has_upper = password.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = password.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = password.chars().any(|c| c.is_ascii_digit());
    if !(has_upper && has_lower && has_digit) {
        bail!("password must include uppercase letters, lowercase letters, and digits");
    }
    Ok(())
}

pub fn hash_password(password: &str) -> Result<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_three_column_users_table_seamlessly() {
        let dir = std::env::temp_dir().join(format!(
            "relaydesk-db-migrate-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy.db");

        // Create a v0.6.1-style 3-column `users` table with an existing account.
        {
            let conn = Connection::open(&db_path).unwrap();
            let hash = hash_password("oldpass123").unwrap();
            conn.execute_batch(
                "CREATE TABLE users (
                    username TEXT PRIMARY KEY NOT NULL,
                    password_hash TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO users (username, password_hash, created_at) VALUES (?1, ?2, 1700000000)",
                params!["legacy_user", hash],
            )
            .unwrap();
        }

        // Opening via Db::open auto-adds is_admin / disabled / token_version cleanly.
        let db = Db::open(&db_path).unwrap();
        let u = db.get_user("legacy_user").unwrap().expect("legacy user preserved");
        assert!(!u.is_admin);
        assert!(!u.disabled);
        assert_eq!(u.token_version, 1);
        assert!(matches!(
            db.verify_user("legacy_user", "oldpass123").unwrap(),
            VerifyOutcome::Ok(_)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn password_policy_requires_length_and_mixed_classes() {
        assert!(validate_credentials("alice", "Ab12345").is_err()); // < 8 chars
        assert!(validate_credentials("alice", "alllower1").is_err()); // no uppercase
        assert!(validate_credentials("alice", "ALLUPPER1").is_err()); // no lowercase
        assert!(validate_credentials("alice", "NoDigitsHere").is_err()); // no digit
        assert!(validate_credentials("alice", "StrongPass1").is_ok());
    }
}
