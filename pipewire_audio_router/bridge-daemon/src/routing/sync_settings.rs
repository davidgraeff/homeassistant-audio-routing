//! Persistent latency/sync tuning knobs for the grouping reconciler
//! (routing/sync_group/mod.rs) — the user-facing dials for "make the group as snappy as
//! possible, but keep everyone playing together".
//!
//! Two things live here, both keyed by stable name so they survive restarts,
//! node reloads and device churn (same rationale as store/routing.rs):
//!
//! - **`group_lead_ms`** — the sendspin group's presentation lead
//!   ([`sendspin::server::Group::with_send_ahead_us`]). It's how far ahead of
//!   "now" audio is scheduled; every member must be able to buffer within it.
//!   Raise it so a slower member (e.g. a RAOP receiver sharing the group's
//!   anchor, or a distant speaker) can still play the same instant; lower it
//!   for snappier start. One value for the whole daemon — the protocol itself
//!   only supports one lead per group.
//! - **`sendspin_delays`** — a per-device *static* delay in ms
//!   (`PlayerCommandType::SetStaticDelay`), for trimming an individual speaker
//!   that's consistently early/late relative to the rest of its group. Applied
//!   in-band by the sendspin server on (re)connect (outputs/sendspin/volume.rs).
//! - **`ap2_latency`** — the AirPlay-2 per-output render delay in ms (the PT=87
//!   anchor shift; outputs/ap2/server.rs), keyed by AP2 node name. It's retuned LIVE on
//!   the running stream (ap2_control → SetRenderDelay), and used as the initial
//!   delay on the next (membership/rate) reconnect. `None` = the sender's
//!   built-in default ([`crate::outputs::ap2::server::AP2_RENDER_DELAY_MS`], 0 ms).
//! - **`pwsink_jitter`** — the pw-sink per-output playout delay in ms, keyed by
//!   `pwsink-dev-*` node name. It is the receiver's jitter buffer
//!   (`sess.latency.msec` on the remote `module-rtp-session`), pushed to that
//!   host's agent in `welcome` and re-pushed live when it changes. `None` = the
//!   module's own default ([`DEFAULT_PWSINK_JITTER_MS`]). This is the pw-sink
//!   counterpart of the two knobs above: it is the *only* lever on that path's
//!   delay, so it both delays a target that runs early and — dialled down —
//!   trims the 100 ms the module would otherwise take.
//! - **`align_band_split`** — a per-output *measured* band split in ms
//!   ([`BandSplit`]), keyed by node name. The odd one out here: not a knob the user
//!   turns but a **calibration** the microphone alignment measured, and the only
//!   entry in this file that is written by a measurement rather than by a choice.
//!   It lives here because it is per-output persistent latency data like everything
//!   else, and because a delay solve and this are read together
//!   (`api/measure.rs::measure_deps`).
//!
//! Mirrors the other `/data` stores: no `options.json` seeding, the file is
//! authoritative and created on first mutation; a missing file means defaults.

use crate::util::locks::LockRecover;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Default sendspin group lead: **180 ms** — the smallest value measured to play cleanly
/// on ESP32 speakers over 2.4 GHz WiFi.
///
/// This is a floor, not necessarily the value used: `required_send_ahead_us` raises a
/// group's send-ahead further if a member asks for more (its reported `min_buffer_ms` +
/// its static delay, or the wire codec's decode floor).
///
/// ## Why it is not 0, which is what "no added latency" would suggest
///
/// It **was** 0, on the reasoning that the per-member floor already covers what the
/// hardware needs. That reasoning is only sound for hardware that *states* what it needs,
/// and the ESPHome firmware pinned here reports neither `min_buffer_ms` nor
/// `required_lead_time_ms` — so a group of four Voice PE / Satellite1 speakers fell back
/// to the Opus block floor ([`crate::outputs::sendspin::codec::DEFAULT_OPUS_FLOOR_MS`],
/// 40 ms) and stuttered on every cold start until someone forced the lead up by hand.
///
/// **Bisected on hardware, 2026-08-13** (four speakers, Opus, 2.4 GHz, medium household
/// WiFi load): 180 ms plays clean, below it stutters. The sender is not the constraint —
/// its own numbers are flat at 130 ms and at 930 ms alike (exact 20 ms timestamp gaps, no
/// dropped writes) — so this budget is entirely the receiver's: WiFi retransmit chains and
/// airtime contention, DTIM/beacon wakeups, the MCU's Opus decode and its scheduling, and
/// on ESPHome before 2026.7.0 an off-channel roam scan while playing (esphome#17133).
///
/// 802.11 guarantees none of that — it is CSMA/CA best-effort, so this is a *site*
/// measurement, not a constant of nature. It is exposed as a knob for exactly that reason,
/// and the UI reports what a group is really streaming at
/// ([`crate::routing::sync_group::GroupReconciler::running_sendspin_leads`]) so the number can be
/// re-bisected when the radio environment changes.
pub const DEFAULT_GROUP_LEAD_MS: u32 = 180;

