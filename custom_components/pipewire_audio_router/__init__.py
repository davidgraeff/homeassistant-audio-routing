"""PipeWire Audio Router — talks to one bridge-daemon instance's REST API.

See ../PLAN.md Section 6/9 for why this is a custom_components integration
rather than MQTT discovery (no media_player MQTT platform exists in HA
core at all).
"""

from __future__ import annotations

import asyncio
import logging
from datetime import timedelta

import aiohttp
import voluptuous as vol
from homeassistant.config_entries import ConfigEntry
from homeassistant.const import Platform
from homeassistant.core import HomeAssistant, ServiceCall, callback
from homeassistant.exceptions import HomeAssistantError
from homeassistant.helpers import entity_registry as er
from homeassistant.helpers.aiohttp_client import async_get_clientsession
from homeassistant.helpers.typing import ConfigType
from homeassistant.helpers.update_coordinator import DataUpdateCoordinator, UpdateFailed

from . import ws_api
from .api import (
    AnnouncementGroup,
    DaemonStatus,
    MusicGroup,
    Preset,
    NowPlaying,
    NowPlayingFrame,
    OutputMeta,
    PipewireRouterApiClient,
    PipewireRouterApiError,
    PwsinkAgent,
    RoutingMatrix,
    RtpSourceState,
    SourceControl,
)
from .const import (
    ATTR_PRESET,
    CONF_HOST,
    CONF_PORT,
    DEFAULT_RTP_LATENCY_MSEC,
    DEFAULT_RTP_PORT,
    DOMAIN,
    ROUTING_WS_RECONNECT_SECONDS,
    SERVICE_ACTIVATE_PRESET,
    SERVICE_CLEANUP_ENTITIES,
    UPDATE_INTERVAL_SECONDS,
)
from .frontend import async_register_card
from .pwsink_hosts import async_reconcile_pwsink_host_devices
from .service_device import async_register_service_device
from .source_control import CONTROL_PROTOCOL, ControlState, SourceControlClient, SourceControlError, steady_position
from .voice_duck import VoiceDucker

_LOGGER = logging.getLogger(__name__)
PLATFORMS = [Platform.MEDIA_PLAYER, Platform.NUMBER, Platform.SELECT, Platform.SENSOR, Platform.SWITCH]

_EMPTY_ROUTING = RoutingMatrix(sources=[], outputs=[], links=[])


