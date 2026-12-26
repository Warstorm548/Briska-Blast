using Godot;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using BriskaBlast.Net;

namespace BriskaBlast.Core;

/// <summary>
/// Process-wide session + identity state (autoload singleton). Holds the
/// channel identity handed over by the launcher, owns the one
/// <see cref="ServerApi"/> instance, and tracks the current lobby roster.
/// Pure data: the live networking (signaling socket, peer transport) and the
/// session lifecycle belong to <see cref="MatchFlow"/>, which is also the only
/// place this state is mutated from signaling events.
/// </summary>
public partial class SessionContext : Node
{
    public static SessionContext Instance { get; private set; } = null!;

    // ---- Session / lobby state ----
    public string SessionCode { get; set; } = "";
    public string GameMode { get; set; } = "";
    public int MaxPlayers { get; set; }

    /// <summary>The match-end rule for this session (kind + target score), learned
    /// from host setup, the join/poll response, or the <c>start_signaling</c> frame.
    /// Mirrors the server's <c>win_condition</c>. <see cref="WinConditionDisplay"/>
    /// formats it for UI (e.g. the end-game screen).</summary>
    public string WinConditionKind { get; set; } = WinConditionDto.SetScoreKind;
    public int WinScoreTarget { get; set; } = WinConditionDto.ScoreDefault;

    /// <summary>Random-spawn rules for this session (BallSpliter cadence +
    /// chain-split), learned from host setup, the join/poll response, or the
    /// <c>start_signaling</c> frame. Mirror the server's <c>spawn_settings</c>;
    /// <see cref="Game.GameScene"/> drives its local spawner from these.</summary>
    public int SplitterIntervalSecs { get; set; } = SpawnSettingsDto.IntervalDefault;
    public bool ChainSplit { get; set; } = SpawnSettingsDto.ChainSplitDefault;

    /// <summary>Loot-table rules for this session, learned from host setup, the
    /// join/poll response, or the <c>start_signaling</c> frame. Mirrors the server's
    /// <c>loot_settings</c>; <see cref="Game.GameScene"/> drives its local loot
    /// spawner from these.
    ///
    /// Held as the whole DTO rather than unpacked into fields like the two rule sets
    /// above, because the drop odds are a computation over all items
    /// (<see cref="LootSettingsDto.ResolvedRates"/>), not four independent values —
    /// splitting them would put the weighting maths somewhere else than its inputs.</summary>
    public LootSettingsDto LootSettings { get; set; } = LootSettingsDto.Default;

    /// <summary>Human-readable win condition for menus, e.g. "First to 11".</summary>
    public string WinConditionDisplay =>
        WinConditionKind == WinConditionDto.SetScoreKind
            ? $"First to {WinScoreTarget}"
            : WinConditionKind;

    /// <summary>Roster as server player_ids — host first as of the last
    /// Identified snapshot. Drives the lobby slots; a later promotion updates
    /// <see cref="HostPlayerId"/> without reshuffling positions (the "Host" tag
    /// moves, the slots stay put). Who is host is always answered by
    /// <see cref="HostPlayerId"/>, never by position.</summary>
    public List<string> PlayerIds { get; } = new();
    /// <summary>Live lobby slots, player_id → 1 (P1) … 4 (P4), as last sent by the
    /// server. What the lobby shows; a match uses the frozen
    /// <see cref="SeatOrder"/> instead.</summary>
    public Dictionary<string, int> Seats { get; } = new();
    /// <summary>The server's revision number for <see cref="Seats"/>.</summary>
    private int _seatsRev;
    /// <summary>Frozen Extended-mode seating roster — index 0 = P1, self-inclusive,
    /// "" for a slot nobody holds — captured once at match Start (from
    /// <c>start_signaling</c>) or on a process-death rejoin (from the
    /// <c>Identified</c> frame's <c>seat_order</c>). Drives
    /// <see cref="Game.GameScene"/> portal layout; empty until a match starts and
    /// identical on every client, so the layout matches across screens and is
    /// unaffected by a later host promotion. Cleared when a session starts or ends.</summary>
    public List<string> SeatOrder { get; } = new();
    /// <summary>Everyone in the match in slot order, without the blanks
    /// <see cref="SeatOrder"/> keeps for empty slots. Falls back to the live lobby
    /// roster before a match freezes one.</summary>
    public IEnumerable<string> MatchRoster =>
        SeatOrder.Count > 0 ? SeatOrder.Where(id => id.Length > 0) : PlayerIds;
    /// <summary>player_id of the current host (authoritative, from the server).</summary>
    public string HostPlayerId { get; set; } = "";
    public bool LocalPlayerIsHost => HostPlayerId == PlayerId && !string.IsNullOrEmpty(PlayerId);

