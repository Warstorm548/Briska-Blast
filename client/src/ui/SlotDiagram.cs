using BriskaBlast.Core;
using Godot;

namespace BriskaBlast.UI;

/// <summary>
/// The lobby's picture of the table: a box per slot (P1 bottom, P2 top, P3 left,
/// P4 right) and a pair of arrows between every two, one per direction a ball can
/// travel. The same arrangement <c>GameScene.SeatEdge</c> turns into portals, and each
/// arrow meets a box on the side that is that portal's edge in the match: every
/// player's goal is the outer side of their box, so facing players join top to top and
/// neighbours join side to side, around the corner.
///
/// Purely a view over <see cref="SessionContext.Seats"/>; call
/// <see cref="CanvasItem.QueueRedraw"/> when the roster changes. Slot colours come
/// from the theme's panel styles so it follows the rest of the lobby. Everything is
/// a fraction of <see cref="Side"/>, so it scales with whatever space it is given.
/// </summary>
public partial class SlotDiagram : Control
{
    public const int SlotCount = 4;

    // Box centre and size per slot, in units of the square it is drawn in.
    private static readonly Rect2[] Boxes =
    {
        Box(0.50f, 0.89f, 0.42f, 0.20f), // P1 bottom
        Box(0.50f, 0.11f, 0.42f, 0.20f), // P2 top
        Box(0.15f, 0.50f, 0.28f, 0.28f), // P3 left
        Box(0.85f, 0.50f, 0.28f, 0.28f), // P4 right
    };

    private const float ArrowSpread = 0.024f; // half the gap between a pair
    private const float ArrowGap = 0.004f;    // just shy of the border, so tips touch it
    private const float CurveRoundness = 0.55f; // Bezier handle for a quarter ellipse
    private const int CurveSegments = 20;
    private const float ArrowHead = 0.024f;
    private const float ArrowWidth = 0.0055f;
    private const float EmptyAlpha = 0.35f;
    private const float TextPadding = 0.015f;

    private static Rect2 Box(float cx, float cy, float w, float h) =>
        new(cx - w / 2f, cy - h / 2f, w, h);

    private float Side => Mathf.Min(Size.X, Size.Y);

    public override void _Ready() => MouseFilter = MouseFilterEnum.Ignore;

    public override void _Draw()
    {
        var ctx = SessionContext.Instance;
        if (ctx == null || Side <= 0f)
            return;

        // Who is in each slot. Only listed players: the server can know of a slot a
        // moment before this client has been introduced to the player holding it.
        var holders = new string[SlotCount];
        foreach (var id in ctx.PlayerIds)
            if (ctx.SeatOf(id) is >= 1 and <= SlotCount and var seat)
                holders[seat - 1] = id;

        for (int a = 0; a < SlotCount; a++)
            for (int b = a + 1; b < SlotCount; b++)
                DrawArrowPair(a, b, holders[a] != null && holders[b] != null);

        for (int i = 0; i < SlotCount; i++)
            DrawSlot(i, holders[i], ctx);
    }

    private Rect2 Scaled(Rect2 r)
    {
        var origin = (Size - new Vector2(Side, Side)) / 2f;
        return new Rect2(origin + r.Position * Side, r.Size * Side);
    }

    private void DrawSlot(int index, string? playerId, SessionContext ctx)
    {
        var rect = Scaled(Boxes[index]);
        bool isSelf = playerId != null && playerId == ctx.PlayerId;

        var style = (StyleBoxFlat)GetThemeStylebox("panel", "PanelContainer").Duplicate();
        if (isSelf && GetThemeStylebox("focus", "LineEdit") is StyleBoxFlat glow)
        {
            // The lobby's existing "this one is live" look: cyan border and halo.
            style.BorderColor = glow.BorderColor;
            style.SetBorderWidthAll(4);
            style.ShadowColor = glow.ShadowColor;
            style.ShadowSize = 22;
        }
        else if (playerId == null)
        {
            style.BgColor = style.BgColor with { A = style.BgColor.A * EmptyAlpha };
            style.BorderColor = style.BorderColor with { A = EmptyAlpha };
            style.ShadowSize = 0;
        }
        DrawStyleBox(style, rect);

        var textColor = new Color(1f, 1f, 1f, playerId == null ? EmptyAlpha : 1f);
        var centre = rect.GetCenter();
        DrawCentred($"P{index + 1}", 0.062f, centre - new Vector2(0f, 0.025f * Side), rect, textColor);
        DrawCentred(playerId == null ? "Empty" : ctx.DisplayNameFor(playerId), 0.028f,
            centre + new Vector2(0f, 0.045f * Side), rect, textColor);
    }

