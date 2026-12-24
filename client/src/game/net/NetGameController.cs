using System;
using System.Collections.Generic;
using Godot;
using BriskaBlast.Core;
using BriskaBlast.Game.Net;
using BriskaBlast.Net;

namespace BriskaBlast.Game;

/// <summary>
/// Sits between the local simulation, the WebRTC mesh transport, and the
/// session signaling socket. Takes sim events out to the network (handoffs +
/// score reports), brings network events into the simulation (inbound balls +
/// authoritative ScoreUpdate), and keeps the edge map honest as peers come and
/// go. Names only <see cref="IPeerTransport"/> — never WebRTC.
/// </summary>
public sealed class NetGameController : IDisposable
{
    private readonly GameState _state;
    private readonly IPeerTransport _transport;
    private readonly SignalingClient _signaling;
    private readonly float _spawnRadius;

    // peerId → local edge assigned to that peer. Built from GameState.Edges at
    // construction; an entry is removed when its peer drops (and the edge is
    // flipped to a wall) so an inbound packet from a gone peer is dropped.
    private readonly Dictionary<string, Edge> _peerToEdge = new();

    // peerId → its ORIGINAL local edge, captured once and never pruned. Lets a
    // rejoining peer's walled edge be restored to the same portal it held before
    // it dropped (OnPeerLost removes the live mapping above, losing it otherwise).
    private readonly Dictionary<string, Edge> _peerHomeEdge = new();

    private readonly PeerPingTracker _pings = new();

    /// <summary>Bind the controller to the live match: snapshot the seat's portal
    /// edges, then subscribe to the peer transport and the signaling socket. Every
    /// subscription taken here is dropped again in <see cref="Dispose"/>.</summary>
    public NetGameController(GameState state, IPeerTransport transport,
        SignalingClient signaling, float spawnRadius)
    {
        _state = state;
        _transport = transport;
        _signaling = signaling;
        _spawnRadius = spawnRadius;

        foreach (var kv in _state.Edges)
            if (kv.Value.Kind == EdgeKind.Portal)
            {
                _peerToEdge[kv.Value.PeerId] = kv.Key;
                _peerHomeEdge[kv.Value.PeerId] = kv.Key;
            }

        _transport.PeerData += OnPeerData;
        _transport.PeerDisconnected += OnPeerLost;
        _transport.PeerFailed += OnPeerLost;
        _signaling.ScoreUpdate += OnScoreUpdate;
        _signaling.PeerJoined += OnPeerRejoined;
    }

    /// <summary>Push one sim handoff out to its peer (directed Send).</summary>
    public void SendHandoff(HandoffEvent ev)
    {
        var (perp, tang) = BallTransform.ToCanonical(ev.ExitEdge, ev.Velocity);
        // Speed crosses the wire as a fraction of arena HEIGHT per second so it
        // means the same on a differently-sized peer screen. Dividing BOTH
        // components by the same reference (height) keeps tang/perp — the entry
        // angle — invariant across aspect ratios; the receiver multiplies back by
        // ITS own height. ArenaHeight comes from the viewport so it's > 0.
        float invH = 1f / _state.ArenaHeight;
        var pkt = new BallHandoffPacket(
            ev.BallId, ev.LastHitterId, perp * invH, tang * invH, ev.NormalizedAlong,
            _signaling.ServerNowMs(), ev.Kind);
        bool sent = _transport.Send(ev.PeerId, GamePacket.WriteBallHandoff(pkt));
        if (sent)
            Log.Debug("game.handoff", $"OUT ball={ev.BallId} kind={ev.Kind} peer={PeerName(ev.PeerId)} edge={ev.ExitEdge}");
        else
            // The ball just left our screen but the peer channel isn't open, so it
            // vanished into nothing — the classic "no balls crossing" symptom.
            Log.Warn("game.handoff", $"DROPPED ball={ev.BallId} peer={PeerName(ev.PeerId)} — channel not open (ball lost)");
    }

    /// <summary>Award a loot item to the peer who earned it — they last hit the ball
    /// that touched a pickup on our screen. Directed peer-to-peer send, deliberately
    /// not server-relayed: this is the same channel ball handoffs already ride, and a
    /// reward does not warrant being made more reliable than the balls themselves.
    ///
    /// A closed channel loses the award, logged the same way a lost handoff is. The
    /// pickup is already consumed by then, so there is nothing to roll back — an
    /// accepted failure mode, identical in shape to a dropped ball.</summary>
    public void SendItemAward(string peerId, ItemId item)
    {
        bool sent = _transport.Send(peerId, GamePacket.WriteItemAward(item));
        if (sent)
            Log.Debug("game.loot", $"OUT award item={item} peer={PeerName(peerId)}");
        else
            Log.Warn("game.loot", $"DROPPED award item={item} peer={PeerName(peerId)} — channel not open (item lost)");
    }