    /// <summary>player_id → server-provided display name, learned from the
    /// signaling Identified / PeerJoined frames. Backs <see cref="DisplayNameFor"/>
    /// so the lobby roster and in-game scoreboard show usernames rather than the
    /// internal id. Additive within a session (not pruned on PeerLeft, so a
    /// departed player who still holds points keeps their name on the scoreboard);
    /// cleared whenever a session starts or ends.</summary>
    private readonly Dictionary<string, string> _usernames = new();

    // ---- Identity ----
    public string PlayerId { get; private set; } = "";
    public string SecretToken { get; private set; } = "";
    public string LocalUsername { get; private set; } = "Player Username 1";
    public bool HasIdentity => !string.IsNullOrEmpty(PlayerId) && !string.IsNullOrEmpty(SecretToken);

    public ServerApi Api { get; private set; } = null!;

    public override void _Ready()
    {
        Instance = this;

        var handoff = LaunchArgs.FromLauncher;

        if (handoff?.Username?.Trim() is { Length: > 0 } name)
            LocalUsername = name;

        if (handoff?.PlayerId is { Length: > 0 } pid &&
            handoff.SecretToken is { Length: > 0 } token)
        {
            PlayerId = pid;
            SecretToken = token;
            Log.Info("session", $"identity {PlayerId} accepted from launcher.");
        }

        // Defence in depth: the launcher should only ever hand a build the
        // credentials for the channel it was compiled for. A mismatch means
        // something is wrong with the handoff — warn loudly but keep the
        // baked channel as the source of truth.
        if (handoff?.Channel is { Length: > 0 } ch &&
            !ch.Equals(BuildConfig.Channel, System.StringComparison.OrdinalIgnoreCase))
        {
            Log.Warn("session",
                $"handoff channel '{ch}' != build channel '{BuildConfig.Channel}'.");
        }

        // Versions sent on every gated request. Without a launcher handoff
        // (i.e. running from the editor) the launcher version is unknown; in
        // that DEBUG-only dev path we use a sentinel so a fresh local server's
        // version gate doesn't block testing.
        var gameVersion = GameVersion.Current;
        var launcherVersion = handoff?.LauncherVersion ?? "0.0.0";
#if DEBUG
        if (handoff?.PlayerId is null && OS.HasFeature("editor"))
            launcherVersion = "9999.0.0";
#endif

        Api = new ServerApi(gameVersion, launcherVersion);
    }

    /// <summary>
    /// Ensure the client has a usable identity before a server call. With a
    /// launcher handoff this is already satisfied. Running from the editor
    /// (DEBUG, no handoff) it self-registers a throwaway identity so two
    /// editor instances can host/join without the launcher. Release builds
    /// never self-register — they require the launcher's handoff.
    /// </summary>
    public Task<bool> EnsureIdentityAsync()
    {
        if (HasIdentity)
            return Task.FromResult(true);

#if DEBUG
        if (OS.HasFeature("editor"))
            return SelfRegisterAsync();
#endif
        Log.Warn("identity", "no launcher identity available — cannot reach the server.");
        return Task.FromResult(false);
    }

#if DEBUG
    // Editor-only: self-provision a throwaway identity so two editor instances
    // can host/join without the launcher. Compiled out of release builds —
    // keeping this off EnsureIdentityAsync's body avoids an async-without-await
    // (CS1998), which the release export treats as a hard error.
    private async Task<bool> SelfRegisterAsync()
    {
        var devName = $"DevTester-{GD.Randi() % 10000}";
        var result = await Api.RegisterAsync(devName);
        if (result.Ok && result.Value is { } reg)
        {
            PlayerId = reg.PlayerId;
            SecretToken = reg.SecretToken;
            LocalUsername = reg.Username;
            Log.Info("identity", $"dev self-registered as {PlayerId} ({LocalUsername}).");
            return true;
        }
        Log.Warn("identity", $"dev self-register failed: {result.ErrorCode}");
        return false;
    }
#endif

