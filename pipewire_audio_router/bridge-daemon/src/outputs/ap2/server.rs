//! Per-device AirPlay-2 sender for a sync group — the audio path.
//!
//! Mirrors `outputs::sendspin::server::start_server_per_device`, but the transport is the
//! vendored AirPlay-2 sender (`airplay_client::Connection`) instead of sendspin.
//! For each receiver in a group it opens an independent RTSP session (transient
//! pairing, PIN 3939) + RECORD + realtime-ALAC RTP stream, then fans the group's
//! single captured PCM feed to every receiver. PT=87 anchors carry the daemon's
//! host-global libairptp grandmaster `clock_id` (injected via
//! `Connection::set_ptp_clock_id`) on the shared `CLOCK_MONOTONIC` timeline, so
//! the receivers stay coincident — the standalone spike proved this shape works
//! on real Yamaha + Pioneer hardware.
//!
//! Capture is the same anchor-monitor source the sendspin per-device path uses
//! (48 kHz / S16 / stereo); `LiveAudioDecoder` resamples 48k→44.1k internally.
#![allow(dead_code)] // wired into routing/sync_group/mod.rs in the same phase

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use airplay_client::{Connection, LiveAudioDecoder, LiveFrameSender, LivePcmFrame};
use airplay_core::codec::{AudioFormat, SampleRate};
use airplay_core::device::{Device, DeviceId};
use airplay_core::features::Features;
use airplay_core::stream::{PtpMode, StreamConfig, TimingProtocol};
use tokio::sync::{mpsc, oneshot, Notify};

use crate::outputs::ap2::probe::{probe, Ap2Reach};
use crate::outputs::ap2::ptp::SharedAp2Ptp;
use crate::outputs::ap2::volume::{Ap2Command, SharedAp2Control, AP2_CMD_DEPTH};
use crate::routing::sync_settings::SharedSyncSettings;
use crate::util::locks::LockRecover;

const AP2_PORT: u16 = 7000;

/// Per-attempt timeout for AP2 connect/pair — a hung receiver must not stall the
/// sequential connect loop (blocking teardown → leaking sender SCHED_FIFO threads).
const AP2_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
/// Timeout for SETUP/RECORD and for starting the live stream.
const AP2_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Fresh whole-connect attempts before giving up — the initial cold/stale session
/// often fails once (events/RECORD timeout, M2 re-pair) then succeeds clean.
const AP2_CONNECT_ATTEMPTS: usize = 2;

/// The AP2 realtime stream rate (matches the ALAC magic cookie). We capture at
/// this rate so PipeWire resamples 48k→44.1k in-graph (on its own RT thread),
/// leaving the sender's decode path an identity copy — critical on a weak Pi,
/// where resampling inside the producer starved the RT sender thread and caused
/// the receivers' render buffer to underrun (silence).
const AP2_RATE: u32 = 44_100;

/// Depth of the capture→sender feed channel (`LiveAudioDecoder` input), in captured
/// chunks. The old value (16 ≈ a few hundred ms) let a late `run_streamer` (the
/// vendored producer, still a tokio task) overflow it → dropping `try_send` lost PCM
/// upstream of the streamer's buffer = the live-path silence. A deep channel lets the
/// producer, when it does run, pull a big batch and get ahead — the same "decode
/// ahead, never starve" behaviour that makes the file-path spike audible.
const AP2_FEED_FRAMES: usize = 128;

/// Render delay (ms): shifts the PT=87 anchor into the future so the receiver buffers
/// this much audio before playing. **Default 0** — the anchor says "play now", which
/// the target receivers handle; every ms here is latency the whole system pays for.
///
/// Per-output and live-tunable (routing/sync_settings.rs). Raise it for a receiver that goes
/// *silent* rather than merely early: that is the signature of packets arriving past
/// their play deadline, which a receiver drops rather than plays late.
pub const AP2_RENDER_DELAY_MS: u32 = 0;

/// Upper bound for the per-output render delay: stays inside the negotiated
/// `latency_max` (88200 frames ≈ 2 s at 44.1 kHz) so the delay fits the
/// receiver's buffer. There is deliberately **no** lower bound — a small delay
/// is a legitimate thing to ask for (it's the whole point of tuning this knob
/// down), it just risks dropouts on a jittery sender, which the UI marks red
/// rather than forbidding.
pub const AP2_RENDER_DELAY_MAX_MS: u16 = 2000;

/// ALAC magic cookie for the realtime default format (44100 Hz / 16-bit / stereo,
/// 352 frames/packet), sent as the SETUP phase-2 ASC so the receiver can decode.
/// Deterministic for that format — this is exactly the blob the standalone spike
/// sent and both receivers accepted.
pub(crate) const ALAC_MAGIC_COOKIE: [u8; 24] = [0, 0, 1, 96, 0, 16, 40, 10, 14, 2, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 172, 68];

/// ALAC magic cookie for a given sample `rate`: the base cookie with its trailing
/// 4 bytes (the sample rate, big-endian) rewritten. `ALAC_MAGIC_COOKIE` is the
/// 44100 case (`…,172,68` = 0x0000AC44); 48000 = 0x0000BB80 = `…,187,128`.
pub(crate) fn alac_cookie(rate: u32) -> [u8; 24] {
    let mut c = ALAC_MAGIC_COOKIE;
    c[20..24].copy_from_slice(&rate.to_be_bytes());
    c
}

/// AP2 realtime `StreamConfig` at `rate` — ALAC/16-bit/stereo, PTP master, ~500 ms
/// .. 2 s receiver render buffer, with the matching ALAC cookie. `sample_rate`
/// drives the SETUP `audioFormat` bit (`airplay_format_value`), which must agree
/// with the cookie's rate.
pub(crate) fn ap2_stream_config(rate: u32) -> StreamConfig {
    // ALAC/16/2, 352 frames/packet from Default; only the rate is ours to pick.
    let audio_format =
        AudioFormat { sample_rate: if rate >= 48_000 { SampleRate::Hz48000 } else { SampleRate::Hz44100 }, ..Default::default() };
    StreamConfig {
        timing_protocol: TimingProtocol::Ptp,
        ptp_mode: PtpMode::Master, // sender is the (external) grandmaster reference
        audio_format,
        asc: Some(alac_cookie(rate).to_vec()),
        latency_min: 22050,
        latency_max: 88200,
        ..Default::default()
    }
}

/// Why a receiver connection failed — `at_setup` distinguishes a SETUP rejection
/// (rate-relevant: a receiver refusing 48 kHz) from a pairing/connect failure
/// (transient, e.g. M2). Used to decide whether to cache a 48 kHz→44.1 kHz downgrade.
struct ConnectFail {
    at_setup: bool,
    msg: String,
}

/// How long [`Ap2ServerHandle::shutdown`] waits for the task to TEARDOWN **all** its
/// receivers before giving up, so a powered-off receiver cannot stall process exit past
/// the container's stop-grace (which would SIGKILL us and lose the TEARDOWNs that *did*
/// have somewhere to go).
///
/// This is the group-wide budget; [`AP2_RELEASE_TIMEOUT`] bounds each receiver within it.
const AP2_TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Per-connection budget for releasing one receiver in [`teardown`]: FLUSH + TEARDOWN +
/// close. Deliberately **smaller than [`AP2_TEARDOWN_TIMEOUT`]**, which is the budget for
/// the *whole* group: teardown is sequential, so a single unresponsive receiver must not
/// consume the entire allowance and leave its groupmates un-torn-down on process exit —
/// that would strand exactly the stale sessions this is meant to release. At 1 s, three
/// receivers still fit inside the group budget, and a responsive one answers in ms.
const AP2_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a freshly-connected receiver gets to answer the post-connect
/// `GET_PARAMETER` volume read. Deliberately short: the answer is only a UI nicety
/// (an unknown level is reported honestly), while the wait happens at the one point in
/// the group task's life where the device is already registered for commands but its
/// command channel is not yet being drained.
const AP2_VOLUME_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How often each connected receiver gets a `POST /feedback` on its RTSP session — the
/// keepalive every real AirPlay-2 sender sends, at the ~2 s cadence the vendored client
/// documents. Both test receivers ask for it in their `GET /info` (`keepAliveLowPower`
/// and `keepAliveSendStatsAsBody` are both true), and we sent none at all until now.
///
/// It earns its place twice. It is the keepalive, and it is the **only** thing that
/// notices a session dying under us: the RTSP socket is otherwise write-only after
/// RECORD, so a receiver that tore the session down left the output green in the UI and
/// silent in the room. The liveness probe can't see it either — that opens its own
/// connection, so a receiver whose AirTunes is perfectly healthy but has dropped *our*
/// session answers it happily.
const AP2_FEEDBACK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Consecutive failed feedback round-trips before we treat a member's session as dead.
/// Two, not one: a single failure is a lost packet or a busy receiver, and the cost of
/// being wrong is an audible reconnect.
const AP2_FEEDBACK_FAILS: u32 = 2;

/// A chunk whose largest absolute sample exceeds this counts as audible (≈ −66 dBFS).
/// Above dither, below anything a person would call sound; an idle anchor captures
/// exact zeros.
const AUDIBLE_PEAK: u16 = 16;

