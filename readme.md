# BriskaBlast

BriskaBlast is a real-time multiplayer game for 2 to 4 players. Matches run peer-to-peer between the connected players; a small matchmaking server handles host/join introductions but steps out of the gameplay path once the peer connection is established.

The project is in early development — gameplay mechanics, content, and the user experience are still taking shape.

## Platform Support

BriskaBlast targets **Windows**, **Linux**, and **macOS** (Apple Silicon + Intel, shipped as universal builds) with full cross-platform multiplayer — players on any supported platform can compete against each other in the same match.

## Current Status

Pre-alpha. Components are built in dependency order — server first, then game client, then launcher.

| Component | Status |
|---|---|
| Matchmaking server (Rust + Axum + Redis) | **v0.38.0** — deployed. Player registration (with an id-reuse pool), session host/join for 2–4 players, server-authoritative host promotion with a reconnect grace window, WebSocket signaling for WebRTC peer setup with **Cloudflare TURN relay** for players behind symmetric NAT, a three-stage lobby → game handoff (ready barrier, pause-on-rejoin), server-relayed Extended-mode scoring with a host-set **"Set Score"** win condition and a `GameOver` end-game frame, server-resolved usernames plus lobby **and in-match** chat relay, host-tuned match / random-spawn / **loot-table** settings, per-session log correlation, and a self-update system. The admin panel adds **Pocket ID (OIDC) sign-in**, a container **Logs** tab with client-IP redaction, and a **Chat-Mod** suite — audit logs with a range filter, moderator chat lines, warnings, message deletion, word blacklists, and bans that reach players mid-match. |
| Game client (Godot 4 + C#) | **v0.39.0** — multiplayer **lobby over the live server** (responsive panels + server-relayed chat) + **WebRTC peer-to-peer DataChannels** (full mesh, STUN, with server-minted **TURN** credentials as a fallback) behind a swappable `IPeerTransport`, plus a playable **Extended-mode** round: each player renders their own screen, the ball is handed off between screens across shared edges, scoring is server-relayed, portals follow the slots the **host arranges in the lobby** (shown to everyone on a live diagram), and a host-set **"Set Score"** win condition ends the match on an end-game leaderboard. Adds **corner barriers**, a **ball-splitter** mechanic (splits the master ball into double-value split balls), a five-slot **hotbar** with a **loot table** whose first item is the **Full Barrier**, **portal username labels** with a reconnect countdown, optional **server and peer ping** on the leaderboard, **in-match chat** with moderator warnings and ban notices, a **Credits** screen, per-run structured logging, and single-instance / one-channel-at-a-time enforcement (see [`docs/architecture/extended-mode.md`](docs/architecture/extended-mode.md), [`docs/architecture/loot-table-and-barrier.md`](docs/architecture/loot-table-and-barrier.md), [`docs/planning/multiplayer-client-stages.md`](docs/planning/multiplayer-client-stages.md)). |
| Launcher (Rust + Iced) | **v0.24.0** — installs and updates the game per release channel (an update is locked to the existing install directory), persists identity, hands the client its identity + version on launch, self-updates on every supported OS, prompts for the Windows firewall rule on first play, verifies/repairs installs against a `files.json` manifest, enforces single-instance, and scrolls menu pages that overflow the window. Shows **stepped update progress** — the stage, which stage of how many, and how far into it — and **restarts itself** after updating. Shows the **game and launcher changelogs in-app** — per-channel history anchored at your installed version, and what a pending update contains before you start it (see [`docs/launcher/launcher-changelog-viewer.md`](docs/launcher/launcher-changelog-viewer.md)). **Remembers the channel you last selected** and starts there, falling back to Stable if that memory is missing or damaged. |

Component changes are tracked in their respective changelogs: [`ServerChangeLog.md`](ServerChangeLog.md), [`GameChangeLog.md`](GameChangeLog.md), [`LauncherChangeLog.md`](LauncherChangeLog.md).

## How to Get the Game

> The launcher is built (v0.24.0) but not yet publicly distributed during pre-alpha. For now the game is run by contributors from source — see the development docs below.

When released, BriskaBlast will be launched through the **BriskaBlast Launcher**, which will handle installation, updates, and login. The launcher will let you choose which release channel to play on:

- **Stable** — the main public release, recommended for most players
- **Early Access (EA)** — opt-in to upcoming changes, may have rough edges

## Documentation

The following docs are intended for contributors and developers working on the project.

**Architecture & design**

| Document | Description |
|---|---|
| [`docs/architecture/architecture.md`](docs/architecture/architecture.md) | Overview of how the codebase is structured — packages, folders, and what each part is responsible for |
| [`docs/architecture/game-architecture-summary.md`](docs/architecture/game-architecture-summary.md) | Higher-level design summary covering the cross-platform multiplayer game, launcher, client, and server relay |
| [`docs/architecture/protocol.md`](docs/architecture/protocol.md) | How the client and server communicate — message format rules and where message types are defined |

**Development**

| Document | Description |
|---|---|
| [`docs/dev/setup.md`](docs/dev/setup.md) | How to set up a local development environment and get the project running |
| [`docs/dev/testing.md`](docs/dev/testing.md) | How to run tests across the client, server, and launcher |
| [`docs/dev/devtools.md`](docs/dev/devtools.md) | The hidden dev branch channel and how developer tools are shipped separately from public builds |
| [`docs/dev/workflows.md`](docs/dev/workflows.md) | GitHub Actions CI and release workflows — what they do, how to enable them, and the tools used |

**Operations**

| Document | Description |
|---|---|
| [`docs/server/briska-blast-ops-manual.md`](docs/server/briska-blast-ops-manual.md) | Practical reference for running the server stack on a dedicated host — port allocation, nginx, environments, troubleshooting |
| [`docs/server/server-autoupdate.md`](docs/server/server-autoupdate.md) | Server self-update system: release channels, Watchtower, admin panel update controls, Redis state keys |
| [`docs/server/changing-the-update-system.md`](docs/server/changing-the-update-system.md) | **Read before modifying any update-path code or `docker-compose.yml`.** Pre-merge checklist, risk categories, and safe-evolution patterns for the self-update system |

**Launcher & versioning**

| Document | Description |
|---|---|
| [`docs/launcher/launcher-update-and-version-validation.md`](docs/launcher/launcher-update-and-version-validation.md) | How the launcher updates itself and how server-side version gates enforce protocol compatibility |
| [`docs/launcher/launcher-changelog-viewer.md`](docs/launcher/launcher-changelog-viewer.md) | In-app changelogs — where the text comes from, per-channel filtering, version anchoring, and the CI release-body slice |

**Forward-looking / planned**

| Document | Description |
|---|---|
| [`docs/server/pocket-id-integration.md`](docs/server/pocket-id-integration.md) | Design for replacing the admin password with passkey-only OIDC auth via Pocket ID (not yet implemented) |

**Project tracking**

| Document | Description |
|---|---|
| [`docs/planning/bugs.md`](docs/planning/bugs.md) | Known issues and how to report bugs |
| [`docs/planning/session-notes.md`](docs/planning/session-notes.md) | Personal notes — things to pick up in the next dev session |
