# Known bugs

Confirmed defects in shipped/current builds. Distinct from
[`roadmap.md`](roadmap.md), which tracks *deferred features and decisions* — this
file is for things that are **broken**. Each entry records the observed symptom,
the suspected cause (with code pointers), a fix direction, and status.

Resolved entries are **kept, not deleted** (marked ✅ with the fix version) — a
running record of past defects so a regression can be spotted fast if one ever
resurfaces unintentionally later.

---

## A rejoining client's scoreboard reads 0 until the next point

- **Status:** open — **pre-existing**, surfaced (not caused) by the in-match
  leaderboard in game 0.34.0. Needs a server-side change, so it is not fixed here.
- **Affects:** every client that rejoins a match in progress, any version. The old
  single-line scoreboard had the same gap; a ranked board just makes it obvious.
- **Symptom:** after a process-death rejoin, the leaderboard shows every player on
  0 (ordered by seat order, since no tie stamps exist yet) until the next point is
  scored **anywhere** in the match, at which point the next `ScoreUpdate` broadcast
  resyncs the whole tally and the board corrects itself.
- **Cause:** nothing re-fetches the tally on rejoin. `GameState` is reconstructed
  empty in `GameScene._Ready`, and the `Identified` frame carries
  `host_player_id, peers, seat_order, is_host, usernames, ice_servers` — no
  `scores` field. Scores only ever arrive via the periodic wholesale `ScoreUpdate`
  broadcast, which is emitted when someone scores, not when someone rejoins.
- **Fix direction:** add the current tally to the rejoin path — either as a field
  on `Identified` or as a `ScoreUpdate` pushed to the rejoining socket on identify.
  The latter is smaller and reuses the frame clients already handle. Either way it
  is a **protocol change**, hence deferred out of the 0.34.0 client work.
- **Workaround:** none needed in practice — it self-corrects on the next point.

---

## Rejoining within ~14s of a crash fails ("Could not connect to all players")

- **Status:** open. **Pre-existing**, not caused by the webrtc-native 1.2.1 update:
  reproduced on both game 0.36.0 (plugin 1.1.0) and 0.36.1 (plugin 1.2.1).
- **Affects:** a match where one player's game dies without closing its connection
  (crash, kill; probably also power or network loss) and that player rejoins
  quickly. Found 2026-12-23 with two scripted Linux clients on the dev server;
  not yet seen in a match between real players.
- **Symptom:** the returning player sits on the connecting screen for 30s, then
  lands on the main menu with "Could not connect to all players (timed out)." The
  other player's match freezes for about 25s and then resumes without them.
- **Cause:** the surviving client only learns that the WebRTC link is dead when it
  times out, about 14s after the drop. The server's `PeerJoined` for a quick rejoin
  arrives before that, while the peer is still in `_peerToEdge`, so
  `NetGameController.OnPeerRejoined` (`client/src/game/net/NetGameController.cs`)
  returns early as "link never lost" and never calls `ResyncPeer`. The rejoiner
  waits for a negotiation that never starts. When the old link does time out, the
  edge becomes a wall and nothing retries.
- **Fix direction:** the early return exists for a process-alive WebSocket blip,
  where the mesh link really did survive, so it cannot simply be removed. The two
  cases need telling apart: the server already knows (`identify` carries `rejoin`)
  and pauses the match for a real rejoin, so that signal could force the resync.
- **Workaround:** wait about 20s before rejoining. A rejoin roughly 20s after the
  kill reconnected in the same test setup.

---

## A crashed player can take the master ball with them, leaving no ball in play

- **Status:** open, already known; recorded 2026-12-23 after it was reproduced on
  game 0.36.1 with two scripted Linux clients on the dev server.
- **Affects:** any match where a player's game dies without closing its connection
  while the master ball is on their screen, or is sent to them shortly afterwards.
  The ball code is unchanged since 0.36.0, so earlier builds should behave the same.
- **Symptom:** no ball on any screen, including after the player rejoins. Nobody can
  score, so the match cannot reach its win condition. In the test it stayed that way
  for over two minutes, until the match was stopped.
- **Cause:** there is no watchdog for the master (primary) ball. A new one is only
  spawned at match start and when the current one crosses a goal
  (`GameScene.OnScore` -> `SpawnServeBall`, `client/src/game/GameScene.Ball.cs`), so
  a master that disappears any other way is never replaced. It can disappear because
  the surviving client needs about 14s to notice a dead WebRTC link; until then the
  channel still reads as open and `NetGameController` hands balls into it. In the
  test the master was sent 2s after the other game was killed.