/// How long a feed has to have been silent for audio on it to count as *resuming* —
/// the moment the resume refresh looks at a session's age. Long enough that the gap
/// between two tracks never qualifies, so a playlist is not interrupted mid-way.
const RESUME_AFTER_SILENCE: Duration = Duration::from_secs(15);

/// How often a group checks its sessions against the refresh rules. The idle rule is
/// measured in minutes, so this only bounds how late it fires; the resume rule does
/// not wait for it (the relay wakes the task directly).
const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// After a member was left without a session, how long until the next try: its first
/// connect failed, or a refresh or rebuild could not bring it back. Needed because
/// nothing else would: a member without a session is no longer streamed to, so neither
/// the keepalive nor the PTP watchdog looks at it, and the reconciler sees the group's
/// membership unchanged. On 2026-12-20 the Pioneer refused both first attempts while it
/// was still booting after a power cycle, answered 37 s later, and stayed linked but
/// silent until it was relinked by hand.
const REFRESH_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// Bounds for the `GET /info` round-trip a refresh does first.
const REFRESH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the relay has seen on one receiver's feed since its session started, for the
/// refresh rules. Written on the RT relay thread, read by the group task, so atomics
/// only — no lock, no allocation.
///
/// Times are milliseconds on the group's own clock ([`Feeds::now_ms`]).
struct FeedActivity {
    /// When this session's feed was registered, i.e. when the session started.
    started_ms: u64,
    /// The last audible chunk; `started_ms` until there has been one, so silence is
    /// counted from the start of the session.
    audible_ms: AtomicU64,
    /// Audio came back after at least [`RESUME_AFTER_SILENCE`]; cleared when the task
    /// has looked at it.
    resumed: AtomicBool,
}

impl FeedActivity {
    fn new(now_ms: u64) -> Self {
        Self { started_ms: now_ms, audible_ms: AtomicU64::new(now_ms), resumed: AtomicBool::new(false) }
    }

    /// Record an audible chunk at `now_ms`. Returns true when it ends a silence of at
    /// least [`RESUME_AFTER_SILENCE`] — the caller then wakes the group task.
    fn note_audible(&self, now_ms: u64) -> bool {
        let prev = self.audible_ms.swap(now_ms, Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= RESUME_AFTER_SILENCE.as_millis() as u64 {
            self.resumed.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }
}

/// One receiver's live PCM feed as the relay fans to it.
struct Feed {
    name: String,
    sender: LiveFrameSender,
    activity: Arc<FeedActivity>,
}

/// A group's receiver feeds, shared by the relay thread (which writes PCM into them and
/// notes what it saw) and the group task (which registers them and reads the notes).
#[derive(Clone)]
struct Feeds {
    list: Arc<Mutex<Vec<Feed>>>,
    /// Zero of the group's clock for [`FeedActivity`] times.
    epoch: Instant,
    /// Woken by the relay when audio resumes on any feed.
    resumed: Arc<Notify>,
}

impl Feeds {
    fn new() -> Self {
        Self { list: Arc::new(Mutex::new(Vec::new())), epoch: Instant::now(), resumed: Arc::new(Notify::new()) }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn register(&self, name: &str, sender: LiveFrameSender) {
        let activity = Arc::new(FeedActivity::new(self.now_ms()));
        self.list.lock().unwrap().push(Feed { name: name.to_string(), sender, activity });
    }

    fn remove(&self, name: &str) {
        self.list.lock().unwrap().retain(|f| f.name != name);
    }

    /// The refresh each feed is due for under these settings (in ms; 0 = rule off),
    /// clearing the resume notes it has now consumed. Returns only the feeds due one.
    ///
    /// `watched` names the receivers a refresh is never applied to: those whose broken
    /// session another signal already detects (see [`refresh_sessions`]). Their resume
    /// notes are consumed all the same, so one cannot fire later on a stale note.
    fn due_refreshes(&self, now_ms: u64, idle_ms: u64, max_age_ms: u64, watched: impl Fn(&str) -> bool) -> Vec<(String, Refresh)> {
        let list = self.list.lock().unwrap();
        list.iter()
            .filter_map(|f| {
                let resumed = f.activity.resumed.swap(false, Ordering::Relaxed);
                if watched(&f.name) {
                    return None;
                }
                let audible_ms = f.activity.audible_ms.load(Ordering::Relaxed);
                refresh_due(now_ms, f.activity.started_ms, audible_ms, resumed, idle_ms, max_age_ms).map(|r| (f.name.clone(), r))
            })
            .collect()
    }
}

/// Why a session is rebuilt although nothing reported it broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// It has carried only silence for the idle limit: rebuild it while nobody can hear.
    Idle,
    /// Audio just resumed on a session older than the age limit: rebuild it before the
    /// music depends on it.
    Resume,
}

/// The refresh rules, given one feed's activity (ms on the group clock) and the limits
/// in ms (0 = that rule is off).
///
/// Both exist because a receiver can hold a long-lived session that every health signal
/// calls fine and still render nothing when real audio finally arrives (a Yamaha WX-021,
/// 2026-11-28: a session days old and silent until then; a fresh session played at
/// once). The idle rule keeps a silent session young, so music after a long pause starts
/// with no rebuild in its way. The resume rule covers a pause too short for that to have
/// happened, at the cost of one rebuild at the start of the music.
fn refresh_due(now_ms: u64, started_ms: u64, audible_ms: u64, resumed: bool, idle_ms: u64, max_age_ms: u64) -> Option<Refresh> {
    if resumed && max_age_ms > 0 && now_ms.saturating_sub(started_ms) >= max_age_ms {
        return Some(Refresh::Resume);
    }
    if idle_ms > 0 && now_ms.saturating_sub(audible_ms) >= idle_ms {
        return Some(Refresh::Idle);
    }
    None
}

/// A running group's AP2 senders. Dropping it signals the task to stop + TEARDOWN
/// every receiver session (mirrors `SendspinServerHandle`: drop = tear down), and
/// drops the capture handle — which closes the capture channel so the RT relay
/// thread exits.
///
/// Drop alone is fire-and-forget: the TEARDOWNs happen in the spawned task, which
/// is fine mid-run (the runtime keeps turning) but NOT on process exit, where
/// nothing polls it again. Use [`Self::shutdown`] there to actually wait for them.
pub struct Ap2ServerHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Owned here (not by the relay thread) so dropping this handle closes the
    /// capture channel → the relay's `blocking_recv` returns `None` → the relay
    /// thread exits. `Option` only so [`Self::shutdown`] can close it *before*
    /// awaiting the TEARDOWNs rather than after.
    capture: Option<crate::pw::capture::CaptureHandle>,
    /// The RT relay thread; exits on its own once `capture` closes the channel.
    _relay: std::thread::JoinHandle<()>,
}

impl Ap2ServerHandle {
    /// Graceful stop: signal the task and **wait** (bounded by
    /// [`AP2_TEARDOWN_TIMEOUT`]) for it to TEARDOWN every receiver session, so a
    /// receiver releases its single AirPlay session now instead of holding a stale
    /// one until it times out — which is what makes the next start's first connect
    /// fail ("Pairing error M2" / cold RECORD) and keeps the receiver's AirPlay
    /// input busy for phones. Only worth calling on process exit; mid-run a plain
    /// drop is enough (the runtime still polls the task).
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        // Close the capture NOW so the RT relay stops feeding senders while their
        // connections tear down (the task owns those and does the RTSP work).
        drop(self.capture.take());
        if let Some(task) = self.task.take() {
            if tokio::time::timeout(AP2_TEARDOWN_TIMEOUT, task).await.is_err() {
                tracing::warn!("AP2 group: TEARDOWN did not finish within {:?}; exiting anyway", AP2_TEARDOWN_TIMEOUT);
            }
        }
    }
}

impl Drop for Ap2ServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(()); // task's select! wakes → disconnects receivers
        }
        // `capture` then drops (field order) → capture channel closes → relay exits.
    }
}

/// Construct a minimal receiver `Device` for a discovered AP2 endpoint. The
/// features string is a fixed sender-side value proven to select the
/// transient-pairing + realtime + PTP path on real receivers (the discovered
/// per-device features aren't needed for this path).
pub(crate) fn build_device(ip: IpAddr) -> Device {
    Device {
        id: DeviceId([0; 6]),
        name: "AirPlay2".to_string(),
        model: String::new(),
        manufacturer: None,
        serial_number: None,
        addresses: vec![ip],
        port: AP2_PORT,
        features: Features::from_txt_value("0x4A7FCA00,0x3C354BD0").unwrap_or(Features(0)),
        required_sender_features: None,
        public_key: None,
        source_version: Default::default(),
        firmware_version: None,
        os_version: None,
        protocol_version: None,
        requires_password: false,
        status_flags: 0,
        access_control: None,
        pairing_identity: None,
        system_pairing_identity: None,
        bluetooth_address: None,
        homekit_home_id: None,
        group_id: None,
        is_group_leader: false,
        group_public_name: None,
        group_contains_discoverable_leader: false,
        home_group_id: None,
        household_id: None,
        parent_group_id: None,
        parent_group_contains_discoverable_leader: false,
        tight_sync_id: None,
        raop_port: None,
        raop_encryption_types: None,
        raop_codecs: None,
        raop_transport: None,
        raop_metadata_types: None,
        raop_digest_auth: false,
        vodka_version: None,
    }
}