fn default_group_lead_ms() -> u32 {
    DEFAULT_GROUP_LEAD_MS
}

/// The Opus send-ahead floor, in ms: the decode+network headroom every Opus stream
/// gets whether or not a device asked for it
/// ([`crate::outputs::sendspin::codec::min_send_ahead_us`], default
/// [`crate::outputs::sendspin::codec::DEFAULT_OPUS_FLOOR_MS`]).
///
/// Configurable because the network half of that budget belongs to the site: it is the
/// one term of a sendspin group's latency that is neither the user's choice nor a
/// device's request. Clamped at the bottom to the codec's block size
/// ([`crate::outputs::sendspin::codec::opus_floor_lower_bound_ms`]) — nothing can be sent before
/// a whole block exists.
pub fn default_opus_floor_ms() -> u32 {
    crate::outputs::sendspin::codec::DEFAULT_OPUS_FLOOR_MS
}

/// The pw-sink playout delay used when an output has no stored override: the
/// value `libpipewire-module-rtp-session` picks for `sess.latency.msec` when the
/// argument is omitted, which is what every pw-sink target ran on before the knob
/// existed. Named here so the UI and the routing-graph estimate can quote the
/// figure a target is actually running instead of showing "unknown".
///
/// This path crosses a network to a host whose scheduling the add-on does not control,
/// so the default is the receiving module's own figure. Dial it down per output for a
/// snappier LAN, or up to align against a slower backend.
pub const DEFAULT_PWSINK_JITTER_MS: u16 = 100;

/// Largest pw-sink playout delay the API accepts, matching the AP2 render-delay
/// ceiling ([`crate::outputs::ap2::server::AP2_RENDER_DELAY_MAX_MS`]) so the two knobs span
/// the same range and a group can be aligned across both kinds.
pub const PWSINK_JITTER_MAX_MS: u16 = 2000;

/// Smallest pw-sink playout delay the API accepts: **three packet times**
/// ([`crate::outputs::pwsink::applemidi::PACKET_MS`] = 5 ms ⇒ 15 ms).
///
/// Two independent reasons, both from the transport rather than from taste:
/// * the receiving module refuses a `sess.latency.msec` below `rtp.ptime`
///   outright ("cannot be lower than"), and warns unless it is an integer
///   multiple of it;
/// * the sender sizes its catch-up burst at two thirds of this buffer
///   ([`crate::outputs::pwsink::applemidi::BacklogLimits`]), and a burst has to fit
///   *inside* the buffer with headroom to spare — at two packet times it would be
///   the entire buffer, so the smallest useful buffer is three.
pub const PWSINK_JITTER_MIN_MS: u16 = 3 * crate::outputs::pwsink::applemidi::PACKET_MS as u16;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncConfig {
    #[serde(default = "default_group_lead_ms")]
    group_lead_ms: u32,
    /// Per-sendspin-device static delay (ms), keyed by virtual device node name.
    #[serde(default)]
    sendspin_delays: BTreeMap<String, u16>,
    /// Decode+network headroom imposed on every Opus sendspin stream, in ms.
    #[serde(default = "default_opus_floor_ms")]
    opus_floor_ms: u32,
    /// Per-AP2-output render delay (ms), keyed by AP2 node name.
    #[serde(default)]
    ap2_latency: BTreeMap<String, u16>,
    /// Per-pw-sink-output playout delay (ms) = the remote receiver's
    /// `sess.latency.msec`, keyed by `pwsink-dev-*` node name. Absent ⇒
    /// [`DEFAULT_PWSINK_JITTER_MS`].
    #[serde(default)]
    pwsink_jitter: BTreeMap<String, u16>,
    /// Per-AP2-output wire sample-rate MODE (user choice), keyed by AP2 node name.
    /// Absent ⇒ [`Ap2RateMode::Hz44100`], the default. `Try48000` is the opt-in;
    /// `Fixed44100` forces the AirPlay-standard 44.1 kHz (for receivers that
    /// misbehave at 48 kHz).
    #[serde(default)]
    ap2_rate_mode: BTreeMap<String, Ap2RateMode>,
    /// Per-sendspin-device wire codec choice, keyed by sendspin node name. Absent
    /// ⇒ [`SendspinCodec::Auto`].
    #[serde(default)]
    sendspin_codec: BTreeMap<String, SendspinCodec>,
    /// Per-output **band-split calibration** for microphone alignment, keyed by node
    /// name (see [`BandSplit`]). Absent ⇒ uncalibrated, and the alignment
    /// transitivity check keeps its wider tolerance for that output.
    #[serde(default)]
    align_band_split: BTreeMap<String, BandSplit>,
    /// Per-AP2-device LEARNED capability cache (Hz), keyed by AP2 node name: the
    /// last successfully-negotiated rate, or 44100 if a 48 kHz SETUP was rejected.
    /// Absent ⇒ untested. Only consulted in [`Ap2RateMode::Try48000`], and persisted so
    /// an opt-in that was already refused isn't re-probed on every connect.
    #[serde(default)]
    ap2_rate_cap: BTreeMap<String, u32>,
    /// Minutes an AirPlay-2 session may carry only silence before it is rebuilt in the
    /// background (see [`DEFAULT_AP2_IDLE_REFRESH_MIN`]). 0 = never.
    #[serde(default = "default_ap2_idle_refresh_min")]
    ap2_idle_refresh_min: u32,
    /// Session age in minutes past which audio resuming after a pause first gets a fresh
    /// session (see [`DEFAULT_AP2_MAX_SESSION_AGE_MIN`]). 0 = never.
    #[serde(default = "default_ap2_max_session_age_min")]
    ap2_max_session_age_min: u32,
}

