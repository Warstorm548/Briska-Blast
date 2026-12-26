//! Atomic session-state mutations on host loss or joiner leave. Each is a single
//! Redis Lua script so the read → classify → write/delete happens as one
//! operation that can't race a concurrent `/session/:code/start` transition.
//! Used by the disconnect cleanup in [`super`] and [`super::disconnect`].

use chrono::Utc;
use deadpool_redis::redis::AsyncCommands;

use super::disconnect::{broadcast_peer_left, live_match_host};
use crate::{
    api::seats::{seat_script, SeatMap},
    signaling::protocol::ServerMsg,
    state::AppState,
};

/// How long the ready barrier waits for every seated player's `ClientReady`
/// before starting the match anyway. Sits under the clients' own 30s Preparing
/// deadline so a slow-but-alive lobby always resolves server-side first.
pub(crate) const READY_GRACE_SECS: u64 = 20;

/// How long a pause-on-rejoin may hold the match frozen before the valve
/// resumes it anyway (the rejoiner's edge then stays walled until its mesh
/// heals). Sits under the rejoiner's own 30s Preparing deadline, so a rejoin
/// that will ultimately fail can't freeze everyone for its full window.
pub(super) const PAUSE_VALVE_SECS: u64 = 25;

/// The shared unfreeze countdown clients run when a pause ends.
pub(super) const RESUME_COUNTDOWN_SECS: u64 = 3;

/// Release `player_id`'s pause hold and broadcast `MatchResumed` iff that
/// emptied the pause set. The one resume funnel — the rejoiner's
/// `ClientReady`, its disconnect cleanup, and the valve all call this, and
/// `clear_pause`'s remove-wins semantics make the broadcast single-shot.
pub(super) async fn resume_if_cleared(state: &AppState, code: &str, player_id: &str) {
    if state.signal_hub.clear_pause(code, player_id).await {
        state
            .signal_hub
            .broadcast(
                code,
                ServerMsg::MatchResumed { countdown_secs: RESUME_COUNTDOWN_SECS },
                None,
            )
            .await;
        tracing::info!("ws: session {} resuming ({}'s pause hold cleared)", code, player_id);
    }
}

/// Arm the pause valve when a rejoiner pauses the match: after
/// [`PAUSE_VALVE_SECS`], release its hold whether or not it finished
/// re-meshing (same spawned-timer shape as the ready barrier's valve;
/// `clear_pause` itself is the single-winner latch, so a rejoiner that
/// already readied up or dropped makes this a no-op).
pub(super) fn spawn_pause_valve(state: AppState, code: String, player_id: String) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(PAUSE_VALVE_SECS)).await;
        resume_if_cleared(&state, &code, &player_id).await;
    });
}

/// Resolve the ready barrier: tell the room the match is on and flip the
/// session `starting → active`. Called by exactly one winner of the
/// `match_started` latch — either the last `ClientReady` (`AllReady`) or the
/// grace valve (`force_match_start`) — so it runs once per match.
///
/// Ordering: broadcast first, then the Redis flip. The broadcast is what
/// unblocks clients; the status flip only affects later observers (GET
/// /session polls, rejoin classification), so its latency shouldn't sit in
/// front of the start signal.
pub(crate) async fn start_match(state: &AppState, code: &str) {
    state
        .signal_hub
        .broadcast(code, ServerMsg::MatchStarted {}, None)
        .await;
    activate_session(state, code).await;
}

/// Arm the barrier's grace valve at `/start`: after [`READY_GRACE_SECS`],
/// start the match for whoever is ready. The `match_started` latch (not this
/// timer) is the single-winner mechanism — if every player readied up first,
/// `force_match_start` reports the barrier already resolved and the valve
/// exits without acting. Deliberately NOT the `arm_grace` map: that refuses to
/// arm while the keyed player has a live socket, which everyone here does.
pub(crate) fn spawn_ready_barrier(state: AppState, code: String) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(READY_GRACE_SECS)).await;
        if state.signal_hub.force_match_start(&code).await {
            tracing::info!(
                "ws: session {} ready barrier timed out after {}s — starting anyway",
                code, READY_GRACE_SECS
            );
            start_match(&state, &code).await;
        }
    });
}