/// Connect + pair + SETUP + RECORD + start a live realtime-ALAC stream to one
/// receiver at `rate` Hz, **retrying a fresh connect** on a transient failure.
///
/// The least time between releasing a receiver's session and opening its next one.
///
/// A receiver's AirPlay stack frees a session on its own schedule, and a new session
/// that arrives first can wedge it: on 2026-12-19 unlinking and relinking the Pioneer
/// VSX-934 within 0.7 s opened two sessions back to back, and from then on its port
/// 7000 accepted connections but never answered again — not even `GET /info` — until
/// it was unplugged (an eISCP power cycle does not restart its network module). A short
/// wait costs a rapid relink or a resync a few seconds and nothing else.
const AP2_RECONNECT_GAP: Duration = Duration::from_secs(3);

/// When each receiver's last session was released, by node name.
fn released_at() -> &'static Mutex<HashMap<String, Instant>> {
    static RELEASED: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> = std::sync::OnceLock::new();
    RELEASED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record that `node_name`'s session was just released (TEARDOWN sent or given up on).
fn note_released(node_name: &str) {
    released_at().lock().unwrap_or_else(|e| e.into_inner()).insert(node_name.to_string(), Instant::now());
}

/// How much longer a connect must wait so it starts at least `gap` after the release.
fn remaining_gap(released: Option<Instant>, now: Instant, gap: Duration) -> Option<Duration> {
    let wait = gap.checked_sub(now.saturating_duration_since(released?))?;
    (!wait.is_zero()).then_some(wait)
}

/// The killer case is the "initial session": a cold receiver (or one whose prior
/// RTSP session hasn't been released) times out pairing/events/RECORD on the first
/// try and, on the second — clean — attempt, connects fine. So we try up to
/// [`AP2_CONNECT_ATTEMPTS`] fresh whole-connects with a short backoff. Only if
/// EVERY attempt fails at SETUP/RECORD (`at_setup`) does the caller treat it as a
/// real 48 kHz rejection and cache a 44.1 kHz downgrade — a single transient RECORD
/// timeout no longer masquerades as a rate rejection.
async fn connect_one(
    node_name: &str,
    ip: IpAddr,
    clock_id: u64,
    render_delay_ms: u32,
    rate: u32,
    feeds: &Feeds,
) -> Result<(Connection, mpsc::Receiver<f32>), ConnectFail> {
    let released = released_at().lock().unwrap_or_else(|e| e.into_inner()).get(node_name).copied();
    if let Some(wait) = remaining_gap(released, Instant::now(), AP2_RECONNECT_GAP) {
        tracing::info!("AP2: waiting {} ms before connecting to '{node_name}' ({ip}) — its last session closed just now", wait.as_millis());
        tokio::time::sleep(wait).await;
    }
    let mut last: Option<ConnectFail> = None;
    for attempt in 0..AP2_CONNECT_ATTEMPTS {
        if attempt > 0 {
            // Fresh retry: a short backoff lets the receiver release its prior
            // session (the "Pairing error M2" / cold-RECORD races) before we build a
            // brand-new session.
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            tracing::info!("AP2: retrying connect to '{node_name}' ({ip}) — attempt {}/{}", attempt + 1, AP2_CONNECT_ATTEMPTS);
        }
        match try_connect_once(node_name, ip, clock_id, render_delay_ms, rate, feeds).await {
            Ok(ok) => return Ok(ok),
            Err(fail) => {
                tracing::warn!(
                    "AP2: connect attempt {}/{} to '{node_name}' ({ip}) failed: {}",
                    attempt + 1,
                    AP2_CONNECT_ATTEMPTS,
                    fail.msg
                );
                last = Some(fail);
            }
        }
    }
    Err(last.expect("at least one attempt ran"))
}

/// One connect attempt (a fresh RTSP session). Every network step is time-bounded
/// so a hung receiver can't stall the sequential connect loop (which would block
/// group teardown and leak the sender's SCHED_FIFO threads). On a start-streaming
/// failure it removes the just-registered feed so a retry doesn't double-register.
async fn try_connect_once(
    node_name: &str,
    ip: IpAddr,
    clock_id: u64,
    render_delay_ms: u32,
    rate: u32,
    feeds: &Feeds,
) -> Result<(Connection, mpsc::Receiver<f32>), ConnectFail> {
    let device = build_device(ip);
    let config = ap2_stream_config(rate);
    // connect_auto: pair-verify if a stored identity exists, else transient (3939).
    let mut conn = match tokio::time::timeout(AP2_CONNECT_TIMEOUT, Connection::connect_auto(device, config, "3939")).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return Err(ConnectFail { at_setup: false, msg: format!("connect/pair failed: {e}") }),
        Err(_) => return Err(ConnectFail { at_setup: false, msg: "connect/pair timed out".into() }),
    };
    // Inject the daemon's grandmaster clock id BEFORE setup so PT=87 carries it.
    conn.set_ptp_clock_id(clock_id);
    // The receiver's OWN volume is authoritative (outputs/ap2/volume.rs): never impose one on
    // connect. Suppress the vendored client's default connect-time volume push, which
    // otherwise forces 0 dB = MAX — blasting a powerful AVR and clobbering the level
    // `get_volume()` reads back below. User intent is re-applied post-connect via the
    // control's command channel (`register`), not here.
    conn.set_send_volume_on_start(false);
    // Render buffer (anchor shifted into the future) — applied by start_streaming_live.
    conn.set_render_delay_ms(render_delay_ms);
    // SETUP now also fails on a bad RECORD (the receiver never acknowledged the
    // session → it wouldn't render); `at_setup` so a PERSISTENT failure (all attempts)
    // is read as a 48 kHz rejection, while a transient RECORD timeout just retries.
    match tokio::time::timeout(AP2_SETUP_TIMEOUT, conn.setup()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            abandon(&mut conn, node_name).await;
            return Err(ConnectFail { at_setup: true, msg: format!("SETUP/RECORD failed: {e}") });
        }
        Err(_) => {
            abandon(&mut conn, node_name).await;
            return Err(ConnectFail { at_setup: false, msg: "SETUP timed out".into() });
        }
    }
    // Live PCM feed at the group's capture rate (PipeWire resampled the anchor to
    // `rate` in-graph). Register it BEFORE starting so the capture-forward loop fills
    // the decoder during start_live's prefill (else it starts starved).
    let (sender, decoder) = LiveAudioDecoder::create_pair(rate, crate::pw::capture::CHANNELS as u8, AP2_FEED_FRAMES);
    feeds.register(node_name, sender);
    // start_streaming_live spawns the RT sender + producer threads. On failure: stop
    // the connection (join those threads, bounded) AND drop the feed we just
    // registered, so a retry starts clean (no orphaned/duplicate sender).
    let start = tokio::time::timeout(AP2_SETUP_TIMEOUT, conn.start_streaming_live(decoder)).await;
    if !matches!(start, Ok(Ok(()))) {
        feeds.remove(node_name);
        // `stop()` is a FLUSH — it stops the audio but leaves the RTSP session open, so
        // the full release below is what lets the next attempt start clean.
        let _ = tokio::time::timeout(AP2_SETUP_TIMEOUT, conn.stop()).await;
        abandon(&mut conn, node_name).await;
        return Err(match start {
            Ok(Err(e)) => ConnectFail { at_setup: true, msg: format!("start_streaming_live failed: {e}") },
            _ => ConnectFail { at_setup: false, msg: "start_streaming_live timed out".into() },
        });
    }
    // Device→UI volume feedback (best-effort; reverse event channel).
    let volume_rx = conn.volume_events();
    Ok((conn, volume_rx))
}

/// Release a connection we are giving up on: TEARDOWN the receiver's session and abort
/// the tasks `setup()` started, bounded so an unresponsive receiver can't stall the
/// connect loop.
///
/// **Why a failed attempt must still clean up.** The vendored `Connection` has **no
/// `Drop` impl**, and the two obvious calls are not interchangeable: `stop()` sends a
/// FLUSH (audio stops, session stays), and only `disconnect()` sends TEARDOWN. Dropping
/// the value therefore tells the receiver *nothing* and detaches — rather than aborts —
/// the `events_task`, `timing_task`, `ptp_master_sync_task` and timing server that
/// `setup()` spawned. All of those exist before the RECORD step, so they outlive exactly
/// the failures we see most.
///
/// The receiver-side half of that is the interesting one, and this project already knew
/// the mechanism from the other direction: [`Ap2ServerHandle::shutdown`] exists so a
/// receiver "releases its single AirPlay session now instead of holding a stale one until
/// it times out — which is what makes the next start's first connect fail". An abandoned
/// *failed* attempt did precisely what that comment warns about, so retry N+1 met a
/// receiver still holding the session from retry N: its event port doesn't accept and
/// RECORD times out, which fails, which abandons another session. That is a
/// self-sustaining loop that ends only when the receiver's own session timeout expires —
/// and it is the most likely explanation for "this receiver always needs a few attempts
/// before it works". Observed against the Pioneer VSX-934 on 2026-08-12 (`Events port …
/// connect timed out after 3s` → `RECORD timed out`) on a unit that answered `GET /info`
/// in ~4 ms throughout, i.e. a perfectly healthy receiver.
async fn abandon(conn: &mut Connection, node_name: &str) {
    if tokio::time::timeout(AP2_TEARDOWN_TIMEOUT, conn.disconnect()).await.is_err() {
        tracing::warn!(
            "AP2: '{node_name}' did not acknowledge TEARDOWN within {:?} after a failed connect; \
             its session may stay busy until the receiver times it out",
            AP2_TEARDOWN_TIMEOUT
        );
    }
    note_released(node_name);
}

