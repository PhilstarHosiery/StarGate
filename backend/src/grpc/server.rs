use std::collections::HashSet;
use std::fmt::Display;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status, Streaming};
use tracing::{error, info, warn};

use super::auth::{TokenHash, TokenStore, bearer_token, hash};
use super::streams::{InboxStream, StreamManager};
use crate::db::{Db, DbError, format_timestamp};
use crate::models::{Contact, Session, User};
use crate::password;
use crate::pb;
use crate::pb::star_gate_core_server::StarGateCore;
use crate::phone;
use crate::sms::OutboundClient;
use crate::sms::import::{self, ImportError};

type RpcResult<T> = Result<Response<T>, Status>;

const DUPLICATE_GROUP: &str = "a group with that name already exists";

/// Implements every RPC of the StarGateCore service.
pub struct StarGateService {
    db: Db,
    streams: Arc<StreamManager>,
    sms_out: Arc<OutboundClient>,
    tokens: TokenStore,
}

impl StarGateService {
    pub fn new(db: Db, streams: Arc<StreamManager>, sms_out: Arc<OutboundClient>) -> Self {
        Self {
            db,
            streams,
            sms_out,
            tokens: TokenStore::default(),
        }
    }

    /// The user whose session token is on the request. Loaded from the database
    /// every time, so permission changes and deletions apply immediately.
    async fn authenticate(&self, metadata: &MetadataMap) -> Result<User, Status> {
        let user_id = bearer_token(metadata)
            .and_then(|token| self.tokens.validate(token))
            .ok_or_else(|| Status::unauthenticated("not signed in or session expired"))?;
        self.db
            .get_user_by_id(&user_id)
            .await
            .map_err(|e| internal("authenticate", e))?
            .ok_or_else(|| Status::unauthenticated("user no longer exists"))
    }

    /// Like `authenticate`, but PermissionDenied unless the user has global access.
    async fn authenticate_admin(&self, metadata: &MetadataMap) -> Result<User, Status> {
        let user = self.authenticate(metadata).await?;
        if !user.has_global_access {
            return Err(Status::permission_denied("global access required"));
        }
        Ok(user)
    }

    /// Loads a contact the caller may see: any contact for global-access users,
    /// otherwise only those in the caller's groups (never unassigned ones).
    async fn accessible_contact(&self, caller: &User, phone: &str) -> Result<Contact, Status> {
        let contact = self
            .db
            .get_contact_by_phone(phone)
            .await
            .map_err(|e| internal("accessible_contact", e))?;
        if caller.has_global_access {
            return contact.ok_or_else(|| Status::not_found("contact not found"));
        }
        // Same answer for missing contacts, so callers can't probe for numbers.
        let denied = || Status::permission_denied("no access to this contact");
        let contact = contact.ok_or_else(denied)?;
        let group_id = contact.group_id.as_deref().ok_or_else(denied)?;
        if !self
            .db
            .user_has_access(&caller.user_id, group_id)
            .await
            .map_err(|e| internal("accessible_contact", e))?
        {
            return Err(denied());
        }
        Ok(contact)
    }

    /// Loads a session, and its contact, that the caller may see.
    async fn accessible_session(
        &self,
        caller: &User,
        session_id: &str,
    ) -> Result<(Session, Contact), Status> {
        let session = self
            .db
            .get_session_by_id(session_id)
            .await
            .map_err(|e| internal("accessible_session", e))?
            .ok_or_else(|| Status::not_found(format!("session {session_id:?} not found")))?;
        let contact = self
            .accessible_contact(caller, &session.contact_phone)
            .await?;
        Ok((session, contact))
    }

    /// Reads an uploaded export, stores what is missing and makes the clients
    /// that can see it reload: there may be far too many texts to push.
    async fn import(
        &self,
        caller: &User,
        mut chunks: impl Stream<Item = Result<pb::ImportChunk, Status>> + Unpin,
    ) -> Result<pb::ImportResponse, Status> {
        let mut export = import::Parser::default();
        while let Some(chunk) = chunks.next().await {
            if let Err(e) = export.push(&chunk?.data) {
                return import_failed(e);
            }
        }
        let (result, not_supported) = match export.finish(&self.db).await {
            Ok(done) => done,
            Err(e) => return import_failed(e),
        };
        info!(
            received = result.received, sent = result.sent,
            already_stored = result.already_stored, not_supported,
            by = %caller.user_id, "admin: ImportMessages"
        );

        // The texts are stored; clients that are missed see them on reload.
        let mut viewers = HashSet::new();
        for group_id in &result.group_ids {
            match self
                .db
                .get_users_with_access_to_group(group_id.as_deref())
                .await
            {
                Ok(users) => viewers.extend(users),
                Err(e) => error!(err = %e, "ImportMessages: users with access lookup failed"),
            }
        }
        for user_id in &viewers {
            self.streams.close_user(user_id, None);
        }

        let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        Ok(pb::ImportResponse {
            success: true,
            error_message: String::new(),
            added_received: count(result.received),
            added_sent: count(result.sent),
            already_stored: count(result.already_stored),
            not_supported: count(not_supported),
        })
    }

    /// The IDs of a contact's sessions, for `notify_changed`.
    async fn sessions_of(&self, phone: &str) -> Vec<String> {
        self.db
            .get_session_ids_by_phone(phone)
            .await
            .inspect_err(|e| warn!(err = %e, "sessions_of: lookup failed"))
            .unwrap_or_default()
    }

