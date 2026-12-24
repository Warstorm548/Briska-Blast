using System.Collections.Generic;

namespace BriskaBlast.Game.Net;

/// <summary>
/// Round-trip time to each connected peer. Pure bookkeeping — no Godot, no I/O:
/// <c>NetGameController</c> sends the packets and passes in the current time.
/// Knows nothing about how a reading is displayed, so gameplay can use it later.
///
/// <para>Each ping carries only a sequence number; the send time stays here. A
/// reply can therefore say "I got ping 7" but cannot supply the time itself.</para>
/// </summary>
public sealed class PeerPingTracker
{
    /// <summary>How often each peer is pinged.</summary>
    private const ulong IntervalMsec = 5_000;

    /// <summary>A reading older than this is dropped: about three pings in a row
    /// went unanswered.</summary>
    private const ulong StaleMsec = 15_000;

    private sealed class Entry
    {
        public int? PendingSeq;
        public ulong SentMsec;
        public int? RttMs;
        public ulong RepliedMsec;
    }

    private readonly Dictionary<string, Entry> _peers = new();
    private ulong _nextRoundMsec;

    // Shared by all peers and never reset, so a reply from before a peer dropped
    // cannot match a ping sent after it rejoined.
    private int _nextSeq;

    /// <summary>True when a round of pings is due, which also schedules the next.</summary>
    public bool TryStartRound(ulong nowMsec)
    {
        if (nowMsec < _nextRoundMsec)
            return false;
        _nextRoundMsec = nowMsec + IntervalMsec;
        return true;
    }

    /// <summary>The sequence number for the next ping to send.</summary>
    public int NextSeq() => unchecked(_nextSeq++);

    /// <summary>A ping went out. Replaces any unanswered one, so only a reply to
    /// the newest ping counts.</summary>
    public void OnSent(string peerId, int seq, ulong nowMsec)
    {
        if (!_peers.TryGetValue(peerId, out var entry))
            _peers[peerId] = entry = new Entry();
        entry.PendingSeq = seq;
        entry.SentMsec = nowMsec;
    }

    /// <summary>A reply arrived. Ignored unless it answers the outstanding ping, so
    /// a late, repeated or invented reply changes nothing.</summary>
    public void OnReply(string peerId, int seq, ulong nowMsec)
    {
        if (!_peers.TryGetValue(peerId, out var entry) || entry.PendingSeq != seq)
            return;
        entry.PendingSeq = null;
        entry.RttMs = (int)(nowMsec - entry.SentMsec);
        entry.RepliedMsec = nowMsec;
    }

    /// <summary>Latest round trip in ms, or null with no recent reading.</summary>
    public int? PingMs(string peerId, ulong nowMsec) =>
        _peers.TryGetValue(peerId, out var entry) && nowMsec - entry.RepliedMsec <= StaleMsec
            ? entry.RttMs
            : null;

    /// <summary>Drop a peer whose link is gone.</summary>
    public void Forget(string peerId) => _peers.Remove(peerId);
}
