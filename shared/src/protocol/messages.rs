use serde::{Deserialize, Serialize};

use std::collections::HashMap;

use crate::types::gamemode::GameMode;
use crate::types::loot_settings::LootSettings;
use crate::types::session::SessionStatus;
use crate::types::spawn_settings::SpawnSettings;
use crate::types::win_condition::WinCondition;

/// Maximum username length, in Unicode scalar values (`char`s, not bytes).
/// Single source of truth shared by the launcher's input cap and the server's
/// authoritative `/register` + `/me/username` validation, so the client-side UX
/// limit and the server's trust-boundary check can never drift apart.
pub const MAX_USERNAME_LEN: usize = 20;

/// Player slots in a lobby (P1–P4). All four are always usable, whatever the
/// session's `player_count`, so two players may sit side by side.
pub const MAX_SEATS: u8 = 4;

/// Sent by the launcher on every boot. `prior_*` are present when the launcher
/// has a cached identity for this channel — the server reuses the existing
/// player_id when the token hash matches, otherwise it falls through to a
/// fresh issuance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub prior_player_id: Option<String>,
    pub prior_secret_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub player_id: String,
    pub secret_token: String,
    /// Echo of the username the server now has on file for this player.
    pub username: String,
    /// Server-side per-user gate. The dev channel UI in the launcher is
    /// hidden unless this is `true` on the dev server's response — the
    /// launcher never persists this; the server is the source of truth.
    pub dev_flag: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateUsernameRequest {
    pub player_id: String,
    pub secret_token: String,
    pub username: String,
}

/// Response to `/me/username`. Always carries the username the server now has on
/// file for this player: the **new** name on a `200` accept, or the **unchanged
/// stored** name on a `422` reject (e.g. a tampered client that bypassed the
/// launcher's input cap). The launcher adopts this value either way, so a reject
/// snaps it back to the last stable username. Mirrors `RegisterResponse.username`
/// being canonical.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateUsernameResponse {
    pub username: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostRequest {
    pub player_id: String,
    pub secret_token: String,
    pub gamemode: GameMode,
    pub player_count: u8,
    /// Required: the server refuses to host without a win condition. An omitted
    /// field is a serde deserialize error (422 naming the field); an out-of-range
    /// value is rejected with `invalid_win_condition` (see `WinCondition::validate`).
    pub win_condition: WinCondition,
    /// Random-spawn rules (BallSpliter cadence + chain-split). Optional on the wire
    /// (`#[serde(default)]`) so an older client that omits it still hosts with the
    /// defaults; an out-of-range value is rejected with `invalid_spawn_settings`.
    #[serde(default)]
    pub spawn_settings: SpawnSettings,
    /// Loot-table rules (drop cadence + per-item enable/weight/duration). Optional
    /// on the wire for the same reason as `spawn_settings`; an out-of-range value
    /// is rejected with `invalid_loot_settings` (see `LootSettings::validate`).
    #[serde(default)]
    pub loot_settings: LootSettings,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostResponse {
    pub session_code: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub session_code: String,
    pub player_id: String,
    pub secret_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinedPeer {
    pub player_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinResponse {
    pub gamemode: GameMode,
    pub win_condition: WinCondition,
    #[serde(default)]
    pub spawn_settings: SpawnSettings,
    #[serde(default)]
    pub loot_settings: LootSettings,
    pub player_count: u8,
    pub current_player_count: u8,
    pub joiners: Vec<JoinedPeer>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionPollResponse {
    pub status: SessionStatus,
    pub gamemode: GameMode,
    pub win_condition: WinCondition,
    #[serde(default)]
    pub spawn_settings: SpawnSettings,
    #[serde(default)]
    pub loot_settings: LootSettings,
    pub player_count: u8,
    pub current_player_count: u8,
    pub joiner_player_ids: Vec<String>,
    /// player_id → slot number (1 = P1 … 4 = P4). Lets a lobby that missed a
    /// `seats_changed` broadcast correct itself on its next poll.
    #[serde(default)]
    pub seats: HashMap<String, u8>,
    /// Revision of `seats`; a client ignores a map older than the one it has.
    #[serde(default)]
    pub seats_rev: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CloseSessionRequest {
    pub player_id: String,
    pub secret_token: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StartSessionRequest {
    pub player_id: String,
    pub secret_token: String,
}

/// Host voluntarily hands the host role to another player already in the
/// lobby. `player_id`/`secret_token` authenticate the *current* host;
/// `new_host_player_id` must be one of the session's joiners.
#[derive(Debug, Serialize, Deserialize)]
pub struct TransferHostRequest {
    pub player_id: String,
    pub secret_token: String,
    pub new_host_player_id: String,
}

/// Host moves a player (possibly themselves) to a slot. Lobby only. If the slot
/// is taken the two players swap.
#[derive(Debug, Serialize, Deserialize)]
pub struct SetSeatRequest {
    pub player_id: String,
    pub secret_token: String,
    pub target_player_id: String,
    /// 1 = P1 … 4 = P4.
    pub seat: u8,
}
