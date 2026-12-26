# fastui: agent notes

Vim-style Spotify TUI (Rust, Linux) on Fastify's core (`fastify-core`, git dep). Rutger is the only user. README = user-facing behaviour (keys, config, paths, Connect, updates); this file = where and how to change things.

## Commands

```bash
cargo clippy -q --all-targets --message-format=short --color=never   # must be clean
cargo test -q                       # unit tests only (no tests/ dir), no network/account needed
cargo test -q connect::              # one module or name substring
cargo build -q --message-format=short --color=never
FASTUI_NULL_SINK=1 FASTUI_DATA_DIR=… ./target/debug/fastui   # TUI without a sound card
./target/debug/fastui play <uri|open.spotify.com link> --null-sink --seconds 5   # headless
FASTUI_STDERR_LOG=1 ./target/debug/fastui recent              # headless, logs on stderr
```

- No `cargo fmt`: there's no rustfmt config and the code isn't rustfmt-formatted (it would rewrite nearly every file). Format by hand like the surrounding code (long lines are fine).

## Map

- `src/main.rs`: clap `Cmd` (login, recent, play, update, update-listen, update-status, setup) + headless `play` loop; no subcommand → `tui::run`.
- `src/lib.rs`: modules; `crate::{queue, history, store}` re-export `fastify_core::playback::*` (no `src/queue.rs` any more).
- `src/config.rs` `Config`/`ConnectConfig` (`config.toml`); `src/paths.rs` `Paths` (XDG dirs, `FASTUI_*_DIR` overrides, file names); `src/logging.rs` filter (`expand`, `directives`) + file/stderr init.
- `src/spotify.rs` `Spotify`: service over `FastifyCore`; `cached_x()` (snapshot, no network) / `x().await` (fetch + store snapshot) pairs, `Snapshots` key = JSON file in `<cache>/library`; login, search, likes, lyrics, autoplay.
- `src/models.rs`: serde snapshot models (`Playlist`, `Album`, `Artist`, `AlbumPage`, `ArtistPage`, `SearchResults`, `Lyrics`) via `From<core record>`; re-exports `Track` (= core `TrackInfo`), `ContextRef`, `ContextInfo`, `PlayedContext`.
- `src/covers.rs` `Covers` disk cache, `CoverSize`, `sized_url`, `mosaic_url` (2x2 `mosaic:` urls, composed + cached per size like downloads); `src/tui/images.rs` `Images`: decoded/encoded per size, misses load off-thread.
- `src/player/`: `mod.rs` API (`Player`, `PlayRequest`, `PlayerEvent`, `Status`, `PlayState`), `engine.rs` thread (decode, gapless append, position, events, loader threads), `decoder.rs` symphonia over `TrackStream`, `output.rs` buffer + cpal/null sink (device released 5 s after a pause/stop, reopened on resume), `prefetch.rs`.
- `src/controller.rs` `Controller`: owns `Queue` + `Player` + `Prefetcher`; history, gapless preload, prefetch, autoplay, end-of-track advance. Methods take a `source` (`"key"`, `"connect"`, …) that ends up in the logs.
- `src/state.rs`: app-written settings `<state>/state.json` (`AppState`, debounced `VolumeSaver`), never `config.toml`.
- `src/resume.rs`: last queue `queue.json` (`SavedQueue`, `VERSION`, `Saver`), restored paused on startup.
- `src/connect.rs`: fastui as Connect receiver. `Receiver::execute` matches `ConnectRequest` → `Controller`; `local_player(Inputs)` builds the published `LocalPlayer`; `Intent` stands in for async player status. Request loop/publish/activate rules: core `playback::{receiver, rules}`.
- `src/remote.rs`: glue for controlling other devices/Jams (`spawn_watch`, `spawn_jam_watch`, `Commander`, `jam_*`, `RemoteMsg`). The model `Remote` (`Target`, `on_state`, `command(RemoteAction) -> Outgoing`, `transfer`, Jam state) + its unit tests: core `playback::{remote, remote_control}`, shared with Fastify.
- `src/mpris.rs`: MPRIS server (`mpris-server`). Pure part (`Command` → `controls()` → `Control`, `State` → `metadata`/`changes`/`seeked`; unit tests) + `start()` → `Link` (snapshot for getters, emits signals) and `Imp` (zbus interfaces).
- `src/tui/mod.rs`: startup order + `select!` event loop; TestBackend tests (`test_app`, `screen`, `Commander::capture()`).
- `src/tui/app.rs` `App`: all TUI state. `Msg` (background results), `on_key` → `act(Action)`, `Control` + `control()` (local vs remote), `ensure(DataKey)` + `cached()`/`fetch()` (file end), picker, `apply_remote`, `on_connect_request`.
- `src/tui/keys.rs`: `actions!` table = `Action` enum grouped in category blocks + config name + help text + default keys; `Keymap` (vim sequences, `[keys]` overrides).
- `src/tui/pages.rs`: `Tab`, `DataKey`, `Data`, `PageKind`, `Item`, `TrackRole`, `Page` (selection/scroll/filter), `build()` data → rows, `queue_items`/`remote_queue_items`.
- `src/tui/ui.rs`: all drawing; `draw` lays out and sets `app.panes`, `draw_list`/`draw_track_row`/`draw_bar`/`draw_now_playing`/`draw_picker`/`draw_help`; colour consts at the top.
- `src/tui/edit.rs`: library edits. Pure: `is_editable` (own or collaborative), `removal` (what `d` means per page), `toggle` (what `X` means: like track / save album / follow artist), `save_page` (`S`: the open album/artist page first), `Edit` (notice texts, y/n `confirm`, DataKeys to `refresh`). Glue: `Editor` serial write worker (`Job::Write` → `Msg::Edited`, `Job::Containing` → `Msg::Containing`; `Editor::capture()` in tests). App side: `PlaylistPicker` (`A`), `Prompt` (name/y-n in the status line), `submit`/`on_edited` in app.rs.
- `src/tui/focus.rs` `Pane` + spatial `neighbor`; `src/tui/term.rs` terminal enter/restore, stderr → `stderr.log`, alsa.
- `src/update/`: `mod.rs` `fastui update`, status, failed state; `release.rs` manifest `Release` + download/verify/replace; `listen.rs` `update-listen` (checks, schedule, re-exec); `push.rs` ntfy release notices; `setup.rs` systemd user unit; `watch.rs` running TUI notices an installed new build (status line).
- `src/logupload.rs`: automatic log upload (README "Log upload") over core `fastify_core::logupload`: env-file key, `State` (`log_upload.json`: marker, recent, last attempt, pending, crashed), `Uploader` (prepare → sign → injectable `Put`), worker task (`start`) + global `trigger`/`upload_now` (no-ops when off), `WarnTrigger` tracing layer (installed in `logging::init`), crash hook, marker rename on rotation (`on_rotated`, called from `main` after `logging::init`).
- `.github/workflows/release.yml`: push to main → test, release build, GitHub release (binary + `update.json`).
- `build.rs` embeds the git commit (`FASTUI_COMMIT`, `--version`, hidden `--build-commit`).
- Core source (Rutger505/fastify `rust/core/src/`, at the pinned rev): `../fastify` if its HEAD matches, else `$CARGO_HOME/git/checkouts/fastify-*/<rev7>/` (default `~/.cargo`). `FastifyCore` API = `impl FastifyCore` in `lib.rs`: `grep -n 'pub .*fn'` it instead of reading files. Queue model `playback/queue.rs`.

