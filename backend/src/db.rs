//! All database queries. Migrations are embedded and run on startup.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeDelta, Utc};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
};

use crate::models::{
    Contact, Group, ImportResult, Message, PhoneText, Session, User, UserWithGroups,
};

/// Embedded migrations, applied in order and tracked in `schema_migrations`
/// (the same table the Go backend used, so existing databases carry over).
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "001_initial.sql",
        include_str!("../migrations/001_initial.sql"),
    ),
    (
        "002_add_gateway_message_id.sql",
        include_str!("../migrations/002_add_gateway_message_id.sql"),
    ),
    (
        "003_add_fk_indexes.sql",
        include_str!("../migrations/003_add_fk_indexes.sql"),
    ),
    (
        "004_delivery_status_and_sender_name.sql",
        include_str!("../migrations/004_delivery_status_and_sender_name.sql"),
    ),
    (
        "005_one_open_session_per_contact.sql",
        include_str!("../migrations/005_one_open_session_per_contact.sql"),
    ),
    (
        "006_dedup_by_id_and_text.sql",
        include_str!("../migrations/006_dedup_by_id_and_text.sql"),
    ),
];

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("contact already exists")]
    ContactExists,
    #[error("no active contact with that number")]
    ContactNotActive,
    #[error("cannot delete group: {0} contact(s) still assigned")]
    GroupNotEmpty(i64),
    #[error("user {0:?} not found")]
    UserNotFound(String),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
}

impl DbError {
    /// True if the write would have duplicated a unique value, e.g. a name.
    pub fn is_duplicate(&self) -> bool {
        matches!(self, Self::Sql(sqlx::Error::Database(e)) if e.is_unique_violation())
    }
}

/// How far apart the phone's and our time for the same message can be.
const IMPORT_WINDOW: TimeDelta = TimeDelta::minutes(2);

/// Our time for a sent message is when it was handed to the phone, which may
/// have sent it later, e.g. when it had no signal.
const IMPORT_SEND_DELAY: TimeDelta = TimeDelta::hours(1);

pub type Result<T> = std::result::Result<T, DbError>;

type UserRow = (String, String, String, i64);
type SessionRow = (String, String, String);
type ContactRow = (Option<String>, Option<String>, i64);
type GroupRow = (String, String);
type MessageRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

