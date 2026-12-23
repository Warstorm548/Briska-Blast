//! Spawn the installed game executable with a one-shot identity handoff.
//!
//! Protocol mirror of `client/src/core/LaunchArgs.cs`:
//!   1. Launcher writes `${TMPDIR}/briskablast-handoff-<uuid>.json`
//!      containing the channel's identity + the launcher version (perms
//!      `0600` on unix — the file now carries the secret token).
//!   2. Launcher spawns the game executable with
//!      `--launcher-handoff <path>` as its single arg.
//!   3. Game reads + **deletes** the file on startup; if the game crashes
//!      before that, the file is left behind. Acceptable for v1 —
//!      cleaning it from the launcher side races against the game's read.
//!
//! Why the extra fields: every server call the client makes (`/host`,
//! `/join`, the WS `identify` frame) needs `player_id` + `secret_token`,
//! and the version gate (`server/src/middleware/version.rs`) checks
//! `X-Launcher-Version` too — which the game has no way to know on its
//! own. The `channel` lets the client assert it wasn't handed credentials
//! for a different channel than the one it was built for. The `data_dir`
//! tells the game which per-user directory to write its `game_instance.json`
//! single-instance file into — the same one the launcher probes for liveness.
//!
//! `spawn_and_wait` is the single public entry point: writes the file,
//! spawns the binary, awaits exit, returns the exit code. Errors at any
//! step surface as a single `Err(String)`.

use crate::channel::Channel;
use crate::updater::branches::installed_manifest;
use serde::Serialize;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const HANDOFF_FLAG: &str = "--launcher-handoff";

#[derive(Debug, Clone, Serialize)]
struct Handoff<'a> {
    username: &'a str,
    player_id: &'a str,
    secret_token: &'a str,
    launcher_version: &'a str,
    channel: Channel,
    /// Per-user data dir the launcher reads/writes (`paths::data_dir()`), passed
    /// explicitly so the game writes its `game_instance.json` single-instance
    /// file into the exact directory the launcher probes — avoiding any
    /// cross-language path drift. Empty when the launcher couldn't resolve it;
    /// the game then computes the same per-user dir itself (see
    /// `client/src/core/SingleInstance.cs`).
    data_dir: &'a str,
}

/// Spawn the channel's installed game, wait for it to exit. The handoff
/// file is written before the spawn and removed by the game on read.
///
/// Returns the exit code (or a synthesised one on signal exits) so the app
/// can log it; any errors before the child actually starts (manifest
/// missing, exe missing, etc) bubble up as `Err`.
pub async fn spawn_and_wait(
    channel: Channel,
    install_dir: PathBuf,
    username: String,
    player_id: String,
    secret_token: String,
    launcher_version: String,
) -> Result<Option<i32>, String> {
    let manifest = installed_manifest(&install_dir)
        .await
        .map_err(|e| format!("read installed.json: {e}"))?
        .ok_or_else(|| {
            format!(
                "no installed.json under {} — channel may not be installed",
                install_dir.display()
            )
        })?;

    let exe_path = install_dir.join(&manifest.executable);
    if !exe_path.exists() {
        return Err(format!(
            "executable {} listed in manifest does not exist on disk",
            exe_path.display()
        ));
    }

    // Pass the launcher's per-user data dir so the game writes its
    // single-instance file (game_instance.json) into the exact directory the
    // launcher probes. On failure pass "" — the game falls back to computing the
    // same dir itself, so a missing value never blocks launch.
    let data_dir = crate::paths::data_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let handoff_path = write_handoff(&Handoff {
        username: &username,
        player_id: &player_id,
        secret_token: &secret_token,
        launcher_version: &launcher_version,
        channel,
        data_dir: &data_dir,
    })
    .await?;
    // RAII guard — removes the handoff file on scope exit (including the
    // early-return `?` from spawn / wait failures below) so a crashing
    // launcher can't leave secret-shaped temp files behind. If the game
    // already consumed and deleted it, the remove just sees NotFound and
    // is silently ignored by the Drop impl.
    let _handoff_cleanup = HandoffCleanup::new(handoff_path.clone());

    tracing::info!(
        ?channel,
        exe = %exe_path.display(),
        handoff = %handoff_path.display(),
        "spawning game"
    );

    let mut cmd = Command::new(&exe_path);
    cmd.arg(HANDOFF_FLAG)
        .arg(&handoff_path)
        // Inherit stdio so any GD.Print output is visible when the
        // launcher itself is being run from a terminal.
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // Run the game from its install dir so relative resource paths resolve.
    cmd.current_dir(&install_dir);

    let earlier_logs = crate::paths::logs_dir(channel).and_then(|dir| game_logs(&dir, channel));
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", exe_path.display()))?;

    // The in-memory `Child` handle below is authoritative for a launcher-spawned
    // session: awaiting it drives `GameExited`. Cross-restart liveness (when this
    // launcher is closed and reopened mid-game) is handled separately by the
    // game's own `game_instance.json` socket, which the launcher probes on boot.
    let status = child
        .wait()
        .await
        .map_err(|e| format!("wait on game process: {e}"))?;
    tracing::info!(?channel, ?status, "game process exited");
    if let Some(reason) = abnormal_exit(status) {
        report_abnormal_exit(channel, earlier_logs, &reason);
    }

    // Cleanup happens via the HandoffCleanup Drop impl when this function
    // returns (success or error). No explicit remove_file call needed.
    Ok(status.code())
}

