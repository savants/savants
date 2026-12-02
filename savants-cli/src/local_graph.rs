//! Whether the local-graph path should be consulted at all, and what to say.
//!
//! Row 3 of `GOAL-operability.md`. Cloud (D1 + Vectorize) is the default and
//! the local FalkorDB path is gated behind `SAVANTS_LOCAL=1` at
//! `main.rs:771` -- but `status` and `up` called `GraphClient::new`
//! unconditionally, so a cloud-mode machine still got a graph line.
//!
//! the operator, 2026-10-28: *"we dont even use falkoredb, when did we even do
//! that"*. Correct, and the line sent me looking for a Redis that was never
//! meant to be running.
//!
//! What was actually measured on this machine is worse than "not connected":
//!
//! ```text
//! $ savants status
//!   ● Context: connected        <- green
//! $ redis-cli -p 6379 MODULE LIST
//!   name vectorset              <- no graph module
//! $ redis-cli -p 6379 GRAPH.QUERY savants "MATCH (n) RETURN count(n)"
//!   ERR unknown command 'GRAPH.QUERY'
//! ```
//!
//! An unrelated system `redis-server` holds 6379. `GraphClient::new` only
//! parses a URL -- `Client::open` does not connect -- and `is_connected()` is
//! `get_connection().is_ok()`, which any Redis satisfies. So the probe
//! answered "is *something* listening", reported green, and the node/edge
//! queries below it failed silently. A confident wrong answer, which is
//! worse than the one the goal row predicted.

/// What `status` should print for the context engine.
#[derive(Debug, PartialEq, Eq)]
pub enum LocalGraph {
    /// Cloud mode. The local graph is not part of this install; say nothing.
    NotInUse,
    /// `SAVANTS_LOCAL=1`, and the endpoint speaks the graph protocol.
    Connected,
    /// `SAVANTS_LOCAL=1`, nothing listening.
    Unreachable,
    /// `SAVANTS_LOCAL=1`, something listening that is NOT a graph server.
    /// Distinct from `Unreachable` because the remedy is different: a port
    /// collision with an unrelated Redis, not a service to start.
    WrongServer,
}

/// Is the local-graph path enabled for this process?
///
/// Reads the same variable and compares the same way as `main.rs:771`, so
/// `status` cannot disagree with `serve` about which mode this is.
pub fn local_mode_enabled(env_value: Option<&str>) -> bool {
    env_value.unwrap_or_default() == "1"
}

/// Classify, from the two facts that matter. Pure, so it is testable without
/// a Redis -- the whole reason the live behaviour went unnoticed.
///
/// `speaks_graph` must be the result of an actual graph command, not a TCP
/// connect. Taking a connect for an answer is the defect being removed.
pub fn classify(local_enabled: bool, reachable: bool, speaks_graph: bool) -> LocalGraph {
    if !local_enabled {
        return LocalGraph::NotInUse;
    }
    match (reachable, speaks_graph) {
        (false, _) => LocalGraph::Unreachable,
        (true, false) => LocalGraph::WrongServer,
        (true, true) => LocalGraph::Connected,
    }
}

