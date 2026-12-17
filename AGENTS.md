# fastui: agent notes

Vim-style Spotify TUI (Rust, Linux) on Fastify's core (`fastify-core`, git dep). Paths, config, architecture, logging: README. Rutger is the only user.

## Rules

- **Merge to main**: no PRs, never commit on `main` itself: branch in a worktree `../fastui-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` with subject `Merge <branch>: <what changed, for users>`.
- **License GPL-3.0** (LICENSE), like Fastify.
- **Never the Web API** (api.spotify.com): always 429s for the desktop client id. Everything goes through the core (spclient, pathfinder, extended metadata).
- **Core changes** go to Rutger505/fastify (`rust/core`, its own rules), never patched here. Then bump the `rev` of BOTH `fastify-core` and `[patch.crates-io] librespot-core` in Cargo.toml to the new fastify commit, `cargo update -p fastify-core -p librespot-core`, check `vergen` stays 9.0.6.
- **Logging**: `tracing` to the file only while the TUI runs (never stderr then). State changes/external events `info` (one line, play/skip/seek with source), decisions/skips/timings `debug`, failures `warn`/`error` with `{e:#}` context, no silently swallowed errors (log why something is ignored). Never tokens, credentials, OAuth URLs.
- **Check**: `cargo clippy --all-targets` clean, `cargo test`.
- Text (UI, docs, commits) English.

## Layout

- `src/player/`: `mod.rs` API (`Player`, `PlayRequest`, `PlayerEvent`, `Status`), `engine.rs` thread (decode, gapless append, position, events), `decoder.rs` symphonia over `TrackStream`, `output.rs` buffer + cpal/null sink, `prefetch.rs`.
- Queue model, history/played contexts/shuffle per context, JSON store, Connect receiver rules: the core's `playback` module (`crate::queue`, `crate::history`, `crate::store` re-export it), shared with the Android app. Behaviour changes go there.
- `src/controller.rs` queue ↔ player ↔ service glue; `src/connect.rs` runs Connect requests on the controller, builds the published state; `src/resume.rs` last queue (`queue.json`) restored paused on startup.
- `src/remote.rs` remote control: pure cluster/Jam state, control target, transfers, optimistic commands (unit tests) + long-poll/command glue; `App::control` routes every playback key through it.
- `src/spotify.rs` service (cache-first snapshots, login); `src/covers.rs`; `src/models.rs` serde models converted from core records.
- `src/tui/`: `mod.rs` startup + event loop, `app.rs` state/keys → actions/loading, `pages.rs` page items + selection/scroll/filter, `ui.rs` drawing, `images.rs` cover cache, `keys.rs` keymap + `[keys]`, `focus.rs` spatial pane moves, `term.rs` terminal/stderr/alsa.
- `build.rs` embeds the git commit (`FASTUI_COMMIT`, `--version`, hidden `--build-commit`).
- `src/update/`: `mod.rs` `fastui update` (clone + `cargo install --path`, verify), status, failed state; `listen.rs` `update-listen` (checks, schedule, re-exec); `push.rs` ntfy push stream; `setup.rs` systemd user unit. README "Updates".

## Testing