/// Cheap to clone; wraps a connection pool.
#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Opens (creating if needed) the SQLite database at path with WAL mode and
    /// foreign keys enabled on every connection.
    pub async fn open(path: &str) -> Result<Self> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new().connect_with(opts).await?;
        Ok(Self { pool })
    }

    /// Fresh in-memory database. A single connection, since each in-memory
    /// connection is its own database.
    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self> {
        let opts = "sqlite::memory:"
            .parse::<SqliteConnectOptions>()?
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        Ok(Self { pool })
    }

    /// Runs all embedded migrations in order, skipping already-applied ones.
    pub async fn migrate(&self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version    TEXT PRIMARY KEY,
                applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&self.pool)
        .await?;

        for &(version, sql) in MIGRATIONS {
            let (count,): (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM schema_migrations WHERE version = ?")
                    .bind(version)
                    .fetch_one(&self.pool)
                    .await?;
            if count > 0 {
                continue;
            }

            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(sql).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO schema_migrations (version) VALUES (?)")
                .bind(version)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Users
    // -------------------------------------------------------------------------

    /// Inserts a new user with a pre-hashed password and returns the new user_id.
    pub async fn create_user(
        &self,
        username: &str,
        password_hash: &str,
        global_access: bool,
    ) -> Result<String> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO users (user_id, username, password_hash, has_global_access) VALUES (?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(username)
        .bind(password_hash)
        .bind(global_access as i64)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<Option<User>> {
        self.fetch_user(
            "SELECT user_id, username, password_hash, has_global_access FROM users WHERE username = ?",
            username,
        )
        .await
    }

    pub async fn get_user_by_id(&self, user_id: &str) -> Result<Option<User>> {
        self.fetch_user(
            "SELECT user_id, username, password_hash, has_global_access FROM users WHERE user_id = ?",
            user_id,
        )
        .await
    }

    async fn fetch_user(&self, sql: &str, arg: &str) -> Result<Option<User>> {
        let row: Option<UserRow> = sqlx::query_as(sql)
            .bind(arg)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|(user_id, username, password_hash, ga)| User {
            user_id,
            username,
            password_hash,
            has_global_access: ga != 0,
        }))
    }

    /// Replaces the stored bcrypt hash for a user.
    pub async fn update_password_hash(&self, user_id: &str, new_hash: &str) -> Result<()> {
        sqlx::query("UPDATE users SET password_hash = ? WHERE user_id = ?")
            .bind(new_hash)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// True if the user can see group_id, either via a user_groups mapping or
    /// because they have has_global_access.
    pub async fn user_has_access(&self, user_id: &str, group_id: &str) -> Result<bool> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM users WHERE user_id = ? AND has_global_access = 1",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await?;
        if count > 0 {
            return Ok(true);
        }

        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM user_groups WHERE user_id = ? AND group_id = ?")
                .bind(user_id)
                .bind(group_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(count > 0)
    }

    // -------------------------------------------------------------------------
    // Sessions
    // -------------------------------------------------------------------------

    /// All sessions the user may see, most recent activity first.
    /// Global-access users see every session; others see sessions for contacts
    /// in their groups.
    pub async fn get_sessions_by_user_access(&self, user_id: &str) -> Result<Vec<Session>> {
        let user = self
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| DbError::UserNotFound(user_id.to_string()))?;

        let rows: Vec<SessionRow> = if user.has_global_access {
            sqlx::query_as(
                "SELECT s.session_id, s.contact_phone, s.status
                 FROM sessions s
                 LEFT JOIN (
                   SELECT session_id, MAX(timestamp) AS last_at
                   FROM messages GROUP BY session_id
                 ) m ON m.session_id = s.session_id
                 ORDER BY m.last_at DESC NULLS LAST",
            )
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query_as(
                "SELECT s.session_id, s.contact_phone, s.status
                 FROM sessions s
                 JOIN contacts c ON c.contact_phone = s.contact_phone
                 LEFT JOIN (
                   SELECT session_id, MAX(timestamp) AS last_at
                   FROM messages GROUP BY session_id
                 ) m ON m.session_id = s.session_id
                 WHERE c.group_id IN (
                   SELECT group_id FROM user_groups WHERE user_id = ?
                 )
                 ORDER BY m.last_at DESC NULLS LAST",
            )
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?
        };
        Ok(rows.into_iter().map(session_from_row).collect())
    }

    pub async fn get_session_by_id(&self, session_id: &str) -> Result<Option<Session>> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT session_id, contact_phone, status FROM sessions WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(session_from_row))
    }

    /// The IDs of all sessions of a contact, open or closed.
    pub async fn get_session_ids_by_phone(&self, contact_phone: &str) -> Result<Vec<String>> {
        Ok(
            sqlx::query_scalar("SELECT session_id FROM sessions WHERE contact_phone = ?")
                .bind(contact_phone)
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// The open session for a contact, if any.
    #[cfg(test)]
    pub async fn get_open_session_by_phone(&self, contact_phone: &str) -> Result<Option<Session>> {
        let row: Option<SessionRow> = sqlx::query_as(
            "SELECT session_id, contact_phone, status FROM sessions
             WHERE contact_phone = ? AND status = 'OPEN'
             LIMIT 1",
        )
        .bind(contact_phone)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(session_from_row))
    }

    /// The contact and open session an inbound SMS belongs to, creating what is
    /// missing: new numbers become unknown contacts (no name, no group). A
    /// contact without a SIM is pinned to `sim`. Atomic, so simultaneous
    /// messages from a new number end up in the same session.
    pub async fn resolve_inbound(&self, phone: &str, sim: i64) -> Result<(Contact, Session)> {
        let mut tx = self.pool.begin().await?;
        let resolved = resolve_contact(&mut tx, phone, sim).await?;
        tx.commit().await?;
        Ok(resolved)
    }

    // -------------------------------------------------------------------------
    // Messages
    // -------------------------------------------------------------------------

    /// All messages for a session, oldest first.
    pub async fn get_messages_by_session(&self, session_id: &str) -> Result<Vec<Message>> {
        let rows: Vec<MessageRow> = sqlx::query_as(
            "SELECT message_id, session_id, direction, text, sent_by_user_id, sent_by_username,
                    CAST(timestamp AS TEXT), delivery_status
             FROM messages WHERE session_id = ? ORDER BY timestamp, rowid",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(
                    message_id,
                    session_id,
                    direction,
                    text,
                    sent_by_user_id,
                    sent_by_username,
                    ts,
                    delivery_status,
                )| Message {
                    message_id,
                    session_id,
                    direction,
                    text,
                    sent_by_user_id,
                    sent_by_username,
                    timestamp: parse_timestamp(&ts),
                    delivery_status,
                },
            )
            .collect())
    }

    /// Inserts a new message. `sent_by_user_id` is None for inbound messages.
    /// `gateway_message_id` is the SMS Gate message ID used, together with the
    /// text, to deduplicate webhook retries (None for outbound). `timestamp` is the authoritative
    /// message time. Outbound messages start out PENDING; see
    /// `set_dispatch_status`. Returns the new message_id, or Ok(None) if the
    /// message was already recorded.
    pub async fn create_message(
        &self,
        session_id: &str,
        direction: &str,
        text: &str,
        sent_by_user_id: Option<&str>,
        gateway_message_id: Option<&str>,
        timestamp: DateTime<Utc>,
    ) -> Result<Option<String>> {
        let message_id = new_id();
        let delivery_status = (direction == "OUTBOUND").then_some("PENDING");
        let result = sqlx::query(
            "INSERT OR IGNORE INTO messages
               (message_id, session_id, direction, text, sent_by_user_id, sent_by_username,
                timestamp, gateway_message_id, delivery_status)
             VALUES (?, ?, ?, ?, ?, (SELECT username FROM users WHERE user_id = ?), ?, ?, ?)",
        )
        .bind(&message_id)
        .bind(session_id)
        .bind(direction)
        .bind(text)
        .bind(sent_by_user_id)
        .bind(sent_by_user_id)
        .bind(format_timestamp(timestamp))
        .bind(gateway_message_id)
        .bind(delivery_status)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None); // duplicate — already processed
        }
        Ok(Some(message_id))
    }

    /// When the latest inbound message was received; None if there are none.
    pub async fn latest_inbound_at(&self) -> Result<Option<DateTime<Utc>>> {
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT CAST(MAX(timestamp) AS TEXT) FROM messages WHERE direction = 'INBOUND'",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(latest.as_deref().map(parse_timestamp))
    }

    /// True if an inbound message with this text, received from this number
    /// within `window` of `received_at`, is already stored. Conversations archived
    /// by `retire_contact` count too.
    pub async fn has_inbound_copy(
        &self,
        phone: &str,
        text: &str,
        received_at: DateTime<Utc>,
        window: TimeDelta,
    ) -> Result<bool> {
        // strftime also reads legacy timestamps.
        let found = sqlx::query_scalar(
            "SELECT EXISTS (
               SELECT 1 FROM messages m
               JOIN sessions s ON s.session_id = m.session_id
               WHERE (s.contact_phone = ?1
                      OR substr(s.contact_phone, 1, length(?1) + 4) = ?1 || '-old')
                 AND m.direction = 'INBOUND' AND m.text = ?2
                 AND abs(CAST(strftime('%s', m.timestamp) AS INTEGER) - ?3) <= ?4)",
        )
        .bind(phone)
        .bind(text)
        .bind(received_at.timestamp())
        .bind(window.num_seconds())
        .fetch_one(&self.pool)
        .await?;
        Ok(found)
    }

    /// Adds texts from a phone's message store, creating contacts as needed, and
    /// skips those already stored. Each stored message accounts for only one
    /// text, so quick repeats ("ok", "ok") are not lost. Atomic; existing
    /// messages are never changed.
    pub async fn import_texts(&self, texts: Vec<PhoneText>) -> Result<ImportResult> {
        let mut result = ImportResult::default();
        let mut by_phone: HashMap<String, Vec<PhoneText>> = HashMap::new();
        for text in texts {
            by_phone.entry(text.phone.clone()).or_default().push(text);
        }

        // Take the write lock up front, so nothing is stored between the
        // comparison and the inserts.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for (phone, texts) in by_phone {
            // strftime also reads legacy timestamps; archived conversations count too.
            let stored: Vec<(String, String, i64)> = sqlx::query_as(
                "SELECT m.direction, m.text, CAST(strftime('%s', m.timestamp) AS INTEGER)
                 FROM messages m
                 JOIN sessions s ON s.session_id = m.session_id
                 WHERE s.contact_phone = ?1
                    OR substr(s.contact_phone, 1, length(?1) + 4) = ?1 || '-old'",
            )
            .bind(&phone)
            .fetch_all(&mut *tx)
            .await?;

            let total = texts.len();
            let missing = missing_texts(texts, &stored);
            result.already_stored += total - missing.len();
            if missing.is_empty() {
                continue;
            }

            // The export does not say which SIM slot was used, so a new contact
            // gets its SIM from the next text received.
            let (contact, session) = resolve_contact(&mut tx, &phone, 0).await?;
            result.group_ids.insert(contact.group_id);
            for text in missing {
                sqlx::query(
                    "INSERT INTO messages
                       (message_id, session_id, direction, text, timestamp, delivery_status)
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(new_id())
                .bind(&session.session_id)
                .bind(direction(&text))
                .bind(&text.text)
                .bind(format_timestamp(text.at))
                .bind(text.delivery_status)
                .execute(&mut *tx)
                .await?;
                if text.inbound {
                    result.received += 1;
                } else {
                    result.sent += 1;
                }
            }
        }
        tx.commit().await?;
        Ok(result)
    }

    /// Records the outcome of handing a message to the gateway: "SENT" or
    /// "FAILED". Ignored if the gateway has already reported a later status.
    pub async fn set_dispatch_status(&self, message_id: &str, status: &str) -> Result<()> {
        sqlx::query(
            "UPDATE messages SET delivery_status = ?
             WHERE message_id = ? AND delivery_status = 'PENDING'",
        )
        .bind(status)
        .bind(message_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Records the gateway's report on an outbound message: "DELIVERED" or
    /// "FAILED". DELIVERED is final. Returns the message's session_id and
    /// sender's username, or None if nothing changed (unknown message, repeat).
    pub async fn set_delivery_report(
        &self,
        message_id: &str,
        status: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        Ok(sqlx::query_as(
            "UPDATE messages SET delivery_status = ?1
             WHERE message_id = ?2 AND direction = 'OUTBOUND'
               AND delivery_status IS NOT ?1 AND delivery_status IS NOT 'DELIVERED'
             RETURNING session_id, sent_by_username",
        )
        .bind(status)
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    // -------------------------------------------------------------------------
    // Contacts
    // -------------------------------------------------------------------------

    pub async fn get_contact_by_phone(&self, phone: &str) -> Result<Option<Contact>> {
        let row: Option<ContactRow> = sqlx::query_as(
            "SELECT name, group_id, assigned_sim FROM contacts WHERE contact_phone = ?",
        )
        .bind(phone)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(name, group_id, assigned_sim)| Contact {
            name,
            group_id,
            assigned_sim,
        }))
    }

    pub async fn rename_contact(&self, phone: &str, name: &str) -> Result<()> {
        sqlx::query("UPDATE contacts SET name = ? WHERE contact_phone = ?")
            .bind(name)
            .bind(phone)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn assign_contact(&self, phone: &str, group_id: &str) -> Result<()> {
        sqlx::query("UPDATE contacts SET group_id = ? WHERE contact_phone = ?")
            .bind(group_id)
            .bind(phone)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Archives the contact under phone+"-old" ("-old-2", "-old-3", ... if the
    /// number was retired before) with its sessions, the open one closed. Then
    /// creates a new unknown contact on the same SIM, and an OPEN session, for
    /// the same number. Returns the new session.
    /// Fails with ContactNotActive if the contact has no open session, i.e. it
    /// does not exist or is itself an archived contact.
    pub async fn retire_contact(&self, phone: &str) -> Result<Session> {
        let mut tx = self.pool.begin().await?;

        // Sessions are re-pointed before the contact is renamed, so FK checks
        // must wait until commit. Resets automatically when the tx ends.
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *tx)
            .await?;

        let closed = sqlx::query(
            "UPDATE sessions SET status = 'CLOSED' WHERE contact_phone = ? AND status = 'OPEN'",
        )
        .bind(phone)
        .execute(&mut *tx)
        .await?;
        if closed.rows_affected() == 0 {
            return Err(DbError::ContactNotActive);
        }

        let mut old_phone = format!("{phone}-old");
        let mut n = 1;
        while sqlx::query("SELECT 1 FROM contacts WHERE contact_phone = ?")
            .bind(&old_phone)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
        {
            n += 1;
            old_phone = format!("{phone}-old-{n}");
        }

        sqlx::query("UPDATE sessions SET contact_phone = ? WHERE contact_phone = ?")
            .bind(&old_phone)
            .bind(phone)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE contacts SET contact_phone = ? WHERE contact_phone = ?")
            .bind(&old_phone)
            .bind(phone)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO contacts (contact_phone, name, group_id, assigned_sim)
             SELECT ?, NULL, NULL, assigned_sim FROM contacts WHERE contact_phone = ?",
        )
        .bind(phone)
        .bind(&old_phone)
        .execute(&mut *tx)
        .await?;

        let session = Session {
            session_id: new_id(),
            contact_phone: phone.to_string(),
            status: "OPEN".to_string(),
        };
        sqlx::query(
            "INSERT INTO sessions (session_id, contact_phone, status) VALUES (?, ?, 'OPEN')",
        )
        .bind(&session.session_id)
        .bind(&session.contact_phone)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(session)
    }

    /// Creates a new contact and an OPEN session for an outbound conversation.
    /// Fails with ContactExists if the phone number is already in use.
    pub async fn start_outbound_session(
        &self,
        phone: &str,
        group_id: &str,
        name: &str,
    ) -> Result<Session> {
        let name = (!name.is_empty()).then_some(name);
        let session = Session {
            session_id: new_id(),
            contact_phone: phone.to_string(),
            status: "OPEN".to_string(),
        };
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO contacts (contact_phone, name, group_id, assigned_sim) VALUES (?, ?, ?, 0)
             ON CONFLICT (contact_phone) DO NOTHING",
        )
        .bind(phone)
        .bind(name)
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(DbError::ContactExists);
        }
        sqlx::query("INSERT INTO sessions (session_id, contact_phone, status) VALUES (?, ?, ?)")
            .bind(&session.session_id)
            .bind(&session.contact_phone)
            .bind(&session.status)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(session)
    }

    // -------------------------------------------------------------------------
    // Groups
    // -------------------------------------------------------------------------

    /// All groups ordered by name.
    pub async fn list_groups(&self) -> Result<Vec<Group>> {
        let rows: Vec<GroupRow> =
            sqlx::query_as("SELECT group_id, group_name FROM groups ORDER BY group_name")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(group_from_row).collect())
    }

    /// Groups the user has access to: all of them for global-access users,
    /// otherwise only those in the user's user_groups mapping.
    pub async fn list_groups_for_user(&self, user_id: &str) -> Result<Vec<Group>> {
        if let Some(user) = self.get_user_by_id(user_id).await?
            && user.has_global_access
        {
            return self.list_groups().await;
        }
        let rows: Vec<GroupRow> = sqlx::query_as(
            "SELECT g.group_id, g.group_name FROM groups g
             JOIN user_groups ug ON ug.group_id = g.group_id
             WHERE ug.user_id = ?
             ORDER BY g.group_name",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(group_from_row).collect())
    }

    /// User IDs of everyone who can see a group: all global-access users plus
    /// users mapped to the group. With no group, only global-access users (HR).
    pub async fn get_users_with_access_to_group(
        &self,
        group_id: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut user_ids: Vec<String> =
            sqlx::query_scalar("SELECT user_id FROM users WHERE has_global_access = 1")
                .fetch_all(&self.pool)
                .await?;

        let Some(group_id) = group_id else {
            return Ok(user_ids);
        };

        let members: Vec<String> =
            sqlx::query_scalar("SELECT user_id FROM user_groups WHERE group_id = ?")
                .bind(group_id)
                .fetch_all(&self.pool)
                .await?;
        let mut seen: HashSet<String> = user_ids.iter().cloned().collect();
        for id in members {
            if seen.insert(id.clone()) {
                user_ids.push(id);
            }
        }
        Ok(user_ids)
    }

    pub async fn create_group(&self, name: &str) -> Result<Group> {
        let group = Group {
            group_id: new_id(),
            group_name: name.to_string(),
        };
        sqlx::query("INSERT INTO groups (group_id, group_name) VALUES (?, ?)")
            .bind(&group.group_id)
            .bind(&group.group_name)
            .execute(&self.pool)
            .await?;
        Ok(group)
    }

    pub async fn rename_group(&self, group_id: &str, name: &str) -> Result<()> {
        sqlx::query("UPDATE groups SET group_name = ? WHERE group_id = ?")
            .bind(name)
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes a group and its user mappings. Refuses while contacts are assigned to it.
    pub async fn delete_group(&self, group_id: &str) -> Result<()> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM contacts WHERE group_id = ?")
            .bind(group_id)
            .fetch_one(&self.pool)
            .await?;
        if count > 0 {
            return Err(DbError::GroupNotEmpty(count));
        }

        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM user_groups WHERE group_id = ?")
            .bind(group_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM groups WHERE group_id = ?")
            .bind(group_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Admin
    // -------------------------------------------------------------------------

    /// All users with their assigned group IDs.
    pub async fn list_users_with_groups(&self) -> Result<Vec<UserWithGroups>> {
        let users: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT user_id, username, has_global_access FROM users ORDER BY username",
        )
        .fetch_all(&self.pool)
        .await?;
        let mappings: Vec<(String, String)> =
            sqlx::query_as("SELECT user_id, group_id FROM user_groups ORDER BY group_id")
                .fetch_all(&self.pool)
                .await?;

        let mut groups_by_user: HashMap<String, Vec<String>> = HashMap::new();
        for (user_id, group_id) in mappings {
            groups_by_user.entry(user_id).or_default().push(group_id);
        }

        Ok(users
            .into_iter()
            .map(|(user_id, username, ga)| UserWithGroups {
                group_ids: groups_by_user.remove(&user_id).unwrap_or_default(),
                user_id,
                username,
                has_global_access: ga != 0,
            })
            .collect())
    }

    /// Removes a user and their group mappings. Messages they sent are kept,
    /// still showing their username.
    pub async fn delete_user(&self, user_id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM user_groups WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE messages SET sent_by_user_id = NULL WHERE sent_by_user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM users WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Atomically replaces a user's has_global_access flag and group memberships.
    pub async fn set_user_permissions(
        &self,
        user_id: &str,
        group_ids: &[String],
        has_global_access: bool,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET has_global_access = ? WHERE user_id = ?")
            .bind(has_global_access as i64)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM user_groups WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        for group_id in group_ids {
            sqlx::query("INSERT INTO user_groups (user_id, group_id) VALUES (?, ?)")
                .bind(user_id)
                .bind(group_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// See `Db::resolve_inbound`. Call within a transaction.
async fn resolve_contact(
    conn: &mut SqliteConnection,
    phone: &str,
    sim: i64,
) -> Result<(Contact, Session)> {
    // Starting with a write takes the write lock up front.
    sqlx::query(
        "INSERT INTO contacts (contact_phone, name, group_id, assigned_sim) VALUES (?, NULL, NULL, ?)
         ON CONFLICT (contact_phone) DO UPDATE SET assigned_sim = excluded.assigned_sim
         WHERE contacts.assigned_sim = 0",
    )
    .bind(phone)
    .bind(sim)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO sessions (session_id, contact_phone, status) VALUES (?, ?, 'OPEN')
         ON CONFLICT (contact_phone) WHERE status = 'OPEN' DO NOTHING",
    )
    .bind(new_id())
    .bind(phone)
    .execute(&mut *conn)
    .await?;

    let (name, group_id, assigned_sim): ContactRow =
        sqlx::query_as("SELECT name, group_id, assigned_sim FROM contacts WHERE contact_phone = ?")
            .bind(phone)
            .fetch_one(&mut *conn)
            .await?;
    let session: SessionRow = sqlx::query_as(
        "SELECT session_id, contact_phone, status FROM sessions
         WHERE contact_phone = ? AND status = 'OPEN'",
    )
    .bind(phone)
    .fetch_one(&mut *conn)
    .await?;
    Ok((
        Contact {
            name,
            group_id,
            assigned_sim,
        },
        session_from_row(session),
    ))
}

fn direction(text: &PhoneText) -> &'static str {
    if text.inbound { "INBOUND" } else { "OUTBOUND" }
}

/// The texts of one contact that are not among the `stored` messages (direction,
/// text, Unix time), oldest first. Pairs up the closest times first.
fn missing_texts(mut texts: Vec<PhoneText>, stored: &[(String, String, i64)]) -> Vec<PhoneText> {
    texts.sort_by_key(|t| t.at); // stable
    // The same message twice in the file.
    let mut seen = HashSet::new();
    texts.retain(|t| seen.insert((t.inbound, t.text.clone(), t.at)));

    let mut stored_times: HashMap<(&str, &str), Vec<(usize, i64)>> = HashMap::new();
    for (i, (direction, text, at)) in stored.iter().enumerate() {
        let times = stored_times.entry((direction, text)).or_default();
        times.push((i, *at));
    }
    let mut pairs = Vec::new(); // (seconds apart, text, stored)
    for (t, text) in texts.iter().enumerate() {
        let Some(times) = stored_times.get(&(direction(text), text.text.as_str())) else {
            continue;
        };
        let latest = if text.inbound {
            IMPORT_WINDOW
        } else {
            IMPORT_SEND_DELAY
        };
        for &(s, stored_at) in times {
            let apart = [Some(text.at), text.network_at]
                .into_iter()
                .flatten()
                .map(|at| at.timestamp() - stored_at)
                .filter(|d| (-IMPORT_WINDOW.num_seconds()..=latest.num_seconds()).contains(d))
                .map(i64::abs)
                .min();
            if let Some(apart) = apart {
                pairs.push((apart, t, s));
            }
        }
    }
    pairs.sort_unstable();
    let mut text_found = vec![false; texts.len()];
    let mut stored_used = vec![false; stored.len()];
    for (_, t, s) in pairs {
        if !text_found[t] && !stored_used[s] {
            text_found[t] = true;
            stored_used[s] = true;
        }
    }
    let mut found = text_found.into_iter();
    texts.retain(|_| !found.next().unwrap_or(false));
    texts
}

fn session_from_row((session_id, contact_phone, status): SessionRow) -> Session {
    Session {
        session_id,
        contact_phone,
        status,
    }
}

fn group_from_row((group_id, group_name): GroupRow) -> Group {
    Group {
        group_id,
        group_name,
    }
}

/// Random 16-byte ID as 32 hex chars.
fn new_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// RFC 3339 in UTC with whole seconds, e.g. "2026-01-02T15:04:05Z".
/// This is the storage and wire format for every timestamp.
pub fn format_timestamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Parses a stored timestamp. Legacy rows were stored without a timezone as
/// "2006-01-02 15:04:05"; they are treated as UTC.
fn parse_timestamp(ts: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(ts)
        .map(|t| t.with_timezone(&Utc))
        .or_else(|_| NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").map(|t| t.and_utc()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> Db {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    #[test]
    fn timestamps_round_trip() {
        let t = parse_timestamp("2026-03-04T05:06:07Z");
        assert_eq!(format_timestamp(t), "2026-03-04T05:06:07Z");
        assert_eq!(
            format_timestamp(parse_timestamp("2026-03-04 05:06:07")),
            "2026-03-04T05:06:07Z"
        );
        assert_eq!(
            format_timestamp(parse_timestamp("2026-03-04T13:06:07+08:00")),
            "2026-03-04T05:06:07Z"
        );
    }

    #[tokio::test]
    async fn migrate_is_idempotent() {
        let db = test_db().await;
        db.migrate().await.unwrap();
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(count, MIGRATIONS.len() as i64);
    }

    #[tokio::test]
    async fn duplicate_gateway_message_is_ignored() {
        let db = test_db().await;
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        let now = Utc::now();
        let first = db
            .create_message(
                &session.session_id,
                "INBOUND",
                "hi",
                None,
                Some("gw-1"),
                now,
            )
            .await
            .unwrap();
        let second = db
            .create_message(
                &session.session_id,
                "INBOUND",
                "hi",
                None,
                Some("gw-1"),
                now,
            )
            .await
            .unwrap();
        assert!(first.is_some());
        assert!(second.is_none());
        assert_eq!(
            db.get_messages_by_session(&session.session_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn different_messages_may_share_a_gateway_id() {
        let db = test_db().await;
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        for text in ["first", "second"] {
            let stored = db
                .create_message(
                    &session.session_id,
                    "INBOUND",
                    text,
                    None,
                    Some("gw-1"),
                    Utc::now(),
                )
                .await
                .unwrap();
            assert!(stored.is_some(), "{text}");
        }
    }

    #[tokio::test]
    async fn latest_inbound_ignores_outbound() {
        let db = test_db().await;
        assert_eq!(db.latest_inbound_at().await.unwrap(), None);
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        for (direction, at) in [
            ("INBOUND", "2026-04-01 10:00:00"),
            ("INBOUND", "2026-03-01 10:00:00"),
            ("OUTBOUND", "2026-05-01 10:00:00"),
        ] {
            let at = parse_timestamp(at);
            db.create_message(&session.session_id, direction, "hi", None, None, at)
                .await
                .unwrap();
        }
        assert_eq!(
            db.latest_inbound_at().await.unwrap(),
            Some(parse_timestamp("2026-04-01 10:00:00"))
        );
    }

    #[tokio::test]
    async fn inbound_copies_are_found_by_number_text_and_time() {
        let db = test_db().await;
        let phone = "+639170000000";
        let (_, session) = db.resolve_inbound(phone, 1).await.unwrap();
        let at = parse_timestamp("2026-04-01 10:00:00");
        db.create_message(&session.session_id, "INBOUND", "hi", None, Some("gw-1"), at)
            .await
            .unwrap();
        let copy = async |phone: &str, text: &str, secs: i64| {
            let at = at + TimeDelta::seconds(secs);
            db.has_inbound_copy(phone, text, at, TimeDelta::minutes(2))
                .await
                .unwrap()
        };
        assert!(copy(phone, "hi", 0).await);
        assert!(copy(phone, "hi", 120).await);
        assert!(copy(phone, "hi", -120).await);
        assert!(!copy(phone, "hi", 121).await);
        assert!(!copy(phone, "hello", 0).await);
        assert!(!copy("+639170000001", "hi", 0).await);

        sqlx::query("UPDATE messages SET timestamp = '2026-04-01 10:00:00'")
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(copy(phone, "hi", 5).await, "legacy timestamp");

        db.retire_contact(phone).await.unwrap();
        assert!(copy(phone, "hi", 5).await, "archived conversation");
    }

    fn phone_text(inbound: bool, text: &str, at: DateTime<Utc>) -> PhoneText {
        PhoneText {
            phone: "+639170000000".to_string(),
            inbound,
            text: text.to_string(),
            at,
            network_at: None,
            delivery_status: (!inbound).then_some("SENT"),
        }
    }

    #[tokio::test]
    async fn import_adds_only_missing_texts_and_changes_nothing_else() {
        let db = test_db().await;
        let phone = "+639170000000";
        let user = db.create_user("maria", "x", true).await.unwrap();
        let (_, session) = db.resolve_inbound(phone, 2).await.unwrap();
        let id = &session.session_id;
        let at = parse_timestamp("2026-04-01 10:00:00");
        let secs = TimeDelta::seconds;
        for (direction, text, by) in [
            ("INBOUND", "ok", None),
            ("INBOUND", "phone was off", None),
            ("OUTBOUND", "hello", Some(user.as_str())),
        ] {
            db.create_message(id, direction, text, by, None, at)
                .await
                .unwrap();
        }
        let before = db.get_messages_by_session(id).await.unwrap();

        let mut delayed = phone_text(true, "phone was off", at + TimeDelta::hours(9));
        delayed.network_at = Some(at + secs(1));
        let texts = vec![
            phone_text(true, "ok", at - secs(30)), // a separate, earlier "ok"
            phone_text(true, "ok", at + secs(3)),
            phone_text(true, "ok", at + secs(3)), // twice in the file
            delayed,
            phone_text(false, "hello", at + TimeDelta::minutes(20)), // sent late
            phone_text(true, "hello", at),                           // other direction
            phone_text(false, "from the phone", at + secs(60)),
        ];
        let result = db.import_texts(texts.clone()).await.unwrap();
        assert_eq!((result.received, result.sent), (2, 1));
        assert_eq!(result.already_stored, 4);
        assert_eq!(result.group_ids, HashSet::from([None]));

        let after = db.get_messages_by_session(id).await.unwrap();
        assert_eq!(after.len(), before.len() + 3);
        for old in &before {
            let kept = after.iter().find(|m| m.message_id == old.message_id);
            assert_eq!(format!("{:?}", kept.unwrap()), format!("{old:?}"));
        }
        assert_eq!(after[0].text, "ok");
        assert_eq!(after[0].timestamp, at - secs(30));
        let sent = after.last().unwrap();
        assert_eq!(sent.text, "from the phone");
        assert_eq!(sent.delivery_status.as_deref(), Some("SENT"));

        let again = db.import_texts(texts.clone()).await.unwrap();
        assert_eq!((again.received, again.sent), (0, 0));
        assert_eq!(again.already_stored, 7);

        db.retire_contact(phone).await.unwrap();
        let archived = db.import_texts(texts).await.unwrap();
        assert_eq!(archived.already_stored, 7);
        let contact = db.get_contact_by_phone(phone).await.unwrap().unwrap();
        assert_eq!(contact.assigned_sim, 2);
    }

    #[tokio::test]
    async fn imported_contact_gets_its_sim_from_the_next_text() {
        let db = test_db().await;
        let phone = "+639170000000";
        db.import_texts(vec![phone_text(true, "hi", Utc::now())])
            .await
            .unwrap();
        let contact = db.get_contact_by_phone(phone).await.unwrap().unwrap();
        assert_eq!((contact.assigned_sim, contact.group_id), (0, None));
        let (contact, _) = db.resolve_inbound(phone, 2).await.unwrap();
        assert_eq!(contact.assigned_sim, 2);
    }

    #[tokio::test]
    async fn delivery_status_only_moves_forward() {
        let db = test_db().await;
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        let id = db
            .create_message(
                &session.session_id,
                "OUTBOUND",
                "hi",
                None,
                None,
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
        let status = || async {
            let messages = db.get_messages_by_session(&session.session_id).await;
            messages.unwrap()[0].delivery_status.clone().unwrap()
        };
        assert!(
            db.set_delivery_report(&id, "FAILED")
                .await
                .unwrap()
                .is_some()
        );
        db.set_dispatch_status(&id, "SENT").await.unwrap(); // lost the race
        assert_eq!(status().await, "FAILED");
        assert!(
            db.set_delivery_report(&id, "FAILED")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            db.set_delivery_report(&id, "DELIVERED")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            db.set_delivery_report(&id, "FAILED")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(status().await, "DELIVERED");
        assert!(
            db.set_delivery_report("?", "FAILED")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn retire_contact_archives_old_and_creates_fresh() {
        let db = test_db().await;
        let group = db.create_group("Welding").await.unwrap();
        let phone = "+639170000001";
        db.start_outbound_session(phone, &group.group_id, "Juan")
            .await
            .unwrap();

        let fresh = db.retire_contact(phone).await.unwrap();

        let old = db
            .get_contact_by_phone(&format!("{phone}-old"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.name.as_deref(), Some("Juan"));
        let new = db.get_contact_by_phone(phone).await.unwrap().unwrap();
        assert_eq!(new.name, None);
        assert_eq!(new.group_id, None);
        let open = db.get_open_session_by_phone(phone).await.unwrap().unwrap();
        assert_eq!(open.session_id, fresh.session_id);
        assert!(
            db.get_open_session_by_phone(&format!("{phone}-old"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn number_can_be_retired_repeatedly_and_keeps_its_sim() {
        let db = test_db().await;
        let phone = "+639170000001";
        db.resolve_inbound(phone, 2).await.unwrap();
        for _ in 0..3 {
            db.retire_contact(phone).await.unwrap();
        }
        for archived in ["-old", "-old-2", "-old-3"] {
            let old = db.get_contact_by_phone(&format!("{phone}{archived}")).await;
            assert!(old.unwrap().is_some(), "{archived}");
        }
        let fresh = db.get_contact_by_phone(phone).await.unwrap().unwrap();
        assert_eq!(fresh.assigned_sim, 2);
    }

    #[tokio::test]
    async fn retire_rejects_missing_and_archived_contacts() {
        let db = test_db().await;
        let phone = "+639170000001";
        db.resolve_inbound(phone, 1).await.unwrap();
        db.retire_contact(phone).await.unwrap();
        for phone in ["+630000000000", "+639170000001-old"] {
            assert!(matches!(
                db.retire_contact(phone).await,
                Err(DbError::ContactNotActive)
            ));
        }
        assert!(
            db.get_contact_by_phone("+630000000000")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn deleting_a_user_keeps_their_messages_and_name() {
        let db = test_db().await;
        let user = db.create_user("maria", "x", false).await.unwrap();
        let (_, session) = db.resolve_inbound("+639170000001", 1).await.unwrap();
        db.create_message(
            &session.session_id,
            "OUTBOUND",
            "hi",
            Some(&user),
            None,
            Utc::now(),
        )
        .await
        .unwrap();

        db.delete_user(&user).await.unwrap();

        assert!(db.get_user_by_id(&user).await.unwrap().is_none());
        let messages = db
            .get_messages_by_session(&session.session_id)
            .await
            .unwrap();
        assert_eq!(messages[0].sent_by_user_id, None);
        assert_eq!(messages[0].sent_by_username.as_deref(), Some("maria"));
        db.create_user("maria", "x", false).await.unwrap(); // name is free again
    }

    #[tokio::test]
    async fn migration_004_backfills_sender_names() {
        let db = Db::open_in_memory().await.unwrap();
        for (_, sql) in &MIGRATIONS[..3] {
            sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
        }
        sqlx::raw_sql(
            "INSERT INTO users VALUES ('u1', 'maria', 'x', 0);
             INSERT INTO contacts VALUES ('+63917', NULL, NULL, 1);
             INSERT INTO sessions VALUES ('s1', '+63917', 'OPEN');
             INSERT INTO messages (message_id, session_id, direction, text, sent_by_user_id, timestamp)
             VALUES ('m1', 's1', 'INBOUND', 'a', NULL, '2026-01-01T00:00:00Z'),
                    ('m2', 's1', 'OUTBOUND', 'b', 'u1', '2026-01-01T00:00:01Z');",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::raw_sql(MIGRATIONS[3].1)
            .execute(&db.pool)
            .await
            .unwrap();
        let messages = db.get_messages_by_session("s1").await.unwrap();
        assert_eq!(messages[0].sent_by_username, None);
        assert_eq!(messages[1].sent_by_username.as_deref(), Some("maria"));
        assert_eq!(messages[1].delivery_status, None);
    }

    #[tokio::test]
    async fn migration_005_merges_duplicate_open_sessions() {
        let db = Db::open_in_memory().await.unwrap();
        for (_, sql) in &MIGRATIONS[..4] {
            sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
        }
        sqlx::raw_sql(
            "INSERT INTO contacts VALUES ('+1', NULL, NULL, 1), ('+2', NULL, NULL, 1);
             INSERT INTO sessions VALUES ('old', '+1', 'CLOSED'), ('a', '+1', 'OPEN'),
                                         ('b', '+1', 'OPEN'), ('c', '+2', 'OPEN');
             INSERT INTO messages (message_id, session_id, direction, text) VALUES
                 ('1', 'old', 'INBOUND', ''), ('2', 'a', 'INBOUND', ''),
                 ('3', 'b', 'INBOUND', ''), ('4', 'c', 'INBOUND', '');",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::raw_sql(MIGRATIONS[4].1)
            .execute(&db.pool)
            .await
            .unwrap();
        for (id, count) in [("old", 1), ("a", 2), ("c", 1)] {
            assert_eq!(db.get_messages_by_session(id).await.unwrap().len(), count);
        }
        assert!(db.get_session_by_id("b").await.unwrap().is_none());
    }

    /// On disk, since the in-memory database has only one connection.
    #[tokio::test(flavor = "multi_thread")]
    async fn simultaneous_messages_from_a_new_number_share_a_session() {
        let dir = std::env::temp_dir().join(format!("stargate-db-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(dir.join("t.db").to_str().unwrap()).await.unwrap();
        db.migrate().await.unwrap();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { db.resolve_inbound("+639170000001", 1).await })
            })
            .collect();
        let mut ids = HashSet::new();
        for task in tasks {
            ids.insert(task.await.unwrap().unwrap().1.session_id);
        }
        db.pool.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(ids.len(), 1);
    }

    #[tokio::test]
    async fn access_follows_groups_and_global_flag() {
        let db = test_db().await;
        let welding = db.create_group("Welding").await.unwrap();
        let logistics = db.create_group("Logistics").await.unwrap();
        let hr = db.create_user("hr", "x", true).await.unwrap();
        let sup = db.create_user("sup", "x", false).await.unwrap();
        db.set_user_permissions(&sup, std::slice::from_ref(&welding.group_id), false)
            .await
            .unwrap();

        assert!(db.user_has_access(&hr, &logistics.group_id).await.unwrap());
        assert!(db.user_has_access(&sup, &welding.group_id).await.unwrap());
        assert!(!db.user_has_access(&sup, &logistics.group_id).await.unwrap());

        let welders = db
            .get_users_with_access_to_group(Some(&welding.group_id))
            .await
            .unwrap();
        assert_eq!(welders, [hr.clone(), sup.clone()]);
        assert_eq!(db.get_users_with_access_to_group(None).await.unwrap(), [hr]);

        let groups = db.list_groups_for_user(&sup).await.unwrap();
        assert_eq!(groups.len(), 1);
    }

    #[tokio::test]
    async fn delete_group_refuses_while_contacts_assigned() {
        let db = test_db().await;
        let group = db.create_group("Welding").await.unwrap();
        db.start_outbound_session("+639170000002", &group.group_id, "")
            .await
            .unwrap();
        assert!(matches!(
            db.delete_group(&group.group_id).await,
            Err(DbError::GroupNotEmpty(1))
        ));
    }
}
