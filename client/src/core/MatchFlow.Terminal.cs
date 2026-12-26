using Godot;
using System.Collections.Generic;

namespace BriskaBlast.Core;

/// <summary>Every way a session ends, and the single teardown they all reach.
/// Closing the socket is factored out into MatchFlow.Signaling.cs because the
/// missed-start recovery reuses it without ending the session.</summary>
public partial class MatchFlow
{
    // ---- terminal events ----

    private void OnSessionEnded(string reason)
    {
        // After a win the server hands cleanup to SessionEnded right behind the
        // GameOver frame; the end screen owns navigation, so this one is expected.
        if (State == MatchFlowState.PostMatch || State == MatchFlowState.Idle)
            return;
        FailFlow(reason == "host_closed"
            ? "The host closed the session."
            : $"Session ended ({reason}).");
    }

    private void OnKicked(string reason) => FailFlow($"Removed from session ({reason}).");

    private void OnClosed(int code, string reason)
    {
        if (State == MatchFlowState.Idle || State == MatchFlowState.PostMatch)
            return;
        // Dropping out of a lobby frees our place at once, so by the time the
        // socket re-dials we are no longer a member. Join again instead.
        if (code == 4403 && State == MatchFlowState.InLobby)
        {
            RejoinLobby();
            return;
        }
        // 1000 is a normal close; 4403/4404 during a rejoin attempt get the
        // friendly rejoin wording; anything else is an unexpected loss.
        string msg = code switch
        {
            4403 => "You're not part of that match.",
            4404 when IsRejoin => "That match no longer exists.",
            4404 when State == MatchFlowState.InLobby => "That session has closed.",
            1000 => "Disconnected from session.",
            // Below 4000 is a transport failure, not the server turning us away.
            < 4000 when State == MatchFlowState.InLobby && _lobbyConnectDeadlineMsec != 0
                => LobbyConnectFailedMessage,
            _ => $"Connection closed ({code}).",
        };
        FailFlow(msg);
    }

    /// <summary>Come back to a lobby we dropped out of: POST /join, then reconnect
    /// the same <see cref="Signaling"/> so the lobby screen and its chat carry on
    /// untouched. The server gives us our old slot if nobody took it.</summary>
    private async void RejoinLobby()
    {
        var ctx = SessionContext.Instance;
        var code = ctx.SessionCode;
        var signaling = Signaling;
        Log.Info("match.flow", $"lobby place was freed while disconnected — rejoining {code}.");
        // Repeated attempts share one deadline, so they cannot go on forever.
        if (_lobbyConnectDeadlineMsec == 0)
            _lobbyConnectDeadlineMsec = Time.GetTicksMsec() + LobbyConnectTimeoutMsec;

        var result = await ctx.Api.JoinAsync(code, ctx.PlayerId, ctx.SecretToken);
        Callable.From(() =>
        {
            // The player may have left (or entered another lobby) while we asked.
            if (State != MatchFlowState.InLobby || signaling == null || Signaling != signaling)
                return;
            if (result.Ok)
            {
                signaling.Connect(code, ctx.PlayerId, ctx.SecretToken);
                return;
            }
            FailFlow(result.ErrorCode switch
            {
                "session_full" => "You lost connection and your place was taken.",
                "session_already_active" => "You lost connection and the match started without you.",
                "not_found" => "That session has closed.",
                _ => $"Could not get back into the session: {result.ErrorCode}",
            });
        }).CallDeferred();
    }

    private void OnGameOver(string winnerPlayerId, Dictionary<string, int> scores)
    {
        if (State == MatchFlowState.Preparing)
        {
            // Rejoined into a match that ended while we were connecting.
            FailFlow("The match just ended.");
            return;
        }
        if (!TransitionTo(MatchFlowState.PostMatch, "game over"))
            return;
        MatchEnded?.Invoke(winnerPlayerId, scores);
    }

    // ---- the one failure + teardown path ----

    /// <summary>Abnormal end: remember why (for the main menu), then run the
    /// one teardown back to the menu.</summary>
    private void FailFlow(string message)
    {
        Log.Info("match.flow", $"flow failed: {message}");
        LastFlowError = message;
        LeaveSession(sendLeaveFrame: false);
    }

    /// <summary>Close and free the live net, clear the session, return to Idle.
    /// Every exit — voluntary, failure, quit — funnels through here.</summary>
    private void Teardown(bool sendLeaveFrame, string why)
    {
        CloseSignaling(sendLeaveFrame);

        if (Transport is { } t)
        {
            t.PeerConnected -= OnMeshPeerConnected;
            t.PeerFailed -= OnMeshPeerFailed;
            t.PeerDisconnected -= OnMeshPeerDisconnected;
            t.Close();
            if (t is Node tn)
                tn.QueueFree();
        }
        Transport = null;

        SessionContext.Instance?.ClearSession();
        IsRejoin = false;
        PreparingStatus = "";
        // Deliberately here and not in CloseSignaling: the missed-start recovery
        // closes and reopens the socket without ending the session, and the
        // conversation has to survive that swap.
        Chat.Clear();
        _expectedPeers.Clear();
        _connectedPeers.Clear();
        _failedPeers.Clear();
        _readySent = false;
        TransitionTo(MatchFlowState.Idle, why);
    }
}