/// How long after `/join` a player has to open their connection. The client gives
/// up on the same deadline and tells the player (`MatchFlow.LobbyConnectTimeoutMsec`),
/// since a player who never connected is one the server cannot message.
const ARRIVAL_GRACE_SECS: u64 = 10;

/// Free the place `/join` just gave out if its player never connects. This is the
/// only timer in a lobby, and it never touches anyone who made it in: a connected
/// player is left alone, and one who connected and left again is already gone.
///
/// `joined_at_ms` ties the check to this one join, so it cannot evict a player who
/// has joined again since and is still on their way.
pub(crate) fn spawn_arrival_check(
    state: AppState,
    code: String,
    player_id: String,
    joined_at_ms: u64,
) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(ARRIVAL_GRACE_SECS)).await;
        if state.signal_hub.room_members(&code).await.contains(&player_id) {
            return;
        }
        if let Err(e) = leave_lobby(&state, &code, &player_id, false, Some(joined_at_ms)).await {
            tracing::warn!("ws: arrival check failed for {} in {}: {}", player_id, code, e);
        }
    });
}

/// Atomic `starting → active` status flip, the Redis half of the barrier
/// resolving. A Lua CAS modeled on `/start`'s `START_SCRIPT`: the read,
/// status check, and write happen as one Redis operation, so a concurrent
/// teardown (session deleted) or a duplicate activation can't interleave —
/// the loser just logs at debug. Losing is expected in benign races; the
/// in-memory `match_started` latch already made the start itself single-shot.
async fn activate_session(state: &AppState, code: &str) {
    // lua-cjson re-encode caveat: an empty `session.joiners` would come back as
    // `{}` (see remove_joiner_on_leave). It can't actually be empty here — a
    // Starting session froze ≥2 seats and a fully-emptied roster deletes the
    // session — but the gsub guard keeps this script safe if that ever shifts.
    const ACTIVATE_SCRIPT: &str = r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
  return cjson.encode({result = 'gone'})
end
local session = cjson.decode(raw)
if session.status ~= 'starting' then
  return cjson.encode({result = 'not_starting'})
end
session.status = 'active'
local encoded = cjson.encode(session)
if #session.joiners == 0 then
  encoded = string.gsub(encoded, '"joiners":{}', '"joiners":[]')
end
redis.call('SET', KEYS[1], encoded, 'EX', tonumber(ARGV[1]))
return cjson.encode({result = 'activated'})
"#;

    #[derive(serde::Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case")]
    enum ActivateOutcome {
        Activated,
        Gone,
        NotStarting,
    }

    let mut conn = match state.redis.get().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("ws: activate_session could not reach Redis for {}: {}", code, e);
            return;
        }
    };
    let script = deadpool_redis::redis::Script::new(ACTIVATE_SCRIPT);
    let raw: Result<String, _> = script
        .key(format!("session:{}", code))
        .arg(state.config.session_ttl_secs)
        .invoke_async(&mut *conn)
        .await;
    let outcome = raw
        .map_err(|e| e.to_string())
        .and_then(|r| serde_json::from_str::<ActivateOutcome>(&r).map_err(|e| e.to_string()));

    match outcome {
        Ok(ActivateOutcome::Activated) => {
            tracing::info!("ws: session {} is now active (ready barrier resolved)", code);
        }
        Ok(ActivateOutcome::Gone) | Ok(ActivateOutcome::NotStarting) => {
            tracing::debug!("ws: activate_session for {} was a no-op", code);
        }
        Err(e) => tracing::warn!("ws: activate_session failed for {}: {}", code, e),
    }
}

/// The shared tail of every path that ends a session: tear down its chat, then
/// tell the room.
///
/// The four end paths (win, host-lost-while-waiting, host-lost-mid-match,
/// last-player-left) each delete the session key their own way — some via
/// status-checked Lua — but they all finish here. Routing the chat teardown
/// through this one place keeps the retention decision in a single home instead
/// of four copies that could drift apart; `chat::transcript::on_session_end`
/// then decides whether the transcript is evidence or is discarded.
///
/// Ordering matters: chat is torn down *before* the broadcast, so a moderator
/// watching the panel never sees a session linger after its players were told it
/// was over.
///
/// The fifth end path, `api::session::close_session`, is a plain REST DELETE that
/// broadcasts to everyone but the host who asked for it, so it calls the chat
/// teardown directly.
pub(super) async fn announce_session_end(state: &AppState, code: &str, reason: &'static str) {
    crate::chat::transcript::on_session_end(state, code).await;
    state
        .signal_hub
        .broadcast(code, ServerMsg::SessionEnded { reason }, None)
        .await;
}

