# fastui

Fast, vim-style Spotify TUI for Linux (built for Arch/Hyprland, Ghostty, PipeWire). It plays
locally through the Rust core of [Fastify](https://github.com/Rutger505/fastify) (librespot
session, CDN fetch/decrypt, audio cache), cache-first, so the library shows up instantly and
cached tracks start with no network.

Status: TUI with local playback (no Spotify Connect yet).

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

- `fastui`: the TUI (runs the login first when there are no credentials).
- `fastui login`: Spotify OAuth in the browser, redirect to `http://127.0.0.1:8898/login`.
  Reusable credentials are stored in the data dir; later runs don't log in again. Logging in on
  another machine: copy the failed redirect URL and `curl '<url>'` it on this one.
- `fastui recent`: recently played playlists/albums (Spotify's list from any device, merged with
  the ones played in fastui).
- `fastui play <uri>...`: headless playback. Track URIs play in order; one album/playlist/artist
  URI plays that context (autoplay continues after it). `open.spotify.com` links work too.
  `--null-sink` decodes without an audio device, `--seconds N` skips to the next track after N
  seconds, `--seek-ms` starts each track there.

## TUI

- **Sidebar**: tabs (Home, Search, Liked Songs, Playlists, Albums, Artists, Made For You,
  Queue) over the library (Liked Songs + your playlists, ♪ = playing).
- **Main**: the tab or an opened playlist/album/artist page (page history: `h` goes back).
  Home = recently played playlists/albums/Liked Songs (any device) plus artists played here.
  Rows have covers (kitty graphics in Ghostty/kitty, sixel/iTerm2 elsewhere, halfblocks
  otherwise).
- **Now playing bar**: cover, title, artists, album, progress, shuffle/repeat/volume, ♥.
- **Now playing view** (`i`): big cover + lyrics (synced ones follow the song).
- Starts from the cached snapshots (no network for the first frame), refreshes in the
  background (at most every 5 min per page, `R` forces); covers pop in when loaded. Errors show
  as they are on the page and in the status line.

Keys (vim notation; `<C-h>` = Ctrl+h). Ctrl+h/j/k/l always move focus between panes, also
while typing in the search box; Escape is never needed for that.

- Focus: `<C-h>` `<C-j>` `<C-k>` `<C-l>` (left/down/up/right pane)
- Move: `j`/`k` (or arrows), `gg`/`G` top/bottom, `<C-d>`/`<C-u>` half page, `<C-f>`/`<C-b>`
  page
- `Enter`: open (playlist/album/artist) or play (track, in its context from there); in the
  sidebar: open; on the bar: now playing view
- `l`: open (on a track: its album); `h`/`Backspace`: back (at the first page: to the sidebar)
- `P`: play the selected playlist/album/artist (or track) directly
- `/`: search from anywhere (live results while typing, Enter searches now, Esc/↓ to the
  results); in the box `<C-w>` deletes a word, `<C-u>` the line
- `f`: filter the current list (Enter keeps it, Esc clears)
- Playback: `Space` play/pause, `n` next, `p` previous, `<`/`,` and `>`/`.` seek 5 s,
  `+`/`=` and `-`/`_` volume, `s` shuffle, `r` repeat off/all/one
- `a`: add the selected track to the queue; `d`: remove it (Queue tab)
- `x`: like/unlike the playing track; `X`: the selected track
- `ga`/`gr`: album/artist of the selected (else playing) track; `gp`: what's playing
- `i`: now playing view; `1`-`8`: tabs; `R`: reload the page; `?`: all keys; `q`/`<C-c>`: quit

## Paths

- Config: `~/.config/fastui/config.toml`
- Data (credentials, key store, `history.json`, `played_contexts.json`, `shuffle.json`):
  `~/.local/share/fastui`
- Cache (audio `audio/`, covers `covers/`, library snapshots `library/`): `~/.cache/fastui`
- Log: `~/.local/state/fastui/fastui.log` (`fastui.log.1` = previous, rotated at 8 MB);
  `stderr.log` next to it catches anything printed to stderr while the TUI runs

Overrides (tests, a second account): `FASTUI_CONFIG_DIR`, `FASTUI_DATA_DIR`, `FASTUI_CACHE_DIR`,
`FASTUI_STATE_DIR`. `FASTUI_NULL_SINK=1`: the TUI decodes without an audio device.

## Config

Every key is optional:

```toml
log_level = "debug"          # or EnvFilter syntax; RUST_LOG wins
audio_cache_mb = 8192        # least recently played tracks are evicted beyond it
normalisation = true         # Spotify's "Normalize volume"
normalisation_level = "normal"  # quiet (-5 dB), normal, loud (+3 dB)
volume = 100                 # start volume 0..100
covers = true                # covers in the TUI

[keys]                       # action = [keys]; replaces that action's defaults
next = ["n", "<C-n>"]
focus_left = ["<C-h>", "H"]
```

Action names: `?` in the TUI lists them with their keys (also `Action` in `src/tui/keys.rs`).
A key taken by an override is removed from the action that had it.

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
- **TUI** (`src/tui/`): ratatui + crossterm event stream on tokio; redraws on events, 4 fps
  only while playing, idle otherwise. Covers download/decode/encode off the UI thread and are
  cached encoded per size; only visible rows are drawn.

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