/// Default for the AirPlay-2 **idle refresh**: a session that has carried nothing but
/// silence for this many minutes is rebuilt while nobody can hear it.
///
/// A receiver can sit on a long-lived session that every check calls healthy —
/// `GET /info` answers, the keepalive is acknowledged, its own status says "playing" —
/// and still render nothing once real audio arrives. Nothing on the wire tells that
/// state apart from a working one, so the remedy is to not let a session get old while
/// idle: music that starts after a pause lands on a session at most this old, with no
/// rebuild in its way.
pub const DEFAULT_AP2_IDLE_REFRESH_MIN: u32 = 10;

/// Default for the AirPlay-2 **resume refresh**: when audio resumes after a pause on a
/// session older than this many minutes, the session is rebuilt first. Off by default:
/// the rebuild costs the start of whatever resumes, and what resumes after a short pause
/// is most often an announcement — on a Yamaha WX-021 the first 1.4 s of a 3 s
/// announcement went into the rebuild (2026-12-08). The idle refresh already keeps a
/// silent session young.
pub const DEFAULT_AP2_MAX_SESSION_AGE_MIN: u32 = 0;

/// Largest value either AirPlay-2 refresh setting accepts: one day.
pub const AP2_REFRESH_MAX_MIN: u32 = 24 * 60;

fn default_ap2_idle_refresh_min() -> u32 {
    DEFAULT_AP2_IDLE_REFRESH_MIN
}

fn default_ap2_max_session_age_min() -> u32 {
    DEFAULT_AP2_MAX_SESSION_AGE_MIN
}

/// One output's measured **band split**: how much later its 1.5 kHz burst arrives
/// than its 3 kHz one, beyond the half-period the click track puts between them
/// (docs/mic-alignment-plan.md §10.2).
///
/// ## Why this is worth persisting
///
/// It is a *fixed property of the loudspeaker* — its crossover delays the two bands
/// differently, often by a millisecond or two and differently per model. Alignment's
/// only instrument against the §5.6 reflection blind spot is the cross-band
/// transitivity check, which compares members' splits; an uncalibrated mixed-model
/// group therefore fails it for a legitimate hardware reason (hardware-observed
/// 2026-08-12: a Home Assistant Voice PE and an ESPHome satellite disagreed by
/// 3.45 ms in one room, with the phone next to both). Subtracting a *measured*
/// constant turns that confound into a known quantity, which is what lets the check
/// become **more** sensitive to reflections rather than blunter.
///
/// ## What makes a stored value trustworthy
///
/// Only that it was measured at close range: at arm's length the direct sound
/// dominates any reflection by far more than the 0.9× that produced §5.6's numbers,
/// which is the same reasoning near-field mode rests on. `std_error_ms` and
/// `peak_snr_db` are stored beside the figure so a bad calibration is visible instead
/// of silently correcting every future measurement, and `measured_at` says how old
/// the claim is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BandSplit {
    /// `phase_B − phase_A − half a pattern period`, in ms. Positive means the low
    /// band arrives later than the high one.
    pub split_ms: f64,
    /// The estimator's standard error on the reading it came from.
    pub std_error_ms: f64,
    /// The weaker channel's peak SNR at the time, in dB.
    pub peak_snr_db: f64,
    /// Unix seconds. A speaker that was replaced keeps its node name, so the age of
    /// the claim is part of the claim.
    pub measured_at: u64,
}

