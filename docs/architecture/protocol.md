# Protocol

## Source of Truth

`shared/protocol/` is the single source of truth for all client↔server message shapes. Any change to a message type must be made there first — never define message structures independently in `client/` or `server/`.

## Constraints

- `shared/` is a Rust library crate shared between `server/` and `launcher/`. It must remain fully platform-agnostic: no browser APIs, no OS-specific built-ins.
- The Godot 4 + C# client uses equivalent types defined in `client/src/` — it cannot directly import the Rust shared crate.
- Serialization format: JSON over HTTP for REST endpoints; JSON-text frames for WebSocket signaling.

## Message Flow

```
Godot 4 + C# Client  <-->  Rust + Axum Server  <-->  Redis (session state)
                                    ^
                             shared/protocol/
                        (Rust types: server + launcher)
```

Once WebRTC peer connections are established, the server is **not** in the game-traffic data path. Players talk directly to each other; the server is a signaling channel only.

## REST Endpoints

| Endpoint | Method | Auth | Purpose |
|---|---|---|---|
| `/register` | POST | none | First-contact or recovery: issue `player_id` + `secret_token`. Reuses prior creds when valid; otherwise allocates a fresh id (see ID allocation below) |
| `/host` | POST | token | Host requests a session with a `gamemode` + `player_count`; receives a session code |
| `/join` | POST | token | Joiner submits the code; receives the gamemode, capacity, and current roster |
| `/session/{code}` | GET | none | Poll session status, capacity, and joiner roster |
| `/session/{code}` | DELETE | token (host) | Explicit session teardown — frees the code immediately |
| `/session/{code}/start` | POST | token (host) | Transition lobby Waiting → Starting and trigger signaling |
| `/session/{code}/host` | POST | token (host) | Voluntarily hand the host role to a listed joiner (Waiting only); broadcasts `HostChanged` |
| `/session/{code}/seat` | POST | token (host) | Move `target_player_id` to `seat` (1–4), swapping if taken (Waiting only); broadcasts `SeatsChanged` |

All authenticated POSTs carry `player_id` + `secret_token` in the JSON body. Token validation: SHA-256 of the supplied token compared against `player:<id>:token_hash` in Redis. A request whose creds no longer match a stored hash gets `401 unauthorized`; the launcher self-heals by re-registering (see below).

**ID allocation & reuse.** `/register` first tries to reuse the caller's `prior_player_id` + `prior_secret_token` when they still validate. Otherwise it allocates a fresh number: it pops the **lowest** entry from the `player:freelist` sorted set (`ZPOPMIN`) if the pool is non-empty, else increments the monotonic `player:counter` (`INCR`). `player:counter` is never decremented, so issued-id totals keep climbing even as numbers are recycled. A number re-enters the pool only when an admin deletes that user via **`POST /admin/users/delete`** (admin listener), which wipes the player's `token_hash` / `username` / `dev_flag` keys and `ZADD`s the freed number back. The reissued id always carries a brand-new secret. A still-active player whose id was deleted gets `401` on their next authenticated call and is re-registered by the launcher onto a fresh id.

