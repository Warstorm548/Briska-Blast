using System.Collections.Generic;
using Godot;
using BriskaBlast.Core;

namespace BriskaBlast.Game.View;

/// <summary>
/// Names the player behind each portal, on a plate centred along that edge, so it
/// is clear where a ball is about to go. A dropped player's name stays up with the
/// time they have left to get back in.
///
/// Observes <see cref="GameState"/> only. Separate from <see cref="View2D"/>, which
/// is a pure play-field renderer and resolves no usernames. Drawn between the
/// background and the balls, and never collided with.
///
/// The server owns the reconnect clock and restates it on a fixed beat; this counts
/// down locally in between and corrects itself on each one. Every step of that is
/// logged under <c>net.reconnect</c>.
/// </summary>
public partial class PortalLabels : Node2D
{
    // Fractions of arena HEIGHT, like the rest of the field, so a plate keeps its
    // proportions on any aspect ratio. Length and depth match the source art's
    // 800x88; replacement art needs the same proportions or these need to follow.
    private const float PlateLengthHFrac = 400f / 1440f;
    private const float PlateDepthHFrac = 44f / 1440f;
    private const float FontHFrac = 28f / 1440f;

    /// <summary>Share of the plate's length text may fill: the trapezoid's short
    /// side, so a long name never spills over the slanted ends.</summary>
    private const float TextWidthFrac = 624f / 800f;

    private const int MinFontSize = 8;

    /// <summary>Above the background (-10), level with the corner barriers, and
    /// below the balls and paddle (0).</summary>
    private const int LabelZIndex = -1;

    // The plate's own colour and transparency are baked into its sprite.
    private static readonly Color NameColor = new(0.93f, 0.96f, 1f, 0.5f);
    private static readonly Color AwayColor = new(1f, 0.75f, 0.3f, 0.9f);

    /// <summary>Past the server's 15s beat by enough that jitter can't trip it.</summary>
    private const long SyncOverdueMsec = 20_000;

    /// <summary>How long 0:00 may stand unconfirmed before it stops being shown.
    /// The server alone decides when a slot is gone; this only covers a verdict
    /// that never arrived.</summary>
    private const long ExpiryGraceMsec = 5_000;

    /// <summary>A correction this large means a missed update or a moved deadline,
    /// not latency.</summary>
    private const float LargeCorrectionSecs = 2f;

    private enum Status { Connected, Offline, CountingDown }

    private sealed class Tag
    {
        public required string PeerId;
        public required Edge Edge;
        public required Node2D Holder;
        public required Label Text;

        /// <summary>Local clock reading at which the hold runs out, or null when no
        /// countdown is running.</summary>
        public long? DeadlineMsec;
        public long LastSyncMsec;
        public bool OverdueLogged;

        // What is currently painted, so a label is only touched on a real change.
        public Status ShownStatus = Status.Connected;
        public long ShownSecs = -1;
    }

    private readonly Dictionary<string, Tag> _tags = new();
    private GameState _state = null!;
    private float _plateLength;
    private int _fontSize;

    /// <summary>Build one label per portal. Call once, after the edges are seated
    /// and this node is in the tree: a peer's edge is only readable while it is
    /// still a portal, since losing them turns it into an anonymous wall.</summary>
    public void Bind(GameState state)
    {
        _state = state;
        ZIndex = LabelZIndex;
        _plateLength = PlateLengthHFrac * state.ArenaHeight;
        _fontSize = Mathf.RoundToInt(FontHFrac * state.ArenaHeight);

        foreach (var (edge, target) in state.Edges)
        {
            if (target.Kind != EdgeKind.Portal)
                continue;
            var tag = BuildTag(edge, target.PeerId);
            _tags[target.PeerId] = tag;
            Paint(tag, Status.Connected, 0);
            Log.Info("net.reconnect", $"portal label: edge={edge} peer={NameOf(tag.PeerId)} shown");
        }
    }

