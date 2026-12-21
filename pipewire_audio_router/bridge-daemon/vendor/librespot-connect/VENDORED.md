# Vendored librespot-connect 0.8.0

The crates.io release of librespot-connect 0.8.0 (upstream commit
d36f9f1907e8cc9d68a93f8ebc6b627b1bf7267d, `connect/`), MIT, with one patch.
Wired in through `[patch.crates-io]` in `bridge-daemon/Cargo.toml`.

## Patch: an empty `skip_to` uri no longer hides the track's uid

`src/model.rs`, `TryFrom<SkipTo> for PlayingTrack`. When you tap a track in a
playlist that is already playing, the Spotify mobile app sends a `play` command
whose `skip_to` has `track_uri: ""` next to the `track_uid` that names the
track. 0.8.0 takes the first field that is present, so it looks up the empty
uri, fails ("Failed to resolve index by Some(Uri(""))") and falls back to index
0. The result is that the current track restarts instead of the one you tapped.
Next and Previous are separate commands and were not affected.

The fix treats an empty uri or uid as absent. It is the same change as upstream
librespot's `dev` branch, so drop this vendored copy once a release containing
it is out.