/// Apply one control command to whichever of this group's connections it names,
/// returning `Some((node_name, reason))` when the command asks for a **reconnect** —
/// which the caller performs, because it owns the connect path and its retries.
///
/// Shared by the two places that drain the command channel — the connect loop and the
/// steady-state loop — because the channel MUST be drained in both. A command for a
/// member that isn't connected (yet, or at all) is silently ignored: `Ap2Control`
/// keeps the desired state and `register` re-applies it on the next connect.
async fn apply_command(conns: &mut [(String, Connection)], cmd: Ap2Command) -> Option<(String, String)> {
    match cmd {
        Ap2Command::SetVolume { node_name, volume } => {
            if let Some((_, conn)) = conns.iter_mut().find(|(n, _)| *n == node_name) {
                if let Err(e) = conn.set_volume(volume).await {
                    tracing::warn!("AP2: set_volume for '{node_name}' failed: {e}");
                }
            }
        }
        Ap2Command::SetRenderDelay { node_name, ms } => {
            // Live anchor-offset change — no reconnect (that churn could leave the
            // receiver silent). The streamer picks it up on the next packet.
            if let Some((_, conn)) = conns.iter_mut().find(|(n, _)| *n == node_name) {
                conn.set_render_delay_live(u32::from(ms)).await;
                tracing::info!("AP2: '{node_name}' render delay set live to {ms}ms");
            }
        }
        // Handled by the caller, not here: rebuilding a session needs the connect
        // path, the member's address and the PTP service, and it must be able to
        // *replace* an entry in `conns` rather than borrow one out of it.
        Ap2Command::Reconnect { node_name, reason } => return Some((node_name, reason)),
    }
    None
}

/// Send one keepalive round — a `POST /feedback` per connected receiver — and return the
/// members whose session has now failed [`AP2_FEEDBACK_FAILS`] round-trips in a row.
///
/// Sequential, like every other RTSP write in this task, because the task owns the
/// `Connection`s. Each call is bounded inside the vendored client (2 s), and a *timeout*
/// there is deliberately reported as success by `send_feedback` — only a transport
/// failure counts here, which is the case that means "this session is gone".
///
/// A round is therefore worst-case 2 s per member, during which the task is not draining
/// `cmd_rx` — the same trade the connect loop and the inline reconnect already make, and
/// what `Ap2Control::try_queue` is lossy-not-fatal for. A responsive receiver answers in
/// milliseconds, so the window only opens when something is already wrong.
async fn feedback_round(conns: &mut [(String, Connection)], fails: &mut HashMap<String, u32>) -> Vec<String> {
    let mut dead = Vec::new();
    for (name, conn) in conns.iter_mut() {
        match conn.send_feedback().await {
            Ok(()) => {
                fails.remove(name);
            }
            Err(e) => {
                let n = fails.entry(name.clone()).or_insert(0);
                *n += 1;
                tracing::debug!("AP2: keepalive to '{name}' failed ({n}/{AP2_FEEDBACK_FAILS}): {e}");
                if *n >= AP2_FEEDBACK_FAILS {
                    fails.remove(name);
                    dead.push(name.clone());
                }
            }
        }
    }
    dead
}

/// What a running group task needs in order to (re)build one member's session on its
/// own — i.e. everything the initial connect loop had in scope.
///
/// Bundled into a struct because it is threaded through three functions and the
/// alternative is a nine-argument signature repeated three times.
struct MemberCtx {
    /// The group's members as `start` was given them: node name, receiver IP, and its
    /// per-output render delay. A reconnect looks its target up here, so a receiver
    /// that isn't a member of this group cannot be dialed by it.
    members: Vec<(String, IpAddr, Option<u16>)>,
    rate: u32,
    clock_id: u64,
    feeds: Feeds,
    control: SharedAp2Control,
    /// The host-global grandmaster, so a reconnect can re-arm the receiver's PTP peer
    /// (see [`reconnect_member`]).
    ptp: SharedAp2Ptp,
    /// Handed to `Ap2Control::register` for each attached member.
    cmd_tx: mpsc::Sender<Ap2Command>,
}

impl MemberCtx {
    /// One member's `(receiver IP, render delay in ms)`, or `None` when this group has no
    /// such member — which is how a request naming an output that belongs to a *different*
    /// group is refused rather than dialed.
    fn member(&self, name: &str) -> Option<(IpAddr, u32)> {
        self.members.iter().find(|(n, _, _)| n == name).map(|(_, ip, delay)| (*ip, u32::from(delay.unwrap_or(AP2_RENDER_DELAY_MS as u16))))
    }
}

/// Take a freshly-connected receiver into the group: clear its fault note, publish its
/// capture rate for announcement overlays, register its command channel, read back the
/// level it is actually playing at, and start its volume forwarder.
///
/// Shared by the initial connect loop and [`reconnect_member`] so a *reconnected*
/// receiver ends up in exactly the state a first connect leaves it in — the thing that
/// is easy to get wrong when a second code path grows next to the first.
async fn attach_member(
    ctx: &MemberCtx,
    name: &str,
    mut conn: Connection,
    mut volume_rx: mpsc::Receiver<f32>,
    conns: &mut Vec<(String, Connection)>,
    fwd_tasks: &mut Vec<(String, tokio::task::JoinHandle<()>)>,
) {
    match ctx.member(name) {
        Some((ip, render_delay_ms)) => {
            tracing::info!("AP2: streaming to '{name}' ({ip}) @ {}Hz render_delay={render_delay_ms}ms", ctx.rate)
        }
        None => tracing::info!("AP2: streaming to '{name}' @ {}Hz", ctx.rate),
    }
    // It works — drop any stale "why isn't this playing" note the UI is still showing
    // from an earlier failure.
    crate::outputs::ap2::health::Ap2Health::global().clear(name);
    // Publish this output's capture rate so announcement overlays are rate-matched to
    // it (overlay_mixer resamples the 48 kHz clip).
    crate::outputs::overlay_mixer::OverlayMixer::global().set_output_rate(name, ctx.rate);
    // Register the command channel (does NOT push a volume unless the user set one —
    // the device's own volume is authoritative).
    ctx.control.lock().await.register(name.to_string(), ctx.cmd_tx.clone());
    // READ the receiver's current volume so the UI reflects the real level (what the
    // user set on the device) rather than a made-up one. If the receiver doesn't answer
    // GET_PARAMETER, leave it unknown (the UI shows no/zero level — honest).
    //
    // **Bounded**, because this sits between `register` (the device is now in
    // `Ap2Control::senders`) and the loop that drains its command channel. An unbounded
    // wait here is the worst possible place for one: the device looks live to every
    // writer while nothing consumes what they write. A wedged receiver — TCP
    // established, RTSP silent — parked this indefinitely and took the daemon's whole UI
    // down with it (see docs/live-instance-debugging.md). A receiver that cannot answer
    // a volume read in this long simply has an unknown level.
    match tokio::time::timeout(AP2_VOLUME_READ_TIMEOUT, conn.get_volume()).await.unwrap_or(None) {
        Some(v) => {
            tracing::info!("AP2: '{name}' reported volume {:.0}%", v * 100.0);
            ctx.control.lock().await.note_reported_volume(name, v);
        }
        None => tracing::debug!("AP2: '{name}' did not report a volume (GET_PARAMETER unsupported); UI shows it as unknown"),
    }
    // Forward this receiver's reported volume into the control so the UI reflects a
    // change made on the device itself.
    let control_fwd = ctx.control.clone();
    let name_fwd = name.to_string();
    fwd_tasks.push((
        name.to_string(),
        tokio::spawn(async move {
            while let Some(vol) = volume_rx.recv().await {
                control_fwd.lock().await.note_reported_volume(&name_fwd, vol);
            }
        }),
    ));
    conns.push((name.to_string(), conn));
}

