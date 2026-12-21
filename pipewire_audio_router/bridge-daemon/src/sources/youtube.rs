//! YouTube Music inputs: configured here, played by the YouTube Music add-on.
//!
//! The router owns each input's **node** and its configuration; the add-on owns
//! everything about YouTube (the cast targets, the resolver, the cookies). The
//! add-on reads the list of inputs (`GET /api/youtube`), runs one cast target per
//! input under the input's label, and plays each one's audio straight into this
//! PipeWire graph through the socket the router shares in `/share` — no RTP, no
//! second PipeWire, no jitter buffer.
//!
//! ## The node
//! One `support.null-audio-sink` per input, named [`node_name`]: an `Audio/Sink`,
//! so the add-on's player links to it like to any sink (WirePlumber honours its
//! `target.object`), and its **monitor ports** are what the routing links onward
//! (routing/mod.rs treats a YouTube input's monitor as its output). The node is
//! created `object.linger`, so it outlives a restart of this daemon and a player
//! that is playing keeps playing through one; it exists whether or not the
//! add-on runs, so an input is always routable — silent while nothing plays.
//!
//! ## Reconciling
//! Desired = one node per stored YouTube source. A node is created when missing
//! and destroyed when its source is gone. Because the nodes linger, the daemon's
//! registry snapshot must have caught up with the graph before anything is
//! created, or a restart would add a second node of the same name: see
//! [`wait_for_registry`].

use crate::pw::thread::{PwCommand, PwCommandSender, SharedState};
use crate::sources::{SourceConfig, SourceEntry, SourcesStore};
use crate::util::locks::LockRecover;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

/// Prefix of every YouTube input node.
pub const NODE_PREFIX: &str = "youtube-in-";
/// Prefix of the add-on's player streams (`--audio-client-name`). They are client
/// streams with output ports, which the routing matrix would otherwise list as
/// sources of their own.
pub const PLAYER_NODE_PREFIX: &str = "youtube-play-";
/// Auto-stop default and ceiling, minutes — the YouTube Music receiver's own
/// (firmware/pi-ytmusic/receiver/playlimit.js).
pub const DEFAULT_MAX_CONTINUOUS_PLAY_MINUTES: u32 = 180;
pub const MAX_CONTINUOUS_PLAY_MINUTES: u32 = 24 * 60;
/// Where run.sh puts this PipeWire's socket when `/share` is mounted
/// (`PIPEWIRE_RUNTIME_DIR`), for the YouTube Music add-on to connect to.
pub const SHARED_RUNTIME_DIR: &str = "/share/pipewire-audio-router";

/// The node a YouTube input plays into and is routed from.
pub fn node_name(id: &str) -> String {
    format!("{NODE_PREFIX}{id}")
}

pub fn is_input_node(node_name: &str) -> bool {
    node_name.starts_with(NODE_PREFIX)
}

pub fn is_player_node(node_name: &str) -> bool {
    node_name.starts_with(PLAYER_NODE_PREFIX)
}

/// The PipeWire socket the YouTube Music add-on connects to, when this PipeWire
/// serves one in `/share`. `None` without `/share` (a dev run, an install whose
/// add-on config predates the mapping): the add-on then says it cannot play.
pub fn shared_socket() -> Option<PathBuf> {
    shared_socket_in(std::env::var_os("PIPEWIRE_RUNTIME_DIR").as_deref().map(Path::new))
}

fn shared_socket_in(runtime_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = runtime_dir?;
    if !dir.starts_with("/share") {
        return None;
    }
    let socket = dir.join("pipewire-0");
    socket.exists().then_some(socket)
}

/// One input as the YouTube Music add-on sees it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct YoutubeInput {
    pub id: String,
    /// The name shown in the YouTube Music app's cast list.
    pub label: String,
    /// The node to play into (`--audio-device=pipewire/<node_name>`).
    pub node_name: String,
    pub max_continuous_play_minutes: u32,
    /// Its node is in the graph right now. After this PipeWire restarted, a player
    /// waits for it before reconnecting, or WirePlumber would link it to another sink.
    pub present: bool,
}

/// `GET /api/youtube`: everything the YouTube Music add-on needs, in one read.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct YoutubeConfig {
    /// Absolute path of the PipeWire socket to connect to, or `null` when this
    /// router serves none in `/share`.
    pub socket: Option<String>,
    pub inputs: Vec<YoutubeInput>,
}