    /// <summary>The server restated how long a dropped peer has left. Starts the
    /// countdown, or corrects the one already running.</summary>
    public void SyncCountdown(string peerId, int remainingSecs)
    {
        if (!_tags.TryGetValue(peerId, out var tag))
        {
            Log.Debug("net.reconnect",
                $"timeout data received: peer={NameOf(peerId)} remaining={remainingSecs}s — no portal label, ignored");
            return;
        }

        long now = Now();
        if (tag.DeadlineMsec is { } deadline)
        {
            float local = (deadline - now) / 1000f;
            float correction = remainingSecs - local;
            string line = $"timeout data received: peer={NameOf(peerId)} remaining={remainingSecs}s " +
                $"local={local:F1}s correction={correction:+0.0;-0.0;0.0}s";
            if (Mathf.Abs(correction) > LargeCorrectionSecs)
                Log.Warn("net.reconnect", line + " (large)");
            else
                Log.Info("net.reconnect", line);
        }
        else
        {
            Log.Info("net.reconnect",
                $"timeout data received: peer={NameOf(peerId)} remaining={remainingSecs}s (countdown started) edge={tag.Edge}");
        }

        tag.DeadlineMsec = now + remainingSecs * 1000L;
        tag.LastSyncMsec = now;
        tag.OverdueLogged = false;
    }

    /// <summary>The peer is back: stop their countdown. No-op if none is running.</summary>
    public void ClearCountdown(string peerId, string reason)
    {
        if (!_tags.TryGetValue(peerId, out var tag) || tag.DeadlineMsec is not { } deadline)
            return;
        Log.Info("net.reconnect",
            $"countdown cleared: peer={NameOf(peerId)} reason={reason} local={(deadline - Now()) / 1000f:F1}s left");
        tag.DeadlineMsec = null;
    }

    /// <summary>The peer is gone for good, so their edge leads nowhere: take the
    /// label down.</summary>
    public void Remove(string peerId, string reason)
    {
        if (!_tags.Remove(peerId, out var tag))
            return;
        string left = tag.DeadlineMsec is { } deadline
            ? $"local={(deadline - Now()) / 1000f:F1}s left"
            : "no countdown was running";
        Log.Info("net.reconnect", $"countdown ended: peer={NameOf(peerId)} reason={reason} {left}");
        tag.Holder.QueueFree();
    }

    /// <summary>Advance the countdowns. Runs on its own rather than from the match
    /// tick, which stops while the match is paused for a rejoiner — a second
    /// missing player's time keeps running through that.</summary>
    public override void _Process(double delta)
    {
        long now = Now();
        foreach (var tag in _tags.Values)
        {
            // Read live: a lost link walls the edge, a healed one restores it.
            bool linkUp = _state.Edges[tag.Edge].Kind == EdgeKind.Portal;
            if (tag.DeadlineMsec is { } running)
                CheckCountdown(tag, running, now, linkUp);

            if (tag.DeadlineMsec is { } deadline)
                Show(tag, Status.CountingDown, System.Math.Max(0, (deadline - now + 999) / 1000));
            else
                Show(tag, linkUp ? Status.Connected : Status.Offline, 0);
        }
    }

    /// <summary>Catch a countdown the server has stopped talking about, which means
    /// a frame was missed. Each case logs once per occurrence, not per frame.</summary>
    private void CheckCountdown(Tag tag, long deadline, long now, bool linkUp)
    {
        if (now >= deadline + ExpiryGraceMsec)
        {
            Log.Warn("net.reconnect",
                $"countdown hit 0:00 but server has not released the spot: peer={NameOf(tag.PeerId)}");
            tag.DeadlineMsec = null;
            return;
        }

        if (tag.OverdueLogged || now - tag.LastSyncMsec < SyncOverdueMsec)
            return;
        tag.OverdueLogged = true;
        Log.Warn("net.reconnect",
            $"timeout sync overdue: peer={NameOf(tag.PeerId)} last update {(now - tag.LastSyncMsec) / 1000}s ago" +
            (linkUp ? ", but their link is up" : ", still counting locally"));
        // Updates stopped and balls still cross: they came back and we missed the
        // notice. If that is wrong, the next update restarts the countdown.
        if (linkUp)
            ClearCountdown(tag.PeerId, "link up, updates stopped");
    }

