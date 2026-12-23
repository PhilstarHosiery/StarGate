//! HTTP server for SMS Gate webhooks (inbound SMS, delivery reports), plus /healthz.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{any, post};
use chrono::{DateTime, TimeDelta, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use tracing::{error, info, warn};

use crate::db::{Db, DbError, format_timestamp};
use crate::grpc::StreamManager;
use crate::pb;
use crate::phone;

/// Webhooks whose X-Timestamp is further than this from now are rejected.
const MAX_CLOCK_SKEW_SECS: i64 = 5 * 60;

/// Inbound SMS older than this are retries or were resent from the phone's inbox.
/// SMS Gate gives a resent SMS a new ID, because it uses the time the phone got
/// it rather than the time the network did, so those are matched on number, text
/// and a time within this window instead.
const LATE: TimeDelta = TimeDelta::minutes(2);

#[derive(Clone)]
struct WebhookState {
    db: Db,
    streams: Arc<StreamManager>,
    /// HMAC-SHA256 signing key from SMS Gate → Settings → Webhooks.
    /// Empty skips signature verification (not recommended in production).
    secret: Arc<str>,
}

/// Top-level JSON body sent by SMS Gate.
#[derive(Deserialize, Default)]
#[serde(default)]
struct SmsGateEvent {
    event: Option<String>,
    payload: SmsGatePayload,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SmsGatePayload {
    message_id: Option<String>,
    sender: Option<String>,
    message: Option<String>,
    sim_number: Option<i64>,
    received_at: Option<String>,
    reason: Option<String>, // sms:failed only
}

pub fn router(db: Db, streams: Arc<StreamManager>, webhook_secret: String) -> Router {
    let state = WebhookState {
        db,
        streams,
        secret: webhook_secret.into(),
    };
    Router::new()
        .route("/webhook", post(handle_webhook))
        .route("/healthz", any(|| async { StatusCode::OK }))
        .with_state(state)
}

type Reply = (StatusCode, &'static str);

const OK: Reply = (StatusCode::OK, "");
const BAD_REQUEST: Reply = (StatusCode::BAD_REQUEST, "bad request");
const INTERNAL: Reply = (StatusCode::INTERNAL_SERVER_ERROR, "internal error");

async fn handle_webhook(State(st): State<WebhookState>, headers: HeaderMap, body: Bytes) -> Reply {
    if !st.secret.is_empty()
        && !verify_signature(&st.secret, &body, &headers, Utc::now().timestamp())
    {
        warn!("webhook: signature verification failed");
        return (StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let event: SmsGateEvent = match serde_json::from_slice(&body) {
        Ok(event) => event,
        Err(e) => {
            warn!(err = %e, "webhook: bad JSON body");
            return BAD_REQUEST;
        }
    };

    match event.event.as_deref() {
        Some("sms:received") => handle_received(&st, event.payload).await,
        Some("sms:delivered") => handle_report(&st, event.payload, "DELIVERED").await,
        Some("sms:failed") => handle_report(&st, event.payload, "FAILED").await,
        _ => OK,
    }
}

/// Updates an outbound message and tells everyone who can see it.
async fn handle_report(st: &WebhookState, payload: SmsGatePayload, status: &str) -> Reply {
    let message_id = payload.message_id.unwrap_or_default();
    let (session_id, sender) = match st.db.set_delivery_report(&message_id, status).await {
        Ok(Some(message)) => message,
        Ok(None) => return OK, // a repeat, or not sent by us
        Err(e) => {
            error!(err = %e, "webhook: SetDeliveryReport failed");
            return INTERNAL;
        }
    };
    if status == "FAILED" {
        warn!(message_id = %message_id, reason = ?payload.reason, "webhook: SMS not delivered");
    }

    let event = pb::MessageEvent {
        session_id,
        sender_type: "status".to_string(),
        sender_username: sender.unwrap_or_default(),
        delivery_status: status.to_string(),
        ..Default::default()
    };
    // The status is stored; clients that miss the event see it on reload.
    match users_with_access(&st.db, &event.session_id).await {
        Ok(targets) => st.streams.broadcast(&event, &targets, None),
        Err(e) => error!(err = %e, "webhook: users with access lookup failed"),
    }
    OK
}

async fn users_with_access(db: &Db, session_id: &str) -> Result<Vec<String>, DbError> {
    let Some(session) = db.get_session_by_id(session_id).await? else {
        return Ok(Vec::new());
    };
    let contact = db.get_contact_by_phone(&session.contact_phone).await?;
    let group_id = contact.and_then(|c| c.group_id);
    db.get_users_with_access_to_group(group_id.as_deref()).await
}

async fn handle_received(st: &WebhookState, payload: SmsGatePayload) -> Reply {
    let phone = payload.sender.unwrap_or_default();
    let message = payload.message.unwrap_or_default();
    let sim = payload.sim_number.unwrap_or_default().max(0);
    if phone.is_empty() || message.is_empty() {
        return (StatusCode::BAD_REQUEST, "missing sender or message");
    }

    info!(from = %phone, sim, "webhook: inbound SMS");

    let phone = match contact_phone(&st.db, phone).await {
        Ok(phone) => phone,
        Err(e) => {
            error!(err = %e, "webhook: GetContactByPhone failed");
            return INTERNAL;
        }
    };
    let (contact, session) = match st.db.resolve_inbound(&phone, sim).await {
        Ok(resolved) => resolved,
        Err(e) => {
            error!(err = %e, "webhook: ResolveInbound failed");
            return INTERNAL;
        }
    };

    // SMS Gate's receive time is authoritative; fall back to now if missing/malformed.
    let received_at = payload
        .received_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);

    let gateway_id = payload.message_id.filter(|id| !id.is_empty());
    if Utc::now() - received_at > LATE {
        match st
            .db
            .has_inbound_copy(&phone, &message, received_at, LATE)
            .await
        {
            Ok(false) => {}
            Ok(true) => {
                info!(gateway_id = ?gateway_id, "webhook: resent message already stored");
                return OK;
            }
            Err(e) => {
                error!(err = %e, "webhook: HasInboundCopy failed");
                return INTERNAL;
            }
        }
    }
    let stored = st
        .db
        .create_message(
            &session.session_id,
            "INBOUND",
            &message,
            None,
            gateway_id.as_deref(),
            received_at,
        )
        .await;
    match stored {
        Ok(Some(_)) => {}
        Ok(None) => {
            info!(gateway_id = ?gateway_id, "webhook: duplicate message ignored");
            return OK;
        }
        Err(e) => {
            error!(err = %e, "webhook: CreateMessage failed");
            return INTERNAL;
        }
    }

    match st
        .db
        .get_users_with_access_to_group(contact.group_id.as_deref())
        .await
    {
        // Don't fail the request — the message is stored; clients will see it on reload.
        Err(e) => error!(err = %e, "webhook: GetUsersWithAccessToGroup failed"),
        Ok(targets) => {
            let event = pb::MessageEvent {
                session_id: session.session_id,
                message_text: message,
                sender_type: "Contact".to_string(),
                timestamp: format_timestamp(received_at),
                sender_username: String::new(),
                delivery_status: String::new(),
            };
            st.streams.broadcast(&event, &targets, None);
        }
    }

    OK
}

/// The number a sender's contact is stored under: E.164 where possible. Short
/// codes and names ("GLOBE") are kept as they are, and so are numbers that
/// already have a contact from before normalization.
pub(super) async fn contact_phone(db: &Db, sender: String) -> Result<String, DbError> {
    match phone::normalize(&sender) {
        Some(phone) if phone != sender && db.get_contact_by_phone(&sender).await?.is_none() => {
            Ok(phone)
        }
        _ => Ok(sender),
    }
}

/// Checks X-Signature against HMAC-SHA256(secret, body + X-Timestamp) and
/// rejects requests whose X-Timestamp is more than 5 minutes from `now`.
fn verify_signature(secret: &str, body: &[u8], headers: &HeaderMap, now: i64) -> bool {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let ts_str = header("X-Timestamp");
    let signature = header("X-Signature");
    if ts_str.is_empty() || signature.is_empty() {
        return false;
    }

    let Ok(ts) = ts_str.parse::<i64>() else {
        return false;
    };
    let age = now.abs_diff(ts);
    if age > MAX_CLOCK_SKEW_SECS as u64 {
        warn!(age_secs = age, "webhook: stale timestamp rejected");
        return false;
    }

    let Ok(signature) = hex::decode(signature) else {
        return false;
    };
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    mac.update(ts_str.as_bytes());
    mac.verify_slice(&signature).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_headers(secret: &str, body: &[u8], ts: i64) -> HeaderMap {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        mac.update(ts.to_string().as_bytes());
        let mut headers = HeaderMap::new();
        headers.insert("X-Timestamp", ts.to_string().parse().unwrap());
        headers.insert(
            "X-Signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn valid_signature_is_accepted() {
        let headers = signed_headers("k", b"{}", 1_000_000);
        assert!(verify_signature("k", b"{}", &headers, 1_000_000 + 60));
    }

    #[test]
    fn tampered_body_wrong_key_or_stale_timestamp_is_rejected() {
        let headers = signed_headers("k", b"{}", 1_000_000);
        assert!(!verify_signature("k", b"{ }", &headers, 1_000_000));
        assert!(!verify_signature("other", b"{}", &headers, 1_000_000));
        assert!(!verify_signature("k", b"{}", &headers, 1_000_000 + 301));
        assert!(!verify_signature("k", b"{}", &HeaderMap::new(), 1_000_000));
    }

    #[tokio::test]
    async fn first_inbound_sms_pins_the_sim_of_an_outbound_contact() {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let phone = "+639170000000";
        let group = db.create_group("Welding").await.unwrap();
        db.start_outbound_session(phone, &group.group_id, "")
            .await
            .unwrap();
        let state = WebhookState {
            db: db.clone(),
            streams: Arc::new(StreamManager::new()),
            secret: "".into(),
        };
        for sim in [2, 1] {
            let body = format!(
                r#"{{"event":"sms:received","payload":{{"sender":"{phone}","message":"hi","simNumber":{sim}}}}}"#
            );
            let reply = handle_webhook(State(state.clone()), HeaderMap::new(), body.into()).await;
            assert_eq!(reply, OK);
            let contact = db.get_contact_by_phone(phone).await.unwrap().unwrap();
            assert_eq!(contact.assigned_sim, 2);
        }
    }

    #[tokio::test]
    async fn senders_are_normalized_unless_already_known() {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        db.resolve_inbound("09170000001", 1).await.unwrap();
        for (sender, want) in [
            ("09170000001", "09170000001"),
            ("09170000002", "+639170000002"),
            ("+639170000003", "+639170000003"),
            ("GLOBE", "GLOBE"),
            ("8080", "8080"),
        ] {
            assert_eq!(contact_phone(&db, sender.to_string()).await.unwrap(), want);
        }
    }

    #[tokio::test]
    async fn resent_sms_are_stored_once_but_quick_repeats_are_kept() {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let state = WebhookState {
            db: db.clone(),
            streams: Arc::new(StreamManager::new()),
            secret: "".into(),
        };
        let now = Utc::now();
        let old = now - TimeDelta::days(30);
        for (id, text, at) in [
            ("a", "old", old),
            ("b", "old", old + TimeDelta::seconds(4)), // same SMS, resent
            ("c", "old", old + TimeDelta::hours(1)),
            ("d", "ok", now),
            ("e", "ok", now + TimeDelta::seconds(1)), // sent twice
        ] {
            let body = format!(
                r#"{{"event":"sms:received","payload":{{"messageId":"{id}","sender":"+639170000000",
                    "message":"{text}","simNumber":1,"receivedAt":"{}"}}}}"#,
                at.to_rfc3339()
            );
            let reply = handle_webhook(State(state.clone()), HeaderMap::new(), body.into()).await;
            assert_eq!(reply, OK);
        }
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        let messages = db
            .get_messages_by_session(&session.session_id)
            .await
            .unwrap();
        let texts: Vec<_> = messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, ["old", "old", "ok", "ok"]);
    }

    #[tokio::test]
    async fn delivery_report_updates_the_message_and_is_broadcast_once() {
        use tokio_stream::StreamExt;

        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let hr = db.create_user("hr", "x", true).await.unwrap();
        let (_, session) = db.resolve_inbound("+639170000000", 1).await.unwrap();
        let id = db
            .create_message(
                &session.session_id,
                "OUTBOUND",
                "hi",
                Some(&hr),
                None,
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
        let streams = Arc::new(StreamManager::new());
        let mut inbox = streams.register(&hr, [1; 32]);
        let state = WebhookState {
            db,
            streams: streams.clone(),
            secret: "".into(),
        };
        let body = format!(
            r#"{{"event":"sms:failed","payload":{{"messageId":"{id}","recipient":"+639170000000",
                "simNumber":null,"failedAt":"2026-01-02T15:04:05.123+08:00","reason":"no signal"}}}}"#
        );
        for _ in 0..2 {
            let reply =
                handle_webhook(State(state.clone()), HeaderMap::new(), body.clone().into()).await;
            assert_eq!(reply, OK);
        }
        streams.close_all();
        let event = inbox.next().await.unwrap().unwrap();
        assert_eq!(event.session_id, session.session_id);
        assert_eq!(event.delivery_status, "FAILED");
        assert_eq!(event.sender_username, "hr");
        assert!(inbox.next().await.is_none());
    }

    #[test]
    fn sms_gate_payload_parses() {
        let event: SmsGateEvent = serde_json::from_str(
            r#"{"event":"sms:received","payload":{"messageId":"abc","sender":"+639170000000",
                "message":"hello","simNumber":2,"receivedAt":"2026-01-02T15:04:05.123+08:00"},
                "deviceId":"x"}"#,
        )
        .unwrap();
        assert_eq!(event.event.as_deref(), Some("sms:received"));
        assert_eq!(event.payload.sim_number, Some(2));
        assert_eq!(event.payload.sender.as_deref(), Some("+639170000000"));
    }
}