/// The YouTube inputs among `entries`, in the store's order, `present` when their node
/// is among `live` (node names in the graph).
pub fn inputs_in(entries: &[SourceEntry], live: &std::collections::HashSet<String>) -> Vec<YoutubeInput> {
    inputs(entries).into_iter().map(|i| YoutubeInput { present: live.contains(&i.node_name), ..i }).collect()
}

/// The YouTube inputs among `entries`, in the store's order (`present` not filled in).
pub fn inputs(entries: &[SourceEntry]) -> Vec<YoutubeInput> {
    entries
        .iter()
        .filter_map(|e| match &e.config {
            SourceConfig::Youtube(c) => Some(YoutubeInput {
                id: e.id.clone(),
                label: e.label.clone(),
                node_name: e.node_name(),
                max_continuous_play_minutes: c.max_continuous_play_minutes,
                present: false,
            }),
            _ => None,
        })
        .collect()
}

pub fn config(entries: &[SourceEntry], live: &std::collections::HashSet<String>) -> YoutubeConfig {
    YoutubeConfig { socket: shared_socket().map(|p| p.to_string_lossy().into_owned()), inputs: inputs_in(entries, live) }
}

/// What to change in the graph: nodes to create (by name) and to destroy (by id).
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    create: Vec<String>,
    destroy: Vec<(String, u32)>,
}

/// Compare the wanted node names with the live YouTube input nodes
/// (`(name, id)`). A wanted node that is live is left alone — including its
/// links, so reconciling never interrupts what plays. Of two live nodes with one
/// name only the newest stays, the one the routing links (`node_id_for`).
fn plan(wanted: &[String], live: &[(String, u32)]) -> Plan {
    let create = wanted.iter().filter(|w| !live.iter().any(|(n, _)| n == *w)).cloned().collect();
    let newest = |name: &str| live.iter().filter(|(n, _)| n == name).map(|(_, id)| *id).max();
    let destroy = live.iter().filter(|(n, id)| !wanted.contains(n) || newest(n).is_some_and(|max| max != *id)).cloned().collect();
    Plan { create, destroy }
}

/// One reconcile at a time: the startup one and those of API calls would otherwise
/// each see a node missing and each create it.
static RECONCILE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Set once the registry snapshot has caught up after the daemon started.
static SETTLED: AtomicBool = AtomicBool::new(false);

/// Wait until the registry snapshot holds the graph as it is: some node is
/// there, and nothing has been added for a moment. Right after the daemon starts,
/// the PipeWire thread is still receiving the server's existing objects; creating
/// an input node before its lingering predecessor has arrived would duplicate it.
/// Bounded, and a no-op once the snapshot is settled (every later reconcile).
async fn wait_for_registry(pw: &SharedState) {
    const QUIET: Duration = Duration::from_millis(300);
    const STEP: Duration = Duration::from_millis(50);
    const LIMIT: Duration = Duration::from_secs(5);
    let started = tokio::time::Instant::now();
    let mut last = usize::MAX;
    let mut stable_since = tokio::time::Instant::now();
    loop {
        let count = { pw.lock_recover().nodes.len() };
        if count != last {
            last = count;
            stable_since = tokio::time::Instant::now();
        }
        if count > 0 && stable_since.elapsed() >= QUIET {
            SETTLED.store(true, Ordering::Relaxed);
            return;
        }
        if started.elapsed() >= LIMIT {
            tracing::warn!("youtube reconcile: the PipeWire registry did not settle within {LIMIT:?}; reconciling anyway");
            return;
        }
        tokio::time::sleep(STEP).await;
    }
}

