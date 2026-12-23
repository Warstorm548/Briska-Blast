//! Disconnect cleanup orchestration: the grace windows a dropped mid-game player
//! gets before their slot is freed (or, for a host, the next player is
//! promoted). These functions arm timers and announce the "reconnecting…"
//! overlays; the atomic Redis mutations they trigger live in
//! [`super::session_ops`].

use deadpool_redis::redis::AsyncCommands;
use std::{convert::Infallible, time::Duration};
use tokio::time::Instant;

use super::session_ops::{promote_demote_or_end_active, remove_joiner_on_leave};
use crate::{
    api::Session,
    signaling::{protocol::ServerMsg, GraceKind},
    state::AppState,
};
use shared::types::session::SessionStatus;

/// How long a mid-game host has to re-Identify after their WebSocket drops
/// before the server promotes the next player in join order (or ends the
/// session). Also the duration peers show a "reconnecting…" overlay (broadcast
/// in `HostReconnecting` / `PeerReconnecting`). Const for now; promoting it to
/// runtime config is a later refinement.
const PROMOTION_GRACE: Duration = Duration::from_secs(30);

/// How long ANY dropped mid-game player's session slot is held so they can
/// rejoin by re-entering the code, before it is freed permanently. Longer than
/// `PROMOTION_GRACE` so a full process relaunch + manual code entry can make it
/// back. A promoted-away ex-host is demoted into `joiners` (kept, not removed)
/// and keeps the remainder of this window, rejoining as a non-host.
const RECONNECT_GRACE: Duration = Duration::from_secs(120);

/// How often peers are told how long a dropped player has left. Clients count
/// down on their own in between, so this only bounds how long a missed frame or
/// a moved deadline can leave a wrong number on screen.
const COUNTDOWN_SYNC_INTERVAL: Duration = Duration::from_secs(15);

/// How long after `PROMOTION_GRACE` a host drop is still treated as unresolved.
/// The promotion timer and a countdown tick both land on the 30s mark; without
/// this margin a tick that beat the session teardown would announce the longer
/// window for a match that is about to end.
const PROMOTION_SETTLE: Duration = Duration::from_secs(1);

/// How long a dropped player really has left, or `None` when there is nothing
/// true to announce. `others_connected` excludes the dropped player.
///
/// Everyone gets `RECONNECT_GRACE`, with one exception: when a host drops and
/// fewer than two others are connected, `promote_demote_or_end_active` ends the
/// session at `PROMOTION_GRACE`, so that is the deadline that matters.
fn countdown_remaining(
    elapsed: Duration,
    host_dropped: bool,
    others_connected: usize,
) -> Option<Duration> {
    let promotion_unresolved = host_dropped && elapsed < PROMOTION_GRACE + PROMOTION_SETTLE;
    let window = if promotion_unresolved && others_connected < 2 {
        PROMOTION_GRACE
    } else {
        RECONNECT_GRACE
    };
    window.checked_sub(elapsed).filter(|left| !left.is_zero())
}

/// Broadcast a `PeerLeft` with the right reason for a deliberate vs transient
/// departure (the common shape used across the cleanup branches).
pub(super) async fn broadcast_peer_left(state: &AppState, code: &str, player_id: &str, explicit_leave: bool) {
    state
        .signal_hub
        .broadcast(
            code,
            ServerMsg::PeerLeft {
                player_id: player_id.to_string(),
                reason: if explicit_leave { "leave" } else { "disconnect" },
            },
            None,
        )
        .await;
}

/// Read-only: is `code` a live match (past Waiting)? A missing / undecodable
/// session, or one that's `Ended`, counts as not active.
pub(super) async fn session_status_is_active(state: &AppState, code: &str) -> bool {
    let Ok(mut conn) = state.redis.get().await else {
        return false;
    };
    let raw: Option<String> = conn.get(format!("session:{}", code)).await.unwrap_or(None);
    let Some(raw) = raw else {
        return false;
    };
    matches!(
        serde_json::from_str::<Session>(&raw).map(|s| s.status),
        Ok(SessionStatus::Starting) | Ok(SessionStatus::Active)
    )
}

