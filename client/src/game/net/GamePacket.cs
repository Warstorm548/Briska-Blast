using System;
using System.Buffers.Binary;
using System.IO;
using System.Text;

namespace BriskaBlast.Game.Net;

/// <summary>Discriminator byte at the head of every game packet.</summary>
public enum GameMsg : byte
{
    BallHandoff = 1,
    ItemAward = 2,
    Ping = 3,
    Pong = 4,
}

/// <summary>
/// A ball leaving one screen for the peer across a portal edge. The fields are
/// the <c>BallTransform</c> canonical form so this packet carries no notion of
/// "which physical edge" — the receiver maps it onto its own entry edge for
/// the sending peer.
/// </summary>
public readonly struct BallHandoffPacket
{
    public readonly int BallId;
    public readonly string LastHitterId;
    /// <summary>Outward-perpendicular speed at the exit edge (≥ 0), as a fraction
    /// of the sender's arena HEIGHT per second. The receiver multiplies by its own
    /// arena height, so entry pace/angle is independent of either screen's size.</summary>
    public readonly float Perp;
    /// <summary>Tangential speed along the exit edge (signed), as a fraction of the
    /// sender's arena HEIGHT per second (see <see cref="Perp"/>).</summary>
    public readonly float Tang;
    /// <summary>Position along the exit edge in [0, 1].</summary>
    public readonly float Along;
    /// <summary>Server-synced time (ms) when the sender emitted this — see
    /// <c>ServerClock</c>. The receiver fast-forwards the entering ball by
    /// <c>now − this</c> in that same shared frame, so the gap reflects real
    /// network transit rather than the offset between two machines' wall
    /// clocks.</summary>
    public readonly long SentTimestampMs;
    /// <summary>The ball's kind, so a handed-off BallBT split ball stays a split ball
    /// on the peer's screen (texture, double score, vanish-on-goal).</summary>
    public readonly BallKind Kind;

    public BallHandoffPacket(int ballId, string lastHitterId,
        float perp, float tang, float along, long sentTimestampMs, BallKind kind)
    {
        BallId = ballId;
        LastHitterId = lastHitterId;
        Perp = perp;
        Tang = tang;
        Along = along;
        SentTimestampMs = sentTimestampMs;
        Kind = kind;
    }
}

/// <summary>
/// Compact binary framing for the game packets clients exchange directly over
/// <c>IPeerTransport</c> DataChannels. Both ends are C# (so BinaryWriter's
/// little-endian default is fine); a leading byte selects the variant.
/// JSON is too verbose for per-tick traffic — see
/// docs/architecture/game-architecture-summary.md §"Packet Contents".
/// </summary>
public static class GamePacket
{
    public static byte[] WriteBallHandoff(BallHandoffPacket p)
    {
        using var ms = new MemoryStream(48);
        using var w = new BinaryWriter(ms, Encoding.UTF8, leaveOpen: false);
        w.Write((byte)GameMsg.BallHandoff);
        w.Write(p.BallId);
        WriteShortString(w, p.LastHitterId);
        w.Write(p.Perp);
        w.Write(p.Tang);
        w.Write(p.Along);
        w.Write(p.SentTimestampMs);
        w.Write((byte)p.Kind);
        return ms.ToArray();
    }

    /// <summary>Returns true and fills <paramref name="pkt"/> when <paramref name="data"/>
    /// is a well-formed BallHandoff frame; false otherwise (unknown discriminator
    /// or truncated payload). Never throws on malformed input — peers can't
    /// crash us with a bad packet.</summary>
    public static bool TryReadBallHandoff(byte[] data, out BallHandoffPacket pkt)
    {
        pkt = default;
        if (data is null || data.Length < 2 || data[0] != (byte)GameMsg.BallHandoff)
            return false;

        try
        {
            using var ms = new MemoryStream(data, writable: false);
            using var r = new BinaryReader(ms, Encoding.UTF8, leaveOpen: false);
            r.ReadByte(); // discriminator
            int id = r.ReadInt32();
            string hitter = ReadShortString(r);
            float perp = r.ReadSingle();
            float tang = r.ReadSingle();
            float along = r.ReadSingle();
            long ts = r.ReadInt64();
            // Kind is appended; tolerate an older packet without it (default Master)
            // and treat any unknown byte as Master so a bad value can't strand a ball.
            BallKind kind = BallKind.Master;
            if (ms.Position < ms.Length && r.ReadByte() == (byte)BallKind.Split)
                kind = BallKind.Split;
            pkt = new BallHandoffPacket(id, hitter, perp, tang, along, ts, kind);
            return true;
        }
        catch
        {
            return false;
        }
    }