## Data flow

- Key: event loop → `App::on_key` (help/input/picker modes first) → `Keymap::feed` → `App::act` → page methods, or `control(Control)` → `control_local` (`Controller` → `Player`) | `control_remote` (`Remote::command` → `Commander`).
- Player: engine → `PlayerEvent` → `Controller::recv` (advance, preload) → `App::on_player`.
- Data: `App::ensure(DataKey)` → snapshot (`cached`, blocking task) + network (`fetch`) → `Msg::Loaded` → `on_loaded` → `rebuild_pages` → `pages::build`. Network refresh at most every 5 min per key (`R` forces).
- Every loop turn: `sync_connect` (publish state), `save_queue`, `save_volume`, redraw if `dirty` (visible rows only; 4 fps while playing).
- MPRIS: D-Bus call → `Msg::Mpris` → `App::on_mpris` → `mpris::controls` → `control_from(_, "mpris")`; every loop turn `sync_mpris` → `Link::sync` (PropertiesChanged/Seeked).
- Connect in: core receiver → `Msg::ConnectRequest` → `on_connect_request` → `Receiver::handle` → `Controller`.
- Remote out: watchers → `Msg::Remote(RemoteMsg)` → `apply_remote` → `Remote`; bar and Queue tab read `Remote` while `is_remote()`.
- Log upload: every WARN/ERROR event → `WarnTrigger` → `logupload::trigger(Warn, target)` → worker (debounce/limits from core `log_upload_delay`) → `Uploader::upload` (spawn_blocking prepare, reqwest PUT); `gl` → `upload_now` → `Msg::LogsUploaded` → status line.
- Covers: `ui` → `Images::get` miss → `Covers::get` (disk or i.scdn.co) → decode/encode → `Msg::Cover`.
- Playlist without a picture (core `image_url` None): `ui::draw_rows` returns drawn ones with no known mosaic → `App::want_mosaics` (once per run: snapshot, then core `playlist_cover_tracks` unless the whole playlist is cached) → `Msg::Mosaic` → `App::mosaics`; a loaded `DataKey::Playlist` recomputes it. Rows use `App::context_cover`.