    /// <summary>Ping every live peer when a round is due. Call each frame while peer
    /// ping is wanted. Answering other players' pings does not depend on this — see
    /// <see cref="OnPeerData"/>.</summary>
    public void TickPings()
    {
        ulong now = Time.GetTicksMsec();
        if (!_pings.TryStartRound(now))
            return;
        foreach (var peerId in _peerToEdge.Keys)
        {
            int seq = _pings.NextSeq();
            // A closed channel sends nothing, so there is no reply to wait for.
            if (_transport.Send(peerId, GamePacket.WritePing(seq)))
                _pings.OnSent(peerId, seq, now);
        }
    }

    /// <summary>Latest round trip to a peer in ms, or null with no recent reading.</summary>
    public int? PeerPingMs(string peerId) => _pings.PingMs(peerId, Time.GetTicksMsec());

    /// <summary>A peer awarded us a loot item we earned on their screen. Raised only
    /// for a well-formed frame from a still-mapped peer; <c>GameScene</c> puts it in
    /// the hotbar (which enforces our own stack cap) and refreshes the bar.</summary>
    public event System.Action<ItemId>? ItemAwarded;

    /// <summary>Report a credited score to the server (server-relayed channel).
    /// Empty <see cref="ScoreEvent.ScoringPlayerId"/> is a self-goal or untouched
    /// ball — no point is awarded, so nothing is sent (the local serve still
    /// fires regardless, handled by GameScene).</summary>
    public void ReportScore(ScoreEvent ev)
    {
        if (!string.IsNullOrEmpty(ev.ScoringPlayerId))
            _signaling.SendReportScore(ev.ScoringPlayerId, ev.Points);
    }

    // TEMP diagnostic (fix/ball-handoff-entry-position): resolve a peer's display
    // name for logs so a capture reads "peer=<the distant/India friend>" instead of
    // an opaque player_id — makes the biased-clock side obvious when comparing two
    // machines' logs. Falls back to the id if the roster isn't available.
    private static string PeerName(string peerId) =>
        SessionContext.Instance?.DisplayNameFor(peerId) ?? peerId;

    /// <summary>A packet arrived from a peer: a ping, a ball handoff or a loot
    /// award. Pings are always answered. A handoff or award from a peer with no live
    /// edge mapping is discarded rather than guessed at — that peer has already
    /// dropped, so a ball has nowhere to enter and an award has no live sender to
    /// have come from.</summary>
    private void OnPeerData(string peerId, byte[] data)
    {
        // Answered whatever this player's own ping setting is: the reading belongs
        // to the sender, who would otherwise see no ping for us.
        if (GamePacket.TryReadPing(data, out int pingSeq))
        {
            _transport.Send(peerId, GamePacket.WritePong(pingSeq));
            return;
        }
        if (GamePacket.TryReadPong(data, out int pongSeq))
        {
            _pings.OnReply(peerId, pongSeq, Time.GetTicksMsec());
            return;
        }

        // A loot award earned on the sender's screen. Checked before handoffs because
        // it is the cheaper parse, and because TryReadBallHandoff would reject it anyway.
        if (GamePacket.TryReadItemAward(data, out var awarded))
        {
            if (!_peerToEdge.ContainsKey(peerId))
                return; // peer no longer mapped (already dropped) — discard
            Log.Debug("game.loot", $"IN  award item={awarded} peer={PeerName(peerId)}");
            ItemAwarded?.Invoke(awarded);
            return;
        }

        if (!GamePacket.TryReadBallHandoff(data, out var pkt))
            return;
        if (!_peerToEdge.TryGetValue(peerId, out var entryEdge))
            return; // peer no longer mapped (already dropped) — discard

        // The numbers came off the wire from a peer: reject NaN/Infinity so a
        // malformed or hostile packet can't poison the ball's pos/vel (a NaN
        // ball never collides and corrupts the sim). Along is a fraction; clamp it.
        if (!float.IsFinite(pkt.Perp) || !float.IsFinite(pkt.Tang) || !float.IsFinite(pkt.Along))
            return;
        float along = Mathf.Clamp(pkt.Along, 0f, 1f);

        // Perp/Tang arrived as a fraction of arena HEIGHT per second; scale by
        // THIS client's height to recover pixels/second in our own frame, so the
        // ball enters at the same relative pace/angle regardless of the sender's
        // screen size. The transit fast-forward below is then in our pixels too.
        float h = _state.ArenaHeight;
        var (pos, vel) = BallTransform.FromCanonical(
            entryEdge, pkt.Perp * h, pkt.Tang * h, along,
            _state.ArenaWidth, _state.ArenaHeight, _spawnRadius);

        // Fast-forward by transit time so the ball doesn't visually lag at entry.
        // Both ends timestamp in the server-synced frame (ServerClock), so this
        // measures real network delay — not the gap between two machines' wall
        // clocks, which used to drift apart and fling the ball partway down the
        // screen. Until our clock has a sample, skip the correction and enter
        // cleanly at the edge; the clamp is a safety net against a bad sample.
        long rawTransitMs = _signaling.ServerNowMs() - pkt.SentTimestampMs;
        float transit = _signaling.ClockSynced
            ? Mathf.Clamp(rawTransitMs / 1000f, 0f, 0.5f)
            : 0f;
        pos += vel * transit;

        // TEMP diagnostic (fix/ball-handoff-entry-position): the entry inset is
        // vel*transit, and transit is entirely THIS client's server-clock offset
        // estimate. Over a relayed/biased path the raw value balloons toward the
        // 500ms clamp and shoves the ball deep inside; a healthy direct peer sits
        // at tens of ms. Log raw vs used transit and the inward push as a fraction
        // of arena height so a Mac/TURN capture can be compared against a WebRTC
        // peer. Info (not Debug) so it surfaces on every channel. Remove once
        // confirmed.
        float pushFrac = _state.ArenaHeight > 0f
            ? (vel.Length() * transit) / _state.ArenaHeight
            : 0f;
        Log.Info("game.handoff",
            $"IN transit ball={pkt.BallId} peer={PeerName(peerId)} synced={_signaling.ClockSynced} " +
            $"raw={rawTransitMs}ms used={transit * 1000f:0}ms push={pushFrac:P0}ofArenaH");

        // Defence: drop a ball we already have (a packet replay, or a ball that
        // crossed back). Ball ids are globally unique (seat-namespaced), so this
        // scan is correct with multiple balls in play.
        foreach (var b in _state.Balls)
            if (b.Id == pkt.BallId)
                return;

        _state.Balls.Add(new Ball
        {
            Id = pkt.BallId,
            Pos = pos,
            Vel = vel,
            Radius = _spawnRadius,
            LastHitterId = pkt.LastHitterId,
            Kind = pkt.Kind,
        });
        Log.Debug("game.handoff", $"IN  ball={pkt.BallId} kind={pkt.Kind} peer={PeerName(peerId)} edge={entryEdge}");
    }

