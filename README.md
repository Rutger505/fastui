# fastui

Fast, vim-style Spotify TUI for Linux (built for Arch/Hyprland, Ghostty, PipeWire). It plays
locally through the Rust core of [Fastify](https://github.com/Rutger505/fastify) (librespot
session, CDN fetch/decrypt, audio cache), cache-first, so the library shows up instantly and
cached tracks start with no network.

Status: foundation. Login, library/service layer, local playback engine and queue work
headless (`fastui recent`, `fastui play`); the TUI itself comes next.

## Install

Requirements: Rust (stable, see `rust-version` in Cargo.toml), ALSA headers (`alsa-lib`; PipeWire
plays it through `pipewire-alsa`), git.

```bash
cargo install --git https://github.com/Rutger505/fastui --locked
fastui login     # opens the browser (xdg-open; the URL is printed too)
fastui --version # version + git commit
```

`--locked` matters: `vergen` is pinned to 9.0.6 in Cargo.lock (9.1 breaks librespot's build.rs).

## Use

- `fastui`: the TUI (placeholder for now).
- `fastui login`: Spotify OAuth in the browser, redirect to `http://127.0.0.1:8898/login`.
  Reusable credentials are stored in the data dir; later runs don't log in again. Logging in on
  another machine: copy the failed redirect URL and `curl '<url>'` it on this one.
- `fastui recent`: recently played playlists/albums (Spotify's list from any device, merged with
  the ones played in fastui).
- `fastui play <uri>...`: headless playback. Track URIs play in order; one album/playlist/artist
  URI plays that context (autoplay continues after it). `open.spotify.com` links work too.
  `--null-sink` decodes without an audio device, `--seconds N` skips to the next track after N
  seconds, `--seek-ms` starts each track there.

## Paths

- Config: `~/.config/fastui/config.toml`
- Data (credentials, key store, `history.json`, `played_contexts.json`, `shuffle.json`):
  `~/.local/share/fastui`
- Cache (audio `audio/`, covers `covers/`, library snapshots `library/`): `~/.cache/fastui`
- Log: `~/.local/state/fastui/fastui.log` (`fastui.log.1` = previous, rotated at 8 MB)

Overrides (tests, a second account): `FASTUI_CONFIG_DIR`, `FASTUI_DATA_DIR`, `FASTUI_CACHE_DIR`,
`FASTUI_STATE_DIR`.

## Config

Every key is optional:

```toml
log_level = "debug"          # or EnvFilter syntax; RUST_LOG wins
audio_cache_mb = 8192        # least recently played tracks are evicted beyond it
normalisation = true         # Spotify's "Normalize volume"
normalisation_level = "normal"  # quiet (-5 dB), normal, loud (+3 dB)
volume = 100                 # start volume 0..100
```

## Architecture

- **Core** (`fastify-core`, git dependency pinned to a fastify commit, plus its patched
  `librespot-core` via `[patch.crates-io]`): session, login, key store (track → file id + audio
  key, so cached tracks need no network), CDN fetch/decrypt, audio cache (LRU by last play),
  prefetch, library/search/lyrics/autoplay over spclient and pathfinder. Never the Web API
  (api.spotify.com): it always 429s for this client id.
- **Player** (`src/player/`): the core's decrypted Ogg Vorbis stream (`TrackStream`) → symphonia
  → cpal (default device) or a null sink. Engine thread + loader threads (opening an uncached
  stream blocks on the network), position from what the output actually consumed, gapless
  preload of the next track, volume normalisation from the Spotify header (track or album gain +
  level, clamped to the peak), prefetch of the next 3 tracks into the audio cache.
- **Queue** (`src/queue.rs`): context + play order, hand-queued tracks before the context
  continues, shuffle (remembered per context), repeat off/context/track, autoplay appended when
  one context track is left.
- **Service** (`src/spotify.rs`): cache-first library (JSON snapshots, refreshed in the
  background), recently played (Spotify's + our own), search, likes, lyrics, covers
  (`i.scdn.co`, 640 px for now playing, 64/160 px for rows, disk cache of 256 MB).
- **Controller** (`src/controller.rs`): queue ↔ player ↔ service glue used by the TUI and
  `fastui play`.

## Logging

File only (the TUI owns the terminal); `FASTUI_STDERR_LOG=1` mirrors it to stderr for headless
commands. Default filter: debug for fastui and the core, info for librespot and the rest.

- INFO: one line per external event: play/pause/seek/skip with their source, track changes,
  logins, likes, autoplay, errors.
- DEBUG: decisions, skips, timings (open/stream times, library fetches, prefetch).
- WARN/ERROR: failures with context. Never tokens, credentials or auth URLs.

## Caveats

librespot is an unofficial client. Spotify protocol changes can break it, and using it is against
Spotify's terms of service.

## License

GPL-3.0 (see LICENSE), like Fastify.