/// The single, shared "this session is over" teardown: delete the session from
/// Redis (idempotent) and broadcast `SessionEnded { reason }` to the room. The
/// win path calls this with `reason = "game_over"` right after its `GameOver` UI
/// signal — it performs the same DEL-then-`SessionEnded` shape the host-loss and
/// last-player-left branches do below, so the win path reuses the one cleanup
/// concept rather than introducing a parallel teardown. A later WS-close then
/// finds the session gone and no-ops, so no spurious host promotion fires.
///
/// Unlike `leave_lobby` / `remove_joiner_on_leave`, this needs no
/// atomic status-checked Lua: the match is already active and decided over, so
/// there's no concurrent `/start` transition to race.
pub(super) async fn end_session(state: &AppState, code: &str, reason: &'static str) {
    match state.redis.get().await {
        Ok(mut conn) => {
            if let Err(e) = conn.del::<_, ()>(format!("session:{}", code)).await {
                tracing::warn!("ws: end_session DEL failed for {}: {}", code, e);
            }
        }
        Err(e) => tracing::warn!("ws: end_session could not reach Redis for {}: {}", code, e),
    }
    announce_session_end(state, code, reason).await;
    tracing::info!("ws: session {} ended ({})", code, reason);
}

/// What [`leave_lobby`] found, so the caller knows whether the match rules apply.
pub(super) enum LobbyExit {
    /// The session is still a lobby (or already gone); everything is done.
    Handled,
    /// The session is past Waiting. Nothing was changed: the caller applies the
    /// match's own disconnect rules. `is_host` is read from the session just now,
    /// because a socket's own idea of who is host goes stale on any promotion.
    MatchLive { is_host: bool },
}