- TUI in tmux: `tmux new-session -d -s fastui-test -x 160 -y 45 'FASTUI_NULL_SINK=1 FASTUI_DATA_DIR=… ./target/debug/fastui'`, `send-keys`, `capture-pane -p`. Covers are halfblocks there. Leave ~0.3 s between `Escape` and the next key (legacy input reads Esc+key as Alt+key).
- Headless: `fastui play <uri> --null-sink` (no sound card needed), `fastui recent`. `FASTUI_DATA_DIR`/`FASTUI_CACHE_DIR` = separate account/test dirs; `FASTUI_STDERR_LOG=1` = logs on stderr.
- Remote control: never send commands to Rutger's devices or join/leave a real Jam. Watching the cluster read-only is fine: run the TUI with `FASTUI_CONNECT_ONLY=<probe device id>` (or a bogus id: refuses everything) and don't press playback keys while it shows `⇄ on <his device>`. Commands only against a fastify-probe `target` in its own data dir (credentials copied, own `keys/device_id`), and only while nothing of his is active: a probe with a track activates and his Fastify phone claims it back (`DEACTIVATED by …`). Routing/optimistic logic: unit tests in `remote.rs` + TestBackend tests in `tui/mod.rs`. Receiver for remote e2e: a second fastui (fastui-test, current core) beats the old probe `target` (ignores `skip_to`). Probe `target` takes a bare track id: a full uri leaves a malformed state in the cluster that 400s every player registration (fastify#24; fix: play anything in the official app). Transfer e2e: two fastuis, each `FASTUI_CONNECT_ONLY=<the other's id>`; `kill -STOP` one = a device that doesn't answer. tmux sessions inherit the first session's env: pass `FASTUI_*` inline (`env … ./target/debug/fastui`), never two instances with one data dir/device id.
- Connect receiver tests: separate test account dir (own `keys/device_id`), remote side = `fastify-probe <dir> connect` / `cmd <fastui id> …` (fastify README "Spotify Connect"); commands only to fastui's own device id, and before making fastui active check `connect` that no other device is playing.
- Updates: `CARGO_INSTALL_ROOT=/tmp/…` + `FASTUI_UPDATE_URL=<local bare repo with main>` + `FASTUI_CACHE_DIR`/`FASTUI_STATE_DIR`; setup: `XDG_CONFIG_HOME=/tmp/…` + `FASTUI_SETUP_NO_SYSTEMCTL=1`. Never into the real cargo root / user units on a test machine.

## Pitfalls

- `vergen` pinned to 9.0.6 in `Cargo.lock` (9.1 breaks librespot build.rs). Don't `cargo update` it; install with `--locked`.
- `FastifyCore::open_track` blocks via `block_on` on the core's runtime: never call it on a tokio worker (panics). The engine calls it on its own loader threads.
- The core logs through the `log` crate: bridged by tracing-subscriber's `tracing-log`; Linux has no core log sink otherwise.
- Core records other than `TrackInfo`/`ArtistRef` aren't serde: convert to `models.rs` types for snapshots.
- Cover ids: the core hands out the 640 px file id; other sizes of the same picture = same hash, different 16-hex prefix (`covers::SIZES`). Unknown prefixes (uploaded playlist covers, mosaics) only in their own size.
- fastify-core `KeyStore::put` uses one tmp file per track: two concurrent first opens of the same uncached track (preload + prefetch) race, one gets ENOENT. Controller never prefetches the preloaded track; the loader retries an `Other` error once. Proper fix belongs in the core.
- cpal 0.17 ALSA reports POLLERR (device gone/suspended) as `BackendSpecific` and keeps polling: thousands of errors/s. `output.rs` rebuilds on any non-underrun error, logs only the first, backs off.
- alsa-lib prints its own errors to stderr (no device, bad PCM): `term::enter` silences its handler and points fd 2 at `<state>/stderr.log` while the TUI runs.
- ratatui-image's terminal query reads stdin: only before `EventStream` starts. It runs after the first frame (text first) with a 500 ms timeout (detached tmux never answers).
- Kitty covers are unicode placeholders whose fg colour encodes the image id: never restyle cover cells (selection bg goes on the text area only).
- Recently played from Spotify has no artists (the core drops them): Home shows artists only when played in fastui.
- Followed artists: the core only lists ids; names come from artist pages (cached per artist in the snapshot).
- Never `cargo install --git` with a kept `--target-dir`: git sources aren't content-fingerprinted, it reinstalls the old build. `update` clones + `cargo install --path`.
- Update check compares the INSTALLED binary's `--build-commit`, never the running listener's `COMMIT` (stale after an update until it re-execs). Old binaries without `--build-commit` count as outdated.
- `update-listen` picks `systemd-run` when INVOCATION_ID is set (any systemd unit, also e.g. buildq's): build output then lands in `journalctl --user -u fastui-update-run`, not on its stderr.
- User units can't really order after `network-online.target` (system target): the startup check backoff is what covers boot without DNS.