/// Per-AP2-output sample-rate mode.
///
/// **44.1 kHz is the default, and 48 kHz is opt-in per device.** That is the opposite of
/// how this started, and the reason is that 48 kHz cannot be *negotiated*: an AirPlay-2
/// receiver's `GET /info` carries an `audioFormats` capability list only on newer SDKs —
/// neither test receiver publishes one (Yamaha WX-021 / `AirPlay;2.0.4`, Pioneer VSX-934 /
/// `AirPlay;2.0.2`) — and the mDNS `features` bitmask says nothing about rates. So the
/// only way to find out is to try, and a receiver that gets it wrong does not say so:
/// the WX-021 **accepted** every 48 kHz SETUP (log-confirmed, 2026-08-21) and then stopped
/// rendering after a few seconds. Guessing 48 kHz therefore risks silence, while 44.1 kHz
/// is what Apple's own senders use for realtime ALAC and what every receiver is built for.
/// The upside of 48 kHz is one skipped resample in our graph, which is not worth paying
/// for with a silent speaker the user has to diagnose.
///
/// The aliases keep older stores loading. **`fixed44100` with no underscore is the one
/// that matters**: this enum used to carry `#[serde(rename_all = "snake_case")]`, which
/// does not insert a separator before digits, so `Fixed44100` went to disk as
/// `"fixed44100"` — confirmed by reading the live instance's `/data/sync-settings.json`.
/// Aliasing only the underscored spelling (which is what the *API* accepted) would make
/// `SyncSettings::load` fail outright on any store that had the knob set, taking the
/// group lead and render delays down with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Ap2RateMode {
    /// AirPlay's native realtime rate. The default, and the safe answer.
    #[default]
    #[serde(rename = "44100", alias = "fixed44100", alias = "fixed_44100")]
    Hz44100,
    /// Opt-in: try 48 kHz, and fall back to 44.1 kHz if the receiver *rejects* the SETUP.
    /// A receiver that accepts it and then misbehaves has to be switched back by hand —
    /// see the type docs for why that case can't be detected up front.
    #[serde(rename = "try_48000", alias = "auto")]
    Try48000,
}

/// Per-sendspin-output wire codec choice.
///
/// Sendspin negotiates: a device advertises the `{codec, rate, depth, channels}`
/// combinations it decodes, and one stream serves a whole group — so the *effective*
/// codec is this choice narrowed by what the daemon can encode and what every member
/// of the group supports (`outputs::sendspin::server::resolve_codec`). An unusable choice falls
/// back to PCM rather than sending a stream nothing can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendspinCodec {
    /// Best available: Opus when the daemon can encode it and every member decodes
    /// it (≈10× less WiFi airtime), else PCM. The default.
    Auto,
    /// Force uncompressed PCM — zero encode/decode cost, ~1.5 Mbit/s per stream.
    Pcm,
    /// Force Opus (lossy, ~10-15× smaller).
    Opus,
    /// Force FLAC (lossless, ~40-50% smaller). Never chosen by `Auto`: it's a
    /// deliberate "lossless, and I'll pay the bandwidth" decision.
    Flac,
}

impl Default for SendspinCodec {
    fn default() -> Self {
        Self::Auto
    }
}

impl SendspinCodec {
    /// The codec name this mode pins, or `None` for [`Self::Auto`].
    pub fn explicit_codec(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Pcm => Some("pcm"),
            Self::Opus => Some("opus"),
            Self::Flac => Some("flac"),
        }
    }

    /// The wire/API name of this mode (`"auto"`, `"pcm"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pcm => "pcm",
            Self::Opus => "opus",
            Self::Flac => "flac",
        }
    }

    /// Parse an API/wire name; `None` if it isn't a known mode.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "pcm" => Some(Self::Pcm),
            "opus" => Some(Self::Opus),
            "flac" => Some(Self::Flac),
            _ => None,
        }
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            group_lead_ms: DEFAULT_GROUP_LEAD_MS,
            opus_floor_ms: default_opus_floor_ms(),
            sendspin_delays: BTreeMap::new(),
            ap2_latency: BTreeMap::new(),
            pwsink_jitter: BTreeMap::new(),
            ap2_rate_mode: BTreeMap::new(),
            sendspin_codec: BTreeMap::new(),
            ap2_rate_cap: BTreeMap::new(),
            align_band_split: BTreeMap::new(),
            ap2_idle_refresh_min: DEFAULT_AP2_IDLE_REFRESH_MIN,
            ap2_max_session_age_min: DEFAULT_AP2_MAX_SESSION_AGE_MIN,
        }
    }
}

pub struct SyncSettings {
    path: PathBuf,
    config: SyncConfig,
}

