use std::collections::HashSet;

use chrono::{DateTime, Utc};

/// A JavaFX operator who logs into the system.
#[derive(Debug, Clone)]
pub struct User {
    pub user_id: String,
    pub username: String,
    pub password_hash: String,
    pub has_global_access: bool,
}

/// Anyone who texts the system (employee, supplier, unknown).
/// Identified by phone number; name and group can be assigned later.
#[derive(Debug, Clone)]
pub struct Contact {
    pub name: Option<String>,
    pub group_id: Option<String>,
    pub assigned_sim: i64,
}

/// A category that Contacts belong to (e.g. "Welding").
#[derive(Debug, Clone)]
pub struct Group {
    pub group_id: String,
    pub group_name: String,
}

/// An ongoing conversation thread with a Contact.
#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: String,
    pub contact_phone: String,
    pub status: String, // "OPEN" | "CLOSED"
}

/// A User plus their assigned group IDs, used for admin display.
#[derive(Debug, Clone)]
pub struct UserWithGroups {
    pub user_id: String,
    pub username: String,
    pub has_global_access: bool,
    pub group_ids: Vec<String>,
}

/// A text from a phone's message store, to be imported.
#[derive(Debug, Clone, PartialEq)]
pub struct PhoneText {
    pub phone: String,
    pub inbound: bool,
    pub text: String,
    /// When the phone received or sent it.
    pub at: DateTime<Utc>,
    /// Inbound only: when the network got it, which can be much earlier than `at`.
    pub network_at: Option<DateTime<Utc>>,
    pub delivery_status: Option<&'static str>, // as in Message
}

/// What `Db::import_texts` did.
#[derive(Debug, Default)]
pub struct ImportResult {
    pub received: usize,
    pub sent: usize,
    pub already_stored: usize,
    /// Groups of the contacts that got new messages; None for unassigned ones.
    pub group_ids: HashSet<Option<String>>,
}

/// A single text sent or received within a Session.
#[derive(Debug, Clone)]
pub struct Message {
    pub message_id: String,
    pub session_id: String,
    pub direction: String, // "INBOUND" | "OUTBOUND"
    pub text: String,
    pub sent_by_user_id: Option<String>, // None if inbound or the user was deleted
    pub sent_by_username: Option<String>,
    pub timestamp: DateTime<Utc>,
    pub delivery_status: Option<String>, // "PENDING" | "SENT" | "DELIVERED" | "FAILED"; None if inbound or unknown
}