/// The line `status` prints, or `None` to print nothing at all.
///
/// `NotInUse` prints nothing rather than "not connected": a cloud install is
/// not in a degraded state, and a red line claiming otherwise is what sent a
/// reader after a service we do not run.
pub fn status_line(g: &LocalGraph) -> Option<(String, Option<String>)> {
    match g {
        LocalGraph::NotInUse => None,
        LocalGraph::Connected => Some(("connected".into(), None)),
        LocalGraph::Unreachable => Some((
            "not reachable".into(),
            Some("SAVANTS_LOCAL=1 is set but nothing is listening. Run 'savants up', or unset SAVANTS_LOCAL to use cloud.".into()),
        )),
        LocalGraph::WrongServer => Some((
            "wrong server".into(),
            Some("something is listening but does not answer GRAPH.QUERY -- most likely an unrelated Redis on the same port. Set SAVANTS_PORT to the graph port, or unset SAVANTS_LOCAL to use cloud.".into()),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// THE DEFECT THIS MODULE EXISTS FOR. Cloud is the default and the local
    /// path is gated at `main.rs:771`, but `status` called
    /// `GraphClient::new` unconditionally — so a cloud-mode machine printed a
    /// graph line for a service this product does not run, and the line sent
    /// a reader looking for a Redis that was never meant to exist.
    ///
    /// A cloud install is NOT in a degraded state, so the correct output is
    /// nothing at all, not "not connected".
    #[test]
    fn cloud_mode_prints_nothing_rather_than_claiming_a_failure() {
        let g = classify(false, false, false);
        assert_eq!(g, LocalGraph::NotInUse);
        assert_eq!(
            status_line(&g),
            None,
            "a cloud install must print NO graph line; 'not connected' is a \
             false failure report"
        );
        // And the classification must not depend on reachability at all when
        // the mode is off — probing a service we do not use is the bug.
        assert_eq!(classify(false, true, true), LocalGraph::NotInUse);
        assert_eq!(classify(false, true, false), LocalGraph::NotInUse);
    }

    /// `status` must agree with `serve` about which mode this is. Reading the
    /// variable differently is how two parts of one binary come to disagree.
    #[test]
    fn local_mode_matches_the_gate_in_main() {
        assert!(local_mode_enabled(Some("1")));
        for off in [None, Some(""), Some("0"), Some("true"), Some("yes"), Some(" 1")] {
            assert!(
                !local_mode_enabled(off),
                "only the exact string \"1\" enables local mode, matching \
                 main.rs:771; got {off:?}"
            );
        }
    }

    /// `WrongServer` is a separate state because the REMEDY differs: a port
    /// collision with an unrelated Redis is not a service to start. Collapsing
    /// it into `Unreachable` tells the reader to run `savants up`, which will
    /// not fix a collision.
    #[test]
    fn a_listening_non_graph_server_is_distinct_from_nothing_listening() {
        // reachable = a socket accepted; speaks_graph = it answered a graph
        // command. Those are the two independent facts.
        let wrong = classify(true, /*reachable*/ true, /*speaks_graph*/ false);
        let unreachable = classify(true, /*reachable*/ false, /*speaks_graph*/ false);
        assert_eq!(wrong, LocalGraph::WrongServer);
        assert_eq!(unreachable, LocalGraph::Unreachable);
        // Nothing listening cannot speak the protocol, so reachable=false
        // dominates regardless of the second flag.
        assert_eq!(classify(true, false, true), LocalGraph::Unreachable);

        let (w, wh) = status_line(&LocalGraph::WrongServer).expect("prints");
        let (u, uh) = status_line(&LocalGraph::Unreachable).expect("prints");
        assert_ne!(w, u, "the two states must not read identically");
        let wh = wh.expect("wrong-server carries a remedy");
        let uh = uh.expect("unreachable carries a remedy");
        assert!(
            wh.contains("SAVANTS_PORT"),
            "a collision is fixed by pointing at the right port: {wh}"
        );
        assert!(
            uh.contains("savants up"),
            "nothing listening is fixed by starting it: {uh}"
        );
        assert_ne!(wh, uh, "the remedies differ, which is why the states do");
    }

    /// `speaks_graph` must come from an actual graph command. A TCP connect
    /// says only that a socket accepted — which is exactly how an unrelated
    /// Redis read as a working graph.
    #[test]
    fn reachable_alone_is_not_connected() {
        assert_eq!(
            classify(true, /*reachable*/ true, /*speaks_graph*/ false),
            LocalGraph::WrongServer,
            "a socket that accepts but does not answer GRAPH.QUERY is NOT a \
             connected graph; taking a connect for an answer is the defect"
        );
        assert_eq!(classify(true, true, true), LocalGraph::Connected);
    }

    /// Every state that prints must say what to do about it, except the
    /// healthy one — a status line naming a problem with no remedy makes the
    /// reader guess.
    #[test]
    fn every_unhealthy_state_carries_a_remedy_and_connected_does_not() {
        for g in [LocalGraph::Unreachable, LocalGraph::WrongServer] {
            let (label, hint) = status_line(&g).expect("unhealthy states print");
            assert!(!label.is_empty(), "{g:?} needs a label");
            assert!(
                hint.is_some_and(|h| h.contains("SAVANTS_LOCAL")),
                "{g:?} must name the variable that turned this path on, since \
                 unsetting it is always a valid remedy"
            );
        }
        let (label, hint) = status_line(&LocalGraph::Connected).expect("prints");
        assert_eq!(label, "connected");
        assert_eq!(hint, None, "a healthy state needs no remedy");
    }
}