/// Why the game's exit was abnormal, or `None` for a clean exit.
fn abnormal_exit(status: ExitStatus) -> Option<String> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;
    describe_abnormal_exit(status.code(), signal)
}

fn describe_abnormal_exit(code: Option<i32>, signal: Option<i32>) -> Option<String> {
    match (code, signal) {
        (Some(0), _) => None,
        // Windows reports a crash as an NTSTATUS, which only reads as itself in
        // hex (0xC0000005 is an access violation).
        (Some(code), _) if code < 0 => Some(format!("exit code 0x{code:08X}")),
        (Some(code), _) => Some(format!("exit code {code}")),
        (None, Some(6)) => Some("signal 6 (SIGABRT)".to_owned()),
        (None, Some(11)) => Some("signal 11 (SIGSEGV)".to_owned()),
        (None, Some(signal)) => Some(format!("signal {signal}")),
        (None, None) => Some("unknown exit status".to_owned()),
    }
}

/// Note a crash in the game's own log file, so the log a player sends us shows
/// it. The game can't do this itself: native teardown runs after its C# code,
/// and its log, are gone. Best-effort — a failure here is only a launcher warning.
fn report_abnormal_exit(
    channel: Channel,
    earlier_logs: std::io::Result<HashSet<PathBuf>>,
    reason: &str,
) {
    let result = earlier_logs.and_then(|earlier| {
        append_exit_line(&crate::paths::logs_dir(channel)?, channel, &earlier, reason)
    });
    match result {
        Ok(Some(log)) => {
            tracing::warn!(?channel, reason, log = %log.display(), "game ended abnormally")
        }
        Ok(None) => tracing::warn!(?channel, reason, "game ended abnormally before opening a log"),
        Err(e) => {
            tracing::warn!(?channel, reason, error = %e, "game ended abnormally; could not note it in the game log")
        }
    }
}

/// The game's log files for `channel` in `dir`.
fn game_logs(dir: &Path, channel: Channel) -> std::io::Result<HashSet<PathBuf>> {
    let prefix = format!("briskablast_{}_", channel.dir_name());
    let mut logs = HashSet::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".log") {
            logs.insert(entry.path());
        }
    }
    Ok(logs)
}

/// Append the crash line to the log this run created: the one not in `earlier`,
/// the logs that existed before the spawn. Compared by name rather than by time,
/// so a clock change can't pick another run's log. Returns the log used.
/// The line format mirrors `client/src/core/Log.cs`.
fn append_exit_line(
    dir: &Path,
    channel: Channel,
    earlier: &HashSet<PathBuf>,
    reason: &str,
) -> std::io::Result<Option<PathBuf>> {
    // Names end in a timestamp, so `max` is the latest if there is ever more than one.
    let logs = game_logs(dir, channel)?;
    let Some(path) = logs.difference(earlier).max().cloned() else {
        return Ok(None);
    };
    let mut log = std::fs::OpenOptions::new().append(true).open(&path)?;
    writeln!(
        log,
        "[{}] [ERROR] [launcher.exit] game process ended abnormally: {reason}",
        chrono::Local::now().format("%H:%M:%S%.3f")
    )?;
    Ok(Some(path))
}

/// RAII guard that removes a handoff temp file when dropped. Uses the
/// blocking `std::fs::remove_file` because Drop can't be async; the file
/// is small and the operation is microseconds. Silently ignores NotFound
/// (game already deleted it) and warns on any other error.
struct HandoffCleanup {
    path: Option<PathBuf>,
}

impl HandoffCleanup {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }
}

impl Drop for HandoffCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = %path.display(),
                        "failed to remove handoff temp file on cleanup"
                    );
                }
            }
        }
    }
}