    /// Tells everyone with access to one of the groups (None: unassigned) to
    /// fetch these sessions again, except the client that made the change if
    /// given. The change is stored already, so failures are only logged.
    async fn notify_changed(
        &self,
        session_ids: &[String],
        group_ids: &[Option<String>],
        except: Option<TokenHash>,
    ) {
        let mut targets = Vec::new();
        for group_id in group_ids {
            match self
                .db
                .get_users_with_access_to_group(group_id.as_deref())
                .await
            {
                Ok(users) => targets.extend(users),
                Err(e) => warn!(err = %e, "notify_changed: users with access lookup failed"),
            }
        }
        for session_id in session_ids {
            let event = pb::MessageEvent {
                session_id: session_id.clone(),
                sender_type: "system".to_string(),
                ..Default::default()
            };
            self.streams.broadcast(&event, &targets, except);
        }
    }

    /// Builds the wire session, resolving the contact's group and name.
    async fn chat_session(&self, session: Session, op: &str) -> pb::ChatSession {
        let contact = match self.db.get_contact_by_phone(&session.contact_phone).await {
            Ok(contact) => contact,
            Err(e) => {
                warn!(phone = %session.contact_phone, err = %e, "{op}: contact lookup failed");
                None
            }
        };
        let (group_id, contact_name) = contact
            .map(|c| (c.group_id.unwrap_or_default(), c.name.unwrap_or_default()))
            .unwrap_or_default();
        pb::ChatSession {
            session_id: session.session_id,
            contact_phone: session.contact_phone,
            group_id,
            status: session.status,
            contact_name,
        }
    }
}

/// Identifies the signed-in session a request belongs to.
fn session_of(metadata: &MetadataMap) -> Option<TokenHash> {
    bearer_token(metadata).map(hash)
}

/// Logs the underlying error and returns an opaque Internal status.
fn internal(op: &str, err: impl Display) -> Status {
    error!(err = %err, "{op}: error");
    Status::internal("internal error")
}

fn ok() -> pb::ActionResponse {
    pb::ActionResponse {
        success: true,
        error_message: String::new(),
    }
}

fn import_failed(e: ImportError) -> Result<pb::ImportResponse, Status> {
    match e {
        ImportError::Db(e) => Err(internal("ImportMessages", e)),
        e => Ok(pb::ImportResponse {
            error_message: e.to_string(),
            ..Default::default()
        }),
    }
}

fn fail(msg: impl Into<String>) -> pb::ActionResponse {
    pb::ActionResponse {
        success: false,
        error_message: msg.into(),
    }
}

#[tonic::async_trait]
impl StarGateCore for StarGateService {
    /// Validates username/password and returns the user's ID on success.
    async fn login(&self, request: Request<pb::LoginRequest>) -> RpcResult<pb::LoginResponse> {
        let req = request.into_inner();
        let failure = |msg: &str| {
            Ok(Response::new(pb::LoginResponse {
                success: false,
                error_message: msg.to_string(),
                ..Default::default()
            }))
        };
        if req.username.is_empty() || req.password.is_empty() {
            return failure("username and password are required");
        }

        let user = match self.db.get_user_by_username(&req.username).await {
            Ok(Some(user)) => user,
            Ok(None) => return failure("invalid credentials"),
            Err(e) => return Err(internal("Login", e)),
        };
        if !password::verify(req.password, user.password_hash).await {
            return failure("invalid credentials");
        }

        let session_token = self.tokens.issue(&user.user_id);
        info!(user_id = %user.user_id, username = %user.username, "Login: success");
        Ok(Response::new(pb::LoginResponse {
            success: true,
            user_id: user.user_id,
            error_message: String::new(),
            has_global_access: user.has_global_access,
            session_token,
        }))
    }

    /// Verifies the current password and replaces it with a new bcrypt hash.
    async fn change_password(
        &self,
        request: Request<pb::ChangePasswordRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let current = session_of(request.metadata());
        let req = request.into_inner();
        if req.current_password.is_empty() || req.new_password.is_empty() {
            return Ok(Response::new(fail("current and new password are required")));
        }
        if !password::verify(req.current_password, caller.password_hash).await {
            return Ok(Response::new(fail("current password is incorrect")));
        }
        let hash = password::hash(req.new_password)
            .await
            .map_err(|e| internal("ChangePassword", e))?;
        self.db
            .update_password_hash(&caller.user_id, &hash)
            .await
            .map_err(|e| internal("ChangePassword", e))?;
        // Sign out everywhere else, in case the old password was compromised.
        self.tokens.revoke_user(&caller.user_id, current);
        self.streams.close_user(&caller.user_id, current);
        info!(user_id = %caller.user_id, "ChangePassword: success");
        Ok(Response::new(ok()))
    }

    type SubscribeToInboxStream = InboxStream;

    /// Registers the caller's stream; events flow until the client disconnects.
    async fn subscribe_to_inbox(
        &self,
        request: Request<pb::Empty>,
    ) -> RpcResult<Self::SubscribeToInboxStream> {
        let caller = self.authenticate(request.metadata()).await?;
        let session = session_of(request.metadata())
            .ok_or_else(|| Status::unauthenticated("not signed in"))?;
        Ok(Response::new(
            self.streams.register(&caller.user_id, session),
        ))
    }