/// Release one member's session and stop feeding it, leaving the rest of the group
/// alone. The inverse of [`attach_member`], and the first half of a reconnect.
///
/// Order matters: the audio feed goes **first** so the RT relay stops handing PCM to a
/// connection that is about to be torn down, then the RTSP release, then the control
/// registration (so nothing can queue a command for a connection that no longer
/// exists). The release is bounded for the same reason [`teardown`] bounds it — an
/// unresponsive receiver must not hold the group task hostage.
async fn detach_member(
    ctx: &MemberCtx,
    name: &str,
    conns: &mut Vec<(String, Connection)>,
    fwd_tasks: &mut Vec<(String, tokio::task::JoinHandle<()>)>,
) {
    ctx.feeds.remove(name);
    for (_, t) in fwd_tasks.iter().filter(|(n, _)| n == name) {
        t.abort();
    }
    fwd_tasks.retain(|(n, _)| n != name);
    if let Some(pos) = conns.iter().position(|(n, _)| n == name) {
        let (_, mut c) = conns.remove(pos);
        // `disconnect` alone, not `stop` first. `disconnect` releases everything local —
        // sender and producer threads, the control socket, timing and PTP tasks — before
        // its TEARDOWN goes out, so a receiver that does not answer can only cut short
        // the TEARDOWN. `stop` ends in a FLUSH round trip, and a receiver that let it run
        // out the budget (a Yamaha WX-021 does, on every refresh) left `disconnect`
        // unreached: `Connection` has no `Drop` that stops its sender, so each rebuild
        // kept one `rt-sender` thread and its UDP sockets alive. 121 refreshes exhausted
        // the daemon's 1024 descriptors and took the API down (2026-12-08).
        let released = tokio::time::timeout(AP2_RELEASE_TIMEOUT, c.disconnect()).await;
        if released.is_err() {
            tracing::warn!(
                "AP2: '{name}' did not complete TEARDOWN within {:?} while being reconnected; \
                 closing its socket anyway (its session may stay busy until the receiver times it out)",
                AP2_RELEASE_TIMEOUT
            );
        }
        // `c` drops here either way, closing the RTSP socket.
        note_released(name);
    }
    ctx.control.lock().await.unregister(name);
    crate::outputs::overlay_mixer::OverlayMixer::global().clear_output_rate(name);
}

/// Rebuild one member's session in place: release it, re-arm its PTP peer, connect
/// again. Its groupmates are never touched — same anchor, same relay, same clock — so
/// the blast radius is one speaker instead of the whole group (let alone the add-on).
///
/// **Why the PTP peer is removed and re-added.** The receiver slaves to our host-global
/// grandmaster, and the failure this recovers from is precisely that it stopped
/// following it. `airptp_peer_remove` + `airptp_peer_add` restarts the
/// Announce/Sync/Follow_Up sequence toward that address from scratch, which is the only
/// lever the sender has on the receiver's clock; a fresh RTSP session alone would hand
/// the same unlocked clock a new set of PT=87 anchors to ignore.
///
/// Returns whether the receiver is streaming again. On failure the fault is published
/// to [`crate::outputs::ap2::health`], so the UI says why, and the caller's watchdog can
/// try again after its cooldown.
async fn reconnect_member(
    ctx: &MemberCtx,
    name: &str,
    reason: &str,
    conns: &mut Vec<(String, Connection)>,
    fwd_tasks: &mut Vec<(String, tokio::task::JoinHandle<()>)>,
) -> bool {
    let Some((ip, render_delay_ms)) = ctx.member(name) else {
        tracing::warn!("AP2: asked to reconnect '{name}', which is not a member of this group — ignoring");
        return false;
    };
    tracing::info!("AP2: rebuilding '{name}' ({ip})'s session — {reason}. Its groupmates keep streaming.");
    detach_member(ctx, name, conns, fwd_tasks).await;
    let addr = ip.to_string();
    ctx.ptp.remove_peer(&addr);
    if let Err(e) = ctx.ptp.add_peer(&addr) {
        // Not fatal: the grandmaster is still running and the receiver may re-lock from
        // the Announce it hears anyway. Worth a line, because a peer that cannot be
        // re-added means the recovery is only half done.
        tracing::warn!("AP2: could not re-arm the PTP peer for '{name}' ({addr}): {e}");
    }
    match connect_one(name, ip, ctx.clock_id, render_delay_ms, ctx.rate, &ctx.feeds).await {
        Ok((conn, volume_rx)) => {
            attach_member(ctx, name, conn, volume_rx, conns, fwd_tasks).await;
            true
        }
        Err(fail) => {
            tracing::warn!("AP2: could not rebuild '{name}' ({ip}) @ {}Hz: {}", ctx.rate, fail.msg);
            crate::outputs::ap2::health::Ap2Health::global().set(name, format!("Reconnect failed ({reason}): {}", fail.msg));
            false
        }
    }
}

/// The members to retry from the start: those whose first connect failed, as if their
/// last try was at `now`.
fn stranded_from_start(failed: Vec<String>, now: Instant) -> HashMap<String, Instant> {
    failed.into_iter().map(|n| (n, now)).collect()
}

/// The stranded members due for another try at `now`.
fn retries_due(stranded: &HashMap<String, Instant>, now: Instant) -> Vec<String> {
    stranded.iter().filter(|(_, at)| now.saturating_duration_since(**at) >= REFRESH_RETRY_INTERVAL).map(|(n, _)| n.clone()).collect()
}

/// Whether a member's receiver answers `GET /info` right now (see `outputs/ap2/probe.rs`).
async fn answers(ctx: &MemberCtx, name: &str) -> bool {
    let Some((ip, _)) = ctx.member(name) else { return false };
    probe(SocketAddr::new(ip, AP2_PORT), REFRESH_PROBE_TIMEOUT, REFRESH_PROBE_TIMEOUT).await == Ap2Reach::Alive
}

/// Apply the refresh rules ([`refresh_due`]) to every member, and retry any member a
/// previous refresh left without a session.
///
/// A refresh only goes ahead when the receiver answers `GET /info` first: it trades a
/// session that *might* have gone deaf for a fresh one, which is only a good trade if
/// the fresh one can actually be built. Tearing down the session of a receiver that is
/// switched off would turn "maybe deaf" into "certainly gone".
///
/// **Receivers that answer our PTP are left alone.** A two-way receiver (Pioneer
/// VSX-934: ~7 `Delay_Req`/s, also while it carries only silence) shows a broken session
/// as a lost clock lock, which the PTP watchdog in `outputs/ap2/liveness.rs` detects and
/// rebuilds within about 30 s, so a refresh would only cost it a rebuild (3.3 s on the
/// Pioneer) without covering anything that watchdog does not. The rules are for the
/// one-way receivers (Yamaha WX-021) that no signal can watch. A receiver counts as
/// two-way once it has answered in this daemon's lifetime, so until then it is refreshed.
///
/// `stranded` holds the members left without a session (a failed first connect, refresh
/// or rebuild) and when that was last tried; each is retried every
/// [`REFRESH_RETRY_INTERVAL`] once it answers `GET /info`.
async fn refresh_sessions(
    ctx: &MemberCtx,
    sync_settings: &SharedSyncSettings,
    conns: &mut Vec<(String, Connection)>,
    fwd_tasks: &mut Vec<(String, tokio::task::JoinHandle<()>)>,
    stranded: &mut HashMap<String, Instant>,
) {
    let (idle_min, max_age_min) = {
        let s = sync_settings.lock_recover();
        (s.ap2_idle_refresh_min(), s.ap2_max_session_age_min())
    };

    let retry = retries_due(stranded, Instant::now());
    for name in retry {
        if conns.iter().any(|(n, _)| *n == name) {
            stranded.remove(&name); // something else brought it back meanwhile
            continue;
        }
        stranded.insert(name.clone(), Instant::now());
        // Probed first for the same reason as below, and for one more: a connect to a
        // receiver that is switched off takes two full connect timeouts, during which
        // this task serves neither commands nor its groupmates' keepalives.
        if answers(ctx, &name).await && reconnect_member(ctx, &name, "retrying a session refresh that failed", conns, fwd_tasks).await {
            stranded.remove(&name);
        }
    }

    // Collected first, so the PTP service's lock is never taken under the feed list's.
    let watched: HashSet<&str> =
        ctx.members.iter().filter(|(_, ip, _)| ctx.ptp.peer_ptp(&ip.to_string()).two_way).map(|(n, _, _)| n.as_str()).collect();
    let due =
        ctx.feeds.due_refreshes(ctx.feeds.now_ms(), u64::from(idle_min) * 60_000, u64::from(max_age_min) * 60_000, |n| watched.contains(n));
    for (name, refresh) in due {
        if !answers(ctx, &name).await {
            // Keep the session. The idle rule asks again on the next check; a missed
            // resume refresh is not retried, since the music already plays on the
            // session it has. Debug, because an idle receiver that is switched off
            // would otherwise log this on every check until liveness demotes it.
            tracing::debug!("AP2: not refreshing '{name}''s session — the receiver does not answer GET /info");
            continue;
        }
        let reason = match refresh {
            Refresh::Idle => format!("it has carried only silence for {idle_min} min, so it is refreshed while nobody can hear it"),
            Refresh::Resume => format!("audio resumed on a session older than {max_age_min} min, so it starts on a fresh one"),
        };
        if !reconnect_member(ctx, &name, &reason, conns, fwd_tasks).await {
            stranded.insert(name, Instant::now());
        }
    }
}