/// Arm a dropped mid-game host's grace: a 30s `Promotion` timer (promote the
/// next player, demoting this host into joiners so they keep their window) AND
/// the shared 2-min `Reconnect` slot-hold (below). Announces `HostReconnecting`
/// so peers show the overlay. The reconnect path takes whichever entry applies,
/// waking the relevant timer task early.
pub(super) async fn arm_host_disconnect_grace(state: &AppState, code: &str, host_id: &str) {
    let Some(promo_rx) = state.signal_hub.arm_grace(code, host_id, GraceKind::Promotion).await
    else {
        // The host already has a live socket (it reconnected on a new connection
        // before this stale disconnect path ran) — don't arm or announce grace
        // against a host that's actually present.
        tracing::info!("ws: host {} already present in session {}, grace not armed", host_id, code);
        return;
    };

    state
        .signal_hub
        .broadcast(
            code,
            ServerMsg::HostReconnecting {
                player_id: host_id.to_string(),
                grace_secs: PROMOTION_GRACE.as_secs(),
            },
            None,
        )
        .await;
    tracing::info!("ws: host {} dropped from active session {} — {}s promotion grace, {}s rejoin hold",
        host_id, code, PROMOTION_GRACE.as_secs(), RECONNECT_GRACE.as_secs());

    // Promotion timer: at PROMOTION_GRACE, claim the entry (single-winner vs the
    // host reconnecting) and promote the next player, keeping the ex-host as a
    // demoted joiner so they can still rejoin within the reconnect hold.
    {
        let state = state.clone();
        let code = code.to_string();
        let host_id = host_id.to_string();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(PROMOTION_GRACE) => {
                    if state.signal_hub.take_grace(&code, &host_id, GraceKind::Promotion).await {
                        if let Err(e) = promote_demote_or_end_active(&state, &code, &host_id, true).await {
                            tracing::warn!("ws: host-grace promotion failed for {}: {}", code, e);
                        }
                    }
                }
                _ = promo_rx => { /* host re-Identified before promotion */ }
            }
        });
    }

    // Reconnect slot-hold for the (possibly demoted) ex-host.
    arm_reconnect_slot_hold(state, code, host_id.to_string(), true).await;
}

/// Arm a dropped mid-game joiner's reconnect window: announce `PeerReconnecting`
/// (peers show the overlay) and start the shared 2-min slot-hold. No promotion
/// timer — joiners aren't host candidates.
pub(super) async fn arm_joiner_disconnect_grace(state: &AppState, code: &str, player_id: &str) {
    // Arm the hold + spawn the timer; only announce the overlay when a hold was
    // actually armed (false ⇒ the joiner already reconnected on a new socket).
    if arm_reconnect_slot_hold(state, code, player_id.to_string(), false).await {
        state
            .signal_hub
            .broadcast(
                code,
                ServerMsg::PeerReconnecting {
                    player_id: player_id.to_string(),
                    grace_secs: PROMOTION_GRACE.as_secs(),
                },
                None,
            )
            .await;
        tracing::info!("ws: joiner {} dropped from active session {} — {}s rejoin hold",
            player_id, code, RECONNECT_GRACE.as_secs());
    }
}

/// Arm (if not already) the 2-min `Reconnect` slot-hold for `player_id` and spawn
/// the timer that frees their slot when it elapses. Returns `true` if a hold is
/// now pending (false if the player already has a live socket, so nothing to
/// hold). Shared by the host and joiner disconnect paths; `host_dropped` only
/// affects the deadline announced to peers, never the hold itself.
async fn arm_reconnect_slot_hold(
    state: &AppState,
    code: &str,
    player_id: String,
    host_dropped: bool,
) -> bool {
    let Some(recon_rx) = state
        .signal_hub
        .arm_grace(code, &player_id, GraceKind::Reconnect)
        .await
    else {
        return false;
    };

    let state = state.clone();
    let code = code.to_string();
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(RECONNECT_GRACE) => {
                // Window elapsed: claim it (single-winner vs a late reconnect)
                // and free the slot for good.
                if state.signal_hub.take_grace(&code, &player_id, GraceKind::Reconnect).await {
                    free_member_after_timeout(&state, &code, &player_id).await;
                }
            }
            _ = recon_rx => { /* player rejoined within the window */ }
            // Never completes: it runs only for as long as the hold does, and is
            // dropped with it.
            never = announce_countdown(&state, &code, &player_id, host_dropped) => match never {},
        }
    });
    true
}

