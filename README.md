# StarGate

Centralized, real-time SMS Gateway for Philstar. Remote employees text a central number; messages are routed to the appropriate Supervisors, Managers, or HR via a JavaFX desktop client.

## Repository Layout

```
Stargate/
├── proto/          # Shared gRPC contract (stargate.proto)
├── backend/        # Rust server (webhook receiver + gRPC server)
└── client/         # JavaFX desktop client (Gradle)
```

## Prerequisites

| Tool | Version |
|---|---|
| Java JDK | 25 |
| Rust | stable, via [rustup](https://rustup.rs) (Windows: plus Visual Studio Build Tools, C++ workload) |
| Gradle | via wrapper (`./gradlew`) |

## Building

### Client (JavaFX)

```bash
cd client

# Run locally
./gradlew run

# Build jlink runtime image
./gradlew jlink

# Build native installer (msi)
./gradlew jpackage
```

Output: `client/build/image/` (runtime image), `client/build/jpackage/` (installer).

### Backend (Rust)

```bat
cd backend

run.bat          :: cargo run
build.bat        :: cargo build --release, copies stargate-server.exe
cargo test       :: run tests
```

### Generating gRPC Code

Proto changes are compiled for both languages automatically on build.

**Java**:
```bash
cd client && ./gradlew generateProto
```

**Rust** — `backend/build.rs` regenerates the server code from `proto/stargate.proto` on every `cargo build` (pure-Rust `protox`, no `protoc` needed).

## Configuration

Backend config lives in `backend/config/`. Copy the example and edit:
```bash
cp backend/config/config.example.yaml backend/config/config.yaml
```
`config.yaml` is git-ignored. The server looks for `config/config.yaml` first, then falls back to `config.yaml` in the working directory.

### TLS

Without a certificate, gRPC runs in plaintext: passwords and SMS contents are readable on the LAN, and the server logs a warning at startup.

The repository includes Philstar's `server.crt`, so clients built from it use TLS and connect only to the server holding the matching private key, which is not in the repository. **For your own deployment, replace it with your own certificate:** set `HOST` in `GrpcClient.java` to your server, then create a self-signed certificate for that address. Use `DNS:` for a hostname or `IP:` for an IP address:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
  -keyout server.key -out server.crt \
  -subj "/CN=stargate" -addext "subjectAltName=DNS:stargate.local.philstar.biz"
```

1. Replace `client/src/main/resources/com/philstar/stargate/server.crt` with your `server.crt` and rebuild the client. The client trusts only that certificate. To build a client that connects in plaintext, e.g. to a local test server, delete the file instead.
2. Put both files on the server and set `server.tls_cert` and `server.tls_key` in `config.yaml`. Keep `server.key` private and out of git.

Switch the server and all clients together: a TLS client cannot talk to a plaintext server, or the reverse. In Git Bash, prefix the command with `MSYS_NO_PATHCONV=1`.

### Database on ZFS (FreeBSD)

The database can live on a ZFS dataset that is backed up by snapshots and replication. These steps assume a dataset mounted at `/storage/stargate` and the default `stargate` service user. SQLite keeps its `-wal` and `-shm` files next to the database, so one setting covers all three.

1. Stop the server: `service stargate stop`
2. Move an existing database, including any `-wal` and `-shm` files:
   ```bash
   mv /var/db/stargate/stargate.db* /storage/stargate/
   ```
3. Give the service user the folder as well as the files, since SQLite creates files there:
   ```bash
   chown -R stargate /storage/stargate
   chmod 700 /storage/stargate
   ```
4. Set the full path in `config.yaml`:
   ```yaml
   database:
     path: "/storage/stargate/stargate.db"
   ```
5. Start the server: `service stargate start`

If there is no database at that path, the server creates an empty one without an error. If nobody can log in after the move, check the path on the `database ready` line of the log.

**Backups**

- Replicate snapshots (`zfs send`/`receive`, or tools based on it). Do not copy the files of a running server with `cp` or `rsync`: the copy may be incomplete or damaged.
- Keep all three files in the same dataset, and leave its `sync` property at `standard`.
- Keep older snapshots too, because replication also copies mistakes.
- Back up `config.yaml` and `server.key` as well. They hold secrets, so protect the replica like the server.

To restore, stop the server, remove the current `stargate.db*` files, and copy back `stargate.db` and, if present, `stargate.db-wal` from the same snapshot. Then repeat step 3 and start the server.

To test a backup, make a writable clone of a snapshot and check that this prints `ok`:

```bash
sqlite3 /path/to/clone/stargate.db "PRAGMA integrity_check;"
```

## First-time Setup

Create the initial admin user (interactive prompt):
```bash
cd backend
cargo run -- --create-user
# or on Windows:
run.bat --create-user
```

## Credits

Emoji graphics: [Twemoji](https://github.com/jdecked/twemoji) 17.0.3, © Twitter, Inc and other contributors, licensed under [CC-BY 4.0](https://creativecommons.org/licenses/by/4.0/). They are bundled unmodified in `client/src/main/resources/com/philstar/stargate/twemoji.zip`.