    private void Show(Tag tag, Status status, long secs)
    {
        if (tag.ShownStatus == status && tag.ShownSecs == secs)
            return;
        if (tag.ShownStatus != status)
            Log.Info("net.reconnect",
                $"portal label: edge={tag.Edge} peer={NameOf(tag.PeerId)} {tag.ShownStatus} -> {status}");
        Paint(tag, status, secs);
    }

    private void Paint(Tag tag, Status status, long secs)
    {
        string name = NameOf(tag.PeerId);
        tag.Text.Text = status switch
        {
            Status.CountingDown => $"{name}  {secs / 60}:{secs % 60:00}",
            Status.Offline => $"{name}  offline",
            _ => name,
        };

        // Refit per state, not per second, so the type doesn't twitch as digits change.
        if (tag.ShownStatus != status || tag.ShownSecs < 0)
        {
            tag.Text.AddThemeFontSizeOverride("font_size", FitFontSize(tag.Text));
            tag.Text.AddThemeColorOverride("font_color",
                status == Status.Connected ? NameColor : AwayColor);
        }
        tag.ShownStatus = status;
        tag.ShownSecs = secs;
    }

    /// <summary>The standard size, or smaller if the text would overrun the
    /// plate.</summary>
    private int FitFontSize(Label label)
    {
        float width = label.GetThemeFont("font")
            .GetStringSize(label.Text, HorizontalAlignment.Left, -1, _fontSize).X;
        float room = _plateLength * TextWidthFrac;
        return width <= room
            ? _fontSize
            : Mathf.Max(MinFontSize, Mathf.FloorToInt(_fontSize * room / width));
    }

    /// <summary>Build a plate and its text under one holder pinned to the edge's
    /// midpoint. The art is drawn for the top edge (wide side on the edge, depth
    /// running into the field), so rotating the holder is all the sides need, and
    /// plate and text can never disagree about it.</summary>
    private Tag BuildTag(Edge edge, string peerId)
    {
        float w = _state.ArenaWidth, h = _state.ArenaHeight;
        float depth = PlateDepthHFrac * h;
        var (position, rotation) = edge switch
        {
            Edge.Left => (new Vector2(0, h * 0.5f), -Mathf.Pi * 0.5f),
            Edge.Right => (new Vector2(w, h * 0.5f), Mathf.Pi * 0.5f),
            _ => (new Vector2(w * 0.5f, 0), 0f),
        };
        var holder = new Node2D { Position = position, Rotation = rotation };
        AddChild(holder);

        var texture = SpriteRegistry.Instance.GetTexture(AssetId.PortalNameplate);
        var textureSize = texture.GetSize();
        holder.AddChild(new Sprite2D
        {
            Texture = texture,
            Position = new Vector2(0, depth * 0.5f),
            Scale = new Vector2(_plateLength / textureSize.X, depth / textureSize.Y),
        });

        var text = new Label
        {
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            MouseFilter = Control.MouseFilterEnum.Ignore,
            Position = new Vector2(-_plateLength * 0.5f, 0),
            Size = new Vector2(_plateLength, depth),
        };
        holder.AddChild(text);

        return new Tag { PeerId = peerId, Edge = edge, Holder = holder, Text = text };
    }

    private static long Now() => (long)Time.GetTicksMsec();

    private static string NameOf(string peerId) =>
        SessionContext.Instance?.DisplayNameFor(peerId) ?? peerId;
}