class PipewireRouterCoordinator(DataUpdateCoordinator[None]):
    """Two feeds from one daemon:

    - **Polled** state that has no push channel — RTP source, per-device
      volumes, output metadata, named groups — is refreshed on the interval and
      lives in the attributes set up below, not in `.data` (which is unused:
      every value here has a different shape and its own staleness rules).
    - **Routing** (the source×output matrix) is *pushed* over the daemon's
      the `/api/events` socket by a background task (`async_events_ws_loop`)
      and lives in `.routing`, so a re-wire is reflected instantly instead of
      up to one poll interval later.
    """

    def __init__(self, hass: HomeAssistant, entry: ConfigEntry, client: PipewireRouterApiClient) -> None:
        super().__init__(
            hass,
            _LOGGER,
            config_entry=entry,
            name=DOMAIN,
            update_interval=timedelta(seconds=UPDATE_INTERVAL_SECONDS),
        )
        self.client = client
        # Latest routing matrix, kept current by the WS task. Seeded by a
        # one-shot REST fetch at setup (`async_init_routing`) so entities have
        # it before the socket's first push arrives.
        self.routing: RoutingMatrix = _EMPTY_ROUTING
        # What each source is playing, by source node name — pushed on the same
        # socket as the matrix, but in its own low-rate frame (see the daemon's
        # now_playing.rs). Empty until the first push; a source with no entry is
        # simply not playing anything we know about.
        self.now_playing: dict[str, NowPlaying] = {}
        # Latest RTP-source state, refreshed each poll (best-effort — an older
        # daemon without an RTP source in `/api/sources` leaves this `None`). `None` = the
        # switch/number entities show unavailable.
        self.rtp: RtpSourceState | None = None
        # The port the switch enables with. The daemon only remembers a port
        # while the source is *enabled*; when it's disabled the daemon reports
        # the default, so we track the user's intended port here (and the
        # `number` entity restores it across restarts) so a chosen-but-not-yet-
        # enabled port isn't lost.
        self.rtp_desired_port: int = DEFAULT_RTP_PORT
        # Same story for the jitter-buffer latency: tracked here so a value
        # chosen while the source is disabled survives until the next enable
        # (and is restored across restarts by its `number` entity).
        self.rtp_desired_latency_msec: int = DEFAULT_RTP_LATENCY_MSEC
        # Desired per-device sendspin volumes (node_name -> 0-100), refreshed
        # each poll. Sendspin devices are virtual (no PipeWire node volume), so
        # their media_player volume comes from here, not from `.data`.
        self.sendspin_volumes: dict[str, int] = {}
        # Supplementary per-output metadata from `/api/outputs`, keyed by node
        # name, refreshed each poll. The routing matrix (which drives the
        # entities) doesn't carry the receiver IP, and the AirPlay-2 output's
        # device/area adoption needs it — so it's fetched here alongside it.
        self.outputs_meta: dict[str, OutputMeta] = {}
        # Named music/announcement groups (groups_store.rs) + the per-output
        # entity toggle, refreshed each poll. These drive which media_player
        # entities exist: one per music group + one per announcement group, plus
        # one per output when `expose_outputs` is on.
        self.music_groups: list[MusicGroup] = []
        self.announcement_groups: list[AnnouncementGroup] = []
        self.expose_outputs: bool = False
        # Music-group presets (docs/music-group-presets-plan.md), refreshed on the
        # same poll. `presets_enabled` gates the preset select entity; `presets`
        # and `active_preset` are what it offers and reports. With presets off the
        # daemon still has exactly one (`Default`), which is why nothing else here
        # has to branch on the flag.
        self.presets: list[Preset] = []
        self.active_preset: str = ""
        self.presets_enabled: bool = False
        # Which daemon build is running, refreshed each poll (best-effort — an
        # older daemon without `/api/status` leaves this `None`). Only the service
        # device reads it, to show a version and to notice an add-on update.
        self.status: DaemonStatus | None = None
        # Receiver agents by output node name, refreshed each poll: the build each
        # pw-sink host runs (shown as its device's version) and the sink it plays to
        # (a diagnostic sensor). Empty for a daemon without `/api/agents`.
        self.agents: dict[str, PwsinkAgent] = {}
        # Sources whose producer can be driven (play/pause/skip/browse), by source node
        # name — the control API each announced to the daemon — and the last state read
        # from each. A source whose last read failed has no entry in `control_states`,
        # which is what makes its media_player unavailable.
        self.source_controls: dict[str, SourceControl] = {}
        # Node names of sources that changed kind (an RTP stream adopted as a YouTube Music
        # input): their media_player is kept for the new source to take over.
        self.superseded_sources: set[str] = set()
        self.control_states: dict[str, ControlState] = {}
        self._control_clients: dict[str, SourceControlClient] = {}
        # Voice-assistant ducking (voice_duck.py). Set in `async_setup_entry`
        # right after the coordinator exists, because the ducker reads the polled
        # routing/groups/outputs state this object holds. Its enabled/level/scope
        # live on it and are owned by the switch/number/select entities.
        self.voice_duck: VoiceDucker = None  # type: ignore[assignment]

    async def _async_update_data(self) -> None:
        # Reachability first, and it is the only fatal call: everything below is
        # best-effort, so one unavailable endpoint must not take the entities
        # down. (This used to be `GET /api/media_players`, which no longer
        # exists — every output is virtual, so it had nothing to report.)
        try:
            await self.client.async_health()
        except PipewireRouterApiError as err:
            raise UpdateFailed(str(err)) from err
        # RTP state is secondary — never fail the whole update (and take the
        # media_player entities down) if only this call fails.
        try:
            self.rtp = await self.client.async_get_rtp_source()
            if self.rtp.enabled:
                # An enabled source's stored config is authoritative.
                self.rtp_desired_port = self.rtp.port
                self.rtp_desired_latency_msec = self.rtp.latency_msec
        except PipewireRouterApiError as err:
            _LOGGER.debug("rtp source state unavailable: %s", err)
            self.rtp = None
        # Sendspin volumes are secondary too — never take entities down for it.
        try:
            self.sendspin_volumes = await self.client.async_get_sendspin_volumes()
        except PipewireRouterApiError as err:
            _LOGGER.debug("sendspin volumes unavailable: %s", err)
        # Output metadata (IP/kind) is secondary too — an AP2 output simply
        # doesn't adopt an HA device if this is unavailable.
        try:
            self.outputs_meta = {o.node_name: o for o in await self.client.async_get_outputs()}
        except PipewireRouterApiError as err:
            _LOGGER.debug("outputs listing unavailable: %s", err)
        # Receiver agents, likewise secondary: without them a pw-sink host device
        # simply shows no version and its sink sensor goes unknown.
        try:
            self.agents = {a.node_name: a for a in await self.client.async_get_agents()}
        except PipewireRouterApiError as err:
            _LOGGER.debug("agent listing unavailable: %s", err)
        # Groups + the per-output toggle drive entity creation; secondary, and an
        # older daemon without these endpoints simply yields no groups.
        try:
            self.music_groups = await self.client.async_get_music_groups()
            self.announcement_groups = await self.client.async_get_announcement_groups()
            settings = await self.client.async_get_settings()
            self.expose_outputs = settings.expose_outputs_as_media_players
            self.presets_enabled = settings.presets_enabled
            presets = await self.client.async_get_presets()
            self.presets = presets.presets
            self.active_preset = presets.active
        except PipewireRouterApiError as err:
            _LOGGER.debug("groups/settings unavailable: %s", err)
        # Controllable sources, secondary like the rest: their entities go unavailable,
        # nothing else does.
        await self._async_update_controls()
        # The running build, for the service device. Secondary, and re-registering
        # the device only when the version actually changes — an add-on update is
        # the one thing that moves it, not every poll.
        try:
            status = await self.client.async_get_status()
        except PipewireRouterApiError as err:
            _LOGGER.debug("daemon status unavailable: %s", err)
        else:
            changed = self.status is None or self.status.version != status.version
            self.status = status
            if changed and self.config_entry is not None:
                async_register_service_device(self.hass, self.config_entry, self)

    async def _async_update_controls(self) -> None:
        """Refresh which sources can be driven, then read each one's state.

        The announcement list keeps its last value when the daemon cannot be asked (the
        health check above already decides availability of everything else); a producer
        that does not answer loses only its own state."""
        try:
            announced = await self.client.async_get_source_controls()
        except PipewireRouterApiError as err:
            _LOGGER.debug("source controls unavailable: %s", err)
        else:
            usable = {}
            # Node names a source had before it changed kind: their entities wait for it.
            self.superseded_sources = {old for control in announced for old in control.previous_node_names}
            for control in announced:
                if not control.url:
                    continue  # changed kind, not announced yet: only its previous names count
                if control.protocol != CONTROL_PROTOCOL:
                    _LOGGER.warning(
                        "%s announces control protocol %s, this integration speaks %s — not driving it",
                        control.node_name,
                        control.protocol,
                        CONTROL_PROTOCOL,
                    )
                    continue
                usable[control.node_name] = control
            self.source_controls = usable
        if not self.source_controls:
            self.control_states = {}
            return
        results = await asyncio.gather(
            *(self.control_client(n).async_state() for n in self.source_controls), return_exceptions=True
        )
        states: dict[str, ControlState] = {}
        for node_name, result in zip(self.source_controls, results, strict=True):
            if isinstance(result, ControlState):
                states[node_name] = steady_position(self.control_states.get(node_name), result)
            elif isinstance(result, SourceControlError):
                _LOGGER.debug("control state of %s unavailable: %s", node_name, result)
            else:
                _LOGGER.warning("unexpected error reading the control state of %s: %r", node_name, result)
        self.control_states = states

    @callback
    def control_client(self, node_name: str) -> SourceControlClient:
        """The client for a controllable source, reused while its URL stays the same."""
        url = self.source_controls[node_name].url
        client = self._control_clients.get(node_name)
        if client is None or client.url != url.rstrip("/"):
            client = SourceControlClient(async_get_clientsession(self.hass), url)
            self._control_clients[node_name] = client
        return client

    async def async_refresh_control(self, node_name: str) -> None:
        """Re-read one producer's state right after commanding it, and re-render — so a
        pause shows as paused now, not at the next poll."""
        if node_name not in self.source_controls:
            return
        try:
            state = await self.control_client(node_name).async_state()
        except SourceControlError as err:
            _LOGGER.debug("control state of %s unavailable: %s", node_name, err)
            self.control_states.pop(node_name, None)
        else:
            self.control_states[node_name] = state
        self.async_update_listeners()

    async def async_activate_preset(self, preset: str) -> None:
        """Put a preset in force, addressed by **id or name** (case-insensitively).

        The one path the service, the select entity and the card all take, so they
        cannot disagree about what "House party" means. A name is what an automation
        will have been written with, and it is what the add-on UI shows."""
        wanted = preset.strip().casefold()
        match = next(
            (p for p in self.presets if p.id.casefold() == wanted or p.name.casefold() == wanted),
            None,
        )
        if match is None:
            known = ", ".join(f"'{p.name}'" for p in self.presets) or "none"
            raise HomeAssistantError(f"unknown preset '{preset}' (configured: {known})")
        try:
            await self.client.async_activate_preset(match.id)
        except PipewireRouterApiError as err:
            raise HomeAssistantError(str(err)) from err
        # The grouping just changed, so the music-group entities are stale until the
        # next poll — which is up to UPDATE_INTERVAL_SECONDS away.
        await self.async_request_refresh()

    async def async_init_routing(self) -> None:
        """One-shot routing fetch so `source`/`source_list` are populated the
        moment entities are added. Non-fatal on failure — the WebSocket
        delivers a full snapshot on connect regardless."""
        try:
            self.routing = await self.client.async_get_routing()
        except PipewireRouterApiError as err:
            _LOGGER.debug("initial routing fetch failed, waiting for websocket: %s", err)

    @callback
    def _apply_routing(self, matrix: RoutingMatrix) -> None:
        """Store a pushed matrix and re-render every entity immediately."""
        self.routing = matrix
        self.async_update_listeners()

    @callback
    def _apply_now_playing(self, sources: dict[str, NowPlaying]) -> None:
        """Store a pushed metadata frame and re-render.

        The frame is always the *complete* picture, so assigning it (rather than
        merging) is what makes a cleared source disappear — which is the whole
        point of the daemon clearing on session end instead of letting its TTL
        expire."""
        self.now_playing = sources
        self.async_update_listeners()

    @callback
    def now_playing_for(self, source_node_name: str | None) -> NowPlaying | None:
        """What the given source is playing, if anything worth showing.

        The single lookup both the output and the music-group `media_player` use,
        so their metadata can never disagree about the same source."""
        if not source_node_name:
            return None
        entry = self.now_playing.get(source_node_name)
        if entry is None or not entry.has_metadata:
            return None
        return entry

    async def async_events_ws_loop(self) -> None:
        """Hold the daemon's one push socket (`/api/events`) open for the life of the
        config entry, applying each pushed matrix or metadata frame and reconnecting
        after a drop. Ends when the entry is unloaded (the background task is
        cancelled)."""
        while True:
            try:
                async for frame in self.client.async_event_messages():
                    if isinstance(frame, NowPlayingFrame):
                        self._apply_now_playing(frame.sources)
                    else:
                        self._apply_routing(frame)
            except PipewireRouterApiError as err:
                _LOGGER.debug("events websocket disconnected: %s", err)
            except Exception:  # noqa: BLE001 - never let the loop die on a bad frame
                _LOGGER.exception("unexpected error in the events websocket loop")
            # Socket closed/errored (or a bad frame) — back off, then reconnect.
            await asyncio.sleep(ROUTING_WS_RECONNECT_SECONDS)