`/host`, `/join`, `/session/{code}/start`, `/session/{code}/host`, and `/session/{code}/seat` are version-gated — see [Version Enforcement](#version-enforcement) below. `/ws/session/{code}` is not — clients are already gated by the REST step they used to learn the code.

## WebSocket Endpoint

| Endpoint | Method | Auth | Purpose |
|---|---|---|---|
| `/ws/session/{code}` | GET (Upgrade) | identify frame | WebRTC signaling channel for one player in one session |

The client must send `{"type":"identify","player_id":"…","secret_token":"…"}` as the first text frame within 5 seconds of the upgrade. The server validates the token, confirms the player is a member of `session:{code}` in Redis, registers them in the in-process SignalHub, and replies with `Identified`. Any other initial frame closes the connection with code `4400`.

The `Identified` reply carries the lobby roster (`peers`) plus a `usernames` map — `player_id → display name` for the ids in the frame (self, host, peers), resolved from Redis `player:<id>:username`. Ids with no stored username are omitted, so the client labels the lobby roster and in-game scoreboard by username and falls back to `Player <id>` only when a name is unavailable. The numeric `player_id` stays an internal identifier and is never shown to players otherwise.

### TURN credentials (`ice_servers`)

STUN-only ICE cannot connect peers behind symmetric/endpoint-dependent NATs, so the server mints short-lived STUN+TURN credentials from Cloudflare's managed TURN service (`server/src/turn.rs`, `TURN_KEY_ID`/`TURN_API_TOKEN` env — the API token never leaves the server) and delivers them as an `ice_servers` array (`[{urls, username?, credential?}]`) on two frames:

- **`start_signaling`** — one fresh credential set per match (4 h TTL, outlives any match), shared by every member; clients feed it to the WebRTC transport before building the mesh.
- **`identified`** — populated **only when `seat_order` is non-empty** (the match already started ⇒ a process-death rejoiner that missed the Start broadcast, or a transient WS reconnect that will ignore it); serves the match's set cached in-memory on the signaling room at `/start`, so repeated identifies never re-hit Cloudflare. A cache miss (server restarted mid-match) re-mints once and re-caches. Empty on lobby identifies.

Fail-open: when TURN is unconfigured or the Cloudflare mint fails, `ice_servers` is empty and clients keep their built-in STUN-only fallback — playable on friendly NATs, degraded exactly to pre-TURN behavior. Credentials are never stored in the Redis `Session` (minted on demand), which also sidesteps the lua-cjson empty-array re-encode pitfall.

Close codes (4xxx, app-defined):

| Code | Reason | When |
|---|---|---|
| `4400` | `identify_required` | First frame is not `Identify`, or arrives after the 5s deadline |
| `4401` | `unauthorized` | Token doesn't match the stored hash |
| `4403` | `not_in_session` | Authenticated, but not the host or a listed joiner |
| `4404` | `session_not_found` | The session code has no Redis entry (deleted, TTL'd, or never existed) |
| `4500` | `internal` | Redis fault, decoding failure, etc. |

After `Identified`, the client and server exchange the messages documented in `server/src/signaling/protocol.rs` (`ClientMsg` for incoming, `ServerMsg` for outgoing). The server attests `from` on every relayed message based on the authenticated WS connection — clients cannot forge a `from` field.

Lobby lifecycle frames (server → client): `PeerJoined { player_id, username }` (`username` empty when none is on file), `PeerLeft { reason }` (`"disconnect"` for a dropped socket, `"leave"` for a deliberate `Leave`), `HostChanged { player_id }` (a voluntary `/session/{code}/host` transfer, or the host left), `SeatsChanged { seats, seats_rev }`, `SessionEnded { reason }`, and `Kicked { reason }`.

### Lobby slots

`seats` maps `player_id` → slot (1 = P1 … 4 = P4) and is always sent whole: on `SeatsChanged`, `Identified` and `GET /session/{code}`. The rules live in one set of Lua helpers (`SEATS_LUA` in `server/src/api/seats.rs`) that every script seating or unseating someone shares:

- A joiner gets the slot they last held if it is still free, otherwise the lowest free one. `last_seats` on the session holds that note; filling a slot by any route erases it.
- **There are no grace timers in a lobby.** A `Leave` and a dropped socket are the same thing (`leave_lobby` in `session_ops.rs`): the player is removed and the slot freed. A client that dropped is answered `4403` when it re-dials, and rejoins with `POST /join`.
- **The one exception is a player who never arrives.** `/join` holds a slot before the player has a socket, so if they have not identified within 10 seconds (`ARRIVAL_GRACE_SECS`) the slot is freed. The client gives up on the same deadline and shows "Connection failed" itself, since there is no socket to tell it over.
- `seats_rev` goes up with every write of `seats` and travels with every copy. Clients ignore a map with a lower revision than the one they hold.
- If the departing player was host, the connected player in the lowest slot is promoted. If nobody else is connected the session ends.
- `/start` freezes the slots into `seat_order` (index 0 = P1, `""` for an empty slot), sent on `StartSignaling` and to rejoiners on `Identified`.

Mid-match drop: `ReconnectCountdown { player_id, remaining_secs }` is broadcast at the drop and every 15s while the slot is held (`COUNTDOWN_SYNC_INTERVAL` in `server/src/signaling/ws/disconnect.rs`). It is the real deadline, and the server owns that clock; `grace_secs` on `PeerReconnecting` / `HostReconnecting` is only how long to show an overlay. Resolved by `PeerJoined`, `PeerLeft { reason: "reconnect_timeout" }` or `SessionEnded`.

## End-to-end signaling flow

```text
Host                    Server                Joiner(s)
 |-- POST /host -------->|                       |
 |     {gamemode,        |                       |
 |      player_count}    |                       |
 |<- {session_code} -----|                       |
 |                       |<-- POST /join --------|
 |                       |    {code}             |
 |                       |-> {gamemode,          |
 |                       |    player_count,      |
 |                       |    current_count,     |
 |                       |    joiners} --------->|
 |                       |                       |
 |-- WS /ws/session/X -->|                       |
 |-- identify ---------->|                       |
 |<-- identified --------|                       |
 |                       |<-- WS /ws/session/X --|
 |                       |<-- identify ----------|
 |                       |--> identified ------->|
 |<-- peer_joined -------|                       |
 |                       |                       |
 |-- POST /start ------->|                       |
 |   (broadcast)         |                       |
 |<-- start_signaling ---|                       |
 |                       |--> start_signaling -->|
 |                       |                       |
 |-- offer (to=joiner) ->|--> offer (from=host) >|
 |<- answer (from=j) ----|<- answer (to=host) ---|
 |<>=== ICE candidates relayed both ways =======<>|
 |                                               |
 |<======= direct WebRTC peer connection =======>|
 |======= server is no longer in the path =======|
```

`start_signaling` (and a rejoiner's `identified`) carries the `ice_servers` TURN credential list described above; when a peer pair has no direct path, their traffic flows via Cloudflare's TURN relay instead of the arrow labeled "direct" — the game server is still not in the media path either way.

Multi-peer sessions follow the same pattern but every pair exchanges its own offer/answer/ICE — `n` players form an `n*(n-1)/2` mesh.

## Version Enforcement

The server reads `X-Launcher-Version` and `X-Game-Version` on the version-gated REST endpoints. If either is below the corresponding minimum stored in Redis (`min_launcher_version`, `min_game_version`), the server returns `426 Upgrade Required` with a body that names which component is stale. The minimum versions are runtime-configurable via the admin panel — no redeploy needed.

WebSocket upgrade does NOT carry version headers. Browsers cannot easily attach custom headers to a WS upgrade, and clients are already version-gated when they reach the WS via `/host` or `/join`.