    /// <summary>Set up local state after a successful POST /host.</summary>
    public void StartHostSession(string code, string mode, int maxPlayers,
        WinConditionDto winCondition, SpawnSettingsDto spawnSettings,
        LootSettingsDto lootSettings)
    {
        SessionCode = code;
        GameMode = mode;
        MaxPlayers = maxPlayers;
        ApplyWinCondition(winCondition);
        ApplySpawnSettings(spawnSettings);
        ApplyLootSettings(lootSettings);
        PlayerIds.Clear();
        ClearSeats();
        SeatOrder.Clear();
        _usernames.Clear();
        PlayerIds.Add(PlayerId);
        Seats[PlayerId] = 1; // the creator always starts in P1
        HostPlayerId = PlayerId;
    }

    /// <summary>Set up local state after a successful POST /join.</summary>
    public void StartJoinSession(string code, string mode, int maxPlayers,
        WinConditionDto winCondition, SpawnSettingsDto spawnSettings,
        LootSettingsDto lootSettings, IEnumerable<string> roster)
    {
        SessionCode = code;
        GameMode = mode;
        MaxPlayers = maxPlayers;
        ApplyWinCondition(winCondition);
        ApplySpawnSettings(spawnSettings);
        ApplyLootSettings(lootSettings);
        PlayerIds.Clear();
        ClearSeats();
        SeatOrder.Clear();
        _usernames.Clear();
        PlayerIds.AddRange(roster);
        if (!PlayerIds.Contains(PlayerId))
            PlayerIds.Add(PlayerId);
        // Host identity learned authoritatively from the WS Identified frame.
        HostPlayerId = "";
    }

    /// <summary>Set up local state for rejoining a live match by code (process-
    /// death recovery). The roster and host arrive authoritatively in the WS
    /// <c>Identified</c> frame, so they start empty here; the rejoin flavor
    /// itself is tracked by <see cref="MatchFlow.IsRejoin"/>.</summary>
    public void StartRejoinSession(string code, string mode, int maxPlayers,
        WinConditionDto winCondition, SpawnSettingsDto spawnSettings,
        LootSettingsDto lootSettings)
    {
        SessionCode = code;
        GameMode = mode;
        MaxPlayers = maxPlayers;
        ApplyWinCondition(winCondition);
        ApplySpawnSettings(spawnSettings);
        ApplyLootSettings(lootSettings);
        PlayerIds.Clear();
        ClearSeats();
        SeatOrder.Clear();
        _usernames.Clear();
        HostPlayerId = "";
    }

    /// <summary>Replace the lobby slots with the server's full map, unless it is
    /// older than the one we have: the socket and the lobby poll can each deliver a
    /// copy that was read before a change we already know about.</summary>
    public void SetSeats(IReadOnlyDictionary<string, int> seats, int rev)
    {
        if (rev < _seatsRev)
            return;
        ClearSeats();
        _seatsRev = rev;
        foreach (var (id, seat) in seats)
            Seats[id] = seat;
    }

    /// <summary>Forget the slots and their revision, which restarts with every
    /// session.</summary>
    private void ClearSeats()
    {
        Seats.Clear();
        _seatsRev = 0;
    }

    /// <summary>A player's lobby slot (1–4), or 0 if the server has not said.</summary>
    public int SeatOf(string playerId) => Seats.GetValueOrDefault(playerId);

    /// <summary>Capture the server-authoritative, frozen seating roster (slot
    /// order, self-inclusive) for Extended-mode portal layout. Set once at match
    /// Start or on rejoin; see <see cref="SeatOrder"/>.</summary>
    public void SetSeatOrder(IEnumerable<string> order)
    {
        SeatOrder.Clear();
        SeatOrder.AddRange(order);
    }

    /// <summary>Adopt a win condition from a wire DTO (host/join/poll). A null DTO
    /// (a server predating the field) falls back to the default so the game still
    /// has a usable rule.</summary>
    public void ApplyWinCondition(WinConditionDto? winCondition)
    {
        var wc = winCondition ?? WinConditionDto.Default;
        ApplyWinCondition(wc.Kind, wc.Target);
    }

    /// <summary>Adopt a win condition by its parsed fields (used by the
    /// <c>start_signaling</c> frame). An empty kind falls back to the default, and a
    /// target outside the shared bounds (a server predating the field, or an
    /// out-of-range value) falls back to the default rather than displaying a
    /// nonsense score.</summary>
    public void ApplyWinCondition(string kind, int target)
    {
        WinConditionKind = string.IsNullOrEmpty(kind) ? WinConditionDto.SetScoreKind : kind;
        WinScoreTarget = target >= WinConditionDto.ScoreMin && target <= WinConditionDto.ScoreMax
            ? target
            : WinConditionDto.ScoreDefault;
    }