async def async_setup(hass: HomeAssistant, config: ConfigType) -> bool:
    """Domain-wide setup, independent of how many daemons are configured: the
    dashboard card's WebSocket API and the card asset itself. Both are global and
    must survive a single entry being reloaded, so they don't belong in
    `async_setup_entry` — which is also why the commands can be registered before
    any coordinator exists (they resolve one per call)."""
    ws_api.async_register(hass)
    await async_register_card(hass)
    return True


async def async_setup_entry(hass: HomeAssistant, entry: ConfigEntry) -> bool:
    """Set up one bridge-daemon connection from a config entry."""
    session: aiohttp.ClientSession = async_get_clientsession(hass)
    client = PipewireRouterApiClient(session, entry.data[CONF_HOST], entry.data[CONF_PORT])
    coordinator = PipewireRouterCoordinator(hass, entry, client)
    await coordinator.async_config_entry_first_refresh()
    await coordinator.async_init_routing()

    # Live routing over the WebSocket instead of polling /api/routing. Bound
    # to the entry, so it's cancelled automatically on unload.
    entry.async_create_background_task(
        hass, coordinator.async_events_ws_loop(), f"{DOMAIN}_events_ws"
    )

    # Voice-assistant ducking: watches every `assist_satellite` and asks the
    # daemon to duck the outputs in the talking satellite's area. Inert until the
    # switch entity turns it on (off by default — see PipewireVoiceDuckingSwitch).
    coordinator.voice_duck = VoiceDucker(hass, entry, coordinator)
    coordinator.voice_duck.async_start()

    hass.data.setdefault(DOMAIN, {})[entry.entry_id] = coordinator
    # The add-on as one service device, before the platforms add entities to it —
    # created here rather than left to the entities so its version is right and a
    # later add-on update refreshes it (see service_device.py).
    async_register_service_device(hass, entry, coordinator)
    # A device per pw-sink host, also before the platforms: a PC has no device in
    # Home Assistant to inherit a room from, so this is the thing the user assigns
    # an area to and the thing an output entity then links itself to.
    async_reconcile_pwsink_host_devices(hass, entry, coordinator)
    entry.async_on_unload(
        # Hosts come and go with the routing matrix, which arrives on the
        # WebSocket as well as the poll — both land here.
        coordinator.async_add_listener(
            lambda: async_reconcile_pwsink_host_devices(hass, entry, coordinator)
        )
    )
    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    _async_register_cleanup_service(hass)
    _async_register_preset_service(hass)
    return True