impl SyncSettings {
    /// Load from `path`, or start with defaults if it doesn't exist yet (created
    /// on the first mutation).
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            let raw = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading sync settings {}: {e}", path.display()))?;
            let config: SyncConfig =
                serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("parsing sync settings {}: {e}", path.display()))?;
            Ok(Self { path: path.to_path_buf(), config })
        } else {
            Ok(Self { path: path.to_path_buf(), config: SyncConfig::default() })
        }
    }

    pub fn group_lead_ms(&self) -> u32 {
        self.config.group_lead_ms
    }

    /// The group lead in microseconds, ready for [`sendspin::server::Group::with_send_ahead_us`].
    pub fn group_lead_us(&self) -> i64 {
        i64::from(self.config.group_lead_ms) * 1000
    }

    pub fn set_group_lead_ms(&mut self, ms: u32) -> anyhow::Result<()> {
        self.config.group_lead_ms = ms;
        self.persist()
    }

    /// The Opus send-ahead floor in ms (see [`default_opus_floor_ms`]).
    pub fn opus_floor_ms(&self) -> u32 {
        self.config.opus_floor_ms
    }

    /// Set the Opus floor, clamped to the codec's block size at the bottom (below
    /// which it cannot mean anything) and to the group-lead ceiling at the top.
    pub fn set_opus_floor_ms(&mut self, ms: u32) -> anyhow::Result<()> {
        let lower = crate::outputs::sendspin::codec::opus_floor_lower_bound_ms("opus");
        self.config.opus_floor_ms = ms.clamp(lower, 5000);
        self.persist()
    }

    /// Minutes of silence after which an AirPlay-2 session is rebuilt; 0 = never.
    pub fn ap2_idle_refresh_min(&self) -> u32 {
        self.config.ap2_idle_refresh_min
    }

    pub fn set_ap2_idle_refresh_min(&mut self, min: u32) -> anyhow::Result<()> {
        self.config.ap2_idle_refresh_min = min.min(AP2_REFRESH_MAX_MIN);
        self.persist()
    }

    /// Session age in minutes past which resuming audio gets a fresh AirPlay-2 session;
    /// 0 = never.
    pub fn ap2_max_session_age_min(&self) -> u32 {
        self.config.ap2_max_session_age_min
    }

    pub fn set_ap2_max_session_age_min(&mut self, min: u32) -> anyhow::Result<()> {
        self.config.ap2_max_session_age_min = min.min(AP2_REFRESH_MAX_MIN);
        self.persist()
    }

    /// Desired per-device static delays (ms) by node name.
    pub fn sendspin_delays(&self) -> BTreeMap<String, u16> {
        self.config.sendspin_delays.clone()
    }

    /// Set (or clear, when `ms` is 0) a device's static delay and persist.
    pub fn set_sendspin_delay(&mut self, node_name: &str, ms: u16) -> anyhow::Result<()> {
        if ms == 0 {
            self.config.sendspin_delays.remove(node_name);
        } else {
            self.config.sendspin_delays.insert(node_name.to_string(), ms);
        }
        self.persist()
    }

    /// The configured render delay (ms) for an AP2 node, if any (`None` = the
    /// sender's built-in default).
    pub fn ap2_latency(&self, node_name: &str) -> Option<u16> {
        self.config.ap2_latency.get(node_name).copied()
    }

    /// Desired per-output AP2 render delays (ms) by node name.
    pub fn ap2_latencies(&self) -> BTreeMap<String, u16> {
        self.config.ap2_latency.clone()
    }

    /// Set (or clear, when `ms` is `None`) an AP2 output's render delay and persist.
    pub fn set_ap2_latency(&mut self, node_name: &str, ms: Option<u16>) -> anyhow::Result<()> {
        match ms {
            None => {
                self.config.ap2_latency.remove(node_name);
            }
            Some(ms) => {
                self.config.ap2_latency.insert(node_name.to_string(), ms);
            }
        }
        self.persist()
    }

    // ---- pw-sink playout delay (receiver jitter buffer) -------------------

    /// The stored playout delay (ms) for a pw-sink output, if any (`None` = the
    /// module's own default, [`DEFAULT_PWSINK_JITTER_MS`]).
    pub fn pwsink_jitter(&self, node_name: &str) -> Option<u16> {
        self.config.pwsink_jitter.get(node_name).copied()
    }

    /// The delay a pw-sink output actually runs at: its override or the default.
    /// This is what goes on the wire to the agent, so `welcome` never carries
    /// "unset" — the daemon, not the module, decides what a target runs at.
    pub fn pwsink_jitter_effective(&self, node_name: &str) -> u16 {
        self.pwsink_jitter(node_name).unwrap_or(DEFAULT_PWSINK_JITTER_MS)
    }

    /// Every stored pw-sink playout delay by node name (for the routing-graph
    /// latency estimate and the API listing).
    pub fn pwsink_jitters(&self) -> BTreeMap<String, u16> {
        self.config.pwsink_jitter.clone()
    }

    /// Set (or clear, when `ms` is `None`) a pw-sink output's playout delay and
    /// persist. Callers clamp to
    /// [`PWSINK_JITTER_MIN_MS`]..=[`PWSINK_JITTER_MAX_MS`] first (`api/outputs.rs`).
    pub fn set_pwsink_jitter(&mut self, node_name: &str, ms: Option<u16>) -> anyhow::Result<()> {
        match ms {
            None => {
                self.config.pwsink_jitter.remove(node_name);
            }
            Some(ms) => {
                self.config.pwsink_jitter.insert(node_name.to_string(), ms);
            }
        }
        self.persist()
    }

    // ---- alignment band-split calibration (plan §10.2) -------------------

    /// One output's stored band split, or `None` when it has never been calibrated.
    pub fn band_split(&self, node_name: &str) -> Option<BandSplit> {
        self.config.align_band_split.get(node_name).copied()
    }

    /// Every stored band split by node name — what the transitivity check subtracts
    /// and what the API lists.
    pub fn band_splits(&self) -> BTreeMap<String, BandSplit> {
        self.config.align_band_split.clone()
    }

    /// Store (or clear, when `split` is `None`) one output's band split and persist.
    pub fn set_band_split(&mut self, node_name: &str, split: Option<BandSplit>) -> anyhow::Result<()> {
        match split {
            None => {
                self.config.align_band_split.remove(node_name);
            }
            Some(s) => {
                self.config.align_band_split.insert(node_name.to_string(), s);
            }
        }
        self.persist()
    }

    // ---- AP2 sample rate (mode + learned cache) --------------------------

    /// The user-chosen wire codec for a sendspin output (default
    /// [`SendspinCodec::Auto`]).
    pub fn sendspin_codec(&self, node_name: &str) -> SendspinCodec {
        self.config.sendspin_codec.get(node_name).copied().unwrap_or_default()
    }

    /// Every stored sendspin codec choice, by node name (for the API listing).
    pub fn sendspin_codecs(&self) -> BTreeMap<String, SendspinCodec> {
        self.config.sendspin_codec.clone()
    }

    /// Set (and persist) a sendspin output's codec choice. `Auto` clears the entry so
    /// the default keeps following any future change to what `Auto` means.
    pub fn set_sendspin_codec(&mut self, node_name: &str, codec: SendspinCodec) -> anyhow::Result<()> {
        if codec == SendspinCodec::Auto {
            self.config.sendspin_codec.remove(node_name);
        } else {
            self.config.sendspin_codec.insert(node_name.to_string(), codec);
        }
        self.persist()
    }

    /// The user-chosen rate mode for an AP2 output (default [`Ap2RateMode::Hz44100`]).
    pub fn ap2_rate_mode(&self, node_name: &str) -> Ap2RateMode {
        self.config.ap2_rate_mode.get(node_name).copied().unwrap_or_default()
    }

    /// All explicitly-set AP2 rate modes (for the UI/outputs listing).
    pub fn ap2_rate_modes(&self) -> BTreeMap<String, Ap2RateMode> {
        self.config.ap2_rate_mode.clone()
    }

    /// Set an AP2 output's rate mode and persist. Choosing `Try48000` also clears any
    /// learned cap, so asking for 48 kHz again really does re-probe rather than being
    /// silently overruled by an old rejection.
    pub fn set_ap2_rate_mode(&mut self, node_name: &str, mode: Ap2RateMode) -> anyhow::Result<()> {
        self.config.ap2_rate_mode.insert(node_name.to_string(), mode);
        if mode == Ap2RateMode::Try48000 {
            self.config.ap2_rate_cap.remove(node_name);
        }
        self.persist()
    }

    /// Record the outcome of a rate negotiation (48000 = 48 kHz worked, 44100 =
    /// 48 kHz was rejected) so we don't re-probe. Persisted. No-op if unchanged.
    pub fn set_ap2_rate_cap(&mut self, node_name: &str, rate: u32) -> anyhow::Result<()> {
        if self.config.ap2_rate_cap.get(node_name) == Some(&rate) {
            return Ok(());
        }
        self.config.ap2_rate_cap.insert(node_name.to_string(), rate);
        self.persist()
    }

    /// The effective wire rate for one AP2 output: `Hz44100` (the default) ⇒ 44100;
    /// `Try48000` ⇒ 48000 unless a previous SETUP rejection capped it at 44100.
    pub fn ap2_effective_rate(&self, node_name: &str) -> u32 {
        match self.ap2_rate_mode(node_name) {
            Ap2RateMode::Hz44100 => 44_100,
            Ap2RateMode::Try48000 => self.config.ap2_rate_cap.get(node_name).copied().unwrap_or(48_000),
        }
    }

    /// The capture/wire rate for a whole AP2 group: 48000 iff EVERY member's
    /// effective rate is 48000, else 44100 (one capture serves the group, so any
    /// 44.1k member pulls the group to 44.1 kHz).
    pub fn ap2_group_rate<'a>(&self, members: impl IntoIterator<Item = &'a str>) -> u32 {
        if members.into_iter().all(|n| self.ap2_effective_rate(n) == 48_000) {
            48_000
        } else {
            44_100
        }
    }

    fn persist(&self) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.config)?;
        std::fs::write(&self.path, json).map_err(|e| anyhow::anyhow!("writing sync settings {}: {e}", self.path.display()))?;
        Ok(())
    }
}