    /// <summary>A loot item earned by the receiving peer: they were the last player to
    /// hit the ball that touched a pickup on the sender's screen. The sender has
    /// already consumed the pickup, so this frame is the only record of the award.
    ///
    /// Carries just the item id — the pickup's own id is meaningless off the screen
    /// that spawned it, and the recipient re-derives everything else (icon, stack cap)
    /// from its own <c>ItemRegistry</c>.</summary>
    public static byte[] WriteItemAward(ItemId item)
    {
        using var ms = new MemoryStream(4);
        using var w = new BinaryWriter(ms, Encoding.UTF8, leaveOpen: false);
        w.Write((byte)GameMsg.ItemAward);
        w.Write((int)item);
        return ms.ToArray();
    }

    /// <summary>Returns true and fills <paramref name="item"/> when
    /// <paramref name="data"/> is a well-formed ItemAward frame naming an item this
    /// build knows. An unknown discriminator, a truncated payload, or an item id from
    /// a newer client all return false rather than throwing — a peer must not be able
    /// to crash us, and an unrecognised item is safer dropped than guessed at.</summary>
    public static bool TryReadItemAward(byte[] data, out ItemId item)
    {
        item = default;
        if (data is null || data.Length < 5 || data[0] != (byte)GameMsg.ItemAward)
            return false;

        try
        {
            using var ms = new MemoryStream(data, writable: false);
            using var r = new BinaryReader(ms, Encoding.UTF8, leaveOpen: false);
            r.ReadByte(); // discriminator
            int raw = r.ReadInt32();
            if (!Enum.IsDefined(typeof(ItemId), raw))
                return false;
            item = (ItemId)raw;
            return true;
        }
        catch
        {
            return false;
        }
    }

    /// <summary>A latency probe. The receiver answers with <see cref="WritePong"/>
    /// carrying the same <paramref name="seq"/>. Clients that predate it ignore the
    /// unknown discriminator, so the sender simply gets no reading.</summary>
    public static byte[] WritePing(int seq) => WriteSeq(GameMsg.Ping, seq);

    /// <summary>The answer to a <see cref="WritePing"/> probe.</summary>
    public static byte[] WritePong(int seq) => WriteSeq(GameMsg.Pong, seq);

    /// <summary>True, with the probe's sequence number, for a well-formed Ping.</summary>
    public static bool TryReadPing(byte[] data, out int seq) => TryReadSeq(data, GameMsg.Ping, out seq);

    /// <summary>True, with the echoed sequence number, for a well-formed Pong.</summary>
    public static bool TryReadPong(byte[] data, out int seq) => TryReadSeq(data, GameMsg.Pong, out seq);

    private const int SeqPacketLength = 1 + sizeof(int);

    private static byte[] WriteSeq(GameMsg msg, int seq)
    {
        var data = new byte[SeqPacketLength];
        data[0] = (byte)msg;
        BinaryPrimitives.WriteInt32LittleEndian(data.AsSpan(1), seq);
        return data;
    }

    private static bool TryReadSeq(byte[] data, GameMsg msg, out int seq)
    {
        seq = 0;
        if (data is null || data.Length < SeqPacketLength || data[0] != (byte)msg)
            return false;
        seq = BinaryPrimitives.ReadInt32LittleEndian(data.AsSpan(1));
        return true;
    }

    // Length-prefixed UTF-8, byte length. Player IDs are short — well under 255.
    private static void WriteShortString(BinaryWriter w, string s)
    {
        var bytes = Encoding.UTF8.GetBytes(s ?? string.Empty);
        if (bytes.Length > 255)
            throw new ArgumentException("short string exceeds 255 bytes", nameof(s));
        w.Write((byte)bytes.Length);
        w.Write(bytes);
    }

    private static string ReadShortString(BinaryReader r)
    {
        byte len = r.ReadByte();
        return Encoding.UTF8.GetString(r.ReadBytes(len));
    }
}