    /// <summary>Adopt random-spawn settings from a wire DTO (host/join/poll). A null
    /// DTO (a server predating the field) falls back to the defaults.</summary>
    public void ApplySpawnSettings(SpawnSettingsDto? spawnSettings)
    {
        var s = spawnSettings ?? SpawnSettingsDto.Default;
        ApplySpawnSettings(s.SplitterIntervalSecs, s.ChainSplit);
    }

    /// <summary>Adopt random-spawn settings by parsed fields (used by the
    /// <c>start_signaling</c> frame). An out-of-range interval falls back to the
    /// default rather than driving a nonsense spawner cadence.</summary>
    public void ApplySpawnSettings(int splitterIntervalSecs, bool chainSplit)
    {
        SplitterIntervalSecs =
            splitterIntervalSecs >= SpawnSettingsDto.IntervalMin && splitterIntervalSecs <= SpawnSettingsDto.IntervalMax
                ? splitterIntervalSecs
                : SpawnSettingsDto.IntervalDefault;
        ChainSplit = chainSplit;
    }

    /// <summary>Adopt loot-table settings from a wire DTO (host/join/poll/start). A
    /// null DTO (a server predating the field) falls back to the defaults, and each
    /// out-of-range field falls back individually rather than discarding the whole
    /// set — a bad duration should not also reset the host's drop weights.</summary>
    public void ApplyLootSettings(LootSettingsDto? lootSettings)
    {
        var s = lootSettings ?? LootSettingsDto.Default;
        LootSettings = new LootSettingsDto(
            InRange(s.DropIntervalSecs, LootSettingsDto.IntervalMin, LootSettingsDto.IntervalMax,
                LootSettingsDto.IntervalDefault),
            s.BarrierEnabled,
            InRange(s.BarrierWeight, LootSettingsDto.WeightMin, LootSettingsDto.WeightMax,
                LootSettingsDto.BarrierWeightDefault),
            InRange(s.BarrierDurationSecs, LootSettingsDto.BarrierDurationMin,
                LootSettingsDto.BarrierDurationMax, LootSettingsDto.BarrierDurationDefault));

        static int InRange(int value, int min, int max, int fallback) =>
            value >= min && value <= max ? value : fallback;
    }

    /// <summary>Reset all per-session state (code, mode, roster, seating, usernames,
    /// host) back to empty — called by <see cref="MatchFlow"/>'s teardown when a
    /// match ends or is left.</summary>
    public void ClearSession()
    {
        SessionCode = "";
        GameMode = "";
        MaxPlayers = 0;
        WinConditionKind = WinConditionDto.SetScoreKind;
        WinScoreTarget = WinConditionDto.ScoreDefault;
        SplitterIntervalSecs = SpawnSettingsDto.IntervalDefault;
        ChainSplit = SpawnSettingsDto.ChainSplitDefault;
        LootSettings = LootSettingsDto.Default;
        PlayerIds.Clear();
        ClearSeats();
        SeatOrder.Clear();
        _usernames.Clear();
        HostPlayerId = "";
    }

    /// <summary>Record one peer's server-provided display name (from a
    /// PeerJoined frame). Empty ids/names are ignored so a player with no
    /// username on file falls through to the <c>Player &lt;id&gt;</c> fallback.</summary>
    public void SetUsername(string playerId, string username)
    {
        if (!string.IsNullOrEmpty(playerId) && !string.IsNullOrEmpty(username))
            _usernames[playerId] = username;
    }

    /// <summary>Merge a player_id → username map (from an Identified roster
    /// snapshot) into the known names. Empty names are skipped.</summary>
    public void MergeUsernames(IReadOnlyDictionary<string, string> usernames)
    {
        foreach (var (id, name) in usernames)
            SetUsername(id, name);
    }

    /// <summary>Display name for a roster slot: the local username for self, the
    /// server-provided username once we've learned one for this id, otherwise the
    /// <c>Player &lt;id&gt;</c> fallback. The numeric id is an internal key and is
    /// only surfaced through this fallback when no username is available.</summary>
    public string DisplayNameFor(string playerId)
    {
        if (playerId == PlayerId)
            return LocalUsername;
        if (_usernames.TryGetValue(playerId, out var name) && !string.IsNullOrEmpty(name))
            return name;
        return $"Player {playerId}";
    }
}
