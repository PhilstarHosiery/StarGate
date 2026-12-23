use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use tokio::sync::mpsc;
use tokio_stream::Stream;
use tonic::Status;
use tracing::{info, warn};

use super::auth::TokenHash;
use crate::pb::MessageEvent;

/// Events buffered per client before it is disconnected for not keeping up.
const STREAM_BUFFER: usize = 256;

type EventTx = mpsc::Sender<Result<MessageEvent, Status>>;

struct Connection {
    conn_id: u64,
    user_id: String,
    tx: EventTx,
}

/// Tracks active SubscribeToInbox streams, one per signed-in session: a user
/// may be signed in on several computers.
#[derive(Default)]
pub struct StreamManager {
    streams: Mutex<HashMap<TokenHash, Connection>>,
    next_id: AtomicU64,
}

impl StreamManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TokenHash, Connection>> {
        self.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers a stream for the user's session, replacing (and ending) any
    /// previous stream of that session. The stream unregisters itself when dropped.
    pub fn register(self: &Arc<Self>, user_id: &str, session: TokenHash) -> InboxStream {
        let (tx, rx) = mpsc::channel(STREAM_BUFFER);
        let conn_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(
            session,
            Connection {
                conn_id,
                user_id: user_id.to_string(),
                tx,
            },
        );
        info!(user_id = %user_id, "stream registered");
        InboxStream {
            rx,
            _registration: Registration {
                manager: self.clone(),
                user_id: user_id.to_string(),
                session,
                conn_id,
            },
        }
    }

    /// Removes the session's stream, unless it has since been replaced by a newer one.
    fn unregister(&self, session: &TokenHash, conn_id: u64) {
        let mut streams = self.lock();
        if streams.get(session).is_some_and(|c| c.conn_id == conn_id) {
            streams.remove(session);
        }
    }

    /// Sends event to every stream of the listed users, except the session that
    /// caused it. A client that cannot keep up is disconnected rather than left
    /// with a gap: it reconnects and reloads.
    pub fn broadcast(&self, event: &MessageEvent, user_ids: &[String], except: Option<TokenHash>) {
        self.lock().retain(|session, c| {
            if Some(*session) == except || !user_ids.contains(&c.user_id) {
                return true;
            }
            c.tx.try_send(Ok(event.clone()))
                .inspect_err(|e| warn!(user_id = %c.user_id, err = %e, "disconnecting slow client"))
                .is_ok()
        });
    }

    /// Ends the user's streams, except that of `keep` if given.
    pub fn close_user(&self, user_id: &str, keep: Option<TokenHash>) {
        self.lock()
            .retain(|session, c| c.user_id != user_id || Some(*session) == keep);
    }

    #[cfg(test)]
    pub fn connected_users(&self) -> Vec<String> {
        self.lock().values().map(|c| c.user_id.clone()).collect()
    }

    /// Ends every stream. Used on shutdown so the gRPC server can drain.
    pub fn close_all(&self) {
        self.lock().clear();
    }
}

/// The response stream for one SubscribeToInbox call.
pub struct InboxStream {
    rx: mpsc::Receiver<Result<MessageEvent, Status>>,
    _registration: Registration,
}

impl Stream for InboxStream {
    type Item = Result<MessageEvent, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().rx.poll_recv(cx)
    }
}

/// Unregisters the stream when tonic drops it (client disconnected).
struct Registration {
    manager: Arc<StreamManager>,
    user_id: String,
    session: TokenHash,
    conn_id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        info!(user_id = %self.user_id, "stream ended");
        self.manager.unregister(&self.session, self.conn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_stream::StreamExt;

    fn event(text: &str) -> MessageEvent {
        MessageEvent {
            message_text: text.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn broadcast_reaches_only_listed_users() {
        let mgr = Arc::new(StreamManager::new());
        let mut a = mgr.register("a", [1; 32]);
        let mut b = mgr.register("b", [2; 32]);

        mgr.broadcast(
            &event("hello"),
            &["a".to_string(), "nobody".to_string()],
            None,
        );
        mgr.close_all();

        assert_eq!(a.next().await.unwrap().unwrap().message_text, "hello");
        assert!(a.next().await.is_none());
        assert!(b.next().await.is_none());
    }

    #[tokio::test]
    async fn every_session_of_a_user_but_the_sender_gets_the_event() {
        let mgr = Arc::new(StreamManager::new());
        let mut pc1 = mgr.register("a", [1; 32]);
        let mut pc2 = mgr.register("a", [2; 32]);
        mgr.broadcast(&event("hi"), &["a".to_string()], Some([1; 32]));
        mgr.close_user("a", Some([1; 32]));
        assert_eq!(pc2.next().await.unwrap().unwrap().message_text, "hi");
        assert!(pc2.next().await.is_none());
        mgr.close_all();
        assert!(pc1.next().await.is_none());
    }

    #[tokio::test]
    async fn slow_client_is_disconnected() {
        let mgr = Arc::new(StreamManager::new());
        let mut slow = mgr.register("a", [1; 32]);
        for _ in 0..=STREAM_BUFFER {
            mgr.broadcast(&event("x"), &["a".to_string()], None);
        }
        let mut received = 0;
        while slow.next().await.is_some() {
            received += 1;
        }
        assert_eq!(received, STREAM_BUFFER);
    }

    #[tokio::test]
    async fn stale_stream_drop_keeps_newer_registration() {
        let mgr = Arc::new(StreamManager::new());
        let old = mgr.register("a", [1; 32]);
        let mut new = mgr.register("a", [1; 32]);
        drop(old);

        mgr.broadcast(&event("still here"), &["a".to_string()], None);
        mgr.close_all();
        assert_eq!(
            new.next().await.unwrap().unwrap().message_text,
            "still here"
        );
    }
}