- **Fix direction:** the ball-loss watchdog already designed in
  [`roadmap.md`](roadmap.md) and
  [`multiplayer-client-stages.md`](multiplayer-client-stages.md): the ball holder
  broadcasts a heartbeat, and the lowest-id connected player serves after a gap.
  Noticing a dead peer sooner (see "Rejoining within ~14s of a crash fails" above)
  would narrow the window but not close it: a ball already on the crashed player's
  screen is still lost.
- **Workaround:** none in-match; leave and host a new session.

---

## ✅ Chat input stops accepting typing after every send (lobby and match)

- **Status:** ✅ **resolved in game 0.34.1**. Previously marked resolved in 0.33.0
  (`fix/chat-focus-and-cursor`) — **that fix did not work**; see below.
- **Affects:** game 0.32.0 and 0.33.0, both surfaces — the bug is in the shared
  `ChatPanel`, which the lobby and the match both render through.
- **Symptom (as reported):** press Enter to send; the message posts and the box
  clears, but the caret disappears. Anything typed next goes nowhere until Enter
  is pressed a second time (or, in the lobby, the field is clicked again).
- **Cause:** Godot 4.4 split a `LineEdit`'s **edit mode** away from its **focus**,
  and `keep_editing_on_text_submit` defaults to `false`. Enter emits
  `text_submitted` and then leaves edit mode *while preserving focus* — `unedit()`
  is documented in exactly those terms. Focus is never lost on a send.
- **Why 0.33.0 missed it:** it read "no caret" as "no focus" and answered with a
  deferred `GrabFocus()`. The control still had focus, so the grab was a no-op and
  nothing changed. The tell was in the bug report the whole time: pressing Enter
  again fixed it, and Enter on a *focused* `LineEdit` is precisely what re-enters
  edit mode. A focus problem would not have responded to that.
- **Fix (0.34.1):** set `keep_editing_on_text_submit = true` on the input, and
  drop the deferred `GrabFocus()` from both send paths — they never did anything.
  `FocusInput()` additionally calls `Edit()` after `GrabFocus()`, because a grab
  only starts edit mode as a side effect of focus *changing* and so does nothing
  on an input that is already focused but not editing; that is what made `T` and
  `/` look broken too. The intentional release on an empty box or a bare `/` is
  untouched: it releases focus outright, which ends edit mode with it.
- **Regression watch:** the diagnostic question is **`IsEditing()`, not
  `HasFocus()`** — they are different states in Godot 4.4+ and only the first one
  decides whether keystrokes reach the box. If chat ever goes deaf again, print
  both before assuming focus is the problem.

## ✅ Mouse usable during a match; clicking chat silently froze the paddle

- **Status:** ✅ **resolved in game 0.33.0** (`fix/chat-focus-and-cursor`).
- **Affects:** game 0.32.0. Before it, no build ever set `Input.MouseMode` at all
  — the cursor was simply always visible, everywhere.
- **Symptom:** the cursor was visible for the whole match, and clicking the chat
  panel focused the input. Because a focused input sets the `_chatFocused` latch,
  that suspended the paddle, the serve and the hotbar keys with nothing on screen
  to explain why the controls had stopped responding.
- **Cause:** two independent gaps. Nothing hid the cursor, and `ChatPanel.tscn`
  set no `mouse_filter`, so every control in it accepted clicks.
- **Fix:** `GameScene.UpdateCursor` hides the cursor for live play and reveals it
  only for the pause menu and the end screen; `InGameChat` calls
  `ChatPanel.MakeClickThrough()` so clicks pass through the in-match panel. Both
  halves are needed — a hidden cursor still delivers clicks. The lobby is
  unchanged.
- **Regression watch:** `Input.MouseMode` is **global**, so the unconditional
  restore in `GameScene._ExitTree` is what keeps menus usable after a match. A new
  in-match overlay with clickable controls must be added to `UpdateCursor`'s rule.

---

## Ball enters displaced on a TURN-relayed / distant peer's screen

- **Status:** ✅ resolved 2026-12-24 (game v0.38.1). Confirmed the same day in a
  4-player match that included the India player. Full write-up and measurements:
  [`ball-handoff-entry-turn-bug.md`](ball-handoff-entry-turn-bug.md).
- **Affects:** game ≤ v0.38.0, any match with a distant peer (reported: a player in
  **India** vs. others in the USA). It scales with network delay, so short-path
  players (about 12–16 ms) never noticed it.
