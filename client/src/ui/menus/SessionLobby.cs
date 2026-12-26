using Godot;
using System.Collections.Generic;
using System.Linq;
using BriskaBlast.Core;

namespace BriskaBlast.UI.Menus;

/// <summary>
/// Live lobby — a thin view over <see cref="MatchFlow"/>. On entry it hands the
/// lifecycle to the orchestrator (<see cref="MatchFlow.EnterLobby"/>), renders
/// the roster whenever MatchFlow reports it changed, and backs the buttons with
/// the REST endpoints. Everything stateful — the signaling socket, the start
/// choreography, teardown, scene transitions — lives in MatchFlow; this scene
/// only subscribes to the pure-UI signaling events (chat, reconnect status).
/// </summary>
public partial class SessionLobby : Control
{
    private HBoxContainer[] _slots = null!;
    private Label _status = null!;

    // The slot move we asked the server for and have not seen happen yet. Every
    // drop-down is locked meanwhile: a move can swap two players, so a second pick
    // would be judged against slots that are about to change.
    private (string PlayerId, int Seat)? _pendingMove;

    // The signaling instance this scene subscribed to for pure-UI events.
    // Captured (not re-read from MatchFlow) so _ExitTree unsubscribes from the
    // same object even after a teardown already nulled MatchFlow.Signaling.
    private Net.SignalingClient? _signaling;

    public override void _Ready()
    {
        _slots = new[]
        {
            GetNode<HBoxContainer>("RightPanel/RightMargins/RightContent/RosterBox/RosterMargins/PlayerSlots/Slot1"),
            GetNode<HBoxContainer>("RightPanel/RightMargins/RightContent/RosterBox/RosterMargins/PlayerSlots/Slot2"),
            GetNode<HBoxContainer>("RightPanel/RightMargins/RightContent/RosterBox/RosterMargins/PlayerSlots/Slot3"),
            GetNode<HBoxContainer>("RightPanel/RightMargins/RightContent/RosterBox/RosterMargins/PlayerSlots/Slot4"),
        };

        for (int i = 0; i < _slots.Length; i++)
        {
            var idx = i;
            _slots[i].GetNode<Button>("Promote").Pressed += () => OnPromote(idx);

            var picker = _slots[i].GetNode<OptionButton>("SeatPicker");
            for (int seat = 1; seat <= SlotDiagram.SlotCount; seat++)
                picker.AddItem($"P{seat}", seat);
            picker.GetPopup().AddThemeFontSizeOverride("font_size", 24);
            picker.ItemSelected += item => OnSeatPicked(idx, picker.GetItemId((int)item));
        }

        GetNode<Button>("%StartSessionButton").Pressed += OnStartPressed;
        GetNode<Button>("%CancelSessionButton").Pressed += OnCancelPressed;
        GetNode<Button>("%LeaveSessionButton").Pressed += OnLeavePressed;
        GetNode<Button>("%ReturnToSetupButton").Pressed += OnReturnToSetupPressed;
        GetNode<TextureButton>("%CopyCodeButton").Pressed += OnCopyCode;

        _status = new Label { HorizontalAlignment = HorizontalAlignment.Center, Visible = false };
        GetNode("LeftPanel/LeftMargins/LeftContent").AddChild(_status);

        // Hand the lifecycle to the orchestrator: it opens the signaling socket,
        // owns the roster mutations, and will swap scenes on start_signaling.
        var flow = MatchFlow.Instance;
        flow.EnterLobby();
        flow.RosterChanged += Render;

        // Chat is recorded by MatchFlow (it has to outlive this scene), so the
        // panel only binds the shared transcript — drawing what is already there
        // and following it from here on.
        GetNode<Chat.ChatPanel>("RightPanel/RightMargins/RightContent/ChatBox")
            .Bind(flow.Chat);

        // Pure-UI signaling events stay view-subscribed (transient reconnect
        // status). Lifecycle events are MatchFlow's alone.
        _signaling = flow.Signaling;
        if (_signaling != null)
        {
            _signaling.Reconnecting += OnReconnecting;
            _signaling.Reconnected += OnReconnected;
        }

        Render();
    }

