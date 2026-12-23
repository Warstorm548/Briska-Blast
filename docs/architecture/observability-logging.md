# Observability & logging

Permanent, structured logging across the game client and the server. Built to make
the WebRTC/handoff path visible (peers that fail to connect are otherwise silent —
see [`extended-mode.md`](extended-mode.md) §"Ball travel"), and to give every
future issue a durable trail. This is the reference for **where logs go, how they're
shaped, and when a client log file begins and ends**.

## Client (Godot + C#)

### The `Log` API

`client/src/core/Log.cs` is an autoload registered in `project.godot` **after
`SingleInstance`** (so it can honour the duplicate-instance check). It exposes
static, fail-safe methods — nothing here may throw into the game:

```csharp
Log.Info("net.webrtc", $"peer={pid} connection {a}->{b}");
Log.Warn("game.handoff", $"DROPPED ball={id} peer={pid} — channel not open (ball lost)");
```

- **Levels:** `Trace < Debug < Info < Warn < Error`. `MinLevel` defaults to **Debug
  on the `dev` channel, Info on ea/stable**, so release builds don't spew per-frame
  detail. It's a public setter — a future in-game toggle can raise/lower it live.
- **Categories** (free-form tags, current vocabulary): `boot`, `net.webrtc`,
  `net.signaling`, `game`, `game.handoff`, `session`, `identity`, `single-instance`,
  `fatal`.
- **Line format:** `[HH:mm:ss.fff] [LEVEL] [category] message`.
- Every line is **mirrored to the Godot console** (so terminal runs still show it and
  Warn/Error light up the editor) **and** written to the per-run file below.

### The log file — one file per game process

| Aspect | Behaviour |
|---|---|
| **Location** | `<data_dir>/log<channel>/` — `logdev` / `logea` / `logstable`, under the launcher-known per-user data dir (`Paths.LogDir()`). |
| **Filename** | `briskablast_<channel>_<YYYY-MM-DD_HH-mm-ss>.log` (channel in the name too, so a file sent on its own is self-identifying). |
| **Begins** | When the winning instance boots (autoload `_EnterTree`). A **rejected duplicate** instance writes no file. |
| **Ends** | When the process terminates — a clean exit writes `[boot] shutdown: game code finished` and closes; a crash/hang ends at the last flushed line (`AutoFlush` keeps the tail on disk). |
| **Not split by** | Menus, match transitions, `GameOver`, disconnects. One sitting = one file, with in-file `session <CODE>` markers. A new file appears only on **relaunch**. |
| **Retention** | Newest **20** runs per channel folder; older pruned on open. |

`<data_dir>` is resolved by `client/src/core/Paths.cs` (`DataDir()`), which mirrors
the launcher's Rust `directories`/`paths.rs` layout exactly — macOS/Windows append
`/data`, Linux is lowercase with no suffix. That's why the launcher's **Logs button**
can open the same folder (`launcher/src/paths.rs::logs_dir`).

> **Why a custom C# sink, not Godot's built-in `file_logging`?** Godot's `user://`
> can't be made byte-identical cross-platform to the launcher's data dir, and its
> logger path is frozen at boot — so it can't land in the launcher-discoverable
> per-channel folder. The C# sink writes to the path the game already resolves.
> Trade-off: a hard *native* crash isn't captured by a C# sink; mitigated by
> AutoFlush and by the launcher's crash line (below).

### Crash line written by the launcher

When the game ends with anything but exit code 0, the launcher
(`launcher/src/game_launch/mod.rs`) appends one line to that run's log:

```
[HH:mm:ss.fff] [ERROR] [launcher.exit] game process ended abnormally: exit code 0xC0000005
```

