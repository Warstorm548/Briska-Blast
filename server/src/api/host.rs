use axum::{
    extract::{ConnectInfo, State},
    http::HeaderMap,
    Json,
};
use deadpool_redis::redis::AsyncCommands;
use rand::Rng;
use shared::protocol::messages::{HostRequest, HostResponse};
use shared::types::session::SessionStatus;
use std::net::SocketAddr;

use crate::{
    error::{AppError, Result},
    gamemode,
    state::AppState,
};
use super::{client_ip, validate_player, Session};

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn generate_code() -> String {
    let mut rng = rand::thread_rng();
    (0..6)
        .map(|_| CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char)
        .collect()
}

/// `POST /host` — create a new session: validate the caller, allocate a unique
/// join code, and persist a fresh `Waiting` `Session` with this player as host.
pub async fn host(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<HostRequest>,
) -> Result<Json<HostResponse>> {
    let ip = client_ip(&ConnectInfo(addr), &headers);
    if state.rl_host.check_key(&ip).is_err() {
        state.warn_rate_limited(&ip, "host create");
        return Err(AppError::TooManyRequests);
    }

    gamemode::validate_player_count(body.gamemode, body.player_count)?;

    // Defense in depth: the client UI caps the score input to the same range, but
    // a tampered client could send anything — refuse out-of-range here too.
    body.win_condition
        .validate()
        .map_err(|(min, max, requested)| AppError::InvalidWinCondition { min, max, requested })?;

    // Same trust boundary for the random-spawn settings (the UI slider caps input).
    body.spawn_settings
        .validate()
        .map_err(|(min, max, requested)| AppError::InvalidSpawnSettings { min, max, requested })?;

    // And for the loot table. The host UI shrinks each weight slider to the
    // remaining headroom so the 100% total cannot be oversubscribed there, but the
    // cap is re-checked here for the same reason as the two above.
    body.loot_settings
        .validate()
        .map_err(|e| AppError::InvalidLootSettings {
            field: e.field,
            min: e.min,
            max: e.max,
            requested: e.requested,
        })?;

    let mut conn = state
        .redis
        .get()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    validate_player(&mut conn, &body.player_id, &body.secret_token).await?;

    let session_code = loop {
        let code = generate_code();
        let exists: bool = conn
            .exists(format!("session:{}", code))
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;
        if !exists {
            break code;
        }
    };

    let session = Session {
        code: session_code.clone(),
        host_player_id: body.player_id.clone(),
        gamemode: body.gamemode,
        win_condition: body.win_condition,
        spawn_settings: body.spawn_settings,
        loot_settings: body.loot_settings,
        player_count: body.player_count,
        joiners: Vec::new(),
        status: SessionStatus::Waiting,
        seats: std::iter::once((body.player_id.clone(), 1)).collect(),
        seats_rev: 0,
        last_seats: Default::default(),
        seat_order: Vec::new(),
    };

    let json = serde_json::to_string(&session)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    conn.set_ex::<_, _, ()>(
        format!("session:{}", session_code),
        json,
        state.config.session_ttl_secs,
    )
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        "player {} created {} session {} (capacity {})",
        body.player_id, body.gamemode, session_code, body.player_count
    );

    Ok(Json(HostResponse { session_code }))
}