    public override void _ExitTree()
    {
        // Detach from the orchestrator and the surviving socket so neither
        // calls into a freed scene (the socket lives on across the change to
        // the Preparing/game scenes).
        MatchFlow.Instance.RosterChanged -= Render;
        if (_signaling != null)
        {
            _signaling.Reconnecting -= OnReconnecting;
            _signaling.Reconnected -= OnReconnected;
            _signaling = null;
        }
    }

    /// <summary>Copy the session code to the OS clipboard and flash a brief confirmation.</summary>
    private void OnCopyCode() =>
        ClipboardCopy.CopyWithFlash(GetTree(), SessionContext.Instance?.SessionCode,
            GetNode<Label>("%CopiedFlash"));

    // ---- pure-UI signaling callbacks (main thread) ----

    // The WS dropped but the client is re-dialing (transient blip) rather than
    // leaving — surface it on the status line instead of bouncing to the menu.
    private void OnReconnecting() => ShowStatus("Reconnecting…");

    private void OnReconnected() => ShowStatus("");

    // ---- buttons ----

    private async void OnStartPressed()
    {
        var ctx = SessionContext.Instance;
        ShowStatus("Starting…");
        var result = await ctx.Api.StartSessionAsync(ctx.SessionCode, ctx.PlayerId, ctx.SecretToken);
        if (!result.Ok)
        {
            var why = result.ErrorCode switch
            {
                "session_not_startable" => "Not everyone is connected yet.",
                _ => $"Could not start: {result.ErrorCode}",
            };
            Callable.From(() => ShowStatus(why)).CallDeferred();
        }
        // Success → the server broadcasts start_signaling; MatchFlow handles it
        // (rule adoption, seat freeze, mesh, and the scene change).
    }

    // Leaving frees our slot. If we were the host, the server hands the lobby to
    // the lowest slot; if we were the last one in, it closes it.
    private void OnLeavePressed() => MatchFlow.Instance.LeaveSession(sendLeaveFrame: true);

    // Host only: tear the session down for everyone, then leave locally. No leave
    // frame — the session is being deleted anyway. Only leave once the server
    // actually closed it; otherwise stay so the lobby doesn't diverge from a
    // still-live session.
    private async void OnCancelPressed()
    {
        var ctx = SessionContext.Instance;
        var result = await ctx.Api.CloseSessionAsync(ctx.SessionCode, ctx.PlayerId, ctx.SecretToken);
        Callable.From(() =>
        {
            if (result.Ok)
                MatchFlow.Instance.LeaveSession(sendLeaveFrame: false);
            else
                ShowStatus($"Could not close the session: {result.ErrorCode}");
        }).CallDeferred();
    }

    private async void OnReturnToSetupPressed()
    {
        var ctx = SessionContext.Instance;
        var result = await ctx.Api.CloseSessionAsync(ctx.SessionCode, ctx.PlayerId, ctx.SecretToken);
        Callable.From(() =>
        {
            if (result.Ok)
                MatchFlow.Instance.EndMatchTo("res://src/ui/menus/HostSetupMenu.tscn");
            else
                ShowStatus($"Could not close the session: {result.ErrorCode}");
        }).CallDeferred();
    }

    private async void OnPromote(int slotIndex)
    {
        var ctx = SessionContext.Instance;
        if (slotIndex < 0 || slotIndex >= ctx.PlayerIds.Count)
            return;
        var target = ctx.PlayerIds[slotIndex];
        if (target == ctx.HostPlayerId)
            return;

        ShowStatus($"Promoting {ctx.DisplayNameFor(target)}…");
        var result = await ctx.Api.TransferHostAsync(
            ctx.SessionCode, ctx.PlayerId, ctx.SecretToken, target);
        if (!result.Ok)
            Callable.From(() => ShowStatus($"Promote failed: {result.ErrorCode}")).CallDeferred();
        // Success → server broadcasts host_changed; MatchFlow updates the
        // roster and fires RosterChanged on every client.
    }