/// TEARDOWN every connection this group established, releasing each receiver's single
/// AirPlay session and **joining the SCHED_FIFO sender + producer threads that
/// `start_streaming_live` spawned** (`Connection::stop`).
///
/// Factored out because it has to run on *every* exit from the group task, not just the
/// steady-state one. It previously ran only after the connect loop had finished every
/// member, so a task abandoned mid-connect — the handle dropped while an unresponsive
/// receiver burned its timeouts — left the already-connected members' threads running
/// for the life of the process. That is the AP2 thread leak: on 2026-08-12 a daemon 40
/// minutes old had three `ap2-producer` threads and five `rt-sender` threads for one
/// receiver actually streaming, two of the producers still burning ~1.4 % CPU each with
/// nothing to feed.
async fn teardown(conns: Vec<(String, Connection)>, fwd_tasks: Vec<(String, tokio::task::JoinHandle<()>)>, control: &SharedAp2Control) {
    for (_, t) in fwd_tasks {
        t.abort();
    }
    for (name, mut c) in conns {
        control.lock().await.unregister(&name);
        crate::outputs::overlay_mixer::OverlayMixer::global().clear_output_rate(&name);
        // **Bounded per connection.** `stop()` (FLUSH) and `disconnect()` (TEARDOWN +
        // close) are both RTSP round trips, and unbounded they let one unresponsive
        // receiver hang the group task *inside* teardown — still owning `conns`, so no
        // `Connection` is dropped, no socket is closed and no sender thread is joined.
        // One slow receiver would then strand the whole group's resources, which is the
        // opposite of what teardown is for.
        //
        // The evidence this was really happening: four sockets to the two receivers sat
        // in CLOSE_WAIT indefinitely (2026-08-12), in two bursts of one-per-receiver that
        // matched the two abandoned group generations. CLOSE_WAIT means the *receiver*
        // closed and we never did — i.e. a live owner still held the fd. Dropping a
        // `Connection` does close its socket, so bounding these awaits is what guarantees
        // the drop is reached: on timeout we lose the graceful TEARDOWN, but `c` still
        // falls out of scope here and the fd goes with it.
        //
        // `disconnect` alone, for the reason given in `detach_member`: it frees the
        // sender threads and sockets before the TEARDOWN round trip, where a FLUSH first
        // could spend the whole budget and leave them running.
        let released = tokio::time::timeout(AP2_RELEASE_TIMEOUT, c.disconnect()).await;
        if released.is_err() {
            tracing::warn!(
                "AP2: '{name}' did not complete TEARDOWN within {:?}; closing its socket anyway \
                 (its session may stay busy until the receiver times it out)",
                AP2_RELEASE_TIMEOUT
            );
        }
        // `c` drops here whether or not the round trips finished — closing the RTSP
        // socket and releasing the sender/producer threads.
        note_released(&name);
    }
    tracing::info!("AP2 group: senders stopped");
}

/// Best-effort real-time scheduling for the capture→feed relay thread. Mirrors
/// `sendspin_server`'s relay (prio 40) and the AP2 sender's own SCHED_FIFO thread:
/// the relay must never queue behind the daemon's general-purpose async work, or a
/// scheduling gap drops captured PCM before it reaches the sender. Needs
/// `CAP_SYS_NICE` (the add-on runs as root, so it's granted); degrades gracefully.
fn set_relay_realtime_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut param: libc::sched_param = std::mem::zeroed();
        param.sched_priority = 40;
        if libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 {
            tracing::info!("ap2 relay: real-time priority set (SCHED_FIFO, priority 40)");
        } else {
            tracing::debug!("ap2 relay: could not set RT priority (need CAP_SYS_NICE); normal priority");
        }
    }
}