## Recipes

- **Keybind/action**: row in `actions!` (keys.rs), inside its category block (help overlay heading) → arm in `App::act` (exhaustive match; overlays have own `help_key`/`picker_key`) → README "TUI" key list. Help overlay and `[keys]` names follow automatically. Playback action: also a `Control` variant, handled in `control_local` AND `control_remote` (+ `RemoteAction` + `Remote::command` in the core); MPRIS equivalent → `mpris::Command` + `controls()` arm. Test: TestBackend test in `tui/mod.rs` (`app.on_key(key('x'))`, assert on `screen(&t)`); `defaults_have_no_conflicts_or_shadowing` catches clashes.
- **Tab / list from Spotify**: core call in `Spotify::x` + `cached_x` (new snapshot key) → `DataKey` (+ `label`) + `Data` variant → `cached()`/`fetch()` arms in app.rs → `pages::build` arm → `Tab` (+ `ALL`, `title`, `data_key`) → `TabX` action + `act` arm → README "TUI". Row look: `ui::draw_list`/`draw_track_row`. Test: `pages.rs` unit test on `build`, TestBackend screen test.
- **Pane / overlay**: layout in `ui::draw` (push onto `app.panes`, else Ctrl+hjkl can't reach it), `Pane` variant, state on `App`, key mode in `on_key` like `picker`. Test: extend `layout_and_focus_moves`.
- **Config key**: field + doc comment in `Config`/`ConnectConfig` + its `Default` → use in `tui::run_async` (TUI) or `main.rs` `run_cmd` (headless) → README "Config" toml block. Test in `config.rs` (`partial_file_keeps_defaults` style).
- **Core API use / rev bump**: needed core change → Rutger505/fastify first (its rules), merged → bump rev (Rules) → adapt call sites (`spotify.rs` for library, `remote.rs` for Connect commands/Jam, `player/` for streams) → new core record in a snapshot gets a `models.rs` type + `From`.
- **Queue/playback behaviour** (order, shuffle, repeat, autoplay, previous): rules live in core `playback::{queue, rules}` → fastify + rev bump. fastui side: `Controller` (local keys), `connect.rs` (requests from other devices), core `playback::remote` (commands to other devices).
- **Connect receiver**: request → `Receiver::execute` arm; published state → `local_player`; publish/activate timing → core `receiver`. Test: `connect.rs` tests (`inputs()` helper), e2e per Testing.
- **Remote control**: decisions in the core's pure `Remote` (→ fastify + rev bump), wiring in `App::control_remote`/`apply_remote`, new core call → glue fn in remote.rs that sends a `RemoteMsg`. Tests: core `playback::remote` unit tests; key → command via TestBackend + `Commander::capture()`.
- **Library write** (playlists, saved albums, followed artists): `Spotify` wrapper (`info!` the write) → `Edit` variant (+ `done`/`what`/`confirm`/`refresh`) + `run` arm in `edit.rs` → `App::request(edit)` from the action. Tests: assert on `Editor::capture()` jobs, feed `Msg::Edited` back.
- **Log upload trigger**: a failure worth logs is a `warn!`/`error!` line, `WarnTrigger` uploads it; routine stays `info!`/`debug!` (an expected outcome at WARN costs an upload). Limits/debounce are the core's, never re-implement them here.
- **Logging**: `tracing` macros at the levels in Rules; default filter in `logging.rs`; playback logs carry the `source` passed to `Controller`.
- **CLI subcommand**: `Cmd` variant + `run_cmd` arm (no core needed: `is_update` + `run_update_cmd`) → README "Use".
- **Persisted file**: path fn in `paths.rs`, `crate::store::read_json(&Path) -> Option<T>` / `write_json(&Path, &T) -> io::Result<()>` (atomic; example `resume.rs`); format change → version field like `resume::VERSION`.
- **Look/colours**: `ui.rs` consts and draw fns only; check in tmux (Testing).

## Rules

- **Merge to main**: no PRs, never commit on `main` itself: branch in a worktree `../fastui-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` with subject `Merge <branch>: <what changed, for users>`. Every push to main that changes `src/`, `build.rs` or `Cargo.*` is released by CI and auto-updates Rutger's laptop (`update-listen`): merge only checked builds, then check that the release run is green.
- **License GPL-3.0** (LICENSE), like Fastify.
- **Never the Web API** (api.spotify.com): always 429s for the desktop client id. Everything goes through the core (spclient, pathfinder, extended metadata).
- **Core changes** go to Rutger505/fastify (`rust/core`, its own rules), never patched here. Then bump the `rev` of `fastify-core` and the `[patch.crates-io]` `librespot-core` + `librespot-audio` in Cargo.toml to the new fastify commit, `cargo update -p fastify-core -p librespot-core -p librespot-audio`, check `vergen` stays 9.0.6.
- **Logging**: `tracing` to the file only while the TUI runs (never stderr then). State changes/external events `info` (one line, play/skip/seek with source), decisions/skips/timings `debug`, failures `warn`/`error` with `{e:#}` context, no silently swallowed errors (log why something is ignored). Never tokens, credentials, OAuth URLs.
- **Check**: clippy `--all-targets` clean + `cargo test` (Commands).
- **Docs**: user-visible change → README (keys, Config, Paths, Connect, Updates). Moving/renaming a module, file or key type → update the Map/Recipes here in the same change.
- Text (UI, docs, commits) English.

## Testing

- TUI in tmux: `cargo build` first (clippy/test don't make the binary), then `. ~/.local/share/fastui-test/env.sh; tmux new-session -d -s fastui-<name> -c "$PWD" -x 160 -y 45 "env FASTUI_NULL_SINK=1 FASTUI_DATA_DIR=$FASTUI_DATA_DIR FASTUI_CACHE_DIR=$FASTUI_CACHE_DIR FASTUI_STATE_DIR=$FASTUI_STATE_DIR FASTUI_CONFIG_DIR=$FASTUI_CONFIG_DIR FASTUI_CONNECT_ONLY=bogus ./target/debug/fastui"`, `send-keys`, `capture-pane -p`, `kill-session`. Without `-c` tmux starts in the server's directory ("No such file"). Covers are halfblocks there. Leave ~0.3 s between `Escape` and the next key (legacy input reads Esc+key as Alt+key).
- `FASTUI_DATA_DIR`/`FASTUI_CACHE_DIR`/`FASTUI_STATE_DIR`/`FASTUI_CONFIG_DIR` = separate account/test dirs. Like/unlike (`x`/`X`) writes Rutger's real library: ask first.
- Remote control: never send commands to Rutger's devices or join/leave a real Jam. Watching the cluster read-only is fine: run the TUI with `FASTUI_CONNECT_ONLY=<probe device id>` (or a bogus id: refuses everything) and don't press playback keys while it shows `⇄ on <his device>`. Commands only against a fastify-probe `target` in its own data dir (credentials copied, own `keys/device_id`), and only while nothing of his is active: a probe with a track activates and his Fastify phone claims it back (`DEACTIVATED by …`). Receiver for remote e2e: a second fastui (current core) beats the old probe `target` (ignores `skip_to`). Probe `target` takes a bare track id: a full uri leaves a malformed state in the cluster that 400s every player registration (fastify#24; fix: play anything in the official app). Transfer e2e: two fastuis, each `FASTUI_CONNECT_ONLY=<the other's id>`; `kill -STOP` one = a device that doesn't answer. tmux sessions inherit the first session's env: pass `FASTUI_*` inline (`env … ./target/debug/fastui`), never two instances with one data dir/device id.
- Connect receiver: separate test account dir (own `keys/device_id`), remote side = `fastify-probe <dir> connect` / `cmd <fastui id> …` (fastify README "Spotify Connect"); commands only to fastui's own device id, and before making fastui active check `connect` that no other device is playing.
- Updates: `CARGO_INSTALL_ROOT=/tmp/…` + `FASTUI_UPDATE_URL=http://127.0.0.1:<port>/update.json` (`python3 -m http.server`) + `FASTUI_CACHE_DIR`/`FASTUI_STATE_DIR`; setup: `XDG_CONFIG_HOME=/tmp/…` + `FASTUI_SETUP_NO_SYSTEMCTL=1`. Never into the real cargo root / user units on a test machine.

## Pitfalls

- `vergen` pinned to 9.0.6 in `Cargo.lock` (9.1 breaks librespot build.rs). Don't `cargo update` it; install with `--locked`.
- `config.toml` is `deny_unknown_fields`: a renamed/removed key makes existing configs fail to load; new keys need a default.
- Snapshot models: new fields need `#[serde(default)]`, else old snapshots fail to parse (empty first frame until the network answers).
- `FastifyCore::open_track` blocks via `block_on` on the core's runtime: never call it on a tokio worker (panics). The engine calls it on its own loader threads.
- The core logs through the `log` crate: bridged by tracing-subscriber's `tracing-log`; Linux has no core log sink otherwise.
- Core library records (`PlaylistInfo`, `AlbumInfo`, `ArtistInfo`, `Lyrics`) aren't serde: convert to `models.rs` types for snapshots. `TrackInfo`, `ArtistRef` and the `playback` model types are.
- Cover ids: other sizes of the same picture = same hash, different 16-hex prefix (`covers::FAMILIES`, checked against i.scdn.co; the core hands out 640 px, 300 px for uploaded playlist covers). Unknown prefixes (mosaics, made-for-you art) only in their own size.
- fastify-core `KeyStore::put` uses one tmp file per track: two concurrent first opens of the same uncached track (preload + prefetch) race, one gets ENOENT. Controller never prefetches the preloaded track; the loader retries an `Other` error once. Proper fix belongs in the core (fastify#21).
- cpal 0.17 ALSA reports POLLERR (device gone/suspended) as `BackendSpecific` and keeps polling: thousands of errors/s. `output.rs` reopens on any non-underrun error, logs only the first, backs off.
- Idle must stay idle (battery): paused/stopped, the engine and output threads block, no polling. Check with per-thread `voluntary_ctxt_switches` in `/proc/<pid>/task/*/status`; `FASTUI_NULL_SINK` hides the cpal cost, use `modprobe snd-dummy` + `ALSA_CARD=Dummy`.
- alsa-lib prints its own errors to stderr (no device, bad PCM): `term::enter` silences its handler and points fd 2 at `<state>/stderr.log` while the TUI runs.
- ratatui-image's terminal query reads stdin: only before `EventStream` starts. It runs after the first frame (text first) with a 500 ms timeout (detached tmux never answers).
- Kitty covers are unicode placeholders whose fg colour encodes the image id: never restyle cover cells (selection bg goes on the text area only).
- Recently played from Spotify has no artists (the core drops them): Home shows artists only when played in fastui.
- Followed artists: the core only lists ids; names come from artist pages (cached per artist in the snapshot). First load streams `Msg::Progress` with placeholder rows (`Artist::placeholder`, empty name) until fastify#22; never snapshot placeholders.
- `p` always goes to the previous track; a remote's "previous" restarts after 3 s (`connect.rs`), like Spotify's clients. Don't unify them.
- Update check compares the INSTALLED binary's `--build-commit`, never the running listener's `COMMIT` (stale after an update until it re-execs). Old binaries without `--build-commit` count as outdated.
- `update-listen` picks `systemd-run` when INVOCATION_ID is set (any systemd unit): build output then lands in `journalctl --user -u fastui-update-run`, not on its stderr.
- User units can't really order after `network-online.target` (system target): the startup check backoff is what covers boot without DNS.