/// Tell peers how long `player_id` has left, immediately and then every
/// [`COUNTDOWN_SYNC_INTERVAL`]. The figure is recomputed per tick because a
/// host's deadline depends on who else is connected at that moment.
///
/// Silent while the player is back in the room (their identify registers before
/// it cancels the hold) or once the match is over, so a late tick can't start a
/// countdown nobody will ever clear.
async fn announce_countdown(
    state: &AppState,
    code: &str,
    player_id: &str,
    host_dropped: bool,
) -> Infallible {
    let dropped_at = Instant::now();
    let mut ticks = tokio::time::interval(COUNTDOWN_SYNC_INTERVAL);
    loop {
        ticks.tick().await; // the first tick is immediate
        if !session_status_is_active(state, code).await {
            continue;
        }
        let present = state.signal_hub.room_members(code).await;
        if present.iter().any(|p| p == player_id) {
            continue;
        }
        let Some(left) = countdown_remaining(dropped_at.elapsed(), host_dropped, present.len())
        else {
            continue;
        };
        let remaining_secs = left.as_secs_f64().round() as u64;
        state
            .signal_hub
            .broadcast(
                code,
                ServerMsg::ReconnectCountdown { player_id: player_id.to_string(), remaining_secs },
                None,
            )
            .await;
        tracing::debug!(
            "ws: reconnect countdown for {} in session {}: {}s left",
            player_id, code, remaining_secs
        );
    }
}

/// A held slot's rejoin window elapsed: tell peers the player is gone for good
/// and free their Redis slot (reusing the explicit-leave removal, which also
/// ends the session if this leaves the host alone).
async fn free_member_after_timeout(state: &AppState, code: &str, player_id: &str) {
    state
        .signal_hub
        .broadcast(
            code,
            ServerMsg::PeerLeft { player_id: player_id.to_string(), reason: "reconnect_timeout" },
            None,
        )
        .await;
    if let Err(e) = remove_joiner_on_leave(state, code, player_id).await {
        tracing::warn!("ws: reconnect-timeout cleanup failed for {} in {}: {}", player_id, code, e);
    }
    tracing::info!("ws: player {} rejoin window elapsed in session {} — slot freed", player_id, code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(elapsed: u64, host_dropped: bool, others: usize) -> Option<u64> {
        countdown_remaining(Duration::from_secs(elapsed), host_dropped, others)
            .map(|d| d.as_secs())
    }

    #[test]
    fn joiner_gets_the_full_hold_however_few_remain() {
        assert_eq!(left(0, false, 3), Some(120));
        assert_eq!(left(0, false, 1), Some(120));
        assert_eq!(left(105, false, 1), Some(15));
    }

    #[test]
    fn host_gets_the_full_hold_when_someone_can_be_promoted() {
        assert_eq!(left(0, true, 2), Some(120));
        assert_eq!(left(15, true, 3), Some(105));
    }

    #[test]
    fn host_deadline_is_the_promotion_mark_when_the_match_would_end() {
        assert_eq!(left(0, true, 1), Some(30));
        assert_eq!(left(15, true, 1), Some(15));
    }

    /// The deadline moves if another player drops before promotion resolves.
    #[test]
    fn host_deadline_follows_the_connected_count() {
        assert_eq!(left(15, true, 2), Some(105));
        assert_eq!(left(15, true, 1), Some(15));
    }

    /// The tick that races the 30s teardown must not announce the long window.
    #[test]
    fn nothing_is_announced_at_the_promotion_mark_of_a_doomed_match() {
        assert_eq!(left(30, true, 1), None);
    }

    /// Past promotion the match survived, so an ex-host is an ordinary hold even
    /// if a later drop leaves one player connected.
    #[test]
    fn ex_host_keeps_the_remaining_hold_after_promotion() {
        assert_eq!(left(45, true, 1), Some(75));
    }

    #[test]
    fn nothing_is_announced_once_the_window_is_spent() {
        assert_eq!(left(120, false, 2), None);
        assert_eq!(left(121, false, 2), None);
    }
}
