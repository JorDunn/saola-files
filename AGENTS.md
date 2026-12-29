# skidbladnir — agent instructions

GUI file manager for Saola, a Linux desktop environment built in Rust
(iced 0.14 + zbus) targeting the niri Wayland compositor. This is the DE's
first **ordinary toplevel window** — every sibling (panel, capture,
lockscreen) is layer-shell or session-lock. There is no `iced_layershell`
here and never should be.

## Commands

```bash
cargo build
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings   # CI gate — keep it green
cargo fmt --check                                          # CI gate
cargo build --no-default-features                          # CI gate — local-only build must stay green
cargo run                                                  # needs a Wayland session (niri)
cargo run -p skidbladnir-explorer --example pick -- <dir>  # the library without the app; same need
```

## Live GUI verification (proven recipe — use it, don't re-derive)

When a change needs proof in the running app (not just tests), Jordan's live
niri session can be driven directly; opening a window on screen is fine.

1. Build a scratch directory tree under the session scratchpad (never the
   repo) and launch against it: `target/debug/skidbladnir <dir>` in a
   background Bash call.
2. Find the window with `niri msg --json windows` (app-id is `io.nodetwo.Midgard.Files`);
   `niri msg action fullscreen-window --id <ID>` makes coordinates
   predictable. `niri msg --json outputs` gives logical size + scale.
3. Screenshot with `grim shot.png` and **Read the PNG — look at it**; map
   screenshot pixels to pointer coordinates by comparing the image size to
   the output's logical size (scale factor).
4. Inject input with `ydotool` (daemon is enabled):
   `ydotool mousemove --absolute -x X -y Y`, `ydotool click 0xC0` (left),
   `ydotool click --repeat 2 --next-delay 80 0xC0` (double).
5. Screenshot again and verify the *content* changed as claimed —
   before/after pairs are the evidence. Then kill the app.

Never use `slurp` (blocks waiting for a human). Two windows with the same
app-id means a stale instance survived — kill both and relaunch.

The live check is **serialized**: one niri session, one pointer. Only the
orchestrator runs it, on `dev` after merge — never a parallel task agent.
Screenshots stay in the local scratchpad; the repo is public, so issues and
PRs carry worded results only.

## Architecture

Two packages in one workspace; the commands above cover both.

- **The library**, `skidbladnir-explorer`, in `explorer/`: file access
  (`core/`, `modules/`) and the directory view, sidebar, toolbar and explorer
  view (`ui/`). It never depends on the app, and knows nothing of `files.toml`,
  the key table, windows, dialogs or D-Bus services. A host tells a view what
  it needs through `options::ViewOptions` (start settings, its own menu rows,
  an `action::Shortcuts`) and acts on the `dirview::Event`s that come back.
  Something the view needs from the app becomes a plain library type there.
  `explorer/examples/pick.rs` is a whole host.
- **The app**, `skidbladnir`, in `src/`: all of the above that the library
  does not know. `Config::view_options` is the one place that turns the config
  into `ViewOptions`. `src/core/mod.rs`, `src/ui/mod.rs` and `src/lib.rs`
  re-export the library, so app code writes `crate::core::vfs`,
  `crate::ui::dirview` and `tr!` whichever package a module is in.
- The library's manifest is alone in `explorer/crate/`, not beside its `src/`:
  that keeps its sources in the app's package, which is how release-plz sees
  its commits. Don't move it. The library is never released by itself.
- What both packages depend on, the libmidgard pin included, is in the root
  `[workspace.dependencies]`.

Three layers with a hard import rule, across both packages: `core/` never
imports `ui/`; `ui/` never imports `integration/`; `integration/` reaches the
app only through a bounded event channel. `core/` stays iced-free except
`core/thumbs.rs` (produces `iced::widget::image::Handle`s — the one
documented exception).

- `explorer/src/core/vfs.rs` — `Location`, `Caps`, the `Backend` trait. All file
  access goes through a `Backend`; the app never calls `std::fs` directly
  outside `explorer/src/modules/`.
- `explorer/src/modules/<name>.rs` — protocol backends, selected at build time via
  cargo features (`local` is always compiled; `sftp` behind
  `feature = "sftp"`). Adding a protocol = one module file + one feature
  entry + its optional deps, and an app feature that turns it on. Registry in `modules/mod.rs`.