async fn write_handoff(handoff: &Handoff<'_>) -> Result<PathBuf, String> {
    let name = format!("briskablast-handoff-{}.json", uuid::Uuid::new_v4());
    let path = std::env::temp_dir().join(name);

    let payload = serde_json::to_vec(handoff)
        .map_err(|e| format!("serialize handoff: {e}"))?;

    // On unix, atomically create the file with 0o600 from the start so a
    // racing local process can't observe it world-readable in the window
    // between create() and a chmod. create_new(true) also makes us bail
    // (rather than overwrite) if the path was somehow pre-created — extra
    // belt for the random-uuid suspenders. On non-unix targets we fall
    // back to the standard create — Windows file perms aren't expressible
    // through OpenOptionsExt. The payload now carries the secret_token, so
    // the Windows plaintext-in-temp exposure is a known v1 gap (the file is
    // uuid-named and short-lived; see the WS-ticket roadmap entry for the
    // hardening that removes the raw token from the wire entirely).
    #[cfg(unix)]
    let mut f = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .await
        .map_err(|e| format!("create handoff: {e}"))?;
    #[cfg(not(unix))]
    let mut f = tokio::fs::File::create(&path)
        .await
        .map_err(|e| format!("create handoff: {e}"))?;

    f.write_all(&payload)
        .await
        .map_err(|e| format!("write handoff: {e}"))?;
    f.flush()
        .await
        .map_err(|e| format!("flush handoff: {e}"))?;
    drop(f);

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(username: &'static str) -> Handoff<'static> {
        Handoff {
            username,
            player_id: "000000042",
            secret_token: "deadbeefcafef00d",
            launcher_version: "0.10.0",
            channel: Channel::Dev,
            data_dir: "/home/player/.local/share/briskablast",
        }
    }

    #[tokio::test]
    async fn handoff_roundtrips_all_fields() {
        let path = write_handoff(&sample("BlastQueen99")).await.unwrap();
        let bytes = tokio::fs::read(&path).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["username"], "BlastQueen99");
        assert_eq!(v["player_id"], "000000042");
        assert_eq!(v["secret_token"], "deadbeefcafef00d");
        assert_eq!(v["launcher_version"], "0.10.0");
        assert_eq!(v["channel"], "dev");
        assert_eq!(v["data_dir"], "/home/player/.local/share/briskablast");
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn handoff_paths_are_unique() {
        let a = write_handoff(&sample("x")).await.unwrap();
        let b = write_handoff(&sample("x")).await.unwrap();
        assert_ne!(a, b);
        let _ = tokio::fs::remove_file(&a).await;
        let _ = tokio::fs::remove_file(&b).await;
    }

    #[test]
    fn only_abnormal_exits_are_described() {
        assert_eq!(describe_abnormal_exit(Some(0), None), None);
        assert_eq!(
            describe_abnormal_exit(Some(0xC000_0005_u32 as i32), None).unwrap(),
            "exit code 0xC0000005"
        );
        assert_eq!(describe_abnormal_exit(Some(1), None).unwrap(), "exit code 1");
        assert_eq!(
            describe_abnormal_exit(None, Some(11)).unwrap(),
            "signal 11 (SIGSEGV)"
        );
    }

    #[test]
    fn crash_line_goes_to_this_runs_log_only() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("briskablast_dev_2026-01-01_00-00-00.log");
        let current = dir.path().join("briskablast_dev_2026-01-02_00-00-00.log");
        let other_channel = dir.path().join("briskablast_ea_2026-01-02_00-00-00.log");
        std::fs::write(&old, "existing\n").unwrap();
        let earlier = game_logs(dir.path(), Channel::Dev).unwrap();
        std::fs::write(&current, "existing\n").unwrap();
        std::fs::write(&other_channel, "existing\n").unwrap();

        let used = append_exit_line(dir.path(), Channel::Dev, &earlier, "exit code 1").unwrap();

        assert_eq!(used, Some(current.clone()));
        let text = std::fs::read_to_string(&current).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "existing");
        assert!(lines[1].ends_with(
            "] [ERROR] [launcher.exit] game process ended abnormally: exit code 1"
        ));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "existing\n");
        assert_eq!(std::fs::read_to_string(&other_channel).unwrap(), "existing\n");
    }

    #[test]
    fn crash_without_a_log_from_this_run_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        // An earlier run's log dated in the future, as after the clock moved back.
        let old = dir.path().join("briskablast_dev_2099-01-01_00-00-00.log");
        std::fs::write(&old, "existing\n").unwrap();
        let earlier = game_logs(dir.path(), Channel::Dev).unwrap();

        let used = append_exit_line(dir.path(), Channel::Dev, &earlier, "exit code 1").unwrap();

        assert_eq!(used, None);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "existing\n");
    }
}