    /// <summary>One line of text centred on a point, shortened with "…" if it
    /// would not fit its box.</summary>
    private void DrawCentred(string text, float sizeFrac, Vector2 centre, Rect2 box, Color color)
    {
        using var line = new TextLine
        {
            Width = box.Size.X - 2f * TextPadding * Side,
            TextOverrunBehavior = TextServer.OverrunBehavior.TrimEllipsis,
            Alignment = HorizontalAlignment.Center,
        };
        line.AddString(text, GetThemeDefaultFont(), Mathf.RoundToInt(sizeFrac * Side));
        line.Draw(GetCanvasItem(), centre - new Vector2(line.Width, line.GetSize().Y) / 2f, color);
    }

    private void DrawArrowPair(int a, int b, bool lit)
    {
        var border = ((StyleBoxFlat)GetThemeStylebox("panel", "PanelContainer")).BorderColor;
        var color = border with { A = lit ? 1f : EmptyAlpha * 0.6f };
        Rect2 boxA = Boxes[a], boxB = Boxes[b];
        Vector2 ca = boxA.GetCenter(), cb = boxB.GetCenter();

        // Facing players (P1-P2, P3-P4): two straight lines between the inner sides.
        if (Mathf.IsEqualApprox(ca.X, cb.X) || Mathf.IsEqualApprox(ca.Y, cb.Y))
        {
            var dir = (cb - ca).Normalized();
            var offset = dir.Orthogonal() * ArrowSpread;
            var start = ca + dir * (HalfExtent(boxA, dir) + ArrowGap);
            var end = cb - dir * (HalfExtent(boxB, dir) + ArrowGap);
            DrawArrow(start + offset, dir, end + offset, dir, color);
            DrawArrow(end - offset, -dir, start - offset, -dir, color);
            return;
        }

        // Neighbours: `a` is P1 or P2 (top/bottom of the table) and leaves by its left
        // or right side; `b` is P3 or P4 and is entered from above or below.
        var outA = new Vector2(Mathf.Sign(cb.X - ca.X), 0f);
        var outB = new Vector2(0f, Mathf.Sign(ca.Y - cb.Y));
        var sideA = ca + outA * (HalfExtent(boxA, outA) + ArrowGap);
        var sideB = cb + outB * (HalfExtent(boxB, outB) + ArrowGap);
        // One arrow of the pair runs outside the other, so they never cross.
        var outerA = sideA + outB * ArrowSpread;
        var outerB = sideB + outA * ArrowSpread;
        var innerA = sideA - outB * ArrowSpread;
        var innerB = sideB - outA * ArrowSpread;
        DrawArrow(outerA, outA, outerB, -outB, color);
        DrawArrow(innerB, outB, innerA, -outA, color);
    }

    /// <summary>Half a box's size along an axis-aligned direction.</summary>
    private static float HalfExtent(Rect2 box, Vector2 axis) =>
        Mathf.Abs(axis.X) > 0.5f ? box.Size.X / 2f : box.Size.Y / 2f;

    /// <summary>An arrow leaving <paramref name="from"/> along
    /// <paramref name="startDir"/> and arriving at <paramref name="to"/> along
    /// <paramref name="endDir"/>, curving between the two if they differ.</summary>
    private void DrawArrow(Vector2 from, Vector2 startDir, Vector2 to, Vector2 endDir, Color color)
    {
        var origin = (Size - new Vector2(Side, Side)) / 2f;
        Vector2 a = origin + from * Side, tip = origin + to * Side;
        float head = ArrowHead * Side;
        // The shaft stops at the head, so a translucent arrow has no darker overlap.
        var neck = tip - endDir * head;

        var span = neck - a;
        var c1 = a + startDir * Mathf.Abs(span.Dot(startDir)) * CurveRoundness;
        var c2 = neck - endDir * Mathf.Abs(span.Dot(endDir)) * CurveRoundness;
        var points = new Vector2[CurveSegments + 1];
        for (int i = 0; i <= CurveSegments; i++)
            points[i] = a.BezierInterpolate(c1, c2, neck, (float)i / CurveSegments);
        DrawPolyline(points, color, ArrowWidth * Side, antialiased: true);

        var wing = endDir.Orthogonal() * head * 0.55f;
        DrawColoredPolygon(new[] { tip, neck + wing, neck - wing }, color);
    }
}