/// The one exit from a lobby, for a deliberate leave and a dropped connection
/// alike: there are no grace timers before Start. Removes the player and frees
/// their slot (remembering them as its last holder, so they get it back if it is
/// still free when they return). If they were the host, the connected player in
/// the lowest slot takes over; if nobody else is connected the lobby ends.
///
/// The script decides who is host from the session, never from the departing
/// socket: a socket only knows who was host when it connected, which is wrong
/// after any promotion.
///
/// Atomic for the same reason as the rest of this file: `/start` can land at any
/// moment, and then the match rules must win.
///
/// `only_join` limits the exit to a joiner still holding the place that one `/join`
/// gave them (see [`spawn_arrival_check`]); `None` removes the player regardless.
pub(super) async fn leave_lobby(
    state: &AppState,
    code: &str,
    player_id: &str,
    explicit_leave: bool,
    only_join: Option<u64>,
) -> Result<LobbyExit, String> {
    // KEYS[1] = session key
    // ARGV[1] = departing player_id
    // ARGV[2] = JSON array of the other currently-connected player_ids
    // ARGV[3] = session TTL seconds
    // ARGV[4] = joined_at_ms the player must still have, or '' for no condition
    const LEAVE_LOBBY_SCRIPT: &str = r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
  return cjson.encode({result = 'gone'})
end
local session = cjson.decode(raw)
if session.status ~= 'waiting' then
  return cjson.encode({result = 'match_live', is_host = session.host_player_id == ARGV[1]})
end
ensure_seats(session)
if not session.seats[ARGV[1]] then
  return cjson.encode({result = 'gone'})
end
if ARGV[4] ~= '' then
  local same_join = false
  for _, j in ipairs(session.joiners) do
    if j.player_id == ARGV[1] and j.joined_at_ms == tonumber(ARGV[4]) then
      same_join = true
    end
  end
  if not same_join then
    return cjson.encode({result = 'gone'})
  end
end
local connected = {}
for _, pid in ipairs(cjson.decode(ARGV[2])) do
  connected[pid] = true
end
-- Lowest-slotted connected member other than the one leaving.
local successor = nil
for pid, seat in pairs(session.seats) do
  if pid ~= ARGV[1] and connected[pid]
     and (not successor or seat < session.seats[successor]) then
    successor = pid
  end
end
if not successor then
  redis.call('DEL', KEYS[1])
  return cjson.encode({result = 'ended'})
end
free_seat(session, ARGV[1])
local was_host = session.host_player_id == ARGV[1]
local remove = was_host and successor or ARGV[1]
for i, j in ipairs(session.joiners) do
  if j.player_id == remove then
    table.remove(session.joiners, i)
    break
  end
end
if was_host then
  session.host_player_id = successor
end
redis.call('SET', KEYS[1], encode_session(session), 'EX', tonumber(ARGV[3]))
return cjson.encode({
  result = 'left',
  seats = session.seats,
  seats_rev = session.seats_rev,
  new_host = was_host and successor or nil,
})
"#;

    #[derive(serde::Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case")]
    enum LeaveOutcome {
        Left {
            seats: SeatMap,
            seats_rev: u64,
            #[serde(default)]
            new_host: Option<String>,
        },
        Ended,
        Gone,
        MatchLive {
            is_host: bool,
        },
    }

    let connected = state.signal_hub.room_members(code).await;
    if connected.iter().any(|p| p == player_id) {
        // Already back on a newer socket; this one's late cleanup must not evict
        // them. If a match is running, its rules make the same check themselves.
        return Ok(match live_match_host(state, code).await {
            Some(host) => LobbyExit::MatchLive { is_host: host == player_id },
            None => LobbyExit::Handled,
        });
    }
    let connected_json = serde_json::to_string(&connected).map_err(|e| e.to_string())?;

    let mut conn = state.redis.get().await.map_err(|e| e.to_string())?;
    let raw: String = seat_script(LEAVE_LOBBY_SCRIPT)
        .key(format!("session:{}", code))
        .arg(player_id)
        .arg(connected_json)
        .arg(state.config.session_ttl_secs)
        .arg(only_join.map(|ms| ms.to_string()).unwrap_or_default())
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    drop(conn);
    let outcome: LeaveOutcome =
        serde_json::from_str(&raw).map_err(|e| format!("malformed leave-lobby lua result: {e}"))?;

    match outcome {
        LeaveOutcome::MatchLive { is_host } => return Ok(LobbyExit::MatchLive { is_host }),
        LeaveOutcome::Gone => {}
        LeaveOutcome::Ended => {
            announce_session_end(state, code, "last_player_left").await;
            tracing::info!("ws: lobby {} closed (last player {} left)", code, player_id);
        }
        LeaveOutcome::Left { seats, seats_rev, new_host } => {
            if only_join.is_some() {
                tracing::info!(
                    "ws: {} joined {} but never connected within {}s, slot freed",
                    player_id, code, ARRIVAL_GRACE_SECS
                );
            }
            // They may have reconnected between the check above and the script, and
            // would now be watching a lobby they are not in. Drop that connection:
            // their client re-dials, is told it has no place, and joins again.
            if state.signal_hub.disconnect(code, player_id).await {
                tracing::info!("ws: {} reconnected to {} mid-removal, dropped to rejoin", player_id, code);
            }
            broadcast_peer_left(state, code, player_id, explicit_leave).await;
            if let Some(new_host) = new_host {
                tracing::info!("ws: lobby {} host {} left, {} promoted", code, player_id, new_host);
                state
                    .signal_hub
                    .broadcast(code, ServerMsg::HostChanged { player_id: new_host }, None)
                    .await;
            }
            state
                .signal_hub
                .broadcast(code, ServerMsg::SeatsChanged { seats, seats_rev }, None)
                .await;
        }
    }
    Ok(LobbyExit::Handled)
}

