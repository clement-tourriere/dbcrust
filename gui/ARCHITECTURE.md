# DBCrust desktop app — architecture

A native, GPU-rendered database workbench built with [Rune](https://github.com/anomalyco/rune)
(`rune`, `rune-kit` and the OpenCode theme `rune-theme-opencode`, pinned to one `dev`
revision in `gui/Cargo.toml`) on top of the shared DBCrust crates the CLI is built on
(`dbcrust-app`, `dbcrust-core`, `dbcrust-drivers`, `dbcrust-docker`, `dbcrust-secrets`). It
never depends on the CLI crate (`dbcrust`: REPL, `inquire`, TUIs, broker): logic both front
ends need belongs in those crates.

`gui/` is its own Cargo workspace (`gui/Cargo.toml`, `gui/Cargo.lock`, `gui/target/`), so that
CLI builds and installs never fetch Rune: from the repository root, use `mise run gui:*` or
`--manifest-path gui/Cargo.toml`. The shared crates are path dependencies that still inherit
from the root workspace.

```
gui/
├── core/   dbcrust-gui-core — no UI framework. Workers, storage, pure models. `cargo test --manifest-path gui/Cargo.toml -p dbcrust-gui-core`
└── src/    dbcrust-gui      — the Rune app (lib + `dbcrust-gui` bin; headless scenes for screenshots)
```

## Rune in one paragraph

The whole window is a pure function of one state struct: `shell::view(&App, &mut Cx<App>) -> El`.
Handlers (`on_press`, `on_key`, `on_edit`, …) are closures that get `&mut App` (and a `Tx` for
clipboard, dialogs, scrolling) and run between frames; then the view runs again and Rune diffs
it, animating what moved. There are no widgets with their own state: a text field's model is a
`TextEdit` in `App`, a pane's width a `PaneState`, a grid's sort a field of the tab. Overlays
(menus, popups, dialogs, the palette, toasts) are pushed into a `layer` while the view is built
and mounted above everything by `rune_kit::root`. Every run can be headless: `--snap`, `--tree`
and `--script` render the same view with Rune's own renderer, no window.

### The pin

Rune is pre-release and published only as a Git repository. `gui/Cargo.toml` pins one
revision of its fast-forward-only `dev` branch for `rune`, `rune-kit` and
`rune-theme-opencode`. At this revision Rune needs no `[patch.crates-io]` entries (its
windowing, GPU, text, D-Bus and accessibility code is all in its own crates); if a later
revision brings forks back, Cargo does not inherit them from a dependency, so they go in
`gui/Cargo.toml` at the same revision.

Moving the pin is a reviewed change: pick a `dev` commit at least a day old, update the
revisions (and any patches) in `gui/Cargo.toml` and the exact source string in
`.github/scripts/check_cargo_cooldown.py` (`REVIEWED_GIT_SOURCES`) together, run the cooldown
check, `cargo audit --file gui/Cargo.lock` and
`cargo tree --locked --manifest-path gui/Cargo.toml --workspace --target all -i aws-lc-rs`
(must stay empty), and re-render the scenes.

Rune can also need a newer Cargo than the workspace's `rust-version`, which covers the
command line only: at this revision Cargo 1.97 cannot read its manifests, so the desktop app
needs Rust 1.99 or later. Check this on every move and keep the user docs in step.

Also read Rune's feature list on every move. Parts that used to be built in become features,
and a feature left out usually compiles to a silent no-op: the app builds and its virtual
lists, text selection or blurs are simply gone. `gui/Cargo.toml` says what each enabled
feature is for, and `gui/Cargo.toml`'s `gui-release` profile names Rune's per-frame crates, so
rename those when Cargo warns that a spec matched no package.

`retained-paint` (reusing unchanged paint between frames) is off: its fast path at this
revision gives a virtual list the paint key of a plain element when the list sits in an
unchanged span (`finish_clean_span_fast` in `rune-runtime-paint`), which fails a debug
assertion on the results grid and could leave stale pixels in a release build. Without it
every frame is painted in full. Turn it back on once `mise run gui:test` passes with it.

## Backend (`gui/core`)

| Module | Role |
|---|---|
| `worker.rs` | `ConnectionHandle`: one OS thread + current-thread tokio runtime + `LocalSet` per live connection. Owns the `Database` (and its Docker relay) for its whole life; commands are serialized; cancellation is out-of-band with a fresh token per request. `start_connect` / `start_test` return a `ConnectAttempt` (phases as a `watch` channel, a cancel handle, the outcome). |
| `connect.rs` | URL / session / recent / Docker / Vault resolution and `Database` construction from a snapshot of the store's config. |
| `store.rs` | `ConfigStore`: the single in-process owner of DBCrust's `Config` (settings, sessions, recents, saved queries). `save_unsaved_settings()` keeps documentation comments. |
| `statements.rs` | What "Run" executes: `StatementIndex` (selection, the statement under the caret, everything; smart blank-line splitting; `with_calls` keeps a call of a saved query on its own paragraph a statement of its own — judged by `sql_buffer::judge_paragraphs`: it splits beside complete reads, refuses beside a write, stays SQL between halves of one query — and `all()` keeps the known names for a selection). |
| `calls.rs` | A statement that is a call of a saved query (`name arg "arg 2"`): `expand_statement` → the SQL to run (one `Step` per statement of the saved text) or a `Refused` (wrong argument count, call glued to other text). Text that is not a call always ends in `named_query::glued_call`, the one fail-closed write check over the exact text about to be sent (the splitting judgement before it is only convenience). Pure text over `dbcrust_core::named_query`, which the command line shares: the app sends the expanded SQL through its normal path, so the read-only guard, history and results see what ran. Callable queries per connection: `ConfigStore::callable_queries` (session → engine → global → legacy, memoised per catalogue). |
| `schema.rs`, `explain.rs`, `export.rs`, `completion.rs`, `history.rs`, `launcher.rs`, `url_builder.rs`, `sql_format.rs` | Pure models: identifiers and catalog SQL, plan trees, CSV/TSV/JSON/Markdown, desktop adapter over `dbcrust_core::completion` (`StatementIndex`, `StatementSeparators`, `call_before_caret`), history, the Connections page's list and identities, the connection form's URLs, the formatter. |
| `gui_state.rs` | Desktop-only persisted state (`~/.config/dbcrust/gui_state.toml`): drafts, theme mode, sidebar, editor font size, separators, Connections page labels. |
| `docker.rs`, `vault.rs`, `env.rs` | Discovery (each on a short-lived runtime thread) and the login-shell `PATH`. |

Every async backend API returns a `Send + 'static` future that resolves on any executor. Errors
are `GuiError` (`Clone`, user-facing); `GuiError::Cancelled` is a notice, not a failure.

## App (`gui/src`)

| Module | Role |
|---|---|
| `app.rs` | `App`, the one state: store, `Tasks`, preferences, live connections, tabs, the explorer, the Connections page, Settings, history, the open menu / dialog / palette, notices. `setup` (waker), `poll` (lands background results, ticks timers). |
| `bridge.rs` | `Tasks`: a two-thread tokio runtime that runs backend futures (`spawn`) and blocking file work (`blocking`), and an inbox of `FnOnce(&mut App, &mut Tx)` jobs drained by `poll` on the UI thread. `Poster` lets a long future post progress. Nothing blocks the UI thread. |
| `conns.rs` | Live connections (`Live`: handle, summary, schema, description cache, accent, identity, environment): `register`, `connect`, `refresh_schema`, `describe` (cached by `schema::describe_name`), `disconnect`, read-only guard, save as session, open another database. |
| `tabs.rs` | The tabs (`Home`, `Query`, `Table`, `Settings`): open / close / cycle / rename, closed tabs (⇧⌘T), re-binding drafts when their connection opens, drafts restored at launch and autosaved every 3 s. |
| `shell.rs` | The window: `rune_kit::shell::SplitView` with the sidebar (navigation + explorer) and the framed panel whose toolbar band holds the tab strip; the status line; the overlay layer. |
| `explorer.rs` | Open connections and their schema as one flattened, virtualised tree (ids `c{conn}|s:…|k:…|t:…|col:…`; never `/`, Rune's key-path separator). Columns are described when a table opens; filter; context menus; keyboard. |
| `home/` | The Connections page: `list.rs` (search, filters, saved / recent / Docker), `details.rs` (properties, environment, access, actions), `form.rs` (New / Edit), `attempts.rs` (connect / test attempts with phases, failures with Docker route details), `vault.rs` (the Vault wizard). |
| `query/` | The query tab: `editor.rs` (Rune text field with line numbers, syntax colours, the statement Run would execute, indent keys), `completion.rs` (popup at `Cx::caret`, columns described on demand; saved queries at the start of a statement with a card beside the list and the argument hint under the caret; both cards are `.inert()` and placed with `anchored_fit` + `anchored_in("content")` — never absolute — so they stay inside the page: the card for the highlighted query goes beside the list when the page has room right of it, under it (above when there is no room) when not; the caret's call is found by name first and only that query's parameters are read, cached), `toolbar.rs`, `run.rs` (statement / batch / explain, cancel, history), `results.rs` (result tabs, honest LIMIT notes, stale and failure banners, copy / export), `grid.rs` (virtualised grid, sticky row numbers, header following the horizontal scroll through a `Live` offset, local sort, resize, selection, copy), `row_inspector.rs`, `explain.rs` (plan tree + details + observations). |
| `inspector/` | The table inspector: columns, indexes, constraints, referenced by, data (the same grid, `grid::Host::Table`), DDL, count. |
| `settings/` | Every `config_editor::schema()` field on exactly one page (`page_for`), desktop preferences, the saved queries manager and SSH tunnels. Edits apply in memory at once; `config.toml` is written 400 ms after a burst, one save at a time. |
| `commands.rs`, `menubar.rs`, `palette.rs` | The command catalogue (strum `EnumIter`: label, category, icon, chords) → key bindings, the macOS menu bar / Dock menu, and the ⌘K palette (commands, tabs, connections, tables, saved queries; fuzzy). |
| `tray.rs`, `tray/model.rs` | The menu bar / tray icon (macOS, Windows, Linux StatusNotifierItem). `model.rs` is pure and tested: the menu, its ids and labels (names only), the wording per desktop, `close_decision` and the host grace period. `tray.rs` installs the icon, turns the model into Rune's `TrayItem`s and performs the picks; `poll` rebuilds the menu only when its snapshot changes. |
| `dialogs.rs`, `secrets.rs`, `notices.rs`, `menus.rs`, `lifecycle.rs`, `files.rs`, `prefs.rs` | Confirmations and small forms, the in-app passphrase unlock/create dialog for encrypted `secrets.enc` stores (`Argon2id` off the UI thread via `Tasks::blocking`), toasts, dropdown / context menus (one open at a time, `App::menu`), the window's lifecycle (close, hide, reveal, quit, disconnect with running statements), `.sql` files and saved queries, the `gui_state.toml` writer. |
| `writes.rs` | What a newer write or a quit must not overtake: state-file revisions, atomic per-file `.sql` and export writes, the order of saved-query writes, and the bounded wait for these and other pending writes. |
| `motion.rs` | The one rule for movement (see "Motion" below): `instant`, the modal `entrance`, and `layers`, which normalises the overlay layer before `rune_kit::root`. |
| `theme.rs`, `icons.rs`, `widgets.rs` | The OpenCode kit plus DBCrust's hues (engines, connection accents, environments), Lucide icons, shared pieces (badges, chips, key hints, empty states). |
| `scenes.rs`, `tests.rs` | Headless demo scenes (a seeded shop database, no user files) and end-to-end tests that drive the real state and view in Rune's `Runtime` against a real SQLite file. |

Rules:

- **One owner per piece of state.** Views read `&App`; only handlers and `poll` mutate it.
  Handlers find their item by id (`TabId`, `ConnectionId`, a row id), never by an index captured
  at build time.
- **Never block the UI thread.** Backend futures go through `Tasks::spawn`, file I/O through
  `Tasks::blocking`. Replies of superseded work are dropped by generation counters (runs,
  attempts, schema refreshes, wizard steps).
- **Virtual lists change version when their keys do.** `virtual_rows_version` gets a hash of the
  row ids (explorer) or the result identity (grid), or rows keep stale keys.
- **Headless runs read nothing of the user's.** `main` points `DBCRUST_CONFIG_DIR` at an empty
  temp directory for `--snap` / `--tree` / `--script`, and `App::demo()` starts from an empty
  in-memory config.

## Motion

Switching tabs, pages and results must never show the old and the new content at once, so
`shell::view` wraps the main panel, the tab strip, the toolbar actions and the sidebar content in
`motion::instant` (`instant_changes` + no spring + no presence): what they gain, lose or move
lands in the frame that changes it. Only the sidebar pane moves, as a unit (`PaneMotion`). Every
layer root goes through `motion::layers` before `rune_kit::root`: menus, completion, toasts and
scrims are instant; the frontmost modal layer (the palette and the dialogs of `dialogs.rs`, an
allow-list) fades in over 100 ms and leaves at once. `theme::kit` is the OpenCode kit with its
control, overlay and disclosure springs set to none and hover/press instant, and theme changes
use `tx.color_motion(Spring::NONE)`. Reduce Motion (`cx.is_reduced_motion()`, read each view)
also makes the split and the modal entrance instant. New content that appears in a keyed
container needs no animation code; a new overlay root needs an entry in `MODAL_LAYERS` only if it
is a modal that should fade in. `motion_tests.rs` renders real tab switches, palette
dispatch, menus, dialogs, the sidebar and Reduce Motion and checks `Runtime::elements()` (which
lists leaving elements too) frame by frame.

## Window lifecycle

`lib::lifecycle_hooks` attaches the hooks (`on_close_request`, `on_quit_request_with_reason`,
`on_quit`, `on_reopen`, `keep_running`) for the app and for the headless tests; `lifecycle.rs`
implements them.

- **A hidden app always has a way back.** The window hides only while a tray icon exists and
  its host says it draws it (`host_shown() == Some(true)`; unknown counts as no). A host lost
  while hidden brings the window back after 5 s. Turning the setting off reveals it first.
- **Drafts are never lost silently.** Hiding snapshots the drafts and flushes `gui_state.toml`.
  A quit whose final save fails, or that would lose unsaved edits in the saved queries
  manager, asks before going on. While a save to another destination is pending, the tab's
  draft keeps its text but no binding.
- **Quitting waits, but not for ever.** The final save runs on its own thread for at most two
  seconds and includes the `.sql` files, exports, saved queries, sessions and recent
  connections still being written.
- **Quit questions cannot be replaced.** They live in `App::question`, above `App::dialog`,
  and commands, the tray and the palette wait while one is up: it can hold a quit the system
  is waiting for. Another quit request only shows the question; its buttons alone act.
- **Session labels never loosen early.** A session's read-only label is only tightened until
  the session is written, through the same revision-ordered writer as the rest of
  `gui_state.toml`.
- **One way back, one way out.** `lifecycle::reveal` is the only thing that shows the window
  on request; every quit goes through one path, and a running query is always asked about.
- Close (the close button, `⌘W` on macOS) is decided in `on_close_request`, before the window
  goes: with `keep_running`, Rune does not consult the quit hook for a close.
- `main` takes `rune::single_instance` (one per config directory in effect, `.dev` in debug builds) using the unified `APP_ID` (`dev.dbcrust.DBCrust`, matching Wayland `app_id`, X11 `WM_CLASS`, the Linux `.desktop` entry and AppStream metainfo), so a second launch reveals the first. Headless runs don't.
- On Windows, release builds use `windows_subsystem = "windows"` (attaching to a parent console only for `--version` / headless flags while preserving redirected handles), embed the `.ico` and version metadata via `gui/build.rs` (`winresource`, Windows-only build dependency), and suppress child console windows in GUI mode via `dbcrust_app::process` (`CREATE_NO_WINDOW`).
- App icons (`.png` sizes and `.ico`) are committed under `gui/assets/brand/` and regenerated by `gui/scripts/app-icons.sh`; tray icons are regenerated by `gui/scripts/tray-icons.sh`.
- Platform packaging lives under `gui/bundle/macos/` (signed universal DMG), `gui/bundle/linux/` (`.tar.gz` and `.deb` via `bundle.sh`), and `gui/bundle/windows/` (`.zip` and per-user Inno Setup installer via `bundle.ps1` + `DBCrust.iss`).
- Known limits of Rune's tray, at the pinned revision: the Linux StatusNotifierItem worker can
  end (the session bus going away) without a `HostChanged` event, so `host_shown()` may keep
  saying yes; launching DBCrust again still reveals the window. And `MenuOpened` cannot
  rebuild the menu in time on macOS (the callback has no access to `App`): the menu shows the
  state as of the last frame.

## Design language

The OpenCode look (`rune_theme_opencode::kit`): a page-coloured sidebar beside a framed panel,
Inter for the interface and IBM Plex Mono for SQL, identifiers and values.

- **Tokens, never raw colours**: `k.c.*` from the kit. The only literal hues live in `theme.rs`
  (engine badges, connection accents, environment tags), in OKLCH, tuned per appearance.
- **Density**: 26–30 pt rows, 12–13 pt text, monospace for anything the database said.
- **Hierarchy**: one primary (`Submit`) action per surface (Run, Connect); the rest ghost or
  outline.
- **Identity**: wherever a connection appears it shows its accent dot and engine badge;
  environments and read-only are always visible.
- **State is visible**: running (spinner, elapsed, Cancel), empty states with a next step,
  errors with the engine's message and the statement, NULL distinct from empty text, stale
  results flagged.
- **Keyboard first**: every command has a chord, shown in menus, tooltips and the palette.
- **Copy**: name the object and the verb ("Delete “prod”?", "Connect"). No "OK".

## Headless scenes

`dbcrust-gui --list-scenes` lists them (available in all builds, alongside `--version` and the
headless `--self-check` smoke test used by packaging scripts). Rendering flags (`--snap out.png
--scene query --size 1440x900 --theme dark`, `--tree`, `--script s.json`: `tap`, `secondary-click`,
`type`, `key` by element key) need `--features tooling` in every build,
debug builds included (`mise run gui:screenshots` passes it automatically). Rendering
uses Vulkan when it finds a driver and otherwise draws on the CPU; on a machine without a GPU use Mesa's lavapipe (`mesa-vulkan-drivers`,
`VK_ICD_FILENAMES=…/lvp_icd.json`). `mise run gui:screenshots` regenerates the documentation's
images.
