# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

See the root `../CLAUDE.md` for project overview, domain concepts, and core workflows.

## Commands

### Backend (Rust)

```bash
# Run (from backend/)
cargo run
# or on Windows:
run.bat

# Build release binary (target/release/stargate-server)
cargo build --release
# or on Windows (also copies stargate-server.exe into backend/):
build.bat

# Run tests
cargo test

# Run one module's tests
cargo test db::

# Lint
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

gRPC code is generated at build time by `build.rs` from `../proto/stargate.proto` (via `tonic-prost-build` + the pure-Rust `protox` compiler — no `protoc` needed). Proto changes are picked up automatically on the next `cargo build`.

On Windows the MSVC toolchain needs Visual Studio Build Tools with the "Desktop development with C++" workload (SQLite and `ring` are compiled from C).

### Create the first admin user (interactive CLI prompt)

```bash
cargo run -- --create-user
# With explicit config path:
cargo run -- --config /usr/local/etc/stargate/config.yaml --create-user
```

Go-style single-dash flags (`-config`, `-log`, `-pid-file`, `-create-user`) are also accepted, so existing rc.d scripts keep working.

## Architecture

The backend is a single Rust (tokio) binary that runs two servers concurrently:
- **gRPC server** (`:50051`, tonic) — all client-facing RPCs
- **HTTP server** (`:8080`, axum) — SMS Gate webhook endpoint

### Key files and responsibilities

| File | Responsibility |
|------|---------------|
| `src/main.rs` | Entry point: CLI flags, wires config, DB, SMS client, gRPC + HTTP servers, signals/shutdown |
| `src/config.rs` | YAML config loader (`config/config.yaml`, or `config.yaml` if that does not exist); unknown keys are rejected |
| `src/logging.rs` | tracing setup; log file that reopens on SIGHUP |
| `src/models.rs` | Shared data structs (User, Contact, Group, Session, Message) |
| `src/db.rs` | All database queries (sqlx/SQLite); runs embedded `migrations/*.sql` on startup |
| `src/phone.rs` | Normalizes phone numbers to E.164; the only place that does |
| `src/password.rs` | bcrypt hash/verify on the blocking pool (cost 10) |
| `src/grpc/server.rs` | Implements every RPC (`StarGateCore` trait) |
| `src/grpc/auth.rs` | `TokenStore` — session tokens issued by `Login` |
| `src/grpc/streams.rs` | `StreamManager` — thread-safe map of active `SubscribeToInbox` streams |
| `src/sms/webhook.rs` | HTTP router: SMS Gate webhooks (inbound SMS, delivery reports) + `/healthz` |
| `src/sms/import.rs` | Parses SMS Import / Export message files |
| `src/sms/outbound.rs` | Sends outbound SMS / registers the webhook via the SMS Gate REST API |
| `build.rs` | Generates the `pb` module from the proto — do not hand-edit generated code |

### Real-time broadcast flow

`webhook.rs` → `db.rs` (store message) → `streams.rs` `broadcast()` → gRPC `SubscribeToInbox` streams on connected clients.

`server.rs` `send_reply()` follows the same path in reverse: store outbound message (`PENDING`) → `outbound.rs` `send()` → mark it `SENT` or `FAILED` → if sent, `broadcast()` to every other connected session that can see it (including the sender's own on other computers) so their UIs update.

Streams are keyed by login session (token hash), so one user can be connected from several computers; a new subscription for the same session replaces the previous one. Events are queued per stream (bounded); a client that stops reading is disconnected, and catches up by reloading when it reconnects.

Later, SMS Gate's `sms:delivered` / `sms:failed` webhooks move the message to `DELIVERED` / `FAILED` (`set_delivery_report`) and a status event goes to everyone who can see the session. `DELIVERED` is final; not every network returns delivery reports, so `SENT` can be the last status.

### Access control

Every RPC except `Login` must start with `authenticate()` (or `authenticate_admin()` for global-access-only RPCs), which resolves the caller from the `authorization: Bearer` session token. Never take the caller's identity from the request body. Tokens live in memory: they expire after 24 h idle and on server restart, password change (other sessions) or user deletion.

RPCs that touch a contact or session load it through `accessible_contact()` / `accessible_session()`. The underlying gate is `user_has_access(user_id, group_id)` in `db.rs`: A user passes if they appear in `user_groups` for that group **or** `has_global_access = true`. Contacts with no group are visible to global-access users only.

### Deduplication

`create_message()` accepts an optional `gateway_message_id`. SMS Gate's ID is only a 32-bit hash and not unique across messages, so the unique index covers `(gateway_message_id, text)`; duplicate webhook deliveries are silently ignored with an `INSERT OR IGNORE`.

`ResendInbox` (Admin Panel → Missed Texts) makes SMS Gate emit `sms:received` again for the phone's inbox. SMS Gate gives those a different ID from the original webhook, so inbound messages more than 2 minutes old are also skipped if `has_inbound_copy()` finds the same number and text within 2 minutes. SMS Gate versions newer than 1.55.1 may skip texts they have already processed.

`ImportMessages` (same tab) takes the `messages.ndjson` of an SMS Import / Export v2 ZIP, which the client extracts. `import_texts()` compares number, direction, text and time, within 2 minutes, or up to 1 hour later for sent texts the phone was slow to send. Received texts are compared by both phone time and network time, since webhooks store the latter. Each stored message matches only one text in the file. New texts go to the contact's open session in one transaction. Rather than pushing events, the server ends the inbox streams of everyone who can see an affected conversation, so their clients reconnect and reload.

### Database notes

- Foreign keys are enforced on every pooled connection. `retire_contact` uses `PRAGMA defer_foreign_keys` because it re-points sessions before renaming the contact.
- Timestamps are stored and sent as RFC 3339 UTC with whole seconds (`2026-01-02T15:04:05Z`); legacy `YYYY-MM-DD HH:MM:SS` rows are read as UTC.
- Migrations are tracked in `schema_migrations` (same table the old Go backend used), so existing `stargate.db` files work unchanged. Add new migrations to `migrations/` **and** the `MIGRATIONS` list in `db.rs`.

### Deployment (FreeBSD)

The binary accepts a `--config <path>` flag; without it, it falls back to `config/config.yaml` then `config.yaml` (useful for local dev).

```bash
# Build natively on the FreeBSD host (pkg install rust)
cargo build --release

# Standard install paths
/usr/local/bin/stargate-server
/usr/local/etc/stargate/config.yaml
/var/db/stargate/stargate.db        # set database.path in config.yaml

# rc.d service (see deploy/freebsd/rc.d/stargate)
cp deploy/freebsd/rc.d/stargate /usr/local/etc/rc.d/stargate
chmod +x /usr/local/etc/rc.d/stargate
# Add to /etc/rc.conf: stargate_enable="YES"
service stargate start
```

The server handles SIGTERM/SIGINT gracefully: it ends all inbox streams, lets in-flight gRPC and HTTP requests finish (10 s timeout each), then exits. SIGHUP reopens the `--log` file (used by newsyslog).

`GET /healthz` on the webhook port returns 200 OK — use it for uptime monitoring.

Log verbosity follows `RUST_LOG` (default `info,sqlx=warn`).

### Configuration

Copy `config/config.example.yaml` → `config/config.yaml`. Key fields:

```yaml
server:
  grpc_addr: ":50051"
  webhook_addr: ":8080"
  tls_cert: ""                       # PEM cert + key for gRPC TLS; empty = plaintext (logs a warning)
  tls_key: ""
database:
  path: "stargate.db"
sms:
  gate_url: "http://192.168.1.1"    # SMS Gate app / RUT241 API base URL
  username: ""                       # Local Mode basic auth (SMS Gate → Settings → Local Server)
  password: ""
  api_key: ""                        # Cloud Mode bearer token — leave empty for Local Mode
  webhook_secret: ""                 # HMAC-SHA256 signing key from SMS Gate settings; empty = unverified (logs a warning)
  webhook_url: "https://your-server/webhook"  # Externally-accessible URL SMS Gate will POST to
```

An address like `":50051"` binds all IPv4 interfaces.
