# StarGate

StarGate turns an ordinary Android phone into a shared SMS inbox for an organization. Employees, suppliers and others text one central number; each message appears immediately on the computers of the people responsible for that contact, and they reply from there.

It was built for Philstar in the Philippines, where one phone holds a Globe and a Smart SIM, but the parts are common and the setup can be adapted elsewhere.

- **Shared conversations:** contacts belong to groups (e.g. "Welding", "Logistics"), and users see only the groups they are given.
- **Unknown numbers go to HR**, who name them and assign them to a group.
- **Two SIMs:** replies go out through the SIM that the contact first texted, which avoids cross-network fees.
- **Your own hardware:** messages are stored on your server. No SMS provider or cloud account is needed.

## How It Works

```
                     Phone with SIM(s)             Server                    Office PCs
 Contacts  <-SMS->   SMS Gate app      <-LAN->     StarGate server  <-LAN->  StarGate client
                                                   + SQLite database         (Windows)
```

1. A contact texts the number of a SIM in the phone.
2. The [SMS Gate](https://sms-gate.app) app on the phone passes the text to the server (a webhook).
3. The server stores it and pushes it to every signed-in user who may see that contact.
4. Replies take the same way back: client, server, phone, contact.

## Hardware

| Part | What you need | Notes |
|---|---|---|
| **Gateway phone** | Android 6.0 or newer | Dedicated to this job. Dual-SIM if you want two networks. |
| **SIM card(s)** | One or two, with a plan that suits your SMS volume | Texts are charged by your mobile operator as usual. Put the main network in slot 1. |
| **Power** | A charger that stays connected | Android may stop the app to save battery. |
| **Server** | Any always-on PC or small server running Windows or FreeBSD | The load is light: it handles only texts. Linux should work but is not tested. |
| **Network** | A LAN that the phone (Wi-Fi), server and PCs share | Give the phone and the server fixed IP addresses. |
| **Client PCs** | Windows, for the ready-made installer | One per user. |

Worth having: a UPS for the server and the Wi-Fi equipment, and a second disk or machine for [backups](#database-on-zfs-freebsd).

**Phone or industrial router?** A phone is cheap and easy to start with, but it is a consumer device: check on it now and then, and replace it if its battery swells. An industrial 4G router with an SMS API, such as the Teltonika RUT241, is planned as a sturdier alternative. **StarGate does not support routers yet.** Check the number of SIM slots before buying one: most RUT241 versions have only one.

**Limits:** a phone suits conversations, not bulk messaging. Mobile operators may block a SIM that sends many texts in a short time. MMS and RCS chats are not supported.

## Setting Up the Whole System

Example addresses: phone `192.168.1.10`, server `192.168.1.20`.

### 1. Phone

1. Insert the SIM(s), join the Wi-Fi and reserve a fixed IP address for the phone in your router.
2. In the phone's messaging app, turn **RCS chats** off. RCS messages do not reach SMS Gate.
3. Install [SMS Gate](https://docs.sms-gate.app/installation/) and grant its SMS and phone permissions. The phone permission is needed to choose the SIM.
4. On the Home tab, turn on **Local Server** and tap **Start Service**. Note the address, username and password it shows.
5. Turn off battery optimization for SMS Gate. [dontkillmyapp.com](https://dontkillmyapp.com) has steps for each phone brand.
6. In Settings → Webhooks, set a signing key of your own. If the phone has no internet access, also turn off "Require Internet connection".

Check: `http://192.168.1.10:8080/health` should answer in a browser on the server.

### 2. Server

1. [Build the backend](#backend-rust).
2. Create `config.yaml` ([Configuration](#configuration)) and fill in the `sms` section:
   ```yaml
   sms:
     gate_url: "http://192.168.1.10:8080"       # the phone
     username: "from the SMS Gate Home tab"
     password: "from the SMS Gate Home tab"
     api_key: ""
     webhook_secret: "the signing key from step 1.6"
     webhook_url: "https://192.168.1.20:8443/webhook"   # this server, see step 3
   ```
3. Create the first admin user ([First-time Setup](#first-time-setup)).
4. Run the server. On FreeBSD it can run as a service: see the comments in [`backend/deploy/freebsd/rc.d/stargate`](backend/deploy/freebsd/rc.d/stargate).

The server registers its webhooks with the phone by itself, and keeps trying until the phone answers.

### 3. HTTPS for incoming texts

SMS Gate delivers texts [only over HTTPS](https://docs.sms-gate.app/faq/webhooks/), while StarGate's webhook port (8080) is plain HTTP. Put a reverse proxy such as nginx in front of it on the server:

```nginx
server {
    listen 8443 ssl;
    ssl_certificate     /path/to/webhook.crt;
    ssl_certificate_key /path/to/webhook.key;

    location /webhook {
        proxy_pass http://127.0.0.1:8080;
    }
}
```

The phone must trust the certificate. For a private IP address, SMS Gate's own [certificate authority](https://docs.sms-gate.app/services/ca/) issues suitable ones for free. They are valid for one year, so **note the renewal date**: texts stop arriving when it expires. This certificate is separate from the one the clients use.

For a first trial on a trusted network, SMS Gate also has an "insecure" build that accepts `http://192.168.1.20:8080/webhook` without a proxy. Its authors advise against it for real use.

### 4. Clients

1. Set `HOST` in `GrpcClient.java` to your server and replace the bundled certificate ([TLS](#tls)).
2. [Build the installer](#client-javafx) and install it on each PC.
3. Sign in as the admin user, then create groups and users in the Admin Panel.

### 5. Firewall

| From | To | Port |
|---|---|---|
| Client PCs | Server | 50051 |
| Phone | Server | 8443 (HTTPS proxy) |
| Server | Phone | 8080 |

Do not open any of these to the internet. For users outside the office, use a VPN.

### 6. Try it

Text the SIM from another phone. The message should appear in the client within seconds as an unknown contact. Reply to it, then assign it to a group.

| Problem | Check |
|---|---|
| Texts do not arrive | Is SMS Gate running? Are RCS chats off? Does the server log say `webhooks registered with SMS Gate`? Is the HTTPS certificate valid? |
| Log says `signature verification failed` | `webhook_secret` must match the signing key, and the clocks of phone and server must agree within 5 minutes. |
| Replies fail | Check `gate_url`, the username and password, and the SIM's credit. |
| Texts were missed while something was down | Admin Panel → Missed Texts recovers them. |

### Outside the Philippines

Numbers without a country code are read as Philippine (+63). Change this in [`backend/src/phone.rs`](backend/src/phone.rs). SIM slots 1 and 2 work with any network; Globe and Smart are only what Philstar uses.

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
