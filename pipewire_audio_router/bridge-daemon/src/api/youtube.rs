use super::*;
use crate::sources::youtube::{YoutubeConfig, DEFAULT_MAX_CONTINUOUS_PLAY_MINUTES};
use crate::sources::YoutubeSourceConfig;

// ---- YouTube Music inputs (sources/youtube.rs) ----------------------------------
//
// The inputs themselves are ordinary sources (`kind: "youtube"`, `/api/sources`).
// These two routes are for the YouTube Music add-on that plays them: what to run,
// and the one-time hand-over of the stream it used to send over RTP.

/// `GET /api/youtube` — the inputs the YouTube Music add-on should run, and the
/// PipeWire socket to play them through. The add-on polls this; a change here is
/// how a cast target appears, is renamed or goes away.
pub(crate) async fn get_youtube(State(state): State<AppState>) -> Json<YoutubeConfig> {
    let entries = state.sources.lock_recover().list();
    let live = present_node_names(&state.pw);
    Json(crate::sources::youtube::config(&entries, &live))
}

#[derive(Deserialize)]
pub(crate) struct AdoptYoutubeRequest {
    /// The port the add-on's RTP stream was sent to — which RTP source it was.
    pub(crate) rtp_port: u16,
    /// The auto-stop the add-on had for that stream; the default when absent.
    #[serde(default)]
    pub(crate) max_continuous_play_minutes: Option<u32>,
}

#[derive(Serialize)]
pub(crate) struct AdoptYoutubeResponse {
    pub(crate) source: SourceView,
    /// The node name the stream had as an RTP source.
    pub(crate) previous_node_name: String,
    /// Routing links and preset groups moved from the old node name to the new one.
    pub(crate) moved_links: usize,
    pub(crate) moved_presets: usize,
}

/// `POST /api/youtube/adopt` — turn the RTP source the YouTube Music add-on used to
/// send to into a YouTube input, keeping its id, its label and everything that
/// referred to it: the routing links and the music-group presets move to the new
/// node name, and the old name is recorded (`previous_node_names`) so Home
/// Assistant can move its entity too. `404` when no RTP source listens on that
/// port; the add-on then creates a fresh input instead.
pub(crate) async fn adopt_youtube(
    State(state): State<AppState>,
    Json(req): Json<AdoptYoutubeRequest>,
) -> Result<Json<AdoptYoutubeResponse>, ApiError> {
    let cfg =
        YoutubeSourceConfig { max_continuous_play_minutes: req.max_continuous_play_minutes.unwrap_or(DEFAULT_MAX_CONTINUOUS_PLAY_MINUTES) };
    let bridges: Vec<_> = state.bt_bridges.lock_recover().values().cloned().collect();
    let converted = {
        let mut store = state.sources.lock_recover();
        match store.rtp_source_on_port(req.rtp_port) {
            Some(rtp) => {
                // The port is the add-on's word for which source was its stream; a
                // Bluetooth bridge announcing that it sends there says otherwise.
                if let SourceConfig::Rtp(r) = &rtp.config {
                    if let Some(b) = crate::sources::bt_bridge::match_bridge(bridges.iter(), r.port, &r.source_addr) {
                        return Err(ApiError::conflict(format!(
                            "the RTP source on port {} is fed by the Bluetooth bridge '{}', not by the YouTube Music add-on",
                            req.rtp_port, b.display_name
                        )));
                    }
                }
                Some(store.convert(&rtp.id, SourceConfig::Youtube(cfg)).map_err(|e| ApiError::bad_request(e.to_string()))?)
            }
            None => None,
        }
    };
    let Some((entry, old)) = converted else {
        // Already handed over (a retry after a timeout): the same answer, nothing moved.
        let entry = state.sources.lock_recover().adopted_from_port(req.rtp_port);
        let Some(entry) = entry else {
            return Err(ApiError::not_found(format!("no RTP source is configured on port {}", req.rtp_port)));
        };
        let present = node_present(&state.pw, &entry.node_name());
        let previous = entry.previous_node_names.last().cloned().unwrap_or_default();
        let view = with_controls(&state, vec![source_view(&entry, present, &[])]).remove(0);
        return Ok(Json(AdoptYoutubeResponse { source: view, previous_node_name: previous, moved_links: 0, moved_presets: 0 }));
    };
    let new = entry.node_name();
    // The source has changed kind whatever happens next, so a failed rename is logged
    // and the hand-over carries on: the input must get its node either way.
    let moved_links = state.routing.lock_recover().rename_source(&old, &new).unwrap_or_else(|e| {
        tracing::warn!("youtube: could not move the routing links of '{old}' to '{new}': {e}");
        0
    });
    let moved_presets = state.groups_config.lock_recover().rename_source(&old, &new).unwrap_or_else(|e| {
        tracing::warn!("youtube: could not move the presets of '{old}' to '{new}': {e}");
        0
    });
    // The old node's control announcement belongs to a producer that now reports
    // under the new one; dropping it keeps Home Assistant from showing both.
    state.controls.withdraw(&old);
    tracing::info!(
        "youtube: adopted RTP source '{}' as a YouTube input ({old} → {new}; {moved_links} link(s), {moved_presets} preset group(s))",
        entry.id
    );
    // Unloads the orphaned RTP module and creates the input node.
    reconcile_sources(&state).await;
    let _ = state.changes.send(());
    let present = node_present(&state.pw, &new);
    let view = with_controls(&state, vec![source_view(&entry, present, &[])]).remove(0);
    Ok(Json(AdoptYoutubeResponse { source: view, previous_node_name: old, moved_links, moved_presets }))
}

/// The node a self-identifying report is about: a YouTube input by its source id,
/// or (the Bluetooth bridges, the Pi receiver) the RTP source listening on the port
/// the producer sends to. Shared by the now-playing and the control report.
pub(crate) fn reporting_node(state: &AppState, source_id: Option<&str>, rtp_port: Option<u16>) -> Result<String, ApiError> {
    let sources = state.sources.lock_recover();
    if let Some(id) = source_id {
        return match sources.get(id) {
            Some(e) if e.kind() == SourceKind::Youtube => Ok(e.node_name()),
            Some(_) => Err(ApiError::bad_request(format!("source '{id}' is not a YouTube Music input"))),
            None => Err(ApiError::not_found(format!("no source with id '{id}'"))),
        };
    }
    let Some(port) = rtp_port else {
        return Err(ApiError::bad_request("a report names its source_id or its rtp_port".to_string()));
    };
    sources
        .rtp_source_on_port(port)
        .map(|e| e.node_name())
        .ok_or_else(|| ApiError::not_found(format!("no RTP source is configured on port {port}")))
}
