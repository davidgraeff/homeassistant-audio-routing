"""Thin async client for the bridge daemon's REST API (bridge-daemon/src/api.rs)."""

from __future__ import annotations

import logging
from collections.abc import AsyncIterator
from dataclasses import dataclass, field

from urllib.parse import quote

import aiohttp

_LOGGER = logging.getLogger(__name__)

# Ping cadence for the routing WebSocket — lets aiohttp notice a dead
# connection (and trigger the coordinator's reconnect) even when the daemon
# has no routing changes to push for a while.
WS_HEARTBEAT_SECONDS = 25

# The daemon has **one** push socket, `/api/events`, and its frames are chosen by
# subscribing to topics on it (bridge-daemon/src/events.rs). This integration wants
# exactly two:
EVENTS_TOPIC_MATRIX = "matrix"
EVENTS_TOPIC_NOW_PLAYING = "now_playing"
EVENTS_TOPICS = (EVENTS_TOPIC_MATRIX, EVENTS_TOPIC_NOW_PLAYING)
# The acknowledgement the daemon answers a subscribe with. Consumed silently, except
# for its `unknown` list — a topic this daemon does not have would otherwise be an
# eternal silence.
EVENTS_FRAME_SUBSCRIBED = "subscribed"


class PipewireRouterApiError(Exception):
    """Raised when the bridge daemon's API returns an error or is unreachable.

    `kind` is the daemon's machine-readable reason when it sent one (`not_found`,
    `bad_request`, `conflict`, `unavailable`, `internal`, or one of the alignment
    subsystem's own kinds) — branch on it rather than on the message text."""

    def __init__(self, message: str, kind: str | None = None) -> None:
        super().__init__(message)
        self.kind = kind


async def _raise_for_error(resp: aiohttp.ClientResponse, what: str) -> None:
    """Turn a refusal into `PipewireRouterApiError`, carrying the daemon's own sentence.

    **The status carries success.** The daemon answers `{kind, message}` on anything but a
    2xx, and nothing else — no `ok` flag to consult. That is worth a helper rather than a
    line per call site, because the previous shape (status *and* a flag, inconsistently)
    meant every one of these had to remember which endpoints lied."""
    if resp.status < 400:
        return
    kind = message = None
    try:
        body = await resp.json()
        if isinstance(body, dict):
            kind = body.get("kind")
            message = body.get("message")
    except (aiohttp.ClientError, ValueError):
        pass
    raise PipewireRouterApiError(message or f"{what} failed: HTTP {resp.status}", kind)


@dataclass
class OutputMeta:
    """Supplementary per-output info from `/api/outputs` that the routing
    *matrix* (the entity source of truth) doesn't carry — the output `kind`
    (`"airplay"` | `"sendspin"` | `"airplay2"`) and the receiver's resolved
    `ip`. The IP is what lets an AirPlay-2 output correlate to its Home
    Assistant device for name/area adoption (there's no mDNS hostname trick for
    third-party receivers the way there is for ESPHome sendspin devices).

    For AirPlay-2 outputs (`kind == "airplay2"`) the daemon also carries the
    receiver's per-device volume/mute here: `ap2_volume` is the device-
    authoritative level (0.0–1.0) or `None` when it's genuinely unknown (the
    receiver hasn't reported it and the user hasn't set one) — reported to HA as
    `volume_level = None` rather than fabricating a value. `ap2_muted` is the
    last-known mute flag (defaulting to False). Both are `None` for non-AP2
    outputs (and for any daemon too old to send them).

    For pw-sink outputs (`kind == "pwsink"`) the same pair appears as
    `pwsink_volume`/`pwsink_muted` — the *host's own master out*, as reported by
    the pwrouter-agent running on it. The host owns that value (the user can turn
    the knob on their desktop), so it is likewise `None` when no agent is
    connected rather than a fabricated level."""

    node_name: str
    kind: str
    ip: str | None
    ap2_volume: float | None = None
    ap2_muted: bool | None = None
    pwsink_volume: float | None = None
    pwsink_muted: bool | None = None