/// Bring the YouTube input nodes in line with the stored sources. Idempotent; a
/// node that exists is never recreated, so nothing playing is interrupted. Reads the
/// store itself, after the wait, so a change made meanwhile is not undone.
pub async fn reconcile(sources: &Arc<Mutex<SourcesStore>>, pw_cmd: &PwCommandSender, pw: &SharedState) {
    let _one_at_a_time = RECONCILE.lock().await;
    let any_live = || pw.lock_recover().nodes.values().any(|n| is_input_node(&n.node_name));
    if inputs(&sources.lock_recover().list()).is_empty() && !any_live() {
        return; // nothing configured, nothing left behind: no need to wait for the registry
    }
    if !SETTLED.load(Ordering::Relaxed) {
        wait_for_registry(pw).await;
    }
    let wanted: Vec<String> = inputs(&sources.lock_recover().list()).into_iter().map(|i| i.node_name).collect();
    let live: Vec<(String, u32)> = {
        let reg = pw.lock_recover();
        reg.nodes.values().filter(|n| is_input_node(&n.node_name)).map(|n| (n.node_name.clone(), n.node_id)).collect()
    };
    let plan = plan(&wanted, &live);
    for (name, id) in plan.destroy {
        tracing::info!("youtube reconcile: removing the node of a deleted input '{name}' (id={id})");
        let (tx, rx) = oneshot::channel();
        if pw_cmd.send(PwCommand::DestroySinkNode { node_id: id, reply: tx }).is_ok() {
            let _ = rx.await;
        }
    }
    for name in plan.create {
        tracing::info!("youtube reconcile: creating input node '{name}'");
        let (tx, rx) = oneshot::channel();
        if pw_cmd.send(PwCommand::CreateSinkNode { node_name: name.clone(), reply: tx }).is_err() {
            tracing::warn!("youtube reconcile: PipeWire thread unavailable, '{name}' not created");
            continue;
        }
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("youtube reconcile: {e}"),
            Err(_) => tracing::warn!("youtube reconcile: no reply creating '{name}'"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{RtpSourceConfig, SourceConfig, SourceEntry, YoutubeSourceConfig};

    fn entry(id: &str, config: SourceConfig) -> SourceEntry {
        SourceEntry { id: id.into(), label: format!("Label {id}"), config, previous_node_names: Vec::new(), adopted_rtp_port: None }
    }

    #[test]
    fn only_youtube_sources_are_inputs() {
        let rtp = RtpSourceConfig { port: 46000, latency_msec: 200, source_addr: "0.0.0.0".into(), ignore_ssrc: true, rate: 48000 };
        let entries = vec![
            entry("bridge", SourceConfig::Rtp(rtp)),
            entry("kitchen", SourceConfig::Youtube(YoutubeSourceConfig { max_continuous_play_minutes: 60 })),
        ];
        assert_eq!(
            inputs(&entries),
            vec![YoutubeInput {
                id: "kitchen".into(),
                label: "Label kitchen".into(),
                node_name: "youtube-in-kitchen".into(),
                max_continuous_play_minutes: 60,
                present: false,
            }]
        );
        let live: std::collections::HashSet<String> = ["youtube-in-kitchen".to_string()].into();
        assert!(inputs_in(&entries, &live)[0].present);
    }

    #[test]
    fn the_plan_creates_what_is_missing_and_removes_what_is_deleted_only() {
        let wanted = vec!["youtube-in-a".to_string(), "youtube-in-b".to_string()];
        let live = vec![("youtube-in-b".to_string(), 41), ("youtube-in-old".to_string(), 42)];
        assert_eq!(plan(&wanted, &live), Plan { create: vec!["youtube-in-a".into()], destroy: vec![("youtube-in-old".into(), 42)] });
        assert_eq!(plan(&wanted, &[("youtube-in-a".into(), 1), ("youtube-in-b".into(), 2)]), Plan::default());
        // A duplicate keeps only its newest node.
        assert_eq!(
            plan(&wanted, &[("youtube-in-a".into(), 7), ("youtube-in-a".into(), 9), ("youtube-in-b".into(), 2)]),
            Plan { create: vec![], destroy: vec![("youtube-in-a".into(), 7)] }
        );
    }

    #[test]
    fn node_names_are_told_apart() {
        assert!(is_input_node("youtube-in-kitchen"));
        assert!(!is_input_node("youtube-play-kitchen"));
        assert!(is_player_node("youtube-play-kitchen"));
        assert!(!is_player_node("rtp-in-youtube-music"));
    }

    #[test]
    fn the_socket_is_only_offered_from_share() {
        assert_eq!(shared_socket_in(None), None);
        assert_eq!(shared_socket_in(Some(Path::new("/run/pipewire"))), None);
        // Under /share but not created (no PipeWire there): not offered either.
        assert_eq!(shared_socket_in(Some(Path::new("/share/does-not-exist-pwrouter-test"))), None);
    }
}