@callback
def _async_register_cleanup_service(hass: HomeAssistant) -> None:
    """Register the domain-wide `cleanup_entities` service once. It deletes
    media_player registry entries whose output the daemon no longer reports —
    the manual purge for stale/renamed devices left behind as `unavailable`.
    Run it while the daemon is reachable so the live matrix is authoritative."""
    if hass.services.has_service(DOMAIN, SERVICE_CLEANUP_ENTITIES):
        return

    async def _handle_cleanup(_call: ServiceCall) -> None:
        registry = er.async_get(hass)
        removed = 0
        for entry_id, coordinator in hass.data.get(DOMAIN, {}).items():
            # New scheme: one entity per music group + per announcement group,
            # plus per output when the toggle is on. Namespaced unique_ids so the
            # kinds never collide. Anything else (incl. pre-migration
            # f"{entry_id}_{node_name}" per-output ids) is stale → removed.
            valid = {f"{entry_id}_mg_{g.id}" for g in coordinator.music_groups}
            valid |= {f"{entry_id}_ag_{g.id}" for g in coordinator.announcement_groups}
            valid |= {f"{entry_id}_src_{n}" for n in coordinator.source_controls}
            if coordinator.expose_outputs:
                valid |= {f"{entry_id}_out_{o.node_name}" for o in coordinator.routing.outputs}
            for entity in er.async_entries_for_config_entry(registry, entry_id):
                if entity.domain != "media_player":
                    continue
                if entity.unique_id not in valid:
                    registry.async_remove(entity.entity_id)
                    removed += 1
        _LOGGER.info("cleanup_entities removed %d stale media_player entit%s", removed, "y" if removed == 1 else "ies")

    hass.services.async_register(DOMAIN, SERVICE_CLEANUP_ENTITIES, _handle_cleanup)