/// Start AP2 senders for a group's `members` (output node_name + receiver IP +
/// optional per-output render delay in ms; `None` = [`AP2_RENDER_DELAY_MS`]),
/// capturing from the group's anchor sink (`sink_node_id`) and streaming to each
/// receiver with PT=87 anchored to the grandmaster `clock_id`. Non-blocking:
/// connects the receivers inside the spawned task so a slow/absent receiver never
/// stalls the reconciler.
#[allow(clippy::too_many_arguments)]
pub fn start(
    members: Vec<(String, IpAddr, Option<u16>)>,
    sink_node_id: u32,
    clock_id: u64,
    control: SharedAp2Control,
    rate: u32,
    sync_settings: SharedSyncSettings,
    // The host-global grandmaster, so a per-member reconnect can re-arm that
    // receiver's PTP peer (see `reconnect_member`). Not used for the initial
    // connects — the receivers were registered as peers at discovery.
    ptp: SharedAp2Ptp,
) -> anyhow::Result<Ap2ServerHandle> {
    // Capture at the group's negotiated rate: PipeWire resamples the 48 kHz anchor
    // to `rate` in-graph (its own RT thread), so no Rust-side SRC — a 48 kHz group
    // is passthrough, a 44.1 kHz group is PipeWire-downsampled.
    let (capture, mut pcm_rx) = crate::pw::capture::spawn_with_rate("ap2", sink_node_id, rate)
        .map_err(|e| anyhow::anyhow!("failed to start capture for AP2 group: {e}"))?;
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let feeds = Feeds::new();

    // Capture→feed relay on a dedicated SCHED_FIFO OS thread (NOT a tokio task) — so
    // the daemon's general-purpose async work can never preempt the hop from capture
    // to the sender feed (that preemption, on the old plain-tokio relay, starved the
    // live path → silence; mirrors sendspin_server's RT relay). It fans each captured
    // chunk (S16 LE → i16) to every registered receiver feed the instant it's
    // registered, so all feeds get identical PCM and stay coincident under the shared
    // grandmaster clock. `blocking_recv` drains the capture channel; the thread exits
    // when the channel closes — i.e. when the `Ap2ServerHandle`'s `_capture` is
    // dropped on shutdown (do NOT move the capture handle into this thread).
    let feeds_relay = feeds.clone();
    let relay = std::thread::Builder::new()
        .name("ap2-relay".into())
        .spawn(move || {
            set_relay_realtime_priority();
            // Per-device announcement overlay (AG). `mix_into` returns false on the
            // plain-music path (no allocation/work); when a device has an active
            // announcement it returns duck(music)+overlay in `mix_buf`. The overlay
            // PCM was resampled to this group's `rate` when the announcement started
            // (announce/mod.rs), so music and overlay are the same rate here — the mix is
            // pure sample addition. `mix_buf` is reused across chunks AND devices.
            let mixer = crate::outputs::overlay_mixer::OverlayMixer::global();
            // Provisional per-device alignment delay (align/relay_delay.rs), applied AFTER the
            // overlay so it shifts everything this receiver renders — as the AP2 render-
            // delay knob it stands in for does. It emits exactly what it is fed, one
            // block per block, so the feed cadence and the receiver's buffering are
            // unchanged; only the content is older. `delay_buf` is reused like `mix_buf`,
            // and with no alignment running the call is one relaxed atomic load.
            let delayer = crate::align::relay_delay::RelayDelay::global();
            let delay_fmt = crate::align::relay_delay::PcmFormat::new(rate, crate::pw::capture::CHANNELS);
            let mut mix_buf: Vec<u8> = Vec::new();
            let mut delay_buf: Vec<u8> = Vec::new();
            while let Some(pcm) = pcm_rx.blocking_recv() {
                let now_ms = feeds_relay.now_ms();
                let list = feeds_relay.list.lock().unwrap();
                // Fan out with ZERO steady-state allocation on this RT relay thread:
                // each sender hands back a recycled buffer via `take_buffer()`, and we
                // convert the S16LE bytes → i16 straight into it (reusing its
                // capacity). The decoder returns the buffer to the free-list once it's
                // drained the samples. (`pcm` is a pooled `PooledBuf` on the capture
                // side, so the whole capture→feed path is allocation-free once warm.)
                for feed in list.iter() {
                    let mut buf = feed.sender.take_buffer();
                    let mixed: &[u8] = if mixer.mix_into(&feed.name, &pcm, &mut mix_buf) { &mix_buf } else { &pcm };
                    let src: &[u8] = if delayer.delay_into(&feed.name, delay_fmt, mixed, &mut delay_buf) { &delay_buf } else { mixed };
                    buf.extend(src.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                    // Judged on what this receiver is actually sent (announcement mixed
                    // in), since that is what its session has to render.
                    if buf.iter().any(|s| s.unsigned_abs() > AUDIBLE_PEAK) && feed.activity.note_audible(now_ms) {
                        feeds_relay.resumed.notify_one();
                    }
                    let _ = feed.sender.try_send(LivePcmFrame {
                        samples: buf,
                        channels: crate::pw::capture::CHANNELS as u8,
                        sample_rate: rate,
                    });
                }
            }
            tracing::debug!("ap2 relay thread exiting");
        })
        .map_err(|e| anyhow::anyhow!("failed to spawn ap2 relay thread: {e}"))?;

    // Volume/mute commands from outputs/ap2/volume.rs (via the API) land here; the task
    // owns the `Connection`s (which need `&mut` to send SET_PARAMETER volume), so
    // it applies them by node name. Each connected device registers this sender.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<Ap2Command>(AP2_CMD_DEPTH);
    let control_task = control.clone();
    // Everything a mid-run per-member reconnect needs (`Ap2Command::Reconnect`), so the
    // task can rebuild one receiver's session without the reconciler restarting the
    // group. Owns its own clone of `members` — the connect loop below iterates the
    // original.
    let ctx =
        MemberCtx { members: members.clone(), rate, clock_id, feeds: feeds.clone(), control: control.clone(), ptp, cmd_tx: cmd_tx.clone() };

    let task = tokio::spawn(async move {
        // Connect every receiver (sequential; each is ~1-3s of pairing/SETUP).
        // connect_one registers its feed (driven by the relay) before starting.
        let mut conns: Vec<(String, Connection)> = Vec::new();
        // Per-device forwarders: receiver-reported volume (event channel) →
        // Ap2Control (device→UI). Keyed by node name so one member's reconnect can
        // abort just its own; all aborted on teardown.
        let mut fwd_tasks: Vec<(String, tokio::task::JoinHandle<()>)> = Vec::new();
        // Reconnect requests that arrived while the connect loop was still running.
        // Deferred rather than served inline: a reconnect *is* a connect, and running one
        // inside another member's connect would have two sessions dialing at once out of
        // a task that can only await one at a time.
        let mut deferred_reconnects: Vec<(String, String)> = Vec::new();
        // Set when a 48 kHz SETUP was rejected: cache the receiver as 44.1k-only and
        // nudge the reconciler so the group restarts at 44.1 kHz (auto-negotiation).
        let mut downgraded = false;
        // Set once the handle asks us to stop. Checked between members so a group
        // abandoned mid-connect stops connecting the *rest* of them and goes straight to
        // teardown — which is what stops the sender threads of the members already up.
        let mut shutting_down = false;
        // Members whose first connect failed: retried from the steady-state loop below.
        let mut failed_at_start: Vec<String> = Vec::new();
        for (name, ip, delay) in &members {
            if shutting_down {
                tracing::info!("AP2 group: shutting down; skipping the remaining member(s) from '{name}'");
                break;
            }
            let render_delay_ms = u32::from(delay.unwrap_or(AP2_RENDER_DELAY_MS as u16));
            // Connect this member while STILL SERVICING the command channel. Not
            // draining `cmd_rx` for the length of a connect is what let the channel fill
            // up: a caller then blocked on a full channel while holding the `Ap2Control`
            // guard, which deadlocked `/api/outputs`, `/api/routing` and the reconciler
            // (outputs/ap2/volume.rs `try_queue` documents the incident). `try_queue`
            // alone makes that lossy rather than fatal; draining here is what keeps the
            // queue from filling in the first place, since a connect against an
            // unresponsive receiver is precisely the long window.
            //
            // A stop request is *recorded*, not acted on, until this connect returns:
            // cancelling `connect_one` at its `start_streaming_live` await could orphan
            // the SCHED_FIFO threads it had just spawned — the leak this is meant to
            // prevent. Letting the in-flight member finish is bounded by
            // AP2_CONNECT_TIMEOUT/AP2_SETUP_TIMEOUT and leaves a connection we can tear
            // down properly.
            let connect = connect_one(name, *ip, clock_id, render_delay_ms, rate, &feeds);
            tokio::pin!(connect);
            let outcome = loop {
                tokio::select! {
                    result = &mut connect => break result,
                    // Guarded so the oneshot is never polled after it completes.
                    _ = &mut shutdown_rx, if !shutting_down => shutting_down = true,
                    Some(cmd) = cmd_rx.recv() => {
                        if let Some(req) = apply_command(&mut conns, cmd).await {
                            deferred_reconnects.push(req);
                        }
                    }
                }
            };
            match outcome {
                Ok((c, volume_rx)) => {
                    attach_member(&ctx, name, c, volume_rx, &mut conns, &mut fwd_tasks).await;
                }
                Err(fail) => {
                    tracing::warn!("AP2: could not start '{}' ({}) @ {}Hz: {}", name, ip, rate, fail.msg);
                    failed_at_start.push(name.clone());
                    // Surface it: this used to be a log line and nothing else — the
                    // output stayed green in the matrix and simply never played. The
                    // liveness probe overwrites/clears this on its next tick, which is
                    // what turns a one-off failure into a standing diagnosis.
                    crate::outputs::ap2::health::Ap2Health::global()
                        .set(name, format!("Could not start the stream at {rate} Hz: {}", fail.msg));
                    // Auto-negotiation fallback: a 48 kHz SETUP rejection ⇒ this
                    // receiver is 44.1k-only. Cache it (persisted) so we don't re-probe,
                    // and flag a reconcile — the group's rate recomputes to 44.1 kHz and
                    // restarts. (A 44.1 kHz failure is a genuine/transient error, not a
                    // rate issue, so we never downgrade below 44.1k.)
                    if rate >= 48_000 && fail.at_setup {
                        if let Err(e) = sync_settings.lock_recover().set_ap2_rate_cap(name, 44_100) {
                            tracing::warn!("AP2: failed to persist 44.1k cap for '{name}': {e}");
                        }
                        tracing::info!("AP2: '{name}' rejected 48 kHz; caching 44.1 kHz and re-negotiating the group");
                        downgraded = true;
                    }
                }
            }
        }
        if downgraded {
            // Nudge the reconciler (via the control's change notifier) → group
            // restarts at 44.1 kHz. The 400 ms reconcile debounce coalesces this.
            control_task.lock().await.notify_reconcile();
        }
        if conns.is_empty() {
            tracing::warn!("AP2 group: no receivers connected");
        }
        // Serve any reconnect that arrived mid-connect, now that no other session is
        // being dialed. Skipped when shutting down: the teardown below is what that
        // member needs, not a fresh session.
        if !shutting_down {
            for (name, reason) in std::mem::take(&mut deferred_reconnects) {
                reconnect_member(&ctx, &name, &reason, &mut conns, &mut fwd_tasks).await;
            }
        }

        // Run until the handle is dropped (shutdown), applying control commands
        // meanwhile. Skipped entirely if the stop already arrived during the connect
        // loop — `shutdown_rx` has completed by then and must not be polled again.
        // Either way we fall through to teardown, which is the only path that stops the
        // sender threads. The relay thread is stopped separately by the handle dropping
        // `_capture` (closes the capture channel → relay's blocking_recv returns None).
        if !shutting_down {
            // Keepalives start only once every member is connected: the connect loop above
            // is bounded (AP2_CONNECT_TIMEOUT × attempts per member) and well inside any
            // receiver's session timeout, and it is the proven path — not somewhere to add
            // another RTSP write. The first tick fires immediately, so a group that just
            // came up is greeted right away.
            let mut feedback_tick = tokio::time::interval(AP2_FEEDBACK_INTERVAL);
            feedback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut feedback_fails: HashMap<String, u32> = HashMap::new();
            // The refresh rules (`refresh_sessions`): checked on a slow tick for the
            // idle rule, and at once when the relay sees audio resume.
            let mut refresh_tick = tokio::time::interval(REFRESH_CHECK_INTERVAL);
            refresh_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut stranded = stranded_from_start(failed_at_start, Instant::now());
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    _ = refresh_tick.tick() => {
                        refresh_sessions(&ctx, &sync_settings, &mut conns, &mut fwd_tasks, &mut stranded).await;
                    }
                    _ = ctx.feeds.resumed.notified() => {
                        refresh_sessions(&ctx, &sync_settings, &mut conns, &mut fwd_tasks, &mut stranded).await;
                    }
                    _ = feedback_tick.tick() => {
                        for name in feedback_round(&mut conns, &mut feedback_fails).await {
                            // The session is gone while we were still feeding it PCM: this
                            // is the "green in the UI, silent in the room" case.
                            //
                            // If this group is on 48 kHz *because this member opted in*,
                            // that is the first suspect: a receiver can accept a 48 kHz
                            // SETUP and only then fail to sustain it (log-confirmed on a
                            // Yamaha WX-021), which is precisely the failure the
                            // SETUP-rejection fallback cannot see. Cap it at 44.1 kHz and
                            // let the reconciler restart the group there — a reconnect at
                            // the same rate would just fail the same way.
                            let opted_into_48k = rate >= 48_000
                                && sync_settings.lock_recover().ap2_rate_mode(&name)
                                    == crate::routing::sync_settings::Ap2RateMode::Try48000;
                            if opted_into_48k {
                                tracing::warn!(
                                    "AP2: '{name}''s session stopped answering at {rate} Hz — it accepted the rate and \
                                     then dropped the session. Capping it at 44.1 kHz and restarting the group there."
                                );
                                crate::outputs::ap2::health::Ap2Health::global().set(
                                    &name,
                                    format!(
                                        "Stopped playing at {} kHz — the receiver took the stream and then dropped it. \
                                         Back to 44.1 kHz; switch the rate back only if you want to retry.",
                                        rate / 1000
                                    ),
                                );
                                if let Err(e) = sync_settings.lock_recover().set_ap2_rate_cap(&name, 44_100) {
                                    tracing::warn!("AP2: failed to persist 44.1k cap for '{name}': {e}");
                                }
                                control_task.lock().await.notify_reconcile();
                            } else {
                                tracing::warn!(
                                    "AP2: '{name}''s session stopped answering keepalives — rebuilding it. \
                                     Its groupmates keep streaming."
                                );
                                crate::outputs::ap2::health::Ap2Health::global()
                                    .set(&name, "Its AirPlay session stopped responding — rebuilding it".to_string());
                                if !reconnect_member(&ctx, &name, "its session stopped responding", &mut conns, &mut fwd_tasks).await {
                                    stranded.insert(name, Instant::now());
                                }
                            }
                        }
                    }
                    Some(cmd) = cmd_rx.recv() => {
                        // A reconnect is served inline: it is the one command that has to
                        // happen *here*, since only this task owns the connections. It
                        // stops draining `cmd_rx` for the length of one connect
                        // (bounded by AP2_CONNECT_TIMEOUT × attempts), which `try_queue`
                        // already makes lossy-not-fatal for whatever writes meanwhile —
                        // the same trade the connect loop above makes.
                        if let Some((name, reason)) = apply_command(&mut conns, cmd).await {
                            if !reconnect_member(&ctx, &name, &reason, &mut conns, &mut fwd_tasks).await {
                                stranded.insert(name, Instant::now());
                            }
                        }
                    }
                }
            }
        }
        teardown(conns, fwd_tasks, &control_task).await;
    });

    Ok(Ap2ServerHandle { shutdown: Some(shutdown_tx), task: Some(task), capture: Some(capture), _relay: relay })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reconnect must come back out of `apply_command` rather than being carried out
    /// inside it: only the group task can replace an entry in `conns`, and only it owns
    /// the connect path. The other commands stay handled in place.
    ///
    /// The empty-`conns` case is the one worth pinning, because it is what a request for a
    /// receiver whose session already died looks like — the caller still has to hear about
    /// it, since rebuilding is exactly what that receiver needs.
    #[tokio::test]
    async fn a_reconnect_command_is_handed_back_to_the_task() {
        let mut conns: Vec<(String, Connection)> = Vec::new();
        let req = apply_command(
            &mut conns,
            Ap2Command::Reconnect { node_name: "ap2-dev-pioneer".into(), reason: "its PTP clock lock was lost".into() },
        )
        .await;
        assert_eq!(req, Some(("ap2-dev-pioneer".to_string(), "its PTP clock lock was lost".to_string())));

        // Volume/mute/delay for a member that isn't connected are absorbed here, not
        // handed back: `Ap2Control` keeps the desired state and re-applies it on connect.
        assert_eq!(apply_command(&mut conns, Ap2Command::SetVolume { node_name: "ap2-dev-dusche".into(), volume: 0.4 }).await, None);
        assert_eq!(apply_command(&mut conns, Ap2Command::SetRenderDelay { node_name: "ap2-dev-dusche".into(), ms: 250 }).await, None);
    }

    const MIN: u64 = 60_000;

    /// The idle rule: a session that has carried only silence for the limit — counted
    /// from its start when it never carried audio — is due; one that played recently
    /// is not; 0 switches the rule off.
    #[test]
    fn an_idle_session_is_refreshed_after_the_limit_and_not_before() {
        // Started at 0, never audible.
        assert_eq!(refresh_due(10 * MIN - 1, 0, 0, false, 10 * MIN, 30 * MIN), None);
        assert_eq!(refresh_due(10 * MIN, 0, 0, false, 10 * MIN, 30 * MIN), Some(Refresh::Idle));
        // Played until minute 55 of an hour-old session: silent for 5 min only.
        assert_eq!(refresh_due(60 * MIN, 0, 55 * MIN, false, 10 * MIN, 30 * MIN), None);
        assert_eq!(refresh_due(10 * MIN, 0, 0, false, 0, 30 * MIN), None, "0 = off");
    }

    /// The resume rule: audio resuming on a session past the age limit is due; on a
    /// younger session it is not, and the idle rule cannot fire for a feed that is
    /// audible right now.
    #[test]
    fn resuming_audio_refreshes_only_an_old_session() {
        assert_eq!(refresh_due(31 * MIN, 0, 31 * MIN, true, 10 * MIN, 30 * MIN), Some(Refresh::Resume));
        assert_eq!(refresh_due(29 * MIN, 0, 29 * MIN, true, 10 * MIN, 30 * MIN), None, "young session: keep it");
        assert_eq!(refresh_due(31 * MIN, 0, 31 * MIN, true, 10 * MIN, 0), None, "0 = off");
        assert_eq!(refresh_due(31 * MIN, 0, 31 * MIN, false, 10 * MIN, 30 * MIN), None, "no resume, no refresh");
    }

    /// Only a silence of at least `RESUME_AFTER_SILENCE` makes audio count as resuming,
    /// so the gap between two tracks never rebuilds a session mid-playlist — and
    /// silence is counted from the session's start.
    #[test]
    fn audio_resumes_only_after_a_real_pause() {
        let gap = RESUME_AFTER_SILENCE.as_millis() as u64;
        let a = FeedActivity::new(1_000);
        assert!(!a.note_audible(1_000 + gap - 1), "music right after connect is not a resume");
        assert!(!a.note_audible(1_000 + gap + 2_000), "a 2 s track gap is not a pause");
        assert!(a.note_audible(1_000 + 3 * gap), "a pause longer than the threshold is");
        assert!(a.resumed.load(Ordering::Relaxed));
    }

    /// The task consumes a resume note when it looks at it, so one resume causes at
    /// most one refresh.
    #[test]
    fn a_resume_note_is_consumed_by_the_check() {
        let feeds = Feeds::new();
        let activity = Arc::new(FeedActivity::new(0));
        activity.resumed.store(true, Ordering::Relaxed);
        activity.audible_ms.store(31 * MIN, Ordering::Relaxed);
        let (sender, _decoder) = LiveAudioDecoder::create_pair(AP2_RATE, 2, 4);
        feeds.list.lock().unwrap().push(Feed { name: "ap2-dev-dusche".into(), sender, activity });
        assert_eq!(feeds.due_refreshes(31 * MIN, 10 * MIN, 30 * MIN, |_| false), vec![("ap2-dev-dusche".to_string(), Refresh::Resume)]);
        assert!(feeds.due_refreshes(31 * MIN, 10 * MIN, 30 * MIN, |_| false).is_empty());
    }

    /// A receiver the PTP watchdog can watch is never refreshed, by either rule, and its
    /// resume note does not survive to fire once it stops being watched.
    #[test]
    fn a_receiver_that_answers_ptp_is_never_refreshed() {
        let feeds = Feeds::new();
        for name in ["ap2-dev-dusche", "ap2-dev-pioneer"] {
            let activity = Arc::new(FeedActivity::new(0));
            activity.resumed.store(true, Ordering::Relaxed);
            let (sender, _decoder) = LiveAudioDecoder::create_pair(AP2_RATE, 2, 4);
            feeds.list.lock().unwrap().push(Feed { name: name.into(), sender, activity });
        }
        let pioneer_watched = |n: &str| n == "ap2-dev-pioneer";
        // Both are due both rules (silent 31 min, resumed on a 31 min old session).
        assert_eq!(
            feeds.due_refreshes(31 * MIN, 10 * MIN, 30 * MIN, pioneer_watched),
            vec![("ap2-dev-dusche".to_string(), Refresh::Resume)]
        );
        // The Pioneer's resume note was consumed: unwatched now, it is only idle-due.
        assert_eq!(
            feeds.due_refreshes(31 * MIN, 10 * MIN, 30 * MIN, |_| false),
            vec![("ap2-dev-dusche".to_string(), Refresh::Idle), ("ap2-dev-pioneer".to_string(), Refresh::Idle)]
        );
    }

    /// The ALAC cookie's trailing four bytes are the sample rate, and the SETUP
    /// `audioFormat` bit has to agree with them — a mismatch is a receiver that accepts
    /// the session and plays noise.
    #[test]
    fn a_connect_waits_out_the_gap_after_a_release_and_only_then() {
        let gap = Duration::from_secs(3);
        let released = Instant::now();
        assert_eq!(remaining_gap(None, released, gap), None, "never released: connect at once");
        assert_eq!(remaining_gap(Some(released), released, gap), Some(gap));
        assert_eq!(remaining_gap(Some(released), released + Duration::from_millis(700), gap), Some(Duration::from_millis(2300)));
        assert_eq!(remaining_gap(Some(released), released + gap, gap), None);
        assert_eq!(remaining_gap(Some(released), released + Duration::from_secs(60), gap), None);
    }

    #[test]
    fn a_member_whose_first_connect_failed_is_retried_after_the_interval() {
        let start = Instant::now();
        let stranded = stranded_from_start(vec!["ap2-dev-pioneer".to_string()], start);
        assert!(retries_due(&stranded, start + Duration::from_secs(10)).is_empty(), "not retried at once");
        assert_eq!(retries_due(&stranded, start + REFRESH_RETRY_INTERVAL), vec!["ap2-dev-pioneer".to_string()]);
        assert!(stranded_from_start(Vec::new(), start).is_empty());
    }

    #[test]
    fn a_release_is_remembered_per_receiver() {
        note_released("ap2-test-released");
        let map = released_at().lock().unwrap();
        assert!(map.get("ap2-test-released").is_some_and(|t| t.elapsed() < Duration::from_secs(1)));
        assert!(map.get("ap2-test-never").is_none());
    }

    #[test]
    fn the_alac_cookie_carries_the_rate_it_was_asked_for() {
        assert_eq!(alac_cookie(44_100)[20..24], 44_100u32.to_be_bytes());
        assert_eq!(alac_cookie(48_000)[20..24], 48_000u32.to_be_bytes());
        assert_eq!(alac_cookie(44_100), ALAC_MAGIC_COOKIE, "44.1 kHz is the base cookie");
    }
}
