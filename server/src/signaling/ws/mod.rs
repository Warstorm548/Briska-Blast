//! WebSocket signaling endpoint. This module is the lifecycle orchestrator: it
//! upgrades the connection ([`ws_handler`]), runs the identify → register →
//! pump → cleanup phases ([`handle_socket`]), and owns the shared close-code
//! vocabulary. The per-phase work lives in the submodules:
//!
//!   identify      Phase-1 auth + peer-roster snapshot
//!   frame         Phase-3 inbound client-frame routing
//!   disconnect    grace windows / reconnect holds armed during cleanup
//!   session_ops   atomic Redis Lua mutations (end / promote / remove)
//!
//! No behavior or logic differs from the single-file version it was split from —
//! the public `crate::signaling::ws::ws_handler` surface is preserved.

mod disconnect;
mod frame;
mod identify;
mod session_ops;

/// The ready-barrier grace valve, re-exported for `/start` (the barrier is
/// seeded and armed there, but resolves in this module's frame handling).
pub(crate) use session_ops::spawn_ready_barrier;
/// Likewise for `/join`: armed there, but it ends in this module's lobby exit.
pub(crate) use session_ops::spawn_arrival_check;

use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path, State,
    },
    response::IntoResponse,
};
use std::borrow::Cow;
use std::net::SocketAddr;

use crate::{
    api::fetch_usernames,
    signaling::{protocol::ServerMsg, GraceKind},
    state::AppState,
};

use disconnect::{
    arm_host_disconnect_grace, arm_joiner_disconnect_grace, broadcast_peer_left,
};
use frame::handle_client_frame;
use identify::{identify, peer_roster, RosterError, RosterSnapshot};
use session_ops::{
    leave_lobby, promote_demote_or_end_active, remove_joiner_on_leave, LobbyExit,
};

// App-defined close codes in the WebSocket 4xxx range. Chosen to mirror
// the HTTP semantics a launcher developer already knows from REST.
const CLOSE_BAD_INITIAL: u16 = 4400;
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_FORBIDDEN: u16 = 4403;
const CLOSE_NOT_FOUND: u16 = 4404;
const CLOSE_INTERNAL: u16 = 4500;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(code): Path<String>,
    ConnectInfo(_addr): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, code, state))
}