@callback
def _async_register_preset_service(hass: HomeAssistant) -> None:
    """Register the domain-wide `activate_preset` service once.

    `entry_id` is optional because the overwhelmingly common case is one daemon;
    with several configured it must be named rather than guessed, since activating
    the wrong house's party grouping is not a subtle mistake."""
    if hass.services.has_service(DOMAIN, SERVICE_ACTIVATE_PRESET):
        return

    async def _handle_activate(call: ServiceCall) -> None:
        coordinators: dict[str, PipewireRouterCoordinator] = hass.data.get(DOMAIN, {})
        entry_id = call.data.get("entry_id")
        if entry_id is not None:
            coordinator = coordinators.get(entry_id)
            if coordinator is None:
                raise HomeAssistantError(f"no loaded config entry {entry_id}")
        elif not coordinators:
            raise HomeAssistantError("no PipeWire Audio Router config entry is loaded")
        elif len(coordinators) > 1:
            raise HomeAssistantError(
                f"{len(coordinators)} routers are configured — name one with `entry_id`"
            )
        else:
            coordinator = next(iter(coordinators.values()))
        await coordinator.async_activate_preset(call.data[ATTR_PRESET])

    hass.services.async_register(
        DOMAIN,
        SERVICE_ACTIVATE_PRESET,
        _handle_activate,
        schema=vol.Schema({vol.Required(ATTR_PRESET): str, vol.Optional("entry_id"): str}),
    )


async def async_unload_entry(hass: HomeAssistant, entry: ConfigEntry) -> bool:
    unloaded = await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
    if unloaded:
        coordinator = hass.data[DOMAIN].pop(entry.entry_id, None)
        # Stop watching satellites and hand back any duck we're holding, so a
        # reload mid-turn doesn't leave music quiet until the lease expires.
        if coordinator is not None and coordinator.voice_duck is not None:
            await coordinator.voice_duck.async_stop()
    return unloaded