    private async void OnSeatPicked(int slotIndex, int seat)
    {
        var ctx = SessionContext.Instance;
        if (slotIndex >= ctx.PlayerIds.Count)
            return;
        var target = ctx.PlayerIds[slotIndex];
        if (ctx.SeatOf(target) == seat)
            return;

        ShowStatus("");
        _pendingMove = (target, seat);
        Render();
        var result = await ctx.Api.SetSeatAsync(
            ctx.SessionCode, ctx.PlayerId, ctx.SecretToken, target, seat);
        // Success → the server broadcasts seats_changed, which re-renders every
        // client and unlocks the pickers. Refused → unlock them now, back on what
        // the server still has.
        if (!result.Ok)
            Callable.From(() =>
            {
                if (!IsInsideTree())
                    return;
                _pendingMove = null;
                ShowStatus($"Could not change slot: {result.ErrorCode}");
                Render();
            }).CallDeferred();
    }

    // ---- rendering ----

    private void Render()
    {
        var ctx = SessionContext.Instance;

        GetNode<Label>("%SessionCodeValue").Text =
            string.IsNullOrEmpty(ctx.SessionCode) ? "------" : ctx.SessionCode;
        GetNode<Label>("%ModeValue").Text =
            string.IsNullOrEmpty(ctx.GameMode) ? "—" : ctx.GameMode;
        GetNode<Label>("%MaxPlayersValue").Text = ctx.MaxPlayers.ToString();

        // The move is over once the server's slots show it, or once it no longer
        // can happen: that player left (slot 0), or we are not the host any more.
        if (_pendingMove is { } move)
        {
            int currentSeat = ctx.SeatOf(move.PlayerId);
            if (currentSeat == move.Seat || currentSeat == 0 || !ctx.LocalPlayerIsHost)
                _pendingMove = null;
        }

        // Rows follow players, not slots, so a row never jumps when the host moves
        // someone. The rows left over list the slots nobody holds, lowest first.
        var freeSeats = new Queue<int>(Enumerable.Range(1, SlotDiagram.SlotCount)
            .Except(ctx.PlayerIds.Select(ctx.SeatOf)));

        for (int i = 0; i < _slots.Length; i++)
        {
            var slot = _slots[i];
            bool slotUsed = i < ctx.PlayerIds.Count;
            string pid = slotUsed ? ctx.PlayerIds[i] : "";
            bool slotIsHost = slotUsed && pid == ctx.HostPlayerId;

            slot.GetNode<Label>("Name").Text = slotUsed ? ctx.DisplayNameFor(pid) : "Empty Slot";

            int seat = slotUsed ? ctx.SeatOf(pid) : freeSeats.TryDequeue(out var free) ? free : 0;
            bool canPick = slotUsed && ctx.LocalPlayerIsHost && seat > 0;
            var seatLabel = slot.GetNode<Label>("SeatLabel");
            seatLabel.Text = seat > 0 ? $"P{seat}" : "—";
            seatLabel.Visible = !canPick;
            var picker = slot.GetNode<OptionButton>("SeatPicker");
            picker.Visible = canPick;
            picker.Disabled = _pendingMove != null;
            // The row being moved keeps showing the choice the host just made.
            int shownSeat = _pendingMove is { } pending && pending.PlayerId == pid ? pending.Seat : seat;
            if (canPick)
                picker.Select(picker.GetItemIndex(shownSeat)); // does not raise ItemSelected

            slot.Modulate = new Color(1f, 1f, 1f, slotUsed ? 1f : 0.5f);

            // One of these two always fills the last column, at one width, so the
            // slots line up down the list.
            bool canPromote = slotUsed && ctx.LocalPlayerIsHost && !slotIsHost;
            slot.GetNode<Button>("Promote").Visible = canPromote;
            var isHost = slot.GetNode<Label>("IsHost");
            isHost.Visible = !canPromote;
            isHost.Text = slotIsHost ? "Is Host" : "";
            isHost.CustomMinimumSize = new Vector2(ctx.LocalPlayerIsHost ? 220 : 140, 0);
        }

        GetNode<Button>("%StartSessionButton").Visible = ctx.LocalPlayerIsHost;
        GetNode<Button>("%ReturnToSetupButton").Visible = ctx.LocalPlayerIsHost;
        GetNode<Button>("%CancelSessionButton").Visible = ctx.LocalPlayerIsHost;

        GetNode<SlotDiagram>("%SlotDiagram").QueueRedraw();
    }

    private void ShowStatus(string message)
    {
        _status.Text = message;
        _status.Visible = !string.IsNullOrEmpty(message);
    }
}