    /// All sessions the user has permission to see.
    async fn get_sessions(&self, request: Request<pb::Empty>) -> RpcResult<pb::SessionsResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let sessions = self
            .db
            .get_sessions_by_user_access(&caller.user_id)
            .await
            .map_err(|e| internal("GetSessions", e))?;

        let mut out = Vec::with_capacity(sessions.len());
        for session in sessions {
            out.push(self.chat_session(session, "GetSessions").await);
        }
        Ok(Response::new(pb::SessionsResponse { sessions: out }))
    }

    async fn get_session(
        &self,
        request: Request<pb::SessionRequest>,
    ) -> RpcResult<pb::ChatSession> {
        let caller = self.authenticate(request.metadata()).await?;
        let req = request.into_inner();
        let (session, _) = self.accessible_session(&caller, &req.session_id).await?;
        Ok(Response::new(
            self.chat_session(session, "GetSession").await,
        ))
    }

    async fn get_messages(
        &self,
        request: Request<pb::SessionRequest>,
    ) -> RpcResult<pb::MessagesResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let req = request.into_inner();
        self.accessible_session(&caller, &req.session_id).await?;
        let messages = self
            .db
            .get_messages_by_session(&req.session_id)
            .await
            .map_err(|e| internal("GetMessages", e))?;

        let messages = messages
            .into_iter()
            .map(|m| pb::Message {
                message_id: m.message_id,
                session_id: m.session_id,
                direction: m.direction,
                text: m.text,
                sent_by_user_id: m.sent_by_user_id.unwrap_or_default(),
                timestamp: format_timestamp(m.timestamp),
                sent_by_username: m.sent_by_username.unwrap_or_default(),
                delivery_status: m.delivery_status.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(pb::MessagesResponse { messages }))
    }

    /// Stores an outbound message, sends it via the SMS gateway on the
    /// contact's sticky SIM, and broadcasts it to the other users who can see it.
    /// A message the gateway did not accept stays in the history as FAILED.
    async fn send_reply(
        &self,
        request: Request<pb::ReplyRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let sender = session_of(request.metadata());
        let req = request.into_inner();
        if req.session_id.is_empty() || req.message_text.is_empty() {
            return Ok(Response::new(fail(
                "session_id and message_text are required",
            )));
        }

        let (session, contact) = self.accessible_session(&caller, &req.session_id).await?;

        if session.status != "OPEN" {
            return Ok(Response::new(fail("this conversation is closed")));
        }

        let now = Utc::now();
        let message_id = self
            .db
            .create_message(
                &req.session_id,
                "OUTBOUND",
                &req.message_text,
                Some(&caller.user_id),
                None,
                now,
            )
            .await
            .map_err(|e| internal("SendReply: CreateMessage", e))?
            .ok_or_else(|| internal("SendReply: CreateMessage", "message was not stored"))?;

        let sent = self
            .sms_out
            .send(
                &message_id,
                &session.contact_phone,
                contact.assigned_sim,
                &req.message_text,
            )
            .await;
        let status = if sent.is_ok() { "SENT" } else { "FAILED" };
        if let Err(e) = self.db.set_dispatch_status(&message_id, status).await {
            // The row stays PENDING; the caller still learns the real outcome.
            error!(err = %e, message_id = %message_id, status, "SendReply: SetDispatchStatus failed");
        }
        if let Err(e) = sent {
            error!(err = %format!("{e:#}"), phone = %session.contact_phone, "SendReply: SMS dispatch failed");
            return Ok(Response::new(fail(format!("SMS dispatch failed: {e:#}"))));
        }

        match self
            .db
            .get_users_with_access_to_group(contact.group_id.as_deref())
            .await
        {
            Err(e) => warn!(err = %e, "SendReply: GetUsersWithAccessToGroup failed"),
            Ok(targets) => {
                let event = pb::MessageEvent {
                    session_id: req.session_id.clone(),
                    message_text: req.message_text.clone(),
                    sender_type: caller.user_id.clone(),
                    timestamp: format_timestamp(now),
                    sender_username: caller.username.clone(),
                    delivery_status: String::new(),
                };
                self.streams.broadcast(&event, &targets, sender);
            }
        }

        Ok(Response::new(ok()))
    }

    /// Archives a contact whose number was reassigned and returns a fresh session.
    async fn retire_contact(
        &self,
        request: Request<pb::RetireRequest>,
    ) -> RpcResult<pb::ChatSession> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let caller_session = session_of(request.metadata());
        let req = request.into_inner();
        if req.contact_phone.is_empty() {
            return Err(Status::invalid_argument("contact_phone is required"));
        }
        // Afterwards they belong to the archived contact, which keeps the group.
        let old_sessions = self.sessions_of(&req.contact_phone).await;
        let old_group = self
            .db
            .get_contact_by_phone(&req.contact_phone)
            .await
            .map_err(|e| internal("RetireContact", e))?
            .and_then(|c| c.group_id);
        let session = self
            .db
            .retire_contact(&req.contact_phone)
            .await
            .map_err(|e| match e {
                DbError::ContactNotActive => Status::not_found(e.to_string()),
                e => internal("RetireContact", e),
            })?;
        info!(phone = %req.contact_phone, by = %caller.user_id, "RetireContact: success");
        self.notify_changed(&old_sessions, &[old_group], caller_session)
            .await;
        self.notify_changed(
            std::slice::from_ref(&session.session_id),
            &[None],
            caller_session,
        )
        .await;
        Ok(Response::new(pb::ChatSession {
            session_id: session.session_id,
            contact_phone: session.contact_phone,
            group_id: String::new(),
            status: session.status,
            contact_name: String::new(),
        }))
    }

    async fn rename_contact(
        &self,
        request: Request<pb::RenameRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let req = request.into_inner();
        if req.contact_phone.is_empty() || req.name.is_empty() {
            return Ok(Response::new(fail("contact_phone and name are required")));
        }
        let contact = self.accessible_contact(&caller, &req.contact_phone).await?;
        self.db
            .rename_contact(&req.contact_phone, &req.name)
            .await
            .map_err(|e| internal("RenameContact", e))?;
        let sessions = self.sessions_of(&req.contact_phone).await;
        self.notify_changed(&sessions, &[contact.group_id], None)
            .await;
        Ok(Response::new(ok()))
    }

    /// Moves a contact to a group and tells everyone who can, or could, see it.
    async fn assign_contact(
        &self,
        request: Request<pb::AssignRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if req.contact_phone.is_empty() || req.group_id.is_empty() {
            return Ok(Response::new(fail(
                "contact_phone and group_id are required",
            )));
        }
        let contact = self
            .db
            .get_contact_by_phone(&req.contact_phone)
            .await
            .map_err(|e| internal("AssignContact", e))?;
        self.db
            .assign_contact(&req.contact_phone, &req.group_id)
            .await
            .map_err(|e| internal("AssignContact", e))?;

        info!(phone = %req.contact_phone, group_id = %req.group_id, by = %caller.user_id, "AssignContact: success");

        // Those who can no longer see it are told too, so that they drop it.
        let old_group = contact.and_then(|c| c.group_id);
        let sessions = self.sessions_of(&req.contact_phone).await;
        self.notify_changed(&sessions, &[old_group, Some(req.group_id)], None)
            .await;

        Ok(Response::new(ok()))
    }

    /// Groups accessible to the user (all of them for HR).
    async fn list_groups(&self, request: Request<pb::Empty>) -> RpcResult<pb::GroupsResponse> {
        let caller = self.authenticate(request.metadata()).await?;
        let groups = self
            .db
            .list_groups_for_user(&caller.user_id)
            .await
            .map_err(|e| internal("ListGroups", e))?;
        Ok(Response::new(pb::GroupsResponse {
            groups: groups
                .into_iter()
                .map(|g| pb::Group {
                    id: g.group_id,
                    name: g.group_name,
                })
                .collect(),
        }))
    }

    /// Creates a new contact and OPEN session for an outbound conversation.
    async fn create_session(
        &self,
        request: Request<pb::CreateSessionRequest>,
    ) -> RpcResult<pb::ChatSession> {
        let caller = self.authenticate(request.metadata()).await?;
        let caller_session = session_of(request.metadata());
        let req = request.into_inner();
        if req.phone_number.is_empty() || req.group_id.is_empty() {
            return Err(Status::invalid_argument(
                "phone_number and group_id are required",
            ));
        }
        let phone = phone::normalize(&req.phone_number).ok_or_else(|| {
            Status::invalid_argument("enter a full number, like 09171234567 or +639171234567")
        })?;
        let allowed = self
            .db
            .user_has_access(&caller.user_id, &req.group_id)
            .await
            .map_err(|e| internal("CreateSession: UserHasAccess", e))?;
        if !allowed {
            return Err(Status::permission_denied("no access to the selected group"));
        }

        let session = match self
            .db
            .start_outbound_session(&phone, &req.group_id, &req.contact_name)
            .await
        {
            Ok(session) => session,
            Err(DbError::ContactExists) => {
                return Err(Status::already_exists(
                    "a contact with that number already exists",
                ));
            }
            Err(e) => return Err(internal("CreateSession", e)),
        };
        self.notify_changed(
            std::slice::from_ref(&session.session_id),
            &[Some(req.group_id.clone())],
            caller_session,
        )
        .await;
        Ok(Response::new(pb::ChatSession {
            session_id: session.session_id,
            contact_phone: session.contact_phone,
            group_id: req.group_id,
            status: session.status,
            contact_name: req.contact_name,
        }))
    }

    // -------------------------------------------------------------------------
    // Admin RPCs — require global access
    // -------------------------------------------------------------------------

    async fn list_users(&self, request: Request<pb::Empty>) -> RpcResult<pb::UsersResponse> {
        self.authenticate_admin(request.metadata()).await?;
        let users = self
            .db
            .list_users_with_groups()
            .await
            .map_err(|e| internal("ListUsers", e))?;
        Ok(Response::new(pb::UsersResponse {
            users: users
                .into_iter()
                .map(|u| pb::UserInfo {
                    user_id: u.user_id,
                    username: u.username,
                    has_global_access: u.has_global_access,
                    group_ids: u.group_ids,
                })
                .collect(),
        }))
    }

    async fn create_user(
        &self,
        request: Request<pb::CreateUserRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if req.username.is_empty() || req.password.is_empty() {
            return Ok(Response::new(fail("username and password are required")));
        }
        let hash = password::hash(req.password)
            .await
            .map_err(|e| internal("CreateUser", e))?;
        if let Err(e) = self
            .db
            .create_user(&req.username, &hash, req.has_global_access)
            .await
        {
            if e.is_duplicate() {
                return Ok(Response::new(fail("that username is already taken")));
            }
            error!(err = %e, "CreateUser: db error");
            return Ok(Response::new(fail(format!("could not create user: {e}"))));
        }
        info!(username = %req.username, by = %caller.user_id, "admin: CreateUser");
        Ok(Response::new(ok()))
    }

    async fn delete_user(
        &self,
        request: Request<pb::DeleteUserRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if req.user_id == caller.user_id {
            return Ok(Response::new(fail("cannot delete your own account")));
        }
        self.db
            .delete_user(&req.user_id)
            .await
            .map_err(|e| internal("DeleteUser", e))?;
        self.tokens.revoke_user(&req.user_id, None);
        self.streams.close_user(&req.user_id, None);
        info!(user_id = %req.user_id, by = %caller.user_id, "admin: DeleteUser");
        Ok(Response::new(ok()))
    }

    async fn create_group(&self, request: Request<pb::CreateGroupRequest>) -> RpcResult<pb::Group> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let group = self.db.create_group(&req.name).await.map_err(|e| {
            if e.is_duplicate() {
                Status::already_exists(DUPLICATE_GROUP)
            } else {
                internal("CreateGroup", e)
            }
        })?;
        info!(name = %req.name, by = %caller.user_id, "admin: CreateGroup");
        Ok(Response::new(pb::Group {
            id: group.group_id,
            name: group.group_name,
        }))
    }

    async fn rename_group(
        &self,
        request: Request<pb::RenameGroupRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if req.group_id.is_empty() || req.new_name.is_empty() {
            return Ok(Response::new(fail("group_id and new_name are required")));
        }
        match self.db.rename_group(&req.group_id, &req.new_name).await {
            Err(e) if e.is_duplicate() => return Ok(Response::new(fail(DUPLICATE_GROUP))),
            result => result.map_err(|e| internal("RenameGroup", e))?,
        }
        info!(group_id = %req.group_id, new_name = %req.new_name, by = %caller.user_id, "admin: RenameGroup");
        Ok(Response::new(ok()))
    }

    async fn delete_group(
        &self,
        request: Request<pb::DeleteGroupRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        if let Err(e) = self.db.delete_group(&req.group_id).await {
            error!(err = %e, "DeleteGroup: db error");
            return Ok(Response::new(fail(e.to_string())));
        }
        info!(group_id = %req.group_id, by = %caller.user_id, "admin: DeleteGroup");
        Ok(Response::new(ok()))
    }

    async fn get_latest_inbound(
        &self,
        request: Request<pb::Empty>,
    ) -> RpcResult<pb::LatestInboundResponse> {
        self.authenticate_admin(request.metadata()).await?;
        let latest = self
            .db
            .latest_inbound_at()
            .await
            .map_err(|e| internal("GetLatestInbound", e))?;
        Ok(Response::new(pb::LatestInboundResponse {
            timestamp: latest.map(format_timestamp).unwrap_or_default(),
        }))
    }

    async fn resend_inbox(
        &self,
        request: Request<pb::ResendInboxRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        let parse = |s: &str| {
            DateTime::parse_from_rfc3339(s)
                .map(|t| t.with_timezone(&Utc))
                .map_err(|_| Status::invalid_argument("since and until must be ISO 8601 times"))
        };
        let (since, until) = (parse(&req.since)?, parse(&req.until)?);
        if since >= until {
            return Ok(Response::new(fail("The start must be before the end.")));
        }
        if let Err(e) = self.sms_out.export_inbox(since, until).await {
            error!(err = %format!("{e:#}"), "ResendInbox: gateway error");
            return Ok(Response::new(fail(
                "The gateway phone did not confirm. Check that it is online and SMS Gate is \
                 running. Texts may still arrive; trying again is safe.",
            )));
        }
        info!(%since, %until, by = %caller.user_id, "admin: ResendInbox");
        Ok(Response::new(ok()))
    }

    async fn import_messages(
        &self,
        request: Request<Streaming<pb::ImportChunk>>,
    ) -> RpcResult<pb::ImportResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let response = self.import(&caller, request.into_inner()).await?;
        Ok(Response::new(response))
    }

    async fn set_user_permissions(
        &self,
        request: Request<pb::SetPermissionsRequest>,
    ) -> RpcResult<pb::ActionResponse> {
        let caller = self.authenticate_admin(request.metadata()).await?;
        let req = request.into_inner();
        // Also guarantees that at least one admin always remains.
        if req.user_id == caller.user_id && !req.has_global_access {
            return Ok(Response::new(fail("cannot remove your own global access")));
        }
        self.db
            .set_user_permissions(&req.user_id, &req.group_ids, req.has_global_access)
            .await
            .map_err(|e| internal("SetUserPermissions", e))?;
        info!(user_id = %req.user_id, by = %caller.user_id, "admin: SetUserPermissions");
        Ok(Response::new(ok()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SmsConfig;
    use tonic::Code;

    const WELDER: &str = "+639170000001"; // contact in Welding
    const UNKNOWN: &str = "+639170000002"; // contact with no group

    struct Fixture {
        svc: StarGateService,
        hr: String,         // tokens
        welding: String,    // supervisor with access to Welding
        logistics: String,  // supervisor with access to Logistics
        welding_id: String, // group
        welder_session: String,
        unknown_session: String,
    }

    async fn fixture() -> Fixture {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let welding = db.create_group("Welding").await.unwrap().group_id;
        let logistics = db.create_group("Logistics").await.unwrap().group_id;
        let hr = db.create_user("hr", "x", true).await.unwrap();
        let w = db.create_user("w", "x", false).await.unwrap();
        let l = db.create_user("l", "x", false).await.unwrap();
        db.set_user_permissions(&w, std::slice::from_ref(&welding), false)
            .await
            .unwrap();
        db.set_user_permissions(&l, std::slice::from_ref(&logistics), false)
            .await
            .unwrap();
        let welder_session = db
            .start_outbound_session(WELDER, &welding, "Juan")
            .await
            .unwrap()
            .session_id;
        let (_, unknown) = db.resolve_inbound(UNKNOWN, 1).await.unwrap();
        let unknown_session = unknown.session_id;

        let sms = OutboundClient::new(&SmsConfig::default()).unwrap();
        let svc = StarGateService::new(db, Arc::new(StreamManager::new()), Arc::new(sms));
        Fixture {
            hr: svc.tokens.issue(&hr),
            welding: svc.tokens.issue(&w),
            logistics: svc.tokens.issue(&l),
            welding_id: welding,
            welder_session,
            unknown_session,
            svc,
        }
    }

    fn req<T>(token: &str, body: T) -> Request<T> {
        let mut request = Request::new(body);
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    }

    fn code<T>(result: RpcResult<T>) -> Code {
        result.err().map_or(Code::Ok, |status| status.code())
    }

    fn session(id: &str) -> pb::SessionRequest {
        pb::SessionRequest {
            session_id: id.to_string(),
        }
    }

    fn rename(phone: &str) -> pb::RenameRequest {
        pb::RenameRequest {
            contact_phone: phone.to_string(),
            name: "Pedro".to_string(),
        }
    }

    #[tokio::test]
    async fn every_rpc_but_login_requires_a_token() {
        let f = fixture().await;
        macro_rules! check {
            ($($rpc:ident),* $(,)?) => {$(
                let status = f.svc.$rpc(Request::new(Default::default())).await;
                assert_eq!(code(status), Code::Unauthenticated, stringify!($rpc));
                let status = f.svc.$rpc(req("bogus", Default::default())).await;
                assert_eq!(code(status), Code::Unauthenticated, stringify!($rpc));
            )*};
        }
        check!(
            change_password,
            subscribe_to_inbox,
            get_sessions,
            get_session,
            get_messages,
            send_reply,
            retire_contact,
            rename_contact,
            assign_contact,
            list_groups,
            create_session,
            list_users,
            create_user,
            delete_user,
            create_group,
            rename_group,
            delete_group,
            set_user_permissions,
        );
    }

    #[tokio::test]
    async fn admin_rpcs_require_global_access() {
        let f = fixture().await;
        macro_rules! check {
            ($($rpc:ident),* $(,)?) => {$(
                let status = f.svc.$rpc(req(&f.welding, Default::default())).await;
                assert_eq!(code(status), Code::PermissionDenied, stringify!($rpc));
            )*};
        }
        check!(
            retire_contact,
            assign_contact,
            list_users,
            create_user,
            delete_user,
            create_group,
            rename_group,
            delete_group,
            set_user_permissions,
        );
        let assign = pb::AssignRequest {
            contact_phone: UNKNOWN.to_string(),
            group_id: f.welding_id.clone(),
        };
        assert_eq!(
            code(f.svc.assign_contact(req(&f.hr, assign)).await),
            Code::Ok
        );
    }

    #[tokio::test]
    async fn sessions_are_visible_only_through_the_contacts_group() {
        let f = fixture().await;
        for (token, id, want) in [
            (&f.welding, &f.welder_session, Code::Ok),
            (&f.logistics, &f.welder_session, Code::PermissionDenied),
            (&f.welding, &f.unknown_session, Code::PermissionDenied),
            (&f.hr, &f.welder_session, Code::Ok),
            (&f.hr, &f.unknown_session, Code::Ok),
        ] {
            assert_eq!(code(f.svc.get_session(req(token, session(id))).await), want);
            assert_eq!(
                code(f.svc.get_messages(req(token, session(id))).await),
                want
            );
        }
    }

    #[tokio::test]
    async fn denied_reply_is_not_stored() {
        let f = fixture().await;
        let reply = reply(&f.welder_session);
        assert_eq!(
            code(f.svc.send_reply(req(&f.logistics, reply)).await),
            Code::PermissionDenied
        );
        let stored = f.svc.db.get_messages_by_session(&f.welder_session).await;
        assert!(stored.unwrap().is_empty());
    }

    fn reply(session_id: &str) -> pb::ReplyRequest {
        pb::ReplyRequest {
            session_id: session_id.to_string(),
            message_text: "hi".to_string(),
        }
    }

    #[tokio::test]
    async fn undispatched_reply_is_marked_failed() {
        let f = fixture().await; // no gateway URL, so every dispatch fails
        let resp = f
            .svc
            .send_reply(req(&f.welding, reply(&f.welder_session)))
            .await
            .unwrap();
        assert!(!resp.into_inner().success);
        let messages = f
            .svc
            .get_messages(req(&f.welding, session(&f.welder_session)))
            .await
            .unwrap()
            .into_inner()
            .messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].delivery_status, "FAILED");
        assert_eq!(messages[0].sent_by_username, "w");
    }

    #[tokio::test]
    async fn closed_session_rejects_replies() {
        let f = fixture().await;
        let retire = pb::RetireRequest {
            contact_phone: WELDER.to_string(),
        };
        f.svc.retire_contact(req(&f.hr, retire)).await.unwrap();
        let resp = f
            .svc
            .send_reply(req(&f.hr, reply(&f.welder_session)))
            .await
            .unwrap();
        assert!(!resp.into_inner().success);
        let stored = f.svc.db.get_messages_by_session(&f.welder_session).await;
        assert!(stored.unwrap().is_empty());
    }

    #[tokio::test]
    async fn new_sessions_use_normalized_numbers() {
        let f = fixture().await;
        let create = |phone: &str| {
            let body = pb::CreateSessionRequest {
                phone_number: phone.to_string(),
                group_id: f.welding_id.clone(),
                contact_name: String::new(),
            };
            f.svc.create_session(req(&f.welding, body))
        };
        let created = create("0917-123-4567").await.unwrap().into_inner();
        assert_eq!(created.contact_phone, "+639171234567");
        assert_eq!(code(create("+639171234567").await), Code::AlreadyExists);
        assert_eq!(code(create("0917-123").await), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn duplicate_names_are_explained() {
        let f = fixture().await;
        let create = pb::CreateGroupRequest {
            name: "Welding".to_string(),
        };
        assert_eq!(
            code(f.svc.create_group(req(&f.hr, create)).await),
            Code::AlreadyExists
        );
        let rename = pb::RenameGroupRequest {
            group_id: f.welding_id.clone(),
            new_name: "Logistics".to_string(),
        };
        let resp = f.svc.rename_group(req(&f.hr, rename)).await.unwrap();
        assert_eq!(resp.into_inner().error_message, DUPLICATE_GROUP);
    }

    #[tokio::test]
    async fn admin_cannot_remove_own_global_access() {
        let f = fixture().await;
        let set = pb::SetPermissionsRequest {
            user_id: f.svc.tokens.validate(&f.hr).unwrap(),
            has_global_access: false,
            group_ids: vec![],
        };
        let resp = f.svc.set_user_permissions(req(&f.hr, set)).await.unwrap();
        assert!(!resp.into_inner().success);
        assert_eq!(
            code(f.svc.list_users(req(&f.hr, pb::Empty {})).await),
            Code::Ok
        );
    }

    #[tokio::test]
    async fn retiring_an_unknown_number_is_not_found() {
        let f = fixture().await;
        let retire = pb::RetireRequest {
            contact_phone: "+630000000000".to_string(),
        };
        assert_eq!(
            code(f.svc.retire_contact(req(&f.hr, retire)).await),
            Code::NotFound
        );
    }

    #[tokio::test]
    async fn rename_requires_access_to_the_contact() {
        let f = fixture().await;
        for (token, phone, want) in [
            (&f.welding, WELDER, Code::Ok),
            (&f.logistics, WELDER, Code::PermissionDenied),
            (&f.welding, UNKNOWN, Code::PermissionDenied),
            (&f.welding, "+630000000000", Code::PermissionDenied),
            (&f.hr, UNKNOWN, Code::Ok),
            (&f.hr, "+630000000000", Code::NotFound),
        ] {
            assert_eq!(
                code(f.svc.rename_contact(req(token, rename(phone))).await),
                want
            );
        }
    }

    #[tokio::test]
    async fn login_token_works_and_password_change_revokes_others() {
        let f = fixture().await;
        let hash = password::hash("old".to_string()).await.unwrap();
        f.svc.db.create_user("u", &hash, false).await.unwrap();
        let login = || async {
            let login = pb::LoginRequest {
                username: "u".to_string(),
                password: "old".to_string(),
            };
            let resp = f.svc.login(Request::new(login)).await.unwrap();
            resp.into_inner().session_token
        };
        let (current, other) = (login().await, login().await);

        let change = pb::ChangePasswordRequest {
            current_password: "old".to_string(),
            new_password: "new".to_string(),
        };
        let resp = f.svc.change_password(req(&current, change)).await.unwrap();
        assert!(resp.into_inner().success);
        let groups = |token: String| f.svc.list_groups(req(&token, pb::Empty {}));
        assert_eq!(code(groups(current).await), Code::Ok);
        assert_eq!(code(groups(other).await), Code::Unauthenticated);
    }

    #[tokio::test]
    async fn resend_inbox_is_for_admins_and_checks_the_period() {
        let f = fixture().await;
        let resend = async |token: &str, since: &str, until: &str| {
            let period = pb::ResendInboxRequest {
                since: since.to_string(),
                until: until.to_string(),
            };
            f.svc.resend_inbox(req(token, period)).await
        };
        let (day1, day2) = ("2026-04-01T00:00:00+08:00", "2026-04-02T00:00:00+08:00");
        assert_eq!(
            code(resend(&f.welding, day1, day2).await),
            Code::PermissionDenied
        );
        assert_eq!(
            code(resend(&f.hr, "yesterday", day2).await),
            Code::InvalidArgument
        );
        assert_eq!(
            code(
                f.svc
                    .get_latest_inbound(req(&f.welding, pb::Empty {}))
                    .await
            ),
            Code::PermissionDenied
        );
        let reversed = resend(&f.hr, day2, day1).await.unwrap().into_inner();
        assert!(!reversed.success);
    }

    #[tokio::test]
    async fn import_stores_texts_and_makes_only_their_viewers_reload() {
        let f = fixture().await;
        let user = async |token: &str| {
            let request = req(token, ());
            f.svc.authenticate(request.metadata()).await.unwrap()
        };
        let (hr, w, l) = (
            user(&f.hr).await,
            user(&f.welding).await,
            user(&f.logistics).await,
        );
        let mut hr_inbox = f.svc.streams.register(&hr.user_id, [1; 32]);
        let mut w_inbox = f.svc.streams.register(&w.user_id, [2; 32]);
        let _l_inbox = f.svc.streams.register(&l.user_id, [3; 32]);

        let file =
            format!(r#"{{"address":"{WELDER}","body":"hi","type":"1","date":"1775000000000"}}"#);
        let upload = async |data: &str| {
            // Split mid-line, as the client does.
            let (a, b) = data.as_bytes().split_at(data.len() / 2);
            let chunks = [a, b].map(|part| {
                Ok(pb::ImportChunk {
                    data: part.to_vec(),
                })
            });
            f.svc.import(&hr, tokio_stream::iter(chunks)).await.unwrap()
        };

        let bad = upload(&format!("{file}\nnot json")).await;
        assert!(!bad.success && !bad.error_message.is_empty());
        let messages = || f.svc.db.get_messages_by_session(&f.welder_session);
        assert!(messages().await.unwrap().is_empty(), "all or nothing");

        let done = upload(&file).await;
        assert!(done.success);
        assert_eq!((done.added_received, done.already_stored), (1, 0));
        assert_eq!(messages().await.unwrap().len(), 1);
        assert!(hr_inbox.next().await.is_none());
        assert!(w_inbox.next().await.is_none());
        let still_open = f.svc.streams.connected_users();
        assert_eq!(still_open, [l.user_id]);

        let again = upload(&file).await;
        assert_eq!((again.added_received, again.already_stored), (0, 1));
    }

    /// The session IDs that HR, Welding and Logistics are told to fetch again.
    async fn events(f: &Fixture, change: impl AsyncFnOnce()) -> Vec<Vec<String>> {
        let inboxes = [&f.hr, &f.welding, &f.logistics].map(|token| {
            let user = f.svc.tokens.validate(token).unwrap();
            f.svc.streams.register(&user, hash(token))
        });
        change().await;
        f.svc.streams.close_all();
        let mut seen = Vec::new();
        for inbox in inboxes {
            let events: Vec<_> = inbox.map(Result::unwrap).collect().await;
            assert!(events.iter().all(|e| e.sender_type == "system"));
            seen.push(events.into_iter().map(|e| e.session_id).collect());
        }
        seen
    }

    #[tokio::test]
    async fn contact_changes_reach_everyone_affected_once() {
        let f = fixture().await;
        let welder = vec![f.welder_session.clone()];
        let none = Vec::<String>::new();

        let seen = events(&f, async || {
            let request = req(&f.welding, rename(WELDER));
            f.svc.rename_contact(request).await.unwrap();
        })
        .await;
        assert_eq!(seen, [welder.clone(), welder.clone(), none.clone()]);

        let groups = f.svc.db.list_groups().await.unwrap();
        let logistics = groups.iter().find(|g| g.group_name == "Logistics").unwrap();
        let seen = events(&f, async || {
            let assign = pb::AssignRequest {
                contact_phone: WELDER.to_string(),
                group_id: logistics.group_id.clone(),
            };
            f.svc.assign_contact(req(&f.hr, assign)).await.unwrap();
        })
        .await;
        assert_eq!(seen, [welder.clone(), welder.clone(), welder.clone()]);
        assert_eq!(
            code(
                f.svc
                    .get_session(req(&f.welding, session(&welder[0])))
                    .await
            ),
            Code::PermissionDenied // tells the client to drop it
        );

        // The client that starts a conversation or retires a number has the result.
        let seen = events(&f, async || {
            let create = pb::CreateSessionRequest {
                phone_number: "09170000009".to_string(),
                group_id: f.welding_id.clone(),
                contact_name: String::new(),
            };
            f.svc.create_session(req(&f.welding, create)).await.unwrap();
        })
        .await;
        assert_eq!((seen[0].len(), seen[1].len(), seen[2].len()), (1, 0, 0));

        let seen = events(&f, async || {
            let retire = pb::RetireRequest {
                contact_phone: WELDER.to_string(),
            };
            f.svc.retire_contact(req(&f.hr, retire)).await.unwrap();
        })
        .await;
        assert_eq!(seen, [none.clone(), none, welder]);
    }

    #[tokio::test]
    async fn deleted_user_is_signed_out() {
        let f = fixture().await;
        let id = f.svc.tokens.validate(&f.welding).unwrap();
        let delete = pb::DeleteUserRequest { user_id: id };
        assert_eq!(code(f.svc.delete_user(req(&f.hr, delete)).await), Code::Ok);
        assert_eq!(
            code(f.svc.get_sessions(req(&f.welding, pb::Empty {})).await),
            Code::Unauthenticated
        );
    }
}