/// Drive one signaling WebSocket end to end: authenticate the player (Identify),
/// reply with the `Identified` roster snapshot, register with the `SignalHub`, and
/// relay signaling/chat frames until the socket closes.
///
/// A per-connection span carries `session` and `player` so every line emitted
/// while this socket is live — including the signaling relay in `frame.rs`, which
/// runs inside this fn — is attributable to one session and player. `player` is
/// empty until Identify succeeds, then recorded.
#[tracing::instrument(skip(socket, state, code), fields(session = %code, player = tracing::field::Empty))]
async fn handle_socket(mut socket: WebSocket, code: String, state: AppState) {
    // Phase 1: Identify-frame auth with deadline.
    let (player_id, rejoin) =
        match identify(&mut socket, &code, &state).await {
            Ok(pair) => pair,
            Err(_) => return, // identify() already closed the socket with the right code
        };
    tracing::Span::current().record("player", player_id.as_str());

    // Phase 2: Register with SignalHub and announce arrival.
    // conn_id scopes the eventual leave_room call so an older socket's
    // cleanup can't evict a newer socket that re-bound this player_id.
    let (conn_id, mut rx) = state.signal_hub.join_room(&code, &player_id).await;

    // Snapshot the roster at identify time so the client doesn't need a poll.
    // `peers` excludes self (mesh targets); `seat_order` is the frozen seating
    // roster (empty until Start) the client uses to lay out Extended-mode portals.
    let roster = peer_roster(&state, &code, &player_id).await;
    let RosterSnapshot { host_player_id, peers, seats, seats_rev, seat_order } = match roster {
        Ok(r) => r,
        Err(RosterError::NotMember) => {
            // Our previous socket's cleanup freed our lobby place just now. The
            // client answers this close code by joining again.
            state.signal_hub.leave_room(&code, &player_id, conn_id).await;
            close_with(&mut socket, CLOSE_FORBIDDEN, "not_in_session").await;
            return;
        }
        Err(RosterError::Unavailable) => {
            // Session must have been deleted between membership check
            // and now — vanishingly rare race, but bail cleanly.
            close_with(&mut socket, CLOSE_NOT_FOUND, "session_gone").await;
            state.signal_hub.leave_room(&code, &player_id, conn_id).await;
            return;
        }
    };

    // The snapshot is newer than the one identify() authenticated against.
    let is_host = host_player_id == player_id;
    let in_lobby = seat_order.is_empty();

    // Resolve display names for everyone named in this frame (self, host, peers)
    // so the client labels the lobby/scoreboard by username rather than the
    // internal id. peer_roster already returned its own conn, so grab a fresh
    // one; a failure degrades to an empty map (clients fall back to `Player <id>`).
    let usernames = match state.redis.get().await {
        Ok(mut conn) => {
            let mut ids = Vec::with_capacity(peers.len() + 2);
            ids.push(player_id.clone());
            ids.push(host_player_id.clone());
            ids.extend(peers.iter().cloned());
            fetch_usernames(&mut conn, &ids).await
        }
        Err(_) => std::collections::HashMap::new(),
    };

    // The joining player's own name, reused for the PeerJoined broadcast below so
    // existing members can label the newcomer without another lookup. Empty when
    // unknown — peers then fall back to `Player <id>`.
    let self_username = usernames.get(&player_id).cloned().unwrap_or_default();

    // A non-empty seat_order means the match already started, so this identify
    // is either a process-death rejoiner (a fresh process that missed the TURN
    // credentials broadcast in StartSignaling) or a transient WS reconnect
    // (whose client already holds them and ignores these). Reuse the match's
    // set cached on the room at /start — the two cases are indistinguishable
    // here, and the cache makes both free: no per-identify Cloudflare call, so
    // repeated reconnects can't mint unboundedly. Cache miss (server restarted
    // mid-match) re-mints once and re-caches. Lobby identifies (empty
    // seat_order) skip all of this: theirs arrive at Start.
    let ice_servers = if seat_order.is_empty() {
        Vec::new()
    } else {
        match state.signal_hub.ice_servers(&code).await {
            Some(cached) => cached,
            None => {
                let minted = crate::turn::mint_ice_servers(&state.config).await;
                if !minted.is_empty() {
                    state
                        .signal_hub
                        .set_ice_servers(&code, minted.clone())
                        .await;
                }
                minted
            }
        }
    };

    let identified = ServerMsg::Identified {
        your_player_id: player_id.clone(),
        host_player_id,
        peers,
        seats: seats.clone(),
        seats_rev,
        seat_order,
        is_host,
        usernames,
        ice_servers,
    };
    if let Ok(text) = serde_json::to_string(&identified) {
        let _ = socket.send(Message::Text(text)).await;
    }

    state
        .signal_hub
        .broadcast(
            &code,
            ServerMsg::PeerJoined {
                player_id: player_id.clone(),
                username: self_username.clone(),
            },
            Some(&player_id),
        )
        .await;

    // Their slot was assigned at /join; everyone else learns of it here.
    if in_lobby {
        state
            .signal_hub
            .broadcast(&code, ServerMsg::SeatsChanged { seats, seats_rev }, Some(&player_id))
            .await;
    }

    tracing::info!(
        "ws: player {} identified in session {} (is_host={})",
        player_id, code, is_host
    );

    // Back from a mid-game drop: cancel the slot-hold timer so it doesn't free
    // our slot now that we're present — host or joiner alike. No-op when none
    // is armed (a fresh first identify, or already reconnected).
    state
        .signal_hub
        .take_grace(&code, &player_id, GraceKind::Reconnect)
        .await;

    // A host that returns *before* promotion also cancels the promotion timer
    // (take_grace wins the race against the timer firing) and tells peers it's
    // back so they clear the "host reconnecting…" state. After promotion the
    // ex-host re-Identifies as a normal joiner (is_host == false, the Promotion
    // entry already claimed by the timer), so this is skipped and they simply
    // re-mesh via the PeerJoined broadcast above.
    if is_host
        && state
            .signal_hub
            .take_grace(&code, &player_id, GraceKind::Promotion)
            .await
    {
        state
            .signal_hub
            .broadcast(
                &code,
                ServerMsg::HostReconnected { player_id: player_id.clone() },
                None,
            )
            .await;
        tracing::info!("ws: host {} reconnected to session {} within grace", player_id, code);
    }

    // A process-death rejoiner re-entering a *live* match (barrier already
    // resolved) pauses everyone while it re-meshes, so balls sent at its edge
    // don't bounce off a temporary wall. Only the client's explicit rejoin
    // declaration triggers this — a transient WS auto-reconnect (same process,
    // mesh intact) and the initial drop itself never pause. Released by the
    // rejoiner's ClientReady, its disconnect, or the valve, whichever first.
    if rejoin {
        match state.signal_hub.pause_for(&code, &player_id).await {
            crate::signaling::PauseOutcome::Paused => {
                state
                    .signal_hub
                    .broadcast(
                        &code,
                        ServerMsg::MatchPaused {
                            player_id: player_id.clone(),
                            username: self_username.clone(),
                            resume_timeout_secs: session_ops::PAUSE_VALVE_SECS,
                        },
                        None,
                    )
                    .await;
                session_ops::spawn_pause_valve(state.clone(), code.clone(), player_id.clone());
                tracing::info!(
                    "ws: session {} paused for rejoining player {} (valve {}s)",
                    code, player_id, session_ops::PAUSE_VALVE_SECS
                );
            }
            // Same rejoiner blipped again mid-rejoin: overlay already up, valve
            // already armed. A rejoin into a not-yet-started match needs no
            // pause — the whole room is still behind the connecting screen.
            crate::signaling::PauseOutcome::AlreadyPaused
            | crate::signaling::PauseOutcome::NotStarted => {}
        }
    }

    // Phase 3: Pump messages in both directions until either side closes.
    // Single owner of the WS — no split, no spawned tasks, no abort
    // coordination. select! polls both arms; either completion drops us
    // into cleanup.
    //
    // `explicit_leave` records that the client sent a `Leave` frame (a
    // deliberate "I'm out") rather than the socket merely dropping. Mid-match,
    // only a deliberate leave frees a joiner's Redis slot — a transient drop
    // keeps it so the player can reconnect and re-Identify. In the lobby both
    // free it.
    let mut explicit_leave = false;
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !handle_client_frame(&text, &code, &player_id, &state).await {
                            explicit_leave = true;
                            break; // explicit Leave
                        }
                    }
                    Some(Ok(Message::Close(_))) => break,
                    Some(Ok(Message::Ping(payload))) => {
                        // Axum auto-pongs by default, but be explicit for clarity.
                        let _ = socket.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {
                        // Binary/Pong frames — ignore.
                    }
                    Some(Err(e)) => {
                        tracing::debug!("ws: recv error from {}: {}", player_id, e);
                        break;
                    }
                    None => break, // stream ended
                }
            }
            outgoing = rx.recv() => {
                match outgoing {
                    Some(msg) => {
                        let text = match serde_json::to_string(&msg) {
                            Ok(t) => t,
                            Err(e) => {
                                tracing::error!("ws: failed to serialize ServerMsg: {}", e);
                                continue;
                            }
                        };
                        if socket.send(Message::Text(text)).await.is_err() {
                            break; // peer hung up
                        }
                    }
                    None => break, // hub dropped the sender
                }
            }
        }
    }

    // Phase 4: Cleanup. leave_room is scoped to our conn_id so a newer
    // socket that re-bound this player_id (duplicate identify) isn't
    // evicted by our late cleanup; `was_live` is false for exactly that
    // stale-socket case.
    let was_live = state.signal_hub.leave_room(&code, &player_id, conn_id).await;

    // A paused-for rejoiner that died again must not hold the match frozen
    // for the valve's full window — release its hold now. Gated on this being
    // the player's LIVE socket: a stale socket's late cleanup must not clear
    // the hold of a rejoiner that already rebound and is still re-meshing.
    // No-op for anyone without a pause hold (i.e. almost every disconnect).
    if was_live {
        session_ops::resume_if_cleared(&state, &code, &player_id).await;
    }

    // A lobby has its own, timer-free rules, and decides for itself who is host.
    let is_host = match leave_lobby(&state, &code, &player_id, explicit_leave, None).await {
        Ok(LobbyExit::Handled) => {
            tracing::info!("ws: player {} disconnected from session {}", player_id, code);
            return;
        }
        Ok(LobbyExit::MatchLive { is_host }) => is_host,
        Err(e) => {
            tracing::warn!("ws: disconnect cleanup failed for {} in {}: {}", player_id, code, e);
            return;
        }
    };

    // Past Waiting: the session must survive losing anyone.
    if is_host {
        // The host always announces departure (peers update their roster /
        // overlay), then arms grace or promotes.
        broadcast_peer_left(&state, &code, &player_id, explicit_leave).await;
        if explicit_leave {
            // Deliberate mid-game quit: promote now and DROP the ex-host
            // (keep=false) — they left, they're not coming back.
            if let Err(e) =
                promote_demote_or_end_active(&state, &code, &player_id, false).await
            {
                tracing::warn!("ws: host-leave promotion failed for {}: {}", code, e);
            }
        } else {
            // Transient drop: arm the 30s promotion timer AND the 2-min
            // reconnect slot-hold. If promotion fires, the ex-host is
            // demoted into joiners (kept) so they keep the rest of their
            // window and rejoin as a non-host.
            arm_host_disconnect_grace(&state, &code, &player_id).await;
        }
    } else if explicit_leave {
        // A joiner deliberately left. Announce, then drop them from the Redis
        // roster: keeps GET /session accurate and ends the match if the host is
        // now alone.
        broadcast_peer_left(&state, &code, &player_id, true).await;
        if let Err(e) = remove_joiner_on_leave(&state, &code, &player_id).await {
            tracing::warn!("ws: joiner-leave cleanup failed for {} in {}: {}", player_id, code, e);
        }
    } else {
        // Joiner transient drop mid-game: hold the slot for a rejoin window and
        // show peers a "reconnecting…" overlay. The final PeerLeft is deferred
        // to the slot-hold timeout (or superseded by PeerJoined on rejoin) —
        // do NOT announce a leave now.
        arm_joiner_disconnect_grace(&state, &code, &player_id).await;
    }

    tracing::info!("ws: player {} disconnected from session {}", player_id, code);
}

async fn close_with(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: Cow::Borrowed(reason),
    };
    let _ = socket.send(Message::Close(Some(frame))).await;
}
