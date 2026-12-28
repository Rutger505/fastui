# fastui

> **Moved**: fastui is now the terminal app of [Fastify](https://github.com/Rutger505/fastify) (`tui/`, command `fastify`).
> Release v50 here is that program: installed copies switch over by themselves. This repo is archived.

Fast, vim-style Spotify TUI for Linux (built for Arch/Hyprland, Ghostty, PipeWire). It plays
locally through the Rust core of [Fastify](https://github.com/Rutger505/fastify) (librespot
session, CDN fetch/decrypt, audio cache), cache-first, so the library shows up instantly and
cached tracks start with no network.

Status: TUI with local playback; Spotify Connect receiver (other devices can play on fastui)
and remote control of other Connect devices and Jams; MPRIS (media keys, `playerctl`, bars).

## Install

Release binary: x86_64 Linux, glibc >= 2.39, `alsa-lib` (PipeWire plays it through `pipewire-alsa`).

```bash
mkdir -p ~/.cargo/bin
curl -fL https://github.com/Rutger505/fastui/releases/latest/download/fastui -o ~/.cargo/bin/fastui
chmod +x ~/.cargo/bin/fastui && ~/.cargo/bin/fastui setup --now
fastui login     # opens the browser (xdg-open; the URL is printed too)
fastui --version # version + git commit
```

From source instead: Rust (stable, see `rust-version` in Cargo.toml), ALSA headers, git, then
`cargo install --locked --git https://github.com/Rutger505/fastui`. `--locked` matters: `vergen` is
pinned to 9.0.6 in Cargo.lock (9.1 breaks librespot's build.rs). Auto-updates replace it with releases.

`fastui setup --now` enables auto-updates (below); skip it to update by hand with `fastui update`.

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
- `fastui upload-logs`: upload the log since the last upload now (see Log upload); prints the
  object key, or the error with exit code 1.

## TUI

- **Sidebar**: tabs (Home, Search, Liked Songs, Playlists, Albums, Artists, Made For You,
  Queue) over the library (Liked Songs + your playlists, ♪ = playing).
- **Main**: the tab or an opened playlist/album/artist page (page history: `h` goes back).
  Home = recently played playlists/albums/Liked Songs (any device) plus artists played here.
  Rows have covers (kitty graphics in Ghostty/kitty, sixel/iTerm2 elsewhere, halfblocks
  otherwise). Playlists without an uploaded picture get a 2x2 of their first album covers,
  like Spotify (one cover when there are fewer than 4 albums).
- **Now playing bar**: cover, title, artists, album, progress, shuffle/repeat/volume, ♥.
- **Now playing view** (`i`): big cover + lyrics (synced ones follow the song).
- Starts from the cached snapshots (no network for the first frame), refreshes in the
  background (at most every 5 min per page, `R` forces); covers pop in when loaded. Errors show
  as they are on the page and in the status line.

Keys (vim notation; `<C-h>` = Ctrl+h). Only Ctrl+h/j/k/l move focus between panes (also while
typing in the search box; Escape is never needed for that): plain `h`/`l` never leave the pane.

- Focus: `<C-h>` `<C-j>` `<C-k>` `<C-l>` (left/down/up/right pane)
- Move: `j`/`k` (or arrows), `gg`/`G` top/bottom, `<C-d>`/`<C-u>` half page, `<C-f>`/`<C-b>`
  page
- `Enter`: open (playlist/album/artist) or play (track, in its context from there); in the
  sidebar: open; on the bar: now playing view
- `l`: open (on a track: its album; in the sidebar it opens but the focus stays there);
  `h`/`Backspace`: back (at the first page: nothing)
- `P`: play the selected playlist/album/artist (or track) directly
- `/` (or `f`): search the focused list: the open page (playlist, album, Liked Songs, Queue, …)
  or the Library pane. Live matches while typing, Enter keeps the filter, Esc clears it. Never
  leaves the page; on the Search tab it focuses the search box, on Now Playing it does nothing
- `2`: search Spotify from anywhere: the Search tab with the cursor in the box (live results
  while typing, Enter searches now, Esc/↓ to the results); in the box `<C-w>` deletes a word,
  `<C-u>` the line
- Playback: `Space` play/pause, `n` next, `p` previous, `<`/`,` and `>`/`.` seek 5 s,
  `+`/`=` and `-`/`_` volume, `s` shuffle, `r` repeat off/all/one
- `a`: add the selected track to the queue
- `d`: remove: a queued track (Queue tab), the selected track from an own or collaborative
  playlist (its page), or the selected playlist from the library (Playlists tab or the Library
  pane: deletes your own, unfollows others'; asks y/n first)
- `A`: add the selected (else playing) track to one of your own or collaborative playlists
  (picker; ✓ marks the ones that already have it)
- `N`: new playlist (type its name, Enter creates, Esc cancels); `e`: rename the selected or
  open own playlist
- `c`: devices: move playback to another device or here, leave a Jam
- `x`: like/unlike the playing track; `X`: the selected track, or save/unsave the selected album
  and follow/unfollow the selected artist (on an album/artist page without a selected row: that
  album/artist). Liked tracks, saved albums and followed artists get a ♥
- `S`: save/unsave the open album, follow/unfollow the open artist (whatever row is selected);
  on other pages the selected album/artist row
- `ga`/`gr`: album/artist of the selected (else playing) track; `gp`: what's playing
- `gl`: upload the log now (Log upload); the status line shows the object key or the error
- `i`: now playing view; `1`-`8`: tabs; `R`: reload the page; `?`: all keys, grouped by category (`/` in there filters by key, description or category); `q`/Esc: close the now playing view, help or a picker; `<C-c>`: quit

## MPRIS (media keys, playerctl, bars)

While the TUI runs it is `org.mpris.MediaPlayer2.fastui` on the session bus
(`fastui.instance<pid>` if another fastui holds the name), so media keys, `playerctl -p fastui`
and bar/OSD widgets see and control it.

- Play/pause/stop/next/previous, seek and set position, volume, shuffle, loop
  (`None`/`Playlist`/`Track` = repeat off/all/one) go the same way as the playback keys, so
  they also control the remote device while fastui shows `⇄ on <device>`. Logged with source
  `mpris`.
- Metadata: title, artist, album, length, art URL (640 px cover), `xesam:url` (open.spotify.com).
- Stop pauses (queue and position stay). No track list, playlists or `OpenUri`.
- No session bus: a warning in the log, the TUI runs on without it.

## Remote control (Connect, Jam)

fastui follows the account's Connect cluster (its own receiver, see "Spotify Connect", is left
out). The playback keys (Space, `n`/`p`, seek, `s`, `r`, volume, `a`, `d` in the Queue, Enter/`P` on
tracks and contexts) go to one target:

- **Local** (default): fastui's own player, as before.
- **A Connect device**: when another device (phone, PC) plays while fastui doesn't (or fastui
  has nothing loaded), the keys switch to it; they follow playback when it moves to another
  device and fall back to local when nothing is active. The bar, now playing view and Queue tab
  then show that device's state (position extrapolated between cluster updates, titles/covers
  from the core's track metadata). Commands are optimistic (undone when they fail) and sent in
  order by one worker. Volume moves the device's own volume. `P` on a context starts on a random
  track when the device shuffles and keeps its shuffle state (sent with the play).
- **A Jam** this account is a guest in: join it on the phone, fastui picks it up by itself (Jam
  push, change of active device, at startup, else a check every ~50 s), pauses local playback and
  all playback keys go to the Jam until the account leaves it (on the phone, or "Leave the Jam" in
  the `c` picker). Phone on the host's speaker: plain Connect commands to the host's device (like
  Fastify's CONTROL mode), volume included. Phone listening along: skips, seeks and queue edits are
  relayed through the Jam (`jam_command`), play/pause and volume go to the phone. No joining or
  hosting from fastui; a Jam this account hosts is controlled through the device that plays it.

**Moving playback** (Connect transfer), in the `c` picker: Enter on a device moves what the bar
shows there (track, position, hand-queued tracks, shuffle, repeat, play/pause) and the keys
follow; Enter on "This fastui" takes over from the device that plays. The device that already
plays: only the keys move. The bar says `⇄ switching to <device>…` until the cluster names the new
device (or fastui loaded the incoming state); playback keys wait meanwhile. Refused, device gone or
not there within 8 s: the error is shown and the keys go back to what's really active. Not
possible: while in somebody else's Jam, or to/from fastui with `[connect] enabled = false`. The order
of a shuffled context isn't part of a transfer: the receiver shuffles again.

Indicator: the bar title says `⇄ on <device>` / `⇄ on Jam · <host> on <device>` while remote,
`on this computer · <device> playing (c to control)` while local and another device plays.

## Updates

Every push to `main` that changes the source (`src/`, `build.rs`, `Cargo.*`) is a release: `.github/workflows/release.yml` tests
and builds it and publishes GitHub release `v<n>` (n = first-parent commits on main) with the
binary `fastui` (x86_64, glibc >= 2.39) and the manifest `update.json` (`version`, `commit`,
`url`, `sha256`, `size`). A red build publishes nothing; a newer push cancels a running build.

- `fastui update`: reads the latest release's manifest, downloads the binary next to the installed
  one, checks size + sha256, runs it (`--build-commit` must be the release's commit, which also
  proves it loads on this system) and renames it into place. Anything wrong: the installed one
  stays. Installs into the cargo root the running fastui lives in (`<root>/bin/fastui`), else
  cargo's default root (CARGO_INSTALL_ROOT, CARGO_HOME, `~/.cargo`). Already up to date: says so,
  exit 0. One at a time (`~/.cache/fastui/update.lock`; a second one waits, then usually finds
  nothing to do). A running TUI keeps running the old binary, but notices the new build (its
  binary's mtime, checked every 30 s, then `--build-commit`): a notice plus `new version installed:
  restart` on the right of the status line. A newer release that isn't installed yet shows nothing.
- `fastui update-listen`: the checker, run by the systemd user unit `fastui-update`. Check = the
  latest release's commit vs the commit of the installed binary (`<root>/bin/fastui
  --build-commit`); any difference updates, so a local dev build in the cargo root gets replaced.
  When: at start (failed checks retry after 5 s, doubling up to 5 min, until one succeeds: boot
  without DNS; later failures retry after 5 min), on every published release (GitHub webhook →
  ntfy.sh topic `rutger505-fastui-e62425a0940f322f`, message `{{.action}} {{.release.tag_name}}`;
  other actions ignored), on every (re)connect of that stream, and every 30 min as fallback.
  Outdated: `fastui update` as transient unit `fastui-update-run` (`systemd-run --user --wait`)
  when the listener runs under systemd, else as a child process. Success: the listener re-execs the
  new binary (same pid). Failure: that commit is retried after 30 min, a newer one at once
  (`~/.local/state/fastui/update.failed`, `<sha> <unix secs>`).
- `fastui setup [--now]`: writes `~/.config/systemd/user/fastui-update.service` (ExecStart = the
  installed fastui + `update-listen`, PATH with its dir, CARGO_HOME when set), `daemon-reload`,
  `enable`; `--now` also (re)starts it. Safe to rerun (e.g. after moving the cargo root).
- `fastui update-status`: running, installed and latest build, update state, listener state.
- Logs: `journalctl --user -u fastui-update` (listener), `-u fastui-update-run` (update), and
  `fastui.log`.

Test overrides: `FASTUI_UPDATE_URL` (manifest URL, e.g. a local HTTP server), `CARGO_INSTALL_ROOT`,
`FASTUI_SETUP_NO_SYSTEMCTL=1` (setup only writes the unit; with `XDG_CONFIG_HOME` for the unit dir).

## Paths

- Config: `~/.config/fastui/config.toml`
- Data (credentials, key store, `history.json`, `played_contexts.json`, `shuffle.json`,
  `queue.json`): `~/.local/share/fastui`. `queue.json` = the last local queue + position: the
  TUI starts with that track paused there (whole queue, shuffle, repeat), play resumes; saved on
  queue changes, pause, every 15 s while playing and on quit, removed when the queue ended
- Cache (audio `audio/`, covers `covers/`, library snapshots `library/`): `~/.cache/fastui`
- State: `state.json` (last volume, written a second after it last changed and on quit; wins
  over the config's `volume` on start), `update.failed` (auto-update), `log_upload.json` (Log
  upload: marker, recent attempts, pending reasons, crash flag)
- Log upload key: `~/.config/fastui-logs/env` (`$XDG_CONFIG_HOME`; `FASTUI_LOGS_ENV` overrides)
- Log: `~/.local/state/fastui/fastui.log` (`fastui.log.1` = previous, rotated at 8 MB);
  `stderr.log` next to it catches anything printed to stderr while the TUI runs

Overrides (tests, a second account): `FASTUI_CONFIG_DIR`, `FASTUI_DATA_DIR`, `FASTUI_CACHE_DIR`,
`FASTUI_STATE_DIR`. `FASTUI_NULL_SINK=1`: the TUI decodes without an audio device.
`FASTUI_CONNECT_ONLY=<device id>`: remote commands and transfers only to/from that Connect device (also when
it's a Jam's host device) (tests on a real account).

## Config

Every key is optional:

```toml
log_level = "debug"          # or EnvFilter syntax; RUST_LOG wins
audio_cache_mb = 8192        # least recently played tracks are evicted beyond it
normalisation = true         # Spotify's "Normalize volume"
normalisation_level = "normal"  # quiet (-5 dB), normal, loud (+3 dB)
volume = 100                 # start volume 0..100 until fastui saved one (state.json)
covers = true                # covers in the TUI

[connect]                    # Spotify Connect receiver (while the TUI runs)
enabled = true
name = "fastui (laptop)"     # name in other devices' pickers; default "fastui (<hostname>)"

[keys]                       # action = [keys]; replaces that action's defaults
next = ["n", "<C-n>"]
focus_left = ["<C-h>", "H"]
```

Action names: `?` in the TUI lists them with their keys (also `Action` in `src/tui/keys.rs`).
A key taken by an override is removed from the action that had it. `search` is the local
search (`/`); global search is `tab_search` (`2`). Old names still work, their keys are added
to the new action's: `filter` (now `search`), `remove_from_queue` (now `remove`).

## Spotify Connect

While the TUI runs, fastui is a Connect device (type computer, `[connect] name`, default
"fastui (<hostname>)"): phones/PCs list it, transfer or start playback on it and control it (pause/resume,
skip, previous, seek, shuffle/repeat, volume, queue edits). Playing in fastui itself makes it the
account's active device (the other one stops); another device taking over pauses fastui; quitting
unlists it. Controlling other devices: "Remote control" above.

- `src/connect.rs`: request polling (`connect_next_request`, backoff 2 s doubling to 32 s),
  `ConnectRequest` → controller calls, the published `LocalPlayer` (queue + player status).
  Requests run on the event loop; the new state is set before the reply (the reply PUTs it).
  Published on real changes (track, play state, queue, options, volume, seeks), not on position
  ticks. Player commands are async: right after a request its intent (play state, position)
  stands in for the player status until the player gets there (max 10 s).
- Queue entries have stable uids (`queue::Uid`, published as 16 hex): SkipNext/SetQueue refer to
  them (SkipNext falls back to the track uri).
- Big contexts arrive with stub tracks (id only): shown as "…", playable, filled by `Metadata`
  events; unavailable ones are dropped.
- Contexts fastui knows (playlist/album/artist/Liked) become its own; others (radio, ...) play as
  a track list and are published with their original uri. Connect plays aren't recorded in
  Home's played contexts (Spotify's recently played has them).
- Volume: Connect 0..65535 ↔ fastui 0..100; the value another device set is echoed back while
  ours stays at that step, so its slider doesn't jump.
- Not done: Jam queue metadata (who added what) isn't kept.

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
- **Queue** (fastify-core's `playback/queue.rs`): one play order (played, current, upcoming),
  hand-queued tracks before the context continues and kept in the history once played (previous
  goes back through them, last 100), jumps put the skipped tracks in the history, shuffle
  (remembered per context), repeat off/context/track, autoplay appended when one context track
  is left. A new context starts a fresh history and keeps the unplayed hand-queued tracks.
- **Playback errors** (core's `rules::playback_error`): unavailable tracks (no playable file,
  unknown) are skipped; playback stops after 3 transient (network) errors in a row.
- **Service** (`src/spotify.rs`): cache-first library (JSON snapshots, refreshed in the
  background), recently played (Spotify's + our own), search, likes, lyrics, covers
  (`i.scdn.co`, 640 px for now playing, 64/160 px for rows, disk cache of 256 MB).
- **Controller** (`src/controller.rs`): queue ↔ player ↔ service glue used by the TUI and
  `fastui play`.
- **Resume** (`src/resume.rs`): `queue.json` load/save; restored before Connect starts, paused
  (Connect never activates for it, a load error stops on the track instead of skipping on).
- **Remote** (`src/remote.rs`): long-poll/command glue around the core's shared model
  (`playback::remote`: Connect cluster + Jam state, control target, optimistic commands).
- **Connect** (`src/connect.rs`): Spotify Connect receiver on top of the controller (above).
- **MPRIS** (`src/mpris.rs`): `mpris-server` (zbus) on the session bus; calls become the same
  playback controls as keys, state is synced from the bar every event-loop turn.
- **TUI** (`src/tui/`): ratatui + crossterm event stream on tokio; redraws on events, 4 fps
  only while playing, idle otherwise. Covers download/decode/encode off the UI thread and are
  cached encoded per size; only visible rows are drawn.

## Logging

File only (the TUI owns the terminal); `FASTUI_STDERR_LOG=1` mirrors it to stderr for headless
commands. `update`, `update-listen`, `update-status`, `setup` always log to stderr too (journal). Default filter: debug for fastui and the core, info for librespot and the rest.

- INFO: one line per external event: play/pause/seek/skip with their source, track changes,
  logins, likes, autoplay, errors.
- DEBUG: decisions, skips, timings (open/stream times, library fetches, prefetch).
- WARN/ERROR: failures with context. Never tokens, credentials or auth URLs.

## Log upload

Logs of a bug reach S3 without copying files, like Fastify's (its README "Log upload"). Body,
object key, limits and SigV4 signing come from the core (`fastify_core::logupload`); fastui keeps
the state, schedules and does the PUT (`src/logupload.rs`), in a background task.

- **Where**: private bucket `fastui-logs` on `https://cdn.rutgerpronk.com` (SeaweedFS S3),
  path `fastui/<hostname>/<YYYY-MM-DD>/<HHMMSS>-<reasons>.log` (UTC; several reasons joined by
  `_`, e.g. `crash_warn`).
- **Content**: header (fastui version + commit, host + OS + kernel, effective log filter,
  reasons, UTC time, whether the log starts at the last upload), then only the `fastui.log.1` +
  `fastui.log` lines after the marker (file + byte offset where the last successful upload
  ended; follows the file when it's rotated at startup). No marker → from the oldest line.
  Newest ~1 MB at most; a line still being written waits for the next upload.
- **Triggers**: `crash` (panic: flag in `log_upload.json`, uploaded on the next TUI start),
  `warn` (every WARN/ERROR line that reaches `fastui.log`, fastui's, the core's and librespot's;
  not the uploader's own, else a failed upload causes the next one; an unavailable track is INFO),
  `manual` (`gl` in the TUI, `fastui upload-logs`). Automatic uploads only run while the TUI runs.
- **Limits** (automatic only; manual has none): triggers within 5 s become one upload, then min
  5 min between attempts, failed ones too (crash excepted), max 12 successful uploads per rolling
  24 h (failed attempts don't count: offline, librespot's warnings would use up the day); still
  limited when the timer fires → it waits again. Nothing new since the marker → skipped. Pending reasons
  survive a restart and are retried at the next TUI start.
- **Failure**: marker and pending reasons stay; retried after 1 min, doubling up to 30 min, 6
  times (the limits still apply), then at the next trigger. A manual upload takes pending reasons
  along.
- **Key**: write-only (can only put objects in that bucket), read at runtime from
  `~/.config/fastui-logs/env`, never in git:

  ```sh
  FASTUI_LOGS_ACCESS_KEY=…
  FASTUI_LOGS_SECRET_KEY=…
  # FASTUI_LOGS_BUCKET=fastui-logs
  ```

  `export ` prefixes, quotes and comments are fine; `FASTUI_LOGS_ENV=<file>` reads another file.
  No file → upload off (one INFO line at start; `gl` says so).
- **Logging**: start + success INFO (lines, bytes, key, ms), debounce/skip DEBUG, failure WARN
  with HTTP status + S3 `<Code>: <Message>` (never the full error body). Never the key or the
  `Authorization` header.
- **Fetch** (MinIO client with an alias for the CDN's S3, `rcdn` on Rocky's VM):
  `mcli ls --recursive rcdn/fastui-logs/fastui/`, `mcli cat rcdn/fastui-logs/fastui/<host>/<date>/<file>.log`.

## Caveats

librespot is an unofficial client. Spotify protocol changes can break it, and using it is against
Spotify's terms of service.

## License

GPL-3.0 (see LICENSE), like Fastify.