@dataclass
class RtpSourceState:
    """Mirrors bridge-daemon's `RtpSourceInfo` JSON shape (api.rs). The
    Bluetooth-bridge RTP source is a native PipeWire module, not a subprocess,
    so its liveness is `loaded` (its node is in the live graph), not `running`."""

    enabled: bool
    port: int
    latency_msec: int
    loaded: bool


@dataclass
class NowPlaying:
    """What one source is currently playing (`NowPlaying` in the daemon's
    now_playing.rs), as pushed on the routing socket's `now_playing` frame and
    served by `GET /api/now_playing`.

    Keyed elsewhere by source *node name* — the same identity the routing matrix
    and the persisted routing intent use — so an entity can look this up with the
    node name it already resolved for its `source` property.

    `position_updated_at` is Unix milliseconds: the position is only meaningful
    together with when it was true, and Home Assistant extrapolates from it (the
    daemon publishes a position at most every 5 s). `image_path` is a
    daemon-relative path for embedded cover art, already stamped with the
    revision that changes when the picture does; `image_url` is an absolute URL
    when a producer supplied one instead. At most one of the two is set."""

    state: str  # "playing" | "paused" | "stopped"
    title: str | None = None
    artist: str | None = None
    album: str | None = None
    duration_ms: int | None = None
    position_ms: int | None = None
    position_updated_at: int | None = None
    image_url: str | None = None
    image_path: str | None = None

    @property
    def has_metadata(self) -> bool:
        """Whether there is anything worth showing. A bare `stopped` with no
        fields is an entry mid-teardown, not a track."""
        return any((self.title, self.artist, self.album))


def _parse_now_playing(data: dict) -> dict[str, NowPlaying]:
    """Parse a `now_playing` frame / `GET /api/now_playing` body into entries by
    source node name. Unparseable entries are skipped rather than failing the
    whole frame — one odd source must not blank every other entity's metadata."""
    out: dict[str, NowPlaying] = {}
    for node_name, item in (data.get("sources") or {}).items():
        if not isinstance(item, dict):
            continue
        art = item.get("artwork") or {}
        out[str(node_name)] = NowPlaying(
            state=str(item.get("state") or "stopped"),
            title=item.get("title"),
            artist=item.get("artist"),
            album=item.get("album"),
            duration_ms=item.get("duration_ms"),
            position_ms=item.get("position_ms"),
            position_updated_at=item.get("position_updated_at"),
            image_url=art.get("url") if art.get("kind") == "url" else None,
            image_path=art.get("path") if art.get("kind") == "embedded" else None,
        )
    return out


@dataclass
class NowPlayingFrame:
    """A `now_playing` push: every source with metadata, by node name.

    A distinct type (rather than a bare dict) so the routing socket can yield two
    kinds of update and the coordinator can tell them apart without inspecting
    shapes."""

    sources: dict[str, NowPlaying]


@dataclass
class SourceControl:
    """A source whose producer can be *driven*: the control API it announced to the daemon
    (`control` on `GET /api/sources`, the daemon's sources/control.rs).

    The daemon only stores this — it never relays a command — so `url` is where this
    integration talks to the producer directly (`source_control.py`). `features` are the
    producer's own words (`pause`, `next`, `browse_media`, …), and `protocol` is the
    version of its wire format, so one this integration does not speak can be skipped
    rather than misread."""

    node_name: str
    label: str
    url: str
    features: list[str]
    protocol: int = 1
    # Node names the source had before it changed kind (`previous_node_names`): the
    # YouTube Music stream that arrived over RTP and is now an input of its own. The
    # entity made for the old name is moved to the new one rather than replaced.
    previous_node_names: list[str] = field(default_factory=list)