    /// <summary>A peer disconnected or failed. Flips their portal edge to a solid
    /// wall so balls bounce instead of vanishing into a dead channel, remembering
    /// which edge was theirs so a rejoin can restore the same one.</summary>
    private void OnPeerLost(string peerId)
    {
        // Flip the lost peer's portal edge to a solid wall so any future ball
        // heading at them bounces instead of vanishing into a dead channel.
        if (_peerToEdge.TryGetValue(peerId, out var edge))
        {
            Log.Info("session", $"peer={PeerName(peerId)} lost — edge {edge} → wall");
            _state.Edges[edge] = EdgeTarget.Wall;
            _peerToEdge.Remove(peerId);
            _pings.Forget(peerId);
        }
    }

    /// <summary>A peer (re)identified in the session. If it's one of our home
    /// peers whose link we'd walled off (it dropped mid-game and is rejoining),
    /// restore its portal edge and re-negotiate just that connection. Ignored
    /// when the peer is still live (a process-alive WS blip — its mesh link
    /// never died, so it stays in <see cref="_peerToEdge"/>) or isn't ours.
    /// The peer's username (second arg) is irrelevant to mesh healing — the
    /// lobby/scoreboard consume it via SessionContext.</summary>
    private void OnPeerRejoined(string peerId, string username)
    {
        _ = username; // not used for re-meshing; carried by the PeerJoined event
        if (!_peerHomeEdge.TryGetValue(peerId, out var edge))
            return; // not one of this screen's portal peers
        if (_peerToEdge.ContainsKey(peerId))
            return; // link never lost — nothing to heal

        Log.Info("session", $"peer={PeerName(peerId)} rejoined — restoring edge {edge} → portal, re-meshing");
        _state.Edges[edge] = EdgeTarget.Portal(peerId);
        _peerToEdge[peerId] = edge;
        _transport.ResyncPeer(peerId);
    }

    /// <summary>Adopt a server tally. Overwrites wholesale, so a dropped or
    /// duplicated frame cannot desync the local scores.</summary>
    private void OnScoreUpdate(Dictionary<string, int> scores)
    {
        // Server is authoritative — overwrite, never add. A dropped/duplicated
        // ScoreUpdate can't desync the local tally. ApplyScores also stamps
        // whatever moved with a tally count, which is the only record of who
        // reached a score first: this frame carries the whole tally and never
        // says who just scored.
        _state.ApplyScores(scores);
    }

    /// <summary>Drop every transport and signaling subscription. The transport and
    /// socket outlive the match, so a controller that did not detach would keep
    /// handling packets for a match that has ended.</summary>
    public void Dispose()
    {
        _transport.PeerData -= OnPeerData;
        _transport.PeerDisconnected -= OnPeerLost;
        _transport.PeerFailed -= OnPeerLost;
        _signaling.ScoreUpdate -= OnScoreUpdate;
        _signaling.PeerJoined -= OnPeerRejoined;
    }
}