/// Promote the next player after a host is lost from a live (past-Waiting)
/// session, or end the session if too few players remain to continue. Picks the
/// **oldest still-connected joiner** — chronological join order, skipping any
/// joiner whose WS is gone — and requires at least two connected players to
/// keep playing (a lone survivor has no one to play, matching the design's
/// "1 player remains → session ends"). Atomic single Lua script, guarded on the
/// departing player still being the host so a double disconnect can't promote
/// twice.
///
/// When `keep_ex_host` is true (a transient host drop), the departing host is
/// **demoted into `joiners`** at the back of the join order so they remain a
/// member and can rejoin as a non-host within their reconnect window. When false
/// (a deliberate host `Leave`), they're dropped. In the promoted branch
/// `joiners` is always non-empty (promotion needs ≥2 connected joiners, so ≥1
/// remains after removing the promoted one), so the empty-table re-encode quirk
/// can't arise.
pub(super) async fn promote_demote_or_end_active(
    state: &AppState,
    code: &str,
    departing_host: &str,
    keep_ex_host: bool,
) -> Result<(), String> {
    // KEYS[1] = session key
    // ARGV[1] = departing host player_id (guard)
    // ARGV[2] = JSON array of currently-connected player_ids
    // ARGV[3] = session TTL seconds
    // ARGV[4] = now in ms (joined_at_ms for the demoted ex-host)
    // ARGV[5] = "1" to demote-and-keep the ex-host, "0" to drop them
    const PROMOTE_OR_END_SCRIPT: &str = r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
  return cjson.encode({result = 'gone'})
end
local session = cjson.decode(raw)
if session.status == 'waiting' then
  return cjson.encode({result = 'not_active'})
end
if session.host_player_id ~= ARGV[1] then
  return cjson.encode({result = 'not_host'})
end
local connected = {}
for _, pid in ipairs(cjson.decode(ARGV[2])) do
  connected[pid] = true
end
local promote_idx = nil
local connected_count = 0
for i, j in ipairs(session.joiners) do
  if connected[j.player_id] then
    connected_count = connected_count + 1
    if promote_idx == nil then
      promote_idx = i
    end
  end
end
if connected_count >= 2 then
  local new_host = session.joiners[promote_idx].player_id
  table.remove(session.joiners, promote_idx)
  session.host_player_id = new_host
  if ARGV[5] == '1' then
    -- Demote the ex-host to the back of the join order (kept for reconnect).
    table.insert(session.joiners, {player_id = ARGV[1], joined_at_ms = tonumber(ARGV[4])})
  end
  redis.call('SET', KEYS[1], cjson.encode(session), 'EX', tonumber(ARGV[3]))
  return cjson.encode({result = 'promoted', new_host = new_host})
else
  redis.call('DEL', KEYS[1])
  return cjson.encode({result = 'ended'})
end
"#;

    #[derive(serde::Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case")]
    enum PromoteOutcome {
        Promoted { new_host: String },
        Ended,
        Gone,
        NotActive,
        NotHost,
    }

    // Live members at promotion time. The departing host's sender was already
    // removed by leave_room before this runs, so it won't appear here; filter
    // anyway to be defensive.
    let connected: Vec<String> = state
        .signal_hub
        .room_members(code)
        .await
        .into_iter()
        .filter(|p| p != departing_host)
        .collect();
    let connected_json = serde_json::to_string(&connected).map_err(|e| e.to_string())?;

    let now_ms = Utc::now().timestamp_millis().max(0) as u64;
    let mut conn = state.redis.get().await.map_err(|e| e.to_string())?;
    let script = deadpool_redis::redis::Script::new(PROMOTE_OR_END_SCRIPT);
    let raw: String = script
        .key(format!("session:{}", code))
        .arg(departing_host)
        .arg(connected_json)
        .arg(state.config.session_ttl_secs)
        .arg(now_ms)
        .arg(if keep_ex_host { "1" } else { "0" })
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    let outcome: PromoteOutcome =
        serde_json::from_str(&raw).map_err(|e| format!("malformed promote lua result: {e}"))?;

    match outcome {
        PromoteOutcome::Promoted { new_host } => {
            state
                .signal_hub
                .broadcast(code, ServerMsg::HostChanged { player_id: new_host.clone() }, None)
                .await;
            tracing::info!("ws: session {} promoted {} to host after host loss", code, new_host);
        }
        PromoteOutcome::Ended => {
            announce_session_end(state, code, "host_disconnect").await;
            tracing::info!("ws: session {} ended after host loss (too few players remain)", code);
        }
        // Already handled by another path (concurrent promotion, the session
        // was torn down elsewhere, or it was never active). No broadcast.
        PromoteOutcome::Gone | PromoteOutcome::NotActive | PromoteOutcome::NotHost => {
            tracing::debug!("ws: promote_demote_or_end_active for {} was a no-op", code);
        }
    }
    Ok(())
}

