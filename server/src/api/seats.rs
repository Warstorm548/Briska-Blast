//! Lobby slot assignment: who sits in P1–P4, and `POST /session/{code}/seat`,
//! the host's control over it.
//!
//! The rules live in [`SEATS_LUA`], a set of Lua helpers prepended to every
//! script that seats or unseats someone (join, lobby leave, slot change, start).
//! Running them inside Redis is what stops two simultaneous actions from putting
//! two players in one slot.
//!
//! Slots are stored on the session record itself, so they expire and are deleted
//! with it.

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use deadpool_redis::redis::Script;
use serde::Deserialize;
use shared::protocol::messages::{SetSeatRequest, MAX_SEATS};
use std::collections::HashMap;
use std::net::SocketAddr;

use super::{client_ip, validate_player};
use crate::{
    error::{AppError, Result},
    signaling::ServerMsg,
    state::AppState,
};

/// player_id → slot number (1 = P1 … 4 = P4).
pub type SeatMap = HashMap<String, u8>;

/// Shared helpers. Invariants they maintain on `session`:
///   * `seats` maps each lobby member to a distinct slot;
///   * `last_seats` maps a departed player to the slot they last held. An empty
///     slot has at most one last holder and a filled slot has none, so filling a
///     slot by any route (`take_seat`) erases its note.
///
/// `encode_session` repairs lua-cjson's empty-table quirk for `joiners`, the one
/// `Vec` that can be empty here. Both seat fields are maps, where `{}` is right.
const SEATS_LUA: &str = r#"
local MAX_SEATS = 4
local function seat_holder(session, seat)
  for pid, s in pairs(session.seats) do
    if s == seat then return pid end
  end
  return nil
end
local function forget_last_holder(session, seat)
  for pid, s in pairs(session.last_seats) do
    if s == seat then session.last_seats[pid] = nil end
  end
end
local function take_seat(session, pid, seat)
  forget_last_holder(session, seat)
  session.last_seats[pid] = nil
  session.seats[pid] = seat
end
local function assign_seat(session, pid)
  if session.seats[pid] then return end
  local seat = session.last_seats[pid]
  if not seat or seat_holder(session, seat) then
    seat = nil
    for i = 1, MAX_SEATS do
      if not seat_holder(session, i) then
        seat = i
        break
      end
    end
  end
  if seat then take_seat(session, pid, seat) end
end
local function free_seat(session, pid)
  local seat = session.seats[pid]
  if not seat then return end
  session.seats[pid] = nil
  forget_last_holder(session, seat)
  session.last_seats[pid] = seat
end
-- Seats every member who has none. Normally a no-op; it is what gives slots to a
-- lobby created before the server stored them (host first, then join order).
local function ensure_seats(session)
  session.seats = session.seats or {}
  session.last_seats = session.last_seats or {}
  assign_seat(session, session.host_player_id)
  for _, j in ipairs(session.joiners) do
    assign_seat(session, j.player_id)
  end
end
-- Every write of the slots goes through here, so this is also where their revision
-- moves on. Read `session.seats_rev` after calling it, not before.
local function encode_session(session)
  session.seats_rev = (session.seats_rev or 0) + 1
  local encoded = cjson.encode(session)
  if #session.joiners == 0 then
    encoded = string.gsub(encoded, '"joiners":{}', '"joiners":[]')
  end
  return encoded
end
"#;

/// Build a script with the seat helpers in scope.
pub(crate) fn seat_script(body: &str) -> Script {
    Script::new(&format!("{SEATS_LUA}\n{body}"))
}

// KEYS[1] = session key
// ARGV[1] = caller, must be the current host
// ARGV[2] = player to move
// ARGV[3] = destination slot (1-4, validated Rust-side)
// ARGV[4] = session TTL in seconds
const SET_SEAT_SCRIPT: &str = r#"
local raw = redis.call('GET', KEYS[1])
if not raw then
  return cjson.encode({result = 'not_found'})
end
local session = cjson.decode(raw)
if session.host_player_id ~= ARGV[1] then
  return cjson.encode({result = 'not_host'})
end
if session.status ~= 'waiting' then
  return cjson.encode({result = 'not_waiting'})
end
ensure_seats(session)
local target = ARGV[2]
local from = session.seats[target]
if not from then
  return cjson.encode({result = 'target_not_in_session'})
end
local to = tonumber(ARGV[3])
if from ~= to then
  local other = seat_holder(session, to)
  take_seat(session, target, to)
  if other then take_seat(session, other, from) end
end
redis.call('SET', KEYS[1], encode_session(session), 'EX', tonumber(ARGV[4]))
return cjson.encode({result = 'ok', seats = session.seats, seats_rev = session.seats_rev})
"#;

#[derive(Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum SetSeatOutcome {
    Ok { seats: SeatMap, seats_rev: u64 },
    NotFound,
    NotHost,
    NotWaiting,
    TargetNotInSession,
}

/// Host-only, lobby-only: move a player to a slot, swapping with whoever is
/// already there. Broadcasts the resulting full map as `SeatsChanged`.
pub async fn set_seat(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(code): Path<String>,
    Json(body): Json<SetSeatRequest>,
) -> Result<StatusCode> {
    let ip = client_ip(&ConnectInfo(addr), &headers);
    if state.rl_session.check_key(&ip).is_err() {
        state.warn_rate_limited(&ip, "slot change");
        return Err(AppError::TooManyRequests);
    }
    if !(1..=MAX_SEATS).contains(&body.seat) {
        return Err(AppError::BadRequest("invalid_seat".to_string()));
    }

    let mut conn = state
        .redis
        .get()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    validate_player(&mut conn, &body.player_id, &body.secret_token).await?;

    let raw: String = seat_script(SET_SEAT_SCRIPT)
        .key(format!("session:{}", code))
        .arg(&body.player_id)
        .arg(&body.target_player_id)
        .arg(body.seat)
        .arg(state.config.session_ttl_secs)
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let outcome: SetSeatOutcome = serde_json::from_str(&raw)
        .map_err(|e| AppError::Internal(format!("malformed set-seat lua result: {e}")))?;

    match outcome {
        SetSeatOutcome::Ok { seats, seats_rev } => {
            state
                .signal_hub
                .broadcast(&code, ServerMsg::SeatsChanged { seats, seats_rev }, None)
                .await;
            tracing::info!(
                "host {} moved {} to P{} in session {}",
                body.player_id, body.target_player_id, body.seat, code
            );
            Ok(StatusCode::NO_CONTENT)
        }
        SetSeatOutcome::NotFound => Err(AppError::NotFound),
        SetSeatOutcome::NotHost => Err(AppError::Unauthorized),
        SetSeatOutcome::NotWaiting => {
            Err(AppError::Conflict("session_already_active".to_string()))
        }
        SetSeatOutcome::TargetNotInSession => {
            Err(AppError::BadRequest("target_not_in_session".to_string()))
        }
    }
}
