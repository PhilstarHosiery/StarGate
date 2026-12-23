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