- **Directly after `shutdown: game code finished`** → it crashed on exit, after the
  game was done. webrtc-native 1.2.1 is known to do this now and then
  ([#195](https://github.com/godotengine/webrtc-native/issues/195)).
- **Without that shutdown line** → the process ended before the game could shut down:
  a crash, or someone force-closing it (often because it hung). `signal 9`, or exit code
  1 from Windows Task Manager, points to a forced close.
- **Neither line** → the game is still running or hung, or the launcher was closed before
  the game ended.

It comes from the launcher because native teardown runs after the game's C# code
and log file are gone. A run that crashed before opening a log gets no line.

### What's instrumented

- **`WebRtcMeshTransport`** — ICE connection-state transitions, gathering state, ICE
  **candidate types** (host/srflx/relay = the NAT story), data-channel open/close,
  offerer/answerer role. A stalled/failed peer link is diagnosable from the log alone.
- **`NetGameController`** — each ball handoff in/out, plus a **Warn when a handoff is
  sent to a not-yet-open channel** (`IPeerTransport.Send` now returns a success bool),
  which is the previously-silent drop behind "no balls crossing".
- **`SignalingClient` / `SessionContext` / `SingleInstance` / `GameScene`** — connect/
  reconnect, identity, single-instance rendezvous, and session lifecycle.
- **`PortalLabels`** (`net.reconnect`) — each reconnect-timeout update from the server:
  time received, local time, and the correction between them (**Warn** above 2s). Also
  countdowns starting, clearing and ending, **Warn** when updates stop for 20s or 0:00
  passes unconfirmed, and every label state change.

## Server (Rust + tracing)

- **Per-connection span** on the signaling WebSocket handler
  (`signaling/ws/mod.rs::handle_socket`) carries `session` and `player`, so every line
  while a socket is live — including the relay in `frame.rs` — is correlatable.
- **Relay trace** (`debug`): offer/answer/ICE relays; ICE with its candidate type.
- **`PeerConnectionFailed`** logs at **WARN** with structured `peer`/`reason` fields —
  this is the direct server-side signature of a failed WebRTC pair.
- **`LOG_FORMAT`** env (via `Config`): `pretty` (default) or `json`. `json` feeds log
  shippers and the admin **Logs tab** (below).
  Level still comes from `RUST_LOG` (default `server=info,tower_http=info`).

## Admin Logs tab (`server/src/admin/logs.rs`)

A browser-readable **Logs** tab in the admin panel tails this deployment's
container stdout/stderr via `bollard` over the `/var/run/docker.sock` already
mounted for the update flow — no new privileges. Sources (`server` / `redis` /
`watchtower`) are found by their `com.docker.compose.service` label, scoped to
this server's `com.docker.compose.project` (read from its own container labels)
so side-by-side channels never cross-read. Static tail-on-load with a line-count
selector, client-side level/text filters, manual + auto-refresh polling, and a
**Download .log** button. Access is a **per-source min-role policy** (v1: all
three sources Admin+, Moderators excluded); the nav link, the source dropdown,
and every request check the same table, so opening a source to a different group
is a one-line change. (The durable Redis audit stream and live SSE follow remain
deferred — see [`../planning/roadmap.md`](../planning/roadmap.md).)

### Client-IP handling — raw on the box, redacted on the web (`server/src/redact.rs`)

Client IPs are traceable exactly **one** place: directly on the host (`docker
logs` / SSH). The server logs the **raw** client IP on abuse events — every
rate-limit rejection (`register` / `host` / `join` / `session` / `username` /
`start`) and the admin-login + password-rotation rejections emit `client=<ip>`
at WARN — so an operator on the box can trace a bad actor.

Redaction happens only at the **web render boundary**: the Logs tab passes
**every** line through `redact_ips` before it leaves the handler (page, refresh
`/data`, and `/download` alike), rewriting each IPv4/IPv6 literal to a `⟨ip:…⟩`
token — `HMAC-SHA256(key, salt‖ip)`, truncated, `IpAddr`-validated so versions
and timestamps survive. Tokens are deterministic (identical IPs collapse to one,
so patterns stay visible) but non-reversible: the key is `IP_HASH_PEPPER` when
set (tokens stable across restarts), else a random per-boot key, so a token is
never a weak unkeyed hash. **No raw client IP ever reaches the web surface** —
even the raw ones the server itself logs are scrubbed by the render-boundary
redactor before the browser sees them.

Trade-off: raw IPs live in the host's container logs on disk (and anywhere logs
are shipped). That's the deliberate cost of on-box traceability; the browser
surface stays clean.

## Diagnosing "balls don't cross portals"

1. **Client log** (`log<channel>/…`): look for `net.webrtc` — does the data channel
   reach `OPEN`, or does `connection` stall in `Checking` / hit `Failed`? Candidate
   types tell the NAT story (srflx present but no connectable pair ⇒ traversal
   failing). A `game.handoff DROPPED …` Warn means the ball left but the channel
   wasn't open.
2. **Server log**: a `peer connection failed` WARN with `reason=ice_failed` is the
   direct confirmation. Filter by the `session` field to isolate one match.
3. If ICE never connects across the internet but works on a LAN → symmetric NAT; the
   fix is the deferred **TURN relay** (roadmap).