/// On an explicit mid-match joiner leave (or an elapsed rejoin window), remove
/// that joiner from the session's Redis roster. Keeps GET /session honest and, if
/// the leave empties the roster (only the host remains), ends the now-unplayable
/// match. A transient socket drop never reaches here — it keeps the slot for
/// reconnect. Lobby exits go through [`leave_lobby`] instead.
///
/// Atomic for the same reason `leave_lobby` is: a non-atomic
/// GET-then-SET races with `/session/:code/start`. Here the single Lua
/// script reads, removes, status-checks, and writes/deletes as one operation.
/// `/start`'s own CAS (its `expected_joiner_count` guard) handles the
/// cross-operation race — if this removal lands between /start's WS-ready
/// check and its transaction, /start sees the count mismatch and retries.
pub(super) async fn remove_joiner_on_leave(
    state: &AppState,
    code: &str,
    player_id: &str,
) -> Result<(), String> {
    // lua-cjson encodes an empty Lua table as `{}` (a JSON object). If
    // removing the last joiner empties `session.joiners`, the naive re-encode
    // would write `"joiners":{}`, which then fails to deserialize into the
    // Rust `Vec<JoinerEntry>`. The `string.gsub` below forces it back to `[]`
    // in that one case.
    //
    // Safety of the literal-substring gsub: it intentionally targets the exact
    // JSON fragment lua-cjson produces for an empty `session.joiners`. No other
    // session field can contain that substring — `code` is from a brace-free
    // alphabet, `host_player_id` is digits, `gamemode`/`status` are fixed
    // lowercase words, and `player_count` is a number. Revisit this gsub if the
    // Session shape gains a free-form string field.
    const REMOVE_JOINER_ON_LEAVE_SCRIPT: &str = r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
  return cjson.encode({result = 'not_found'})
end
local session = cjson.decode(raw)
local found_idx = nil
for i, j in ipairs(session.joiners) do
  if j.player_id == ARGV[1] then
    found_idx = i
    break
  end
end
if not found_idx then
  return cjson.encode({result = 'not_joiner'})
end
table.remove(session.joiners, found_idx)
if session.status ~= 'waiting' and #session.joiners == 0 then
  redis.call('DEL', KEYS[1])
  return cjson.encode({result = 'ended'})
end
local encoded = cjson.encode(session)
if #session.joiners == 0 then
  encoded = string.gsub(encoded, '"joiners":{}', '"joiners":[]')
end
redis.call('SET', KEYS[1], encoded, 'EX', tonumber(ARGV[2]))
return cjson.encode({result = 'removed'})
"#;

    #[derive(serde::Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case")]
    enum RemoveOutcome {
        Removed,
        Ended,
        NotFound,
        NotJoiner,
    }

    let mut conn = state.redis.get().await.map_err(|e| e.to_string())?;
    let script = deadpool_redis::redis::Script::new(REMOVE_JOINER_ON_LEAVE_SCRIPT);
    let raw: String = script
        .key(format!("session:{}", code))
        .arg(player_id)
        .arg(state.config.session_ttl_secs)
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    let outcome: RemoveOutcome =
        serde_json::from_str(&raw).map_err(|e| format!("malformed lua result: {e}"))?;

    match outcome {
        RemoveOutcome::Removed => {
            tracing::info!("ws: removed joiner {} from session {}", player_id, code);
        }
        RemoveOutcome::Ended => {
            announce_session_end(state, code, "last_player_left").await;
            tracing::info!("ws: session {} ended (last peer left, host alone)", code);
        }
        RemoveOutcome::NotFound | RemoveOutcome::NotJoiner => {}
    }
    Ok(())
}