- **Symptom (as reported):** on the affected player's screen the ball enters
  **late and already deep inside the field** instead of cleanly at the top edge.
  **One-directional** — balls the affected player *sends* arrive normally on a
  WebRTC peer; only balls entering *their* screen are displaced.
- **Cause (measured):** the receiver deliberately skipped each incoming ball ahead by
  its travel time (`pos += vel * transit`, `NetGameController.OnPeerData`). Logs from
  both players for the same match (2026-12-23) show about 140 ms **each way**, which
  is 9 % of the arena at serve speed. Late packets went deeper, up to 31 %.
  So it was **not** one-directional: both screens did it. The India side had more late
  balls (23 of 133 over 160 ms, against 4 of 113), which probably made it more
  noticeable there.
- **Not the explanation:** the earlier theory of a biased server-clock offset, which
  predicted one direction reading high and the other low. These matched. That does not
  prove the clocks agree, but entry no longer depends on them.
- **Fix:** the skip is gone. A ball enters exactly at the portal edge, at the same spot
  along it, with the same speed and angle, whatever the delay. The planned 10–15 %
  cap was dropped: it would not have changed a 9 % entry.
- **What remains:** the travel time itself. The ball is out of sight for about 140 ms
  on that link. Hiding it is on the [`roadmap`](roadmap.md) ("Send balls early for
  distant players").
- **Regression watch:** a ball appearing away from the edge means something is moving it
  after `BallTransform.FromCanonical`. Each client decides its own entry point, so a
  player still on ≤ v0.38.0 keeps seeing the old behaviour.
- **Related (resolved ancestors):** "Ball appears partway down the screen on
  non-16:9 displays" (✅ v0.7.1) and "…after several minutes (clock drift)"
  (✅ v0.10.0, which introduced `ServerClock`) — both below.
- **Workaround:** update to v0.38.1.

---

## Update could be redirected to a different install directory

- **Status:** ✅ resolved 2026-07-01 (launcher v0.17.2). The install/update prompt
  (`launcher/src/ui/center/install_prompt.rs`) shares one view for fresh installs and
  updates; its "Choose…" directory picker was always enabled. On an **update** of an
  already-installed channel a user could point the download at a *different* folder,
  stranding the old install or corrupting the update.
- **Affects:** launcher ≤ v0.17.1, any channel that had already been installed once.
- **Symptom:** updating an installed channel let the user browse to and confirm a new
  install directory instead of the existing one.
- **Fix:** "Choose…" is now disabled and the path is locked to the existing install
  location whenever the channel is already installed (keyed off
  `ChannelCreds::parsed_installed_version()`). It re-enables for a genuine first-time
  install and again after an uninstall (which clears the stored location + version). The
  backend already reused/re-validated the prior root, so this is a UI-lock only. See
  [`../launcher/launcher-foundation.md`](../launcher/launcher-foundation.md) §5F.

---

## Launcher self-update fails with "os error 5" (ACCESS_DENIED) in Program Files

- **Status:** open — root-caused and reproduced in the field 2026-07-03; the durable
  code fix (elevation fallback / clearer error) is **deferred**, not yet built. The
  affected machine was recovered by reinstalling **outside** `C:\Program Files\` plus
  a reboot.
- **Affects:** Windows, machines where the launcher is installed to its default
  `C:\Program Files\BriskaBlast\Launcher` location and run unelevated. Seen on one
  specific Win11 laptop; other Win11 machines self-updated fine.
- **Symptom (as reported):** the in-app launcher **self-update** fails with a message
  ending in **"os error 5"** and never applies, while **game** updates work fine on
  the same machine. An uninstall + manual reinstall of the newer launcher fixes it
  **once**, but the *next* self-update fails again. Adding the launcher/game to the
  **antivirus exclusions did not help.**
- **Cause:** os error 5 = Windows `ERROR_ACCESS_DENIED` — a permission/lock failure,
  **not** an AV signature hit (which is why an AV *exclusion*, which only stops
  quarantine, changes nothing). Self-update uses the `self_update` crate's
  rename-trick: the *running, unelevated* launcher renames its own
  `briskablast-launcher.exe` and drops the new binary in its place, **inside its own
  install dir** (`launcher/src/updater/github.rs:85`,
  `launcher/src/app/handlers/launcher_update.rs:50`). The NSIS installer puts that dir
  at `C:\Program Files\BriskaBlast\Launcher` (`tools/installer/launcher.nsi:17`,
  `RequestExecutionLevel admin`), which a normal user cannot write to
  (`launcher/src/paths.rs:9-13`). So the **game** update (a user-writable, user-chosen
  folder) succeeds while the **launcher** self-update (Program Files, unelevated) is
  denied. Uninstall/reinstall works only because the NSIS installer **elevates** (UAC);
  the in-app self-update never elevates, so the next update hits the same wall. On the
  one affected laptop the write was blocked where other machines' weren't — a
  locked-down / Program-Files ACL, a stale file handle on the old exe (orphan
  `.__relocated__.exe` / a security scan / a pending-rename cleared by the reboot),
  and/or **Controlled Folder Access** (Ransomware protection), whose allow-list is
  **separate from AV exclusions** and which blocks the write even when elevated.
- **Fix direction (durable):** detect access-denied / os-error-5 in the self-update
  result (`launcher/src/app/handlers/launcher_update.rs:79-82`) and **fall back to
  relaunching the elevated NSIS installer** — reuse the one-shot `runas` /
  `ShellExecuteExW` elevation already in `launcher/src/firewall.rs` — or at minimum
  surface a clear, actionable error ("your launcher folder isn't writable / Controlled
  Folder Access is blocking it — reinstall outside Program Files") instead of a raw
  "Update failed: … (os error 5)". Longer term, consider defaulting the install to a
  **per-user** location so unelevated self-update always works.
- **Workaround:** reinstall the launcher **outside** `C:\Program Files\` (a
  user-writable folder, e.g. `C:\Users\<name>\BriskaBlast\Launcher` via the NSIS
  directory page) and reboot to clear any stale lock. If it still fails from a
  user-writable folder, check **Controlled Folder Access** and add
  `briskablast-launcher.exe` to its allow-list. The launcher logs to stdout only
  (`launcher/src/main.rs:47-54`) — run the exe from a console to see the exact denied
  path.

---

## Game closes before the main menu (missing `.NET` runtime DLLs / AV quarantine)

- **Status:** open — **mitigation + triage shipped** in game/launcher 0.17.0
  (Reset Runtime Cache); the durable fix (code-signing the Windows build) is still
  pending. Confirmed via a desktop-vs-laptop folder diff 2026-06-23.
- **Affects:** Windows, some machines only (aggressive antivirus). Not all installs.
- **Symptom:** the game exits before the main menu; logs show "Failed to load hostfxr".
- **Suspected cause:** the self-contained `.NET` runtime extracts to
  `%LOCALAPPDATA%\data_<name>_windows_x86_64` on first launch. On affected machines the
  **native** runtime DLLs (`hostfxr` / `coreclr` / `clrjit`) are absent while the managed
  ones are present — the signature of **antivirus quarantining the unsigned extracted
  binaries**. GPU/resolution/single-instance/missing-system-`.NET` were all ruled out.
- **Mitigation (0.17.0):** Settings → Game Channel Management → **Reset Runtime Cache**
  (Windows) deletes the cache so the game re-extracts a clean copy on next launch. If the
  AV re-quarantines, the user must add an **AV exclusion** for the game folder themselves
  (the launcher never touches AV). See
  [`runtime-cache-and-integrity.md`](../architecture/runtime-cache-and-integrity.md).
- **Fix direction (durable):** **code-sign the Windows build** so AV stops quarantining
  the extracted binaries in the first place. Reset + exclusion only paper over it per-machine.
- **Workaround:** restore the quarantined files (or add the AV exclusion) and use Reset
  Runtime Cache; or run on a machine without aggressive AV.

---

## Ball appears partway down the screen on non-16:9 displays

- **Status:** ✅ resolved 2026-05-29 (game v0.7.1). Fixed with **percentage/relative
  coordinates** rather than the fixed-design-size direction floated below: each
  client keeps its own `GetViewportRect()` arena, but every wire quantity and
  hard-coded size is now relative to it — handoff speeds + the transit fast-forward
  cross the wire as a fraction of arena **height** per second (both components by
  the same reference, so the entry angle survives any aspect ratio), and object
  sizes/speeds in `GameScene` are fractions of the arena. Awaiting on-device
  confirmation on two different-aspect displays. (Game v0.38.1 removed the
  fast-forward altogether.)
- **Status (original):** open — needs on-device reproduction to confirm the exact mechanism.
- **Affects:** game v0.6.0+ (Extended-mode round). Reported with **2 players**
  connected.
- **Symptom (as reported):** the player whose native display is **not** 2560×1440
  sees the ball appear roughly **half to three-quarters of the way down** from the
  top edge of their screen (rather than entering cleanly from the top portal).
- **Suspected cause:** `GameScene._Ready()` derives the simulation arena size from
  `GetViewportRect().Size` (`client/src/game/GameScene.cs`) — the paddle, goal gap
  and edge positions are all built from it. Under the project's `canvas_items`
  stretch mode with `aspect = "expand"` (`client/project.godot`), that size is the
  **display-aspect-dependent** logical viewport, which only equals the 2560×1440
  design space when the window is exactly 16:9. On any other aspect (16:10 laptops,
  ultrawides, a non-16:9 window) the two players run **different arena dimensions**,
  so they don't share a coordinate frame. The handoff math
  (`BallTransform.FromCanonical` + `NetGameController.OnPeerData`) preserves a
  normalized along-fraction but reconstructs the ball's entry against the
  *receiver's* arena and a transit-time fast-forward in absolute pixels — so a
  mismatched arena places the ball at the wrong vertical position on the
  non-2560×1440 player's screen.
- **Fix direction (later):** drive the simulation off a **constant 2560×1440 design
  size** (a shared constant, not `GetViewportRect()`), so every peer integrates and
  hands off in the same coordinate frame. The `canvas_items` stretch system already
  scales that single design space to fit any window/aspect, so rendering is
  unaffected — only the simulation should stop reading the per-machine viewport.
  Confirm with two clients on different-aspect displays before and after.
- **Workaround:** run both clients at a 16:9 resolution/window until fixed.

---

## Ball appears partway down the screen after several minutes (clock drift)

- **Status:** ✅ resolved 2026-06-02 (game v0.10.0 + server v0.11.0). The handoff
  now timestamps in a **server-synced time frame** (`client/src/net/ServerClock.cs`
  fed by a `time_sync` probe in `SignalingClient`) instead of each machine's wall
  clock, so the transit fast-forward measures real network delay and the
  per-machine skew cancels. Awaiting on-device confirmation over a >5-minute
  session. (Game v0.38.1 removed the fast-forward altogether, so clock error can no
  longer move a ball; it only affects the logged delay.)
- **Affects:** game v0.6.0–v0.9.x. Reported with **2 players**, only after the
  match had run **at least ~5 minutes** — distinct from the non-16:9 bug above,
  which is present from the very first handoff.
- **Symptom (as reported):** after a while, **one** player's screen shows the ball
  entering roughly **halfway down** from the top portal instead of cleanly at the
  edge; the other player's screen looks fine.
- **Cause:** the fast-forward in `NetGameController.OnPeerData` computed transit as
  `receiverWallClock − senderWallClock`, each from its own `DateTimeOffset.UtcNow`.
  That difference is `realTransit + clockSkew`; as two unsynchronized PC clocks
  drift apart (or one is stepped by NTP/sleep), the skew grows until every handoff
  fast-forwards toward the 0.5 s clamp — and only the player whose clock runs ahead
  sees it, hence "one screen." Ball speed is constant and `View2D` is
  allocation-free, so neither a speed-up nor frame drops were involved.
- **Fix:** server-anchored clock sync (option 3b) — see the game v0.10.0 changelog.

---

## A served ball that reaches a goal untouched scores nobody

- **Status:** ✅ resolved 2026-06-14 (game v0.12.1). The serve now tags the ball
  with the serving player's `player_id` at launch (`GameScene._PhysicsProcess`,
  the `serve` branch), so serving counts as applied force exactly like a paddle
  hit. Everything downstream was already correct — a later paddle hit overwrites
  the id, the handoff carries it across screens, and the goal check credits it —
  so this was the only missing link. Verified by reasoning + a clean build;
  awaiting on-device confirmation of a serve scoring into an opponent's goal.
- **Affects:** game builds with the playable Extended-mode round before v0.12.1
  (≈ v0.6.0–v0.12.0).
- **Symptom (as reported):** when a ball enters another player's screen and goes
  into that player's goal **without being hit by a paddle** — e.g. when no paddle
  moved on either screen — no point is awarded to anyone, in particular not to the
  player who served/sent it.
- **Cause:** `Ball.LastHitterId` was only ever set by a paddle deflection
  (`GameSimulation.StepBall`, the paddle branch) — serving launched the ball
  without tagging it. The goal check treats an empty `LastHitterId` as an untouched
  ball and emits a `ScoreEvent("")` (`GameSimulation.StepBall`, the
  `ball.Pos.Y >= h` block), which `NetGameController.ReportScore` then drops (empty
  scorer ⇒ nothing sent over the session socket). So any ball that reached a goal
  without a paddle ever touching it — every clean serve included — credited nobody.
  The game server's scoring channel was fine; it simply never received a report.
- **Fix:** treat the serve as applied force — set `_serveBall.LastHitterId =
  _state.LocalPlayerId` at the serve press, alongside the launch velocity.
  Self-goals stay suppressed (a serve bouncing back into your own goal still scores
  nobody). See the game v0.12.1 changelog and
  [`../architecture/extended-mode.md`](../architecture/extended-mode.md) (Scoring).

---

## ✅ Server forgets a promoted host

- **Status:** ✅ resolved 2026-12-25 (server v0.38.0).
- **Affects:** server ≤ v0.37.0, after any host change.
- **Symptom:** after "Promote to Host", the old host leaving closed the lobby. In a match,
  the new host dropping was treated as an ordinary player, so nobody was promoted.
- **Cause:** each connection remembered who was host when it opened. The host is now read
  from the session at the moment someone leaves, in a lobby or a match. `leave_lobby` does
  the check for both, then hands a live match over to the match disconnect rules.

## ✅ Cancelling a session strands the other players

- **Status:** ✅ resolved 2026-12-25 (server v0.38.0).
- **Symptom:** the host pressed Cancel Session and everyone else stayed in a dead lobby.
- **Cause:** `DELETE /session/{code}` never notified the room. It now sends
  `session_ended { reason: "host_closed" }`.

## A frozen or unplugged player can linger in the lobby

- **Status:** open.
- **Symptom:** a player whose PC froze or whose cable was pulled still shows in the lobby,
  holding their slot, until the server sees the connection close. They can rejoin meanwhile.
- **Fix idea:** treat a connection with no `time_sync` for a while as dropped.

## Extended-mode portals don't match the seating diagram

- **Status:** ✅ resolved 2026-06-19 (game v0.14.1); seating basis refined to
  **join order** 2026-06-20 (game v0.14.2 + server v0.17.0). `GameScene.BuildEdges`
  seats players at a fixed table — **P1 (bottom), P2 top, P3 left, P4 right** — and
  assigns each peer's edge via a `SeatEdge[localSeat, peerSeat]` lookup: the peer
  opposite you → Top, right-hand → Right, left-hand → Left. Seat order is the
  server's frozen `seat_order` roster (`[host, …joiners]` in join order; P1 = the
  player who created the lobby), snapshotted at `/start` and delivered via
  `start_signaling`/the `Identified` frame; v0.14.1 originally used a `player_id`
  sort. Since server v0.38.0 the order is the lobby slots the host arranged, not join
  order. The seating is read once in `_Ready` at Start and **frozen** for the match,
  so a mid-game host promotion never re-seats anyone (`OnHostChangedInGame` updates
  the host notion only — it does not re-run `BuildEdges`), a dropped peer still
  heals back to its **same** edge (`NetGameController._peerHomeEdge`), and a
  process-death rejoiner reconstructs the identical layout from the server snapshot
  even if a promotion happened while it was gone. Verified by reasoning against the
  diagram + clean server/client builds; awaiting on-device confirmation of a 3–4
  player match (incl. a rejoin).
- **Affects:** game builds with the playable Extended-mode round before v0.14.1
  (≈ v0.6.0–v0.14.0).
- **Symptom (as reported):** every player's screen showed the **same** Top/Right/
  Left portal arrangement regardless of where they sat, so the portals didn't line
  up with the canonical seating in `Example Imgs/GameMode Extended.png` (e.g. P3
  should see P4 on Top, P1 on Right, P2 on Left).
- **Cause:** the old `BuildEdges` collected present peers, sorted them by
  `player_id`, and filled a flat `{ Top, Right, Left }` slot list in that order —
  a per-client id-sort with no notion of seating, so the layout was identical for
  everyone and unrelated to the table geometry.
- **Fix:** seat-relative assignment via the `SeatEdge` table (see above) and
  [`../architecture/extended-mode.md`](../architecture/extended-mode.md). The
  fewer-than-4-player cases are unchanged (2 → 1 Top portal + 2 walls, 3 → 2
  portals + 1 wall). See the game v0.14.1 changelog.