- `explorer/src/ui/explorer.rs` — sidebar + breadcrumbs + directory view composed
  behind one state/view. This is the seam a future saola-portal embeds as
  the file picker; keep it free of app-window concerns.
- `DirectoryView` (`explorer/src/ui/dirview/`) is self-contained per-directory state;
  the app (`src/app/`) holds `Vec<(ViewId, DirectoryView)>` + a `focused`
  `ViewId` (the tabs seam — UI shows one for now). `ViewId`
  (`ui/explorer.rs`) is monotonic and never reused, never a `Vec` index:
  every directory message is `explorer::Message::Directory(ViewId, _)`, and
  one addressed to a closed view is dropped, except the results of New File,
  New Folder and a rename: those are still recorded for undo
  (`event_without_view`). Keyboard input is the app's `Message::Keyboard`,
  routed to the focused view. Shared caches (thumbs, mime, apps, undo,
  clipboard, ops engine) live on the App, never per-view.
- Capability-honest UI: a backend without `TRASH` gets permanent delete
  worded as such; without `WATCH`, refresh-on-navigate + F5; without
  `LOCAL_PATH`, open = download-to-temp with a read-only caveat.

## Task workflow

- **The board is the plan.** Work is GitHub issues on the "Saola" organization
  Project (https://github.com/orgs/MidgardDesktop/projects/1): epics are parent
  issues with sub-issues, ordering is "blocked by" links. PLAN.md is
  retired and gitignored — don't recreate it.
- `dev` is the integration branch and `main` the release branch. One task =
  one issue = one branch `task/<issue>-<slug>` cut from `dev` = one PR into
  `dev`, landed by squash merge. Never push to `dev` or `main`; `main`
  takes the release PR from `dev` (a merge commit) and release-plz's
  `chore: release` PR.
- `needs-human` waits on the maintainer and is never dispatched;
  `blocked:external` waits on an outside crate; `lock:*` and `area:*` are
  listed in `docs/DISPATCH.md`.
- The PR title is the Conventional Commit: it becomes the squash commit and
  the changelog line, and CI's `pr-title` check enforces it. The body has
  `Closes #<n>` and the notes the next task needs; a `BREAKING CHANGE:`
  footer goes in the PR body.
- Never hand-edit the version or CHANGELOG.md (release-plz owns both).
- The toolchain is pinned: `rust-toolchain.toml` and the workflows'
  `toolchain:` inputs move together, by PR.
- The workflows are this repo's own, not the `github-actions` skill's
  managed files: don't run its sync over them. CI runs every check on every
  PR, those into `dev` included.
- Dispatching, review and merge mechanics: `docs/DISPATCH.md`.

## Design language (binding)

The source of truth is the [Midgard style guide](https://github.com/MidgardDesktop/libmidgard/blob/libmidgard-v2.7.1/design/MIDGARD-STYLE-GUIDE.md), at the tag the app
pins. It wins over any implementation. Move the link when you move the pin.

- `libmidgard` (imported as `midgard`) is a git dependency **pinned to a
  release tag**, never `branch = "main"`. `tag` and `version` move together.
  Bumping the tag is a deliberate, reviewed change. The `live` feature is off:
  the app draws the built-in Classic theme and does not follow `theme.toml`.
- **Zero hardcoded colors or sizes.** Every color is a theme role
  (`theme.ground(Chrome::Window)`), every radius and stroke comes from
  `theme.geometry`, layout sizes from `theme.sizes`, paddings from
  `midgard::theme::PADDINGS`, text sizes from `theme.typography.roles`, and
  every widget style from `midgard::style`. Never name a color of the theme.
  If something is missing, request it in libmidgard (`docs/DISPATCH.md`,
  "Theme requests") — never restyle locally.
- Every style helper and widget takes `Chrome::Window`: this app is a window.
  Popovers, menus, dialogs and the undo toast are part of it and follow the
  window's mode.
- The mode is the `surface` config knob: `paper` (the default) is Classic
  light and `ink` is Classic dark. It is resolved once, into the `Theme` that
  `App` owns, so no view takes a parameter for it.
- Selected rows and tiles are styled with `style::pane_grid::PaneTheme`
  (`list_row`, `selection_tile`, `selected_text`), which the split view will
  need for an unfocused pane.
- Mimetype differentiation is **glyph shape only, never hue**, and severity is
  carried by wording: no view uses a status or category color.
- The window is `chrome::window_frame` with `chrome::window_header`
  (`sizes.window_header`). **No minimise button** — niri has no taskbar.
- Icons are Lucide outline, tinted at draw time. The assets and the `Icon`
  enum live in `midgard::icon`; `explorer/src/icons.rs` here only maps domain types
  onto it.
- Tabular numerals on size and date columns. Only the animations the style
  guide allows. No spinners.
- The embedded terminal's grid draws the theme's terminal palette
  (`midgard::terminal_palette`); the style guide allows that inside the grid
  only. All chrome around it takes the ordinary roles.

## Conventions

- **No-panic rule (binding):** no `panic!`/`unwrap`/`expect`/indexing on any
  runtime path. Missing services (udisks, D-Bus) degrade to rendering
  nothing or a worded empty state, never take the app down. EACCES is a
  normal Tuesday.
- **OsString discipline:** filenames are `OsString`/`PathBuf` end-to-end;
  `to_string_lossy` only at view time. SFTP names are bytes too.
- **Config:** `~/.config/saola/files.toml`, hand-walked `toml::Table` —
  never `#[derive(Deserialize)]` on the config struct — so each bad knob
  gets its own named warning. Resolution chain: `--config-dir` >
  `$SAOLA_CONFIG_DIR` > `$XDG_CONFIG_HOME/saola` > `~/.config/saola` (empty
  env vars count as unset). No file → silent defaults; unparseable → one
  warning + defaults, still start; one bad knob → warn on that knob only.
  The window's ground is one of those knobs — `surface = "paper"|"ink"`,
  default paper, resolved once on `App` to Classic light or dark; the whole
  window follows it, popovers, the undo toast and the modal dialogs
  included.
- **Signal, never poll:** inotify for local watching; backends that can't
  signal declare it via `Caps` and the UI refreshes on navigate instead.
  Nothing ticks without a documented exception.
- **One async runtime:** iced's tokio executor and zbus's tokio integration
  share it; never construct a second.
- **Messages:** nested enums per module (`Message::Sidebar(sidebar::Message)`);
  keyboard input resolves through `keymap.rs` to an `Action` enum — `update`
  consumes Actions, never raw key events.
- **Async → iced bridging:** `iced::futures::channel::mpsc`, bounded,
  `try_send`, never `tokio::sync` types inside messages. Blocking prompts
  (op conflicts, auth) use a capacity-1 reply `mpsc::Sender` (capture's
  pattern).
- **Testing:** pure logic unit-tested inline (`#[cfg(test)] mod tests`);
  D-Bus and compositor behind traits with fakes; **never `std::env::set_var`
  in a test** — resolve env at a thin wrapper and test the argument-taking
  half. Anything mapping surfaces or grabbing input is tested in nested niri.
- **User-visible strings (binding):** every string a person reads in
  `src/ui/`, `src/app/`, `src/core/` or the library's
  `explorer/src/{ui,core,modules}/` is a message in
  `i18n/en-US/files.ftl`, looked up with `tr!("id")` /
  `tr!("id", name = value)` (owned `String`) or `tr_static!("id")`
  (`&'static str`, for `midgard` widgets that borrow their label).
  Plurals are Fluent selectors in the catalogue, never `if n == 1` in code.
  Filenames and paths are arguments (`name.to_string_lossy()` at the call
  site), never part of a message.
  Code never depends on the wording of a message; `core::failure` reads only
  a trailing `(os error N)`, so a message with a `{ $detail }` keeps it at
  the end. `eprintln!` log text stays literal. A test fails on a stray
  user-visible literal in those folders and on an id missing from the
  catalogue; text that is never translated is listed in that test with its
  reason. Rationale and survey: `docs/decisions/i18n.md`.
- **Teaching notes:** Jordan is newer to Rust — comment non-obvious async
  ownership, macro behaviour, and stream bridging; prefer explicit code over
  clever abstraction.
- **Dependencies:** every non-trivial addition carries a dated survey
  comment in Cargo.toml (alternatives considered, why they lost).
- **Pure Rust only (binding):** no C-library bindings — protocols, codecs
  and decoders alike. Where no suitable crate exists, it is written in its
  own repository outside the Saola project; this repo carries a brief under
  `docs/external-crates/` and a `blocked:external` task, and the feature
  waits for the crate.
  **One exception** (approved by Jordan, 2026-12-26): `rusqlite` with its
  `bundled` feature, only through `midgard-config`'s `state` feature, for the
  app's own state database (#124). It is the shared Midgard state store and
  lets two running copies write without losing changes. The cost is a C
  compiler at build time. It is no precedent for protocols, codecs or
  decoders.
- **Releases:** Conventional Commits; release-plz opens the release PR from
  `main`, and merging it tags and publishes. Never hand-edit the version or
  CHANGELOG.md. Tags are `vX.Y.Z` (releases made as `saola-files` are tagged
  `saola-files-vX.Y.Z`).

## Merge-safe conventions

Several agents work in parallel, so shared choke points are laid out to
merge cleanly. These are in force: the code is laid out this way.

- One enum variant, struct field, initialiser line and `update` arm per
  feature, each placed under the `// --- features (alphabetical) ---`
  marker at the end of that enum/struct/initialiser/match, in alphabetical
  order by feature among the other feature lines — never reorder or
  regroup neighbours. Markers exist in `app::Message`, `App` + `App::new`
  + `App::update`, `dirview::{Message, Event, DirectoryView}` +
  `DirectoryView::new` + `DirectoryView::update`, `menu::Message` +
  `on_menu`, `action::{Action, AppAction}`, `apply_action`,
  `handle_directory_event`, `handle_app_action`, and `Config` + its
  `Default` + `Config::parse`.
- App-level shortcuts are `action::AppAction` variants (`Action::App`);
  the view bubbles them as `dirview::Event::App`, and `App::
  handle_app_action` carries them out. Never widen `Action` for those.
- Each feature exposes its own `<feature>_subscription()` and
  `<feature>_layer()` (in `src/app/<feature>.rs`); the app batches them in
  `src/app/subscription.rs` / stacks them in `src/app/view.rs`, one line
  per feature under the marker.
- One `read_<feature>(&Table)` per config feature; the top-level config
  reader (`Config::parse`) only calls them.
- Module lists (`mod` / `pub mod`) and Cargo dependencies alphabetical, one
  per line.
- Context-menu entries are an ordered table (`CONTEXT_MENU` in
  `explorer/src/ui/menus.rs`), one line per entry with a predicate deciding when it
  shows, inserted at the position it displays; the click is a
  `dirview::menu::Message` variant.

Already true today, independent of the split: every new icon glyph is a
libmidgard release (`explorer/src/icons.rs` only maps onto `midgard::icon::Icon`).
Request it there; never inline an asset.

## iced 0.14 gotchas (verified — don't re-derive)

The full list lives in libmidgard's CLAUDE.md; the ones that bite here:

- Copy token values into locals *before* a `move` style closure (E0700).
- `Element` is not `Clone`; consume `Vec<Element>` with `.into_iter()`.
- `button` has no `Status::Focused` — keyboard focus is app state, drawn
  with `style::focus_border`. A button without `.on_press` renders
  `Disabled` **and does not capture its press** — wrap must-swallow chrome
  in `mouse_area(...).on_press(noop)`.
- `pick_list` needs `.style(...)` *and* `.menu_style(...)`.
- No `horizontal_space`/`vertical_space` — use `Space`.
- Single-window Tasks: `window::latest().and_then(window::drag)` etc.
- With `decorations: false, transparent: true`, the app `Style` must set
  `background_color: Color::TRANSPARENT` or iced clears the surface to ink
  and the rounded corners render as square ink wedges.
- There is **no virtualized list widget** (`lazy` is memoization only):
  directory views render only the visible slice between two sized spacers.
  Never build 100k Elements.

## Boundaries (binding)

- No xdg-desktop-portal implementation here — a future saola-portal owns
  that; this repo only keeps `ui/explorer.rs` embeddable.
- No notifications daemon. Calling `org.freedesktop.Notifications` as a
  client is allowed.
- No network-configuration UI.
- Archives arrive as an `archive://` backend module, like any protocol.
- The app itself never elevates. An admin helper, when built, is a separate
  polkit-authorised binary.
- Never run `sudo`; never edit Jordan's niri or user config — print the
  commands and wait.