@dataclass
class RoutingNode:
    """One source or output in the bridge daemon's routing matrix
    (`RoutingNode` in routing.rs). `node_name` is the stable identity callers
    route on. `present` is False for a configured/previously-routed entity
    that isn't in the live graph right now (shown grayed; re-linked when it
    returns). `node_id` is the ephemeral live id, present only when `present`."""

    node_name: str
    display_name: str
    present: bool = True
    configured: bool = True
    node_id: int | None = None
    # Outputs only: the level as the daemon last knew it (0.0–1.0, the same scale as
    # `volume_level` and `PUT /api/outputs/{node_name}/volume`) and its mute. `None` is
    # *unknown* — never heard or set, or a pw-sink host with no agent — not "silent".
    # They ride the pushed matrix, so a level changed anywhere (the add-on UI, a
    # `volume_set`, a receiver reporting its own knob) arrives with the next frame.
    volume: float | None = None
    muted: bool | None = None
    # Outputs only: which of the two knobs a write can reach right now (the daemon's
    # `level_caps`); `None` for sources and for a daemon too old to say.
    level_caps: LevelCaps | None = None


@dataclass(frozen=True)
class LevelCaps:
    """Whether a volume / a mute write to one output can be expected to land
    (routing.rs `LevelCaps`). Per output, not per kind: a pw-sink host can set its
    level only while its agent reports one, and may have a level but no mute."""

    volume: bool
    mute: bool


@dataclass
class RoutingMatrix:
    """Mirrors bridge-daemon's `RoutingMatrix` (routing.rs). `links` are
    `(source_node_name, output_node_name)` pairs — the persisted routing
    intent (stable names), node-level (channels are paired daemon-side)."""

    sources: list[RoutingNode]
    outputs: list[RoutingNode]
    links: list[tuple[str, str]]


@dataclass
class MusicGroup:
    """A named music group (groups_store.rs): exclusive set of member outputs."""

    id: str
    name: str
    members: list[str]


@dataclass
class AnnouncementGroup:
    """A named announcement group: target outputs + priority + duck level."""

    id: str
    name: str
    targets: list[str]
    priority: int
    duck: float


@dataclass
class Preset:
    """A music-group preset (store/groups.rs): a named grouping of the house.

    Only what Home Assistant shows — the id and the name. The membership it holds
    is the add-on UI's business; here a preset is something to *pick*, and the
    grouping it puts in force then arrives as the usual music-group members."""

    id: str
    name: str


@dataclass
class PresetsInfo:
    """`GET /api/presets` — every preset plus the one in force."""

    active: str
    presets: list[Preset]


@dataclass
class AppSettings:
    """Subset of the daemon's `/api/settings` the integration needs."""

    expose_outputs_as_media_players: bool
    """Whether the user works with presets. Gates the preset select entity: with
    presets off there is exactly one grouping, and an entity offering that one
    choice is clutter on every device page."""
    presets_enabled: bool = False


@dataclass
class PwsinkAgent:
    """One receiver agent from `GET /api/agents` — the `pwrouter-agent` process on a
    remote PipeWire host, which is what a `pwsink-dev-*` output actually is.

    Only the parts the integration shows: the build it is running (`version`, `None`
    while the host is not connected — the daemon only learns it from a live Hello)
    and the sink it plays to on that machine (`sink_name`, e.g.
    `alsa_output.pci-0000_0a_00.4.analog-stereo`). Volume and mute come through
    `/api/outputs` with the rest of the per-output state, not from here."""

    node_name: str
    label: str
    paired: bool
    connected: bool
    version: str | None = None
    sink_name: str | None = None


@dataclass
class DaemonStatus:
    """Subset of the daemon's `/api/status` used to describe the service device:
    which build is running, and what it is running on."""

    version: str
    host_model: str | None = None
    host_arch: str | None = None


def _parse_routing_matrix(data: dict) -> RoutingMatrix:
    """Parse the daemon's `RoutingMatrix` JSON (routing.rs). Shared by the
    REST fetch and the WebSocket push so both stay in lock-step."""

    def _node(item: dict) -> RoutingNode:
        volume = item.get("volume")
        muted = item.get("muted")
        caps = item.get("level_caps")
        return RoutingNode(
            node_name=item.get("node_name") or item["display_name"],
            display_name=item["display_name"],
            present=item.get("present", True),
            configured=item.get("configured", True),
            node_id=item.get("node_id"),
            volume=float(volume) if isinstance(volume, (int, float)) and not isinstance(volume, bool) else None,
            muted=muted if isinstance(muted, bool) else None,
            level_caps=(
                LevelCaps(volume=bool(caps.get("volume")), mute=bool(caps.get("mute")))
                if isinstance(caps, dict)
                else None
            ),
        )

    return RoutingMatrix(
        sources=[_node(s) for s in data.get("sources", [])],
        outputs=[_node(o) for o in data.get("outputs", [])],
        links=[(str(link["source"]), str(link["output"])) for link in data.get("links", [])],
    )