/// Shared handle used across the API and the reconcile task.
pub type SharedSyncSettings = Arc<Mutex<SyncSettings>>;

/// Convenience: lock and read the current group lead in microseconds.
pub fn group_lead_us(settings: &SharedSyncSettings) -> i64 {
    settings.lock_recover().group_lead_us()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sync-settings-{tag}-{}.json", std::process::id()))
    }

    #[test]
    fn defaults_when_absent_and_persists_across_reload() {
        let path = temp_path("basic");
        let _ = std::fs::remove_file(&path);
        let mut s = SyncSettings::load(&path).unwrap();
        assert_eq!(s.group_lead_ms(), DEFAULT_GROUP_LEAD_MS);
        // The shipped default is the bisected 180 ms, not 0: firmware that reports no
        // buffer requirement would otherwise get only the codec's block floor and stutter
        // (see DEFAULT_GROUP_LEAD_MS). `required_send_ahead_us` raises it further for a
        // member that does ask for more.
        assert_eq!(s.group_lead_us(), 180_000);
        s.set_group_lead_ms(600).unwrap();
        s.set_sendspin_delay("sendspin-dev-kitchen", 40).unwrap();
        s.set_ap2_latency("ap2-dev-dusche", Some(800)).unwrap();
        s.set_pwsink_jitter("pwsink-dev-shop_david", Some(40)).unwrap();

        let reloaded = SyncSettings::load(&path).unwrap();
        assert_eq!(reloaded.group_lead_ms(), 600);
        assert_eq!(reloaded.sendspin_delays().get("sendspin-dev-kitchen").copied(), Some(40));
        assert_eq!(reloaded.ap2_latency("ap2-dev-dusche"), Some(800));
        assert_eq!(reloaded.pwsink_jitter("pwsink-dev-shop_david"), Some(40));
        let _ = std::fs::remove_file(&path);
    }

    /// The rate default and its history. An untouched AP2 output must run at 44.1 kHz —
    /// the rate AirPlay realtime audio actually is — because 48 kHz cannot be negotiated
    /// (no test receiver publishes `audioFormats`) and a receiver that mishandles it
    /// **accepts the SETUP anyway** and goes quiet seconds later. And a store written
    /// before the flip has to keep loading: `auto`/`fixed_44100` are the old spellings.
    #[test]
    fn the_rate_default_is_44_1_and_old_stores_still_load() {
        let path = temp_path("ap2-rate");
        let _ = std::fs::remove_file(&path);
        let s = SyncSettings::load(&path).unwrap();
        assert_eq!(s.ap2_rate_mode("ap2-dev-dusche"), Ap2RateMode::Hz44100, "the default must be the safe rate");
        assert_eq!(s.ap2_effective_rate("ap2-dev-dusche"), 44_100);

        // A store from before the flip. `fixed44100` — no underscore — is the spelling the
        // live instance actually had on disk (`rename_all = "snake_case"` doesn't separate
        // digits); the underscored form is what the API took. BOTH have to load, or a real
        // store fails to parse and takes the group lead and render delays with it.
        std::fs::write(
            &path,
            r#"{"group_lead_ms":180,"ap2_rate_mode":{"ap2-dev-old-auto":"auto","ap2-dev-old-fixed":"fixed44100","ap2-dev-old-api":"fixed_44100"}}"#,
        )
        .unwrap();
        let mut s = SyncSettings::load(&path).unwrap();
        assert_eq!(s.ap2_rate_mode("ap2-dev-old-api"), Ap2RateMode::Hz44100);
        assert_eq!(s.ap2_rate_mode("ap2-dev-old-auto"), Ap2RateMode::Try48000);
        assert_eq!(s.ap2_rate_mode("ap2-dev-old-fixed"), Ap2RateMode::Hz44100);
        assert_eq!(s.ap2_effective_rate("ap2-dev-old-auto"), 48_000);

        // A refused 48 kHz sticks, so we don't re-probe a receiver that said no...
        s.set_ap2_rate_cap("ap2-dev-old-auto", 44_100).unwrap();
        assert_eq!(s.ap2_effective_rate("ap2-dev-old-auto"), 44_100);
        // ...but asking for 48 kHz again is a real request to retry, not a no-op.
        s.set_ap2_rate_mode("ap2-dev-old-auto", Ap2RateMode::Try48000).unwrap();
        assert_eq!(s.ap2_effective_rate("ap2-dev-old-auto"), 48_000);

        // One capture serves a whole group, so a single 44.1 kHz member decides for all.
        assert_eq!(s.ap2_group_rate(["ap2-dev-old-auto"]), 48_000);
        assert_eq!(s.ap2_group_rate(["ap2-dev-old-auto", "ap2-dev-old-fixed"]), 44_100);

        // And the new names round-trip through the file.
        let reloaded = SyncSettings::load(&path).unwrap();
        assert_eq!(reloaded.ap2_rate_mode("ap2-dev-old-auto"), Ap2RateMode::Try48000);
        let _ = std::fs::remove_file(&path);
    }

    /// An output with no override must still report a concrete figure — the
    /// module default — because that is what its receiver is running, and both
    /// the `welcome` message and the routing graph quote it as such.
    #[test]
    fn pwsink_jitter_falls_back_to_the_module_default_and_clears() {
        let path = temp_path("pwsink-jitter");
        let _ = std::fs::remove_file(&path);
        let mut s = SyncSettings::load(&path).unwrap();
        assert_eq!(s.pwsink_jitter("pwsink-dev-shop_david"), None);
        assert_eq!(s.pwsink_jitter_effective("pwsink-dev-shop_david"), DEFAULT_PWSINK_JITTER_MS);

        s.set_pwsink_jitter("pwsink-dev-shop_david", Some(20)).unwrap();
        assert_eq!(s.pwsink_jitter_effective("pwsink-dev-shop_david"), 20);
        assert_eq!(s.pwsink_jitters().len(), 1);

        // Clearing is `None`, not 0: 0 is below the module's ptime floor, so it
        // could never be a stored value the way a 0 static delay can.
        s.set_pwsink_jitter("pwsink-dev-shop_david", None).unwrap();
        assert!(s.pwsink_jitters().is_empty());
        assert_eq!(s.pwsink_jitter_effective("pwsink-dev-shop_david"), DEFAULT_PWSINK_JITTER_MS);
        let _ = std::fs::remove_file(&path);
    }

    /// A band split is a measured *property of the speaker*, so it has to outlive
    /// restarts exactly like a delay does — and an output with no calibration must read
    /// as absent rather than as 0 ms, which would be a claim ("this speaker has no
    /// crossover split") the daemon never measured.
    #[test]
    fn a_band_split_calibration_persists_per_output_and_clears() {
        let path = temp_path("band-split");
        let _ = std::fs::remove_file(&path);
        let mut s = SyncSettings::load(&path).unwrap();
        assert!(s.band_split("sendspin-dev-voice_pe").is_none());
        s.set_band_split(
            "sendspin-dev-voice_pe",
            Some(BandSplit { split_ms: 0.3, std_error_ms: 0.04, peak_snr_db: 41.0, measured_at: 1_760_000_000 }),
        )
        .unwrap();
        s.set_band_split(
            "sendspin-dev-satellite1",
            Some(BandSplit { split_ms: 3.75, std_error_ms: 0.06, peak_snr_db: 38.0, measured_at: 1_760_000_100 }),
        )
        .unwrap();

        let reloaded = SyncSettings::load(&path).unwrap();
        assert_eq!(reloaded.band_splits().len(), 2);
        let voice = reloaded.band_split("sendspin-dev-voice_pe").expect("stored");
        assert!((voice.split_ms - 0.3).abs() < 1e-9);
        // The evidence is stored with the figure, so a wrong calibration is visible.
        assert!((voice.peak_snr_db - 41.0).abs() < 1e-9);
        assert_eq!(voice.measured_at, 1_760_000_000);

        let mut reloaded = reloaded;
        reloaded.set_band_split("sendspin-dev-voice_pe", None).unwrap();
        assert!(reloaded.band_split("sendspin-dev-voice_pe").is_none(), "clearing puts it back on the wider tolerance");
        assert_eq!(SyncSettings::load(&path).unwrap().band_splits().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn zero_delay_clears_entry() {
        let path = temp_path("clear");
        let _ = std::fs::remove_file(&path);
        let mut s = SyncSettings::load(&path).unwrap();
        s.set_sendspin_delay("sendspin-dev-bath", 30).unwrap();
        assert_eq!(s.sendspin_delays().len(), 1);
        s.set_sendspin_delay("sendspin-dev-bath", 0).unwrap();
        assert!(s.sendspin_delays().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    /// The AirPlay-2 session refresh is on by default — including for a store written
    /// before the setting existed, which is every installed one — and 0 switches each
    /// rule off on its own.
    #[test]
    fn ap2_idle_refresh_defaults_on_resume_refresh_off_and_zero_turns_either_off() {
        let path = temp_path("ap2-refresh");
        std::fs::write(&path, r#"{"group_lead_ms": 180}"#).unwrap();
        let mut s = SyncSettings::load(&path).unwrap();
        assert_eq!(s.ap2_idle_refresh_min(), DEFAULT_AP2_IDLE_REFRESH_MIN);
        assert_eq!(DEFAULT_AP2_IDLE_REFRESH_MIN, 10);
        assert_eq!(s.ap2_max_session_age_min(), 0, "the resume refresh swallows the start of announcements");

        s.set_ap2_idle_refresh_min(0).unwrap();
        s.set_ap2_max_session_age_min(100_000).unwrap();
        let reloaded = SyncSettings::load(&path).unwrap();
        assert_eq!(reloaded.ap2_idle_refresh_min(), 0, "0 must survive a reload, not fall back to the default");
        assert_eq!(reloaded.ap2_max_session_age_min(), AP2_REFRESH_MAX_MIN, "clamped to one day");
        let _ = std::fs::remove_file(&path);
    }
}