class PipewireRouterApiClient:
    """Talks to one bridge-daemon instance (one add-on / one Pi)."""

    def __init__(self, session: aiohttp.ClientSession, host: str, port: int) -> None:
        self._session = session
        self._base_url = f"http://{host}:{port}"

    @property
    def base_url(self) -> str:
        """This daemon's base URL. Needed to turn a daemon-relative artwork path
        into something Home Assistant can fetch."""
        return self._base_url

    async def async_health(self) -> None:
        """Reachability probe (`GET /health`) — the daemon's cheapest endpoint,
        used by the config flow and as the coordinator's authoritative call (the
        one whose failure takes the entities down). Raises on anything else."""
        try:
            async with self._session.get(f"{self._base_url}/health") as resp:
                resp.raise_for_status()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err

    async def async_get_outputs(self) -> list[OutputMeta]:
        """Fetch the Outputs listing (`GET /api/outputs`) for the per-output
        `kind` and resolved `ip`. The routing matrix omits both, but the
        AirPlay-2 device-adoption path needs the IP; the `kind` is a convenience
        (the media_player platform still keys behaviour off the node-name
        prefix). Best-effort — an older daemon without this endpoint just yields
        an empty map coordinator-side."""
        try:
            async with self._session.get(f"{self._base_url}/api/outputs") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return [
            OutputMeta(
                node_name=str(item["node_name"]),
                kind=str(item.get("kind", "")),
                ip=item.get("ip"),
                # Absent/null => volume genuinely unknown; keep it None (do not
                # coerce to a number) so the entity can report volume_level=None.
                ap2_volume=item.get("ap2_volume"),
                ap2_muted=item.get("ap2_muted"),
                pwsink_volume=item.get("pwsink_volume"),
                pwsink_muted=item.get("pwsink_muted"),
            )
            for item in data
        ]

    async def async_get_sendspin_volumes(self) -> dict[str, int]:
        """Desired per-device sendspin volumes (`GET /api/sendspin/volumes`),
        keyed by virtual device node name (0–100). Sparse — a device with no
        entry is at full scale."""
        try:
            async with self._session.get(f"{self._base_url}/api/sendspin/volumes") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return {str(k): int(v) for k, v in data.items()}

    async def async_set_output_volume(self, node_name: str, volume: float) -> None:
        """Set one output's volume (`PUT /api/outputs/{node_name}/volume`), 0.0–1.0 —
        the same scale as HA's `volume_level`, whatever kind the output is.

        The daemon converts and dispatches: in-band over the sendspin protocol, as an
        RTSP `SET_PARAMETER` to an AirPlay-2 receiver, or through a PipeWire host's own
        agent. This integration used to pick the endpoint itself from the node-name
        prefix and convert the scale per branch, which is how a `pwsink-dev-*` write once
        ended up stored as a sendspin intent and silently overwritten.

        A kind with no volume knob answers 400 and an unknown name 404; a PipeWire host
        with no live agent answers 503, because a host owns its level and reports it back
        rather than having an intent saved for it."""
        await self._async_output_op("put", node_name, "volume", {"volume": volume})

    async def async_set_output_mute(self, node_name: str, muted: bool) -> None:
        """Mute/unmute one output (`PUT /api/outputs/{node_name}/mute`), same dispatch
        and the same failure modes as the volume."""
        await self._async_output_op("put", node_name, "mute", {"muted": muted})

    async def _async_output_op(self, method: str, node_name: str, op: str, payload: dict) -> None:
        """One output-scoped write. The subject is in the path, so this is generic —
        which is the point of addressing the output rather than its transport."""
        url = f"{self._base_url}/api/outputs/{quote(node_name, safe='')}/{op}"
        try:
            async with self._session.request(method.upper(), url, json=payload) as resp:
                resp.raise_for_status()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not set {op} on '{node_name}': {err}") from err

    # The RTP source is now one entry in the daemon's source collection
    # (`/api/sources`), not the retired singular `/api/source/rtp`. This
    # integration models a single Bluetooth-bridge RTP input, so it operates on
    # THE rtp source: the well-known legacy id `bt-bridge-rtp` if present, else
    # the first source of kind `rtp`. Disabled defaults mirror the daemon's own
    # (rtp_source.rs): 46000 / 200 ms.
    _RTP_LEGACY_ID = "bt-bridge-rtp"
    _RTP_DEFAULT_PORT = 46000
    _RTP_DEFAULT_LATENCY_MSEC = 200

    async def _async_list_sources(self) -> list[dict]:
        """The daemon's source collection (`GET /api/sources`)."""
        try:
            async with self._session.get(f"{self._base_url}/api/sources") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return list(data.get("sources", []))

    def _pick_rtp(self, sources: list[dict]) -> dict | None:
        """THE rtp source this integration manages (legacy id, else first rtp)."""
        rtp = [s for s in sources if s.get("kind") == "rtp"]
        for src in rtp:
            if src.get("id") == self._RTP_LEGACY_ID:
                return src
        return rtp[0] if rtp else None

    async def async_get_rtp_source(self) -> RtpSourceState:
        """Fetch the Bluetooth-bridge RTP source state from the source collection
        (`GET /api/sources`). `enabled` = the source exists in the collection;
        `loaded` = its PipeWire node is live (`present`)."""
        src = self._pick_rtp(await self._async_list_sources())
        if src is None:
            return RtpSourceState(
                enabled=False,
                port=self._RTP_DEFAULT_PORT,
                latency_msec=self._RTP_DEFAULT_LATENCY_MSEC,
                loaded=False,
            )
        rtp = src.get("rtp") or {}
        return RtpSourceState(
            enabled=True,
            port=int(rtp.get("port", self._RTP_DEFAULT_PORT)),
            latency_msec=int(rtp.get("latency_msec", self._RTP_DEFAULT_LATENCY_MSEC)),
            loaded=bool(src.get("present", False)),
        )

    async def async_get_source_controls(self) -> list[SourceControl]:
        """Every source whose producer announced a control API (`GET /api/sources`,
        `control`). Empty for a daemon that predates announcements — the field is simply
        absent there.

        Also, with an empty `url`, every source that changed kind and has *not* announced
        (yet): its `previous_node_names` say which entity must be kept for it to take over —
        the YouTube Music input in the seconds between the old receiver going and the new
        one announcing."""
        controls = []
        for src in await self._async_list_sources():
            control = src.get("control")
            previous = [str(n) for n in src.get("previous_node_names") or []]
            announced = isinstance(control, dict) and bool(control.get("url"))
            if not announced and not previous:
                continue
            control = control if announced else {}
            controls.append(
                SourceControl(
                    node_name=str(src.get("node_name") or src.get("id")),
                    label=str(src.get("label") or src.get("node_name") or ""),
                    url=str(control.get("url") or "").rstrip("/"),
                    features=[str(f) for f in control.get("features") or []],
                    protocol=int(control.get("protocol") or 1),
                    previous_node_names=previous,
                )
            )
        return controls

    async def async_set_rtp_source(self, port: int, latency_msec: int) -> None:
        """Enable (or re-point) the RTP source. If it already exists, its stored
        config is read and only `port`/`latency_msec` are overridden — so
        `source_addr`/`ignore_ssrc`/`rate` (e.g. a multicast group) are PRESERVED
        (`PUT /api/sources/{id}`); if it doesn't exist yet it's created with the
        daemon's defaults for the rest (`POST /api/sources`). Logical failure is
        carried as `{ok: false}`, so that flag — not the HTTP status alone — is
        authoritative. (ids are slugs, URL-safe, so used unescaped.)"""
        src = self._pick_rtp(await self._async_list_sources())
        if src is not None:
            rtp = dict(src.get("rtp") or {})
            rtp["port"] = port
            rtp["latency_msec"] = latency_msec
            url = f"{self._base_url}/api/sources/{src['id']}"
            payload: dict = {"rtp": rtp}
            request = self._session.put
        else:
            url = f"{self._base_url}/api/sources"
            payload = {"label": "Bluetooth Bridge", "kind": "rtp", "rtp": {"port": port, "latency_msec": latency_msec}}
            request = self._session.post
        try:
            async with request(url, json=payload) as resp:
                await _raise_for_error(resp, "enabling the RTP source")
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not enable RTP source: {err}") from err

    async def async_disable_rtp_source(self) -> None:
        """Disable the RTP source by removing it from the collection
        (`DELETE /api/sources/{id}`). Idempotent: a no-op if none exists."""
        src = self._pick_rtp(await self._async_list_sources())
        if src is None:
            return
        try:
            async with self._session.delete(f"{self._base_url}/api/sources/{src['id']}") as resp:
                await _raise_for_error(resp, "disabling the RTP source")
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not disable RTP source: {err}") from err

    async def async_get_routing(self) -> RoutingMatrix:
        """Fetch the source×output routing matrix once (`GET /api/routing`).
        Used to seed state at setup; live updates come over the WebSocket
        (`async_event_messages`)."""
        try:
            async with self._session.get(f"{self._base_url}/api/routing") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return _parse_routing_matrix(data)

    async def async_event_messages(self) -> AsyncIterator[RoutingMatrix | NowPlayingFrame]:
        """Subscribe to the daemon's one push socket (`/api/events`) and yield a fresh
        `RoutingMatrix` for every `matrix` frame and a `NowPlayingFrame` for every
        `now_playing` frame.

        **Topics are subscribed, not implied by the URL.** The daemon multiplexes every
        push feed onto this one connection — the routing matrix, the output listings,
        per-source metadata, live meters, and the speaker-alignment feeds — because four
        separate sockets used to eat four of a browser's six per-host HTTP/1.1
        connections. So this asks for the two topics an HA entity can act on and is sent
        nothing else; in particular it never receives the 4 Hz `meters` frame, which the
        previous single-socket version had to skip four times a second.

        Subscribing answers with that topic's **current state at once**, so this still
        replaces polling `GET /api/routing`: the first matrix arrives without waiting for
        a change.

        Returns normally when the socket closes (the caller reconnects);
        raises `PipewireRouterApiError` on a connect/transport failure."""
        try:
            async with self._session.ws_connect(
                f"{self._base_url}/api/events", heartbeat=WS_HEARTBEAT_SECONDS
            ) as ws:
                await ws.send_json({"op": "subscribe", "topics": list(EVENTS_TOPICS)})
                async for msg in ws:
                    if msg.type is aiohttp.WSMsgType.TEXT:
                        data = msg.json()
                        if not isinstance(data, dict):
                            continue
                        frame = data.get("type")
                        if frame == EVENTS_TOPIC_MATRIX:
                            yield _parse_routing_matrix(data)
                        elif frame == EVENTS_TOPIC_NOW_PLAYING:
                            yield NowPlayingFrame(_parse_now_playing(data))
                        elif frame == EVENTS_FRAME_SUBSCRIBED:
                            if unknown := data.get("unknown"):
                                _LOGGER.warning(
                                    "the daemon does not know these event topics: %s",
                                    ", ".join(str(t) for t in unknown),
                                )
                        else:
                            # A topic we never asked for, or one newer than this
                            # integration: skipped rather than parsed. Feeding a listing
                            # frame to `_parse_routing_matrix` used to raise `KeyError`,
                            # which the caller's catch-all turned into a reconnect — so
                            # the socket never survived its first second.
                            _LOGGER.debug("ignoring an unsubscribed '%s' frame", frame)
                    elif msg.type in (
                        aiohttp.WSMsgType.CLOSE,
                        aiohttp.WSMsgType.CLOSING,
                        aiohttp.WSMsgType.CLOSED,
                        aiohttp.WSMsgType.ERROR,
                    ):
                        break
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"events websocket error: {err}") from err

    async def async_link(self, source: str, output: str) -> None:
        """Link a source into an output by stable node name
        (`POST /api/routing/link`). Persists intent daemon-side; applies live
        when both ends are present."""
        await self._async_routing_op("link", source, output)

    async def async_unlink(self, source: str, output: str) -> None:
        """Remove the `source`→`output` route by stable node name
        (`POST /api/routing/unlink`). Idempotent daemon-side."""
        await self._async_routing_op("unlink", source, output)

    async def _async_routing_op(self, op: str, source: str, output: str) -> None:
        # The routing endpoints answer 200 even for a logical failure (e.g.
        # "no matching channel ports"), carrying `{ok, message}` — so a 2xx
        # status alone isn't success; the `ok` flag is authoritative.
        try:
            async with self._session.post(
                f"{self._base_url}/api/routing/{op}",
                json={"source": source, "output": output},
            ) as resp:
                await _raise_for_error(resp, op)
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not {op}: {err}") from err

    async def async_get_music_groups(self) -> list[MusicGroup]:
        """Named music groups (`GET /api/groups/music`)."""
        try:
            async with self._session.get(f"{self._base_url}/api/groups/music") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return [
            MusicGroup(id=str(g["id"]), name=str(g["name"]), members=[str(m) for m in g.get("members", [])])
            for g in data
        ]

    async def async_get_announcement_groups(self) -> list[AnnouncementGroup]:
        """Named announcement groups (`GET /api/groups/announcement`)."""
        try:
            async with self._session.get(f"{self._base_url}/api/groups/announcement") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return [
            AnnouncementGroup(
                id=str(g["id"]),
                name=str(g["name"]),
                targets=[str(t) for t in g.get("targets", [])],
                priority=int(g.get("priority", 0)),
                duck=float(g.get("duck", 0.25)),
            )
            for g in data
        ]

    async def async_get_settings(self) -> AppSettings:
        """Daemon app settings (`GET /api/settings`) — the toggle for per-output entities."""
        try:
            async with self._session.get(f"{self._base_url}/api/settings") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return AppSettings(
            expose_outputs_as_media_players=bool(data.get("expose_outputs_as_media_players", False)),
            presets_enabled=bool(data.get("presets_enabled", False)),
        )

    async def async_get_presets(self) -> PresetsInfo:
        """Music-group presets and which one is in force (`GET /api/presets`)."""
        try:
            async with self._session.get(f"{self._base_url}/api/presets") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        return PresetsInfo(
            active=str(data.get("active", "")),
            presets=[Preset(id=str(p["id"]), name=str(p["name"])) for p in data.get("presets", [])],
        )

    async def async_activate_preset(self, preset_id: str) -> None:
        """Put a preset in force (`POST /api/presets/{id}/activate`).

        One daemon call, which regroups the speakers and routes what the preset
        says in a single pass — so this never has to walk the groups itself."""
        try:
            async with self._session.post(f"{self._base_url}/api/presets/{quote(preset_id, safe='')}/activate") as resp:
                await _raise_for_error(resp, "activating the preset")
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not activate preset: {err}") from err

    async def async_get_status(self) -> DaemonStatus:
        """Which daemon build is running, and on what (`GET /api/status`).

        Only the service device uses this, so it is deliberately a thin read of a
        much larger payload (uptime, node counts, a realtime-capability verdict):
        the device page is not a diagnostics screen, the add-on's own UI is."""
        try:
            async with self._session.get(f"{self._base_url}/api/status") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        host = data.get("host") or {}
        return DaemonStatus(
            version=str(data.get("version") or ""),
            host_model=host.get("cpu_model"),
            host_arch=host.get("arch"),
        )

    async def async_get_agents(self) -> list[PwsinkAgent]:
        """Receiver agents (`GET /api/agents`) — the hosts behind `pwsink-dev-*`
        outputs. Pending (unpaired) hosts are included by the daemon; the caller
        decides what to do with them."""
        try:
            async with self._session.get(f"{self._base_url}/api/agents") as resp:
                resp.raise_for_status()
                data = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not reach bridge daemon: {err}") from err
        agents = []
        for item in data:
            state = item.get("state") or {}
            agents.append(
                PwsinkAgent(
                    node_name=item["node_name"],
                    label=item.get("label") or item["node_name"],
                    paired=bool(item.get("paired", False)),
                    connected=bool(item.get("connected", False)),
                    # Absent on a daemon older than the agent build-identity change.
                    version=item.get("version"),
                    sink_name=state.get("sink_name"),
                )
            )
        return agents

    async def async_route_music_group(self, group_id: str, source: str) -> None:
        """Route a source to a whole music group (`POST /api/groups/music/{id}/route`)."""
        try:
            async with self._session.post(
                f"{self._base_url}/api/groups/music/{group_id}/route",
                json={"source": source},
            ) as resp:
                await _raise_for_error(resp, "routing the group")
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not route group: {err}") from err

    async def async_unroute_music_group(self, group_id: str) -> None:
        """Un-route a whole music group (`DELETE /api/groups/music/{id}/route`)."""
        try:
            async with self._session.delete(f"{self._base_url}/api/groups/music/{group_id}/route") as resp:
                await _raise_for_error(resp, "un-routing the group")
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not un-route group: {err}") from err

    # --- Duck holds (voice ducking, overlay_mixer.rs) ---
    #
    # A hold attenuates an output's music with no clip of its own, on a lease the
    # holder renews. The daemon un-ducks by itself one lease after we stop
    # renewing, so a reload mid-turn can't leave music quiet — which is why
    # `async_duck_renew` reports a lost hold instead of raising: the caller starts
    # a fresh one rather than believing it is still ducking.

    async def async_duck_start(self, targets: list[str], level: float, ttl_ms: int) -> int:
        """Start a duck hold on `targets` (`POST /api/duck`), returning its id."""
        try:
            async with self._session.post(
                f"{self._base_url}/api/duck",
                json={"targets": targets, "level": level, "ttl_ms": ttl_ms},
            ) as resp:
                await _raise_for_error(resp, "ducking")
                body = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not duck: {err}") from err
        # A 2xx *is* the hold: `hold_id` is not optional on success any more.
        if body.get("hold_id") is None:
            raise PipewireRouterApiError(body.get("message") or "duck answered without a hold id")
        return int(body["hold_id"])

    async def async_duck_renew(self, hold_id: int, ttl_ms: int) -> bool:
        """Extend a hold's lease. `False` = the daemon no longer has it (expired,
        or the daemon restarted), so the caller should start a new hold."""
        try:
            async with self._session.post(
                f"{self._base_url}/api/duck/{hold_id}",
                json={"ttl_ms": ttl_ms},
            ) as resp:
                if resp.status == 404:
                    return False
                resp.raise_for_status()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not renew duck hold: {err}") from err
        return True

    async def async_duck_release(self, hold_id: int) -> None:
        """Release a hold (`DELETE /api/duck/{id}`). Releasing one the daemon has
        already dropped is success — the intent is "not ducking"."""
        try:
            async with self._session.delete(f"{self._base_url}/api/duck/{hold_id}") as resp:
                resp.raise_for_status()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not release duck hold: {err}") from err

    async def async_announce_group(self, group_id: str, *, url: str) -> None:
        """Announce to a named announcement group (`POST /api/announce`), which
        resolves the group's targets/priority/duck. Returns once **admitted**
        (playing/queued), not after playback."""
        payload: dict = {"announcement_group": group_id, "url": url}
        try:
            async with self._session.post(
                f"{self._base_url}/api/announce",
                json=payload,
                timeout=aiohttp.ClientTimeout(total=30),
            ) as resp:
                await _raise_for_error(resp, "announcing")
                body = await resp.json()
        except aiohttp.ClientError as err:
            raise PipewireRouterApiError(f"could not announce to group: {err}") from err
        # `admission` is the outcome on a 200 — the arbiter can legitimately reject an
        # announcement (the output is busy and the group says so) without the request
        # having failed.
        if body.get("admission") == "rejected":
            raise PipewireRouterApiError(body.get("message") or body.get("reason") or "announce rejected")
