# skidbladnir

Skidbladnir, the file manager for
[Midgard](https://github.com/MidgardDesktop/libmidgard), a Linux desktop environment
built in Rust (iced 0.14 + zbus) targeting the niri Wayland compositor.

An ordinary toplevel window — the first in the DE — with a self-drawn 46 px
header. It is drawn with the Classic theme of `libmidgard`, light (or, by
config, dark), following the
[Midgard style guide](https://github.com/MidgardDesktop/libmidgard/blob/libmidgard-v2.6.0/design/MIDGARD-STYLE-GUIDE.md).

## Status

v0.1.0-track. Places sidebar, breadcrumb navigation, list/grid views, full
file operations with progress and undo, freedesktop trash, thumbnails, SFTP
remote browsing, and `org.freedesktop.FileManager1`/`io.nodetwo.Midgard.Files1` D-Bus
integration (single-instance activation) are all in place. See
`docs/UPSTREAM-THEME-DEBT.md` for open design questions carried in the
shared `libmidgard` crate rather than fixed locally.

## Building

```bash
cargo build --release                 # default feature set (includes sftp)
cargo build --no-default-features     # local-filesystem-only binary
```

Protocol backends are feature-gated modules in `explorer/src/modules/` — pick your
set at build time with `--features`. `local` (plain filesystem browsing) is
always compiled in; `sftp` is a default feature and can be dropped with
`--no-default-features` for a smaller, network-free binary.

The repository holds two packages: the app, at the top, and
`skidbladnir-explorer` in `explorer/`, the library with the directory view, the
sidebar and file access. The commands above cover both. The library works
without the app; its example is a small file picker that prints what was
selected:

```bash
cargo run -p skidbladnir-explorer --example pick -- ~/Pictures
```

## Running

```bash
skidbladnir [OPTIONS] [PATH|URI]

  PATH|URI            directory: browse it; file: reveal it in its parent
                       — `skidbladnir /some/file` is a universal "reveal"
                       command. An `sftp://[user@]host[:port]/path`
                       address connects first, with the same host-key and
                       sign-in prompts as "Connect to Server…"; a password
                       written in it is ignored
  --select <PATH>     reveal PATH (same as passing a file positional)
  --config-dir <DIR>  read files.toml from DIR instead of the standard
                       resolution chain
  --dbus-service      used by D-Bus: wait for a request, then open its folder
  -V, --version       print version and exit
  -h, --help          print usage and exit
```

`midgard-files` is an alias: a symlink to `skidbladnir` that the package
installs. Other programs that start the file manager should use it.

**Single instance.** The first `skidbladnir` invocation in a session becomes
the primary instance and serves `org.freedesktop.FileManager1` (the
freedesktop file-manager activation spec — `ShowItems`/`ShowFolders`/
`ShowItemProperties`) and `io.nodetwo.Midgard.Files1` (a bare `Activate()`, for "just
raise the window") on the session bus. Every subsequent invocation forwards
its `PATH|URI`/`--select` to the running instance over D-Bus and exits
immediately — there is never a second window. This is why a second
`skidbladnir ~/Downloads` while one is already open just re-navigates the
existing window instead of opening another.

### Show in folder

"Show in folder" in a browser or another program calls
`org.freedesktop.FileManager1` on D-Bus. If the app runs, it answers in its
window. If no file manager runs, D-Bus starts one: the package installs
`resources/io.nodetwo.Midgard.Files.FileManager1.service` in
`/usr/share/dbus-1/services/`, which runs `skidbladnir --dbus-service`. One
window opens at the requested place, and the process ends with that window. If
no request arrives within ten seconds, it ends without opening one.

**With another file manager installed.** Nautilus and others install a service
file for the same bus name. Which one D-Bus starts depends on the bus:

- `dbus-broker` 34 or later (the default on Arch Linux) reads a folder in
  file-name order and keeps the first file for a name. `io.nodetwo…` sorts
  before `org.freedesktop…`, so this app is started.
- The reference `dbus-daemon` keeps the first file in the order the disk
  returns them, so either can win. Choose one yourself, as below.

This applies to every desktop session on the computer, not only Midgard.

**To choose a file manager yourself**, on either bus, create
`~/.local/share/dbus-1/services/org.freedesktop.FileManager1.service`. That
folder comes before `/usr/share`. For Nautilus:

```ini
[D-BUS Service]
Name=org.freedesktop.FileManager1
Exec=/usr/bin/nautilus --gapplication-service
```

For this app, use `Exec=/usr/bin/skidbladnir --dbus-service`. Log out and in
again for the change to apply. A file manager that already runs and holds the
name still answers first. The setting for opening folders (`xdg-mime`, next
section) is separate.

### Desktop entry

The file `resources/io.nodetwo.Midgard.Files.desktop` is a desktop entry for
Files. The package installs it in `/usr/share/applications/`. For a build from
source, install it there for all users, or in `~/.local/share/applications/`
for one user.

The entry was called `io.saola.Files.desktop` before. If that was your default
file manager, set the default again:

```bash
xdg-mime default io.nodetwo.Midgard.Files.desktop inode/directory
```

Remove any copy of the old entry that you installed by hand.

## Coming from saola-files

The app was called `saola-files`. Nothing reads the old names, so change these
by hand:

- **Package.** The package is `skidbladnir`. When `makepkg -si` asks to remove
  `saola-files`, answer yes. After a `cargo install`, run
  `cargo uninstall saola-files` and install again.
- **Commands.** In your niri config, key bindings and scripts, change
  `saola-files` to `skidbladnir` or `midgard-files`.
- **Desktop entry.** If you installed it by hand, copy the new file over the
  old one: it starts `skidbladnir`.
- **Cache.** Opened copies of remote files are now in
  `~/.cache/midgard/files/`, and failed thumbnails are recorded under
  `~/.cache/thumbnails/fail/midgard-files/`. The old folders are no longer
  cleaned up. Delete them:

  ```bash
  chmod -R u+w ~/.cache/saola-files && rm -rf ~/.cache/saola-files
  rm -rf ~/.cache/thumbnails/fail/saola-files
  ```

Settings and saved state stay where they are.

## Configuration

`files.toml`, hand-walked TOML (never `#[derive(Deserialize)]`, so one bad
knob only ever warns and falls back on that knob — the rest of the file
still applies). No file present means silent defaults; an unparseable file
prints one warning and starts with defaults anyway. The app never fails to
start over a bad config.

**Resolution chain** (first match wins, an env var set to the empty string
counts as unset):

1. `--config-dir <DIR>`
2. `$SAOLA_CONFIG_DIR`
3. `$XDG_CONFIG_HOME/saola`
4. `~/.config/saola`

The file itself is `<that directory>/files.toml`.

### Schema

```toml
# Terminal emulator for "Open in terminal" and Terminal=true desktop
# entries. Omit to fall through to $TERMINAL, then "alacritty".
terminal = "alacritty"

# Light or dark: "paper" (Classic light, the default) or "ink" (Classic
# dark). The whole window follows it, menus, dialogs and the undo toast
# included.
surface = "paper"

# Default directory presentation: "list" or "grid".
view = "list"

# Default sort column: "name" | "size" | "modified" | "type".
sort = "modified"
sort-descending = true

# Show dotfiles by default (toggle at runtime with Ctrl+H).
show-hidden = false

# Generate freedesktop-spec thumbnails for images, and the size cap (MiB)
# above which a source file is skipped rather than decoded.
thumbnails = true
thumbnail-max-mb = 64

# Ask before permanently emptying the trash.
confirm-empty-trash = true

# Ask before deleting files for good: Shift+Delete, and Delete where there
# is no trash (SFTP). Moving to the trash never asks.
confirm-permanent-delete = true

# Zero or more custom context-menu actions. `exec` uses desktop-entry field
# codes (%f = one path, %F = many). Empty mimetypes/schemes means "applies
# everywhere".
[[action]]
name = "Edit as text"
exec = "alacritty -e nvim %f"
mimetypes = ["text/*", "application/json"]

# Zero or more saved remote locations, shown in the places sidebar and
# offered as a one-click target from the connect dialog (Ctrl+L or the
# sidebar's "Connect to Server…" row also take a bare URI ad hoc, without
# needing an entry here).
[[server]]
name = "homelab"
uri = "sftp://jordan@10.0.0.10/srv"

# Keyboard shortcuts: action name = "chord" or ["chord", ...]. See
# "Keyboard shortcuts" below for the grammar, names and conflict rules.
[keys]
new_folder = "ctrl+alt+n"
```

Every knob above degrades independently: an unrecognized `surface`/`view`/
`sort` value, a non-boolean where a boolean is expected, or a malformed
`[[action]]`/`[[server]]` entry (missing `name`/`exec`/`uri`) prints one
named warning and falls back to that knob's default (or, for array-of-table
entries, skips just that entry) — every other knob and entry in the file
still takes effect.

## Keyboard shortcuts

Every binding resolves through the table in `src/keymap.rs` into an `Action`
enum; nothing downstream ever matches a raw key. Each row has a stable action
name, which is how `files.toml` refers to it. Cursor-left/right are a no-op in
list view (there is no "next column over").

| Action name | Default chord(s) | What it does |
|---|---|---|
| `move_cursor_up` | `up` | Move cursor up |
| `move_cursor_down` | `down` | Move cursor down |
| `move_cursor_left` | `left` | Move cursor left |
| `move_cursor_right` | `right` | Move cursor right |
| `move_cursor_home` | `home` | Move cursor to first item |
| `move_cursor_end` | `end` | Move cursor to last item |
| `move_cursor_page_up` | `pageup` | Move cursor up a page |
| `move_cursor_page_down` | `pagedown` | Move cursor down a page |
| `extend_selection_up` | `shift+up` | Extend selection up |
| `extend_selection_down` | `shift+down` | Extend selection down |
| `extend_selection_left` | `shift+left` | Extend selection left |
| `extend_selection_right` | `shift+right` | Extend selection right |
| `extend_selection_home` | `shift+home` | Extend selection to first item |
| `extend_selection_end` | `shift+end` | Extend selection to last item |
| `extend_selection_page_up` | `shift+pageup` | Extend selection up a page |
| `extend_selection_page_down` | `shift+pagedown` | Extend selection down a page |
| `toggle_cursor_selected` | `ctrl+space` | Toggle selection of the cursor item |
| `select_all` | `ctrl+a` | Select all |
| `descend` | `enter` | Open selection |
| `ascend` | `backspace`, `alt+up` | Go to parent folder |
| `history_back` | `alt+left` | Back |
| `history_forward` | `alt+right` | Forward |
| `edit_path` | `ctrl+l` | Edit location |
| `refresh` | `f5` | Refresh |
| `toggle_hidden` | `ctrl+h` | Show or hide hidden files |
| `set_view_list` | `ctrl+1` | List view |
| `set_view_grid` | `ctrl+2` | Grid view |
| `copy` | `ctrl+c` | Copy |
| `cut` | `ctrl+x` | Cut |
| `paste` | `ctrl+v` | Paste |
| `rename` | `f2` | Rename (one item inline; two or more open the bulk-rename dialog) |
| `new_folder` | `ctrl+shift+n` | New folder |
| `delete` | `delete` | Move to Trash; where there is no trash, delete permanently (asks first) |
| `permanent_delete` | `shift+delete` | Delete permanently (asks first) |
| `undo` | `ctrl+z` | Undo |
| `properties` | `alt+enter` | Properties |
| `open_context_menu` | `menu`, `shift+menu`, `shift+f10` | Open context menu |

A permanent delete on this computer refuses a folder that holds a path too long
for the system, or folders nested more than 512 deep: it deletes nothing from
it and says why. A server's own limit on paths isn't known in advance: there, an item the
server refuses is reported and the rest is deleted. An item in the trash that
is nested too deeply can be restored but not emptied from the app.

On this computer, a permanent delete, Empty Trash and the removal of the
originals after a move work from folders they hold open, so a folder swapped for
a link while they run sends no removal behind the link. A delete, a move and a
move to the trash also note which folder each picked item is in before they
change anything: an item whose path leads to another folder by its turn is left
alone, with a message. A folder that another program moves elsewhere while it is
being emptied is still emptied.

Some things still go by path. A move reads and renames, and a move to the trash
renames, right after checking the path, so a swap in that instant is not seen.
If a folder is swapped and swapped back while a move is copying a file, the
original can be removed while the copy holds the other file's contents. Copies
and moves write to the destination by path, so a folder swapped for a link there
is followed, and Overwrite can replace files behind it. Undo goes by path too. A
server offers no calls for open folders (SFTP names everything by its path), so
there a folder swapped for a link during a delete is followed, and files outside
the folder you picked can be removed.

Cancel stops a copy, or a move that has to copy, at once: the partial copy of
the file in progress is discarded. A delete, or a move to the trash, stops
before its next item. A Cancel that arrives while the last file is being
finished changes nothing: the operation is reported as finished. When a folder
is moved to another disk and everything has been copied, its originals are
removed even if you cancel; the progress strip says so, and Cancel then only
stops the items after that folder. Errors from before a Cancel, and from that
removal, are still shown, with a line saying that you cancelled.

Not in the table, so not rebindable: text editing inside inputs (the focused
field consumes those keys), **Escape** closing the popover, rename box or
path editor in front, and type-ahead (a bare letter or digit jumps to the
entry that starts with it).

### Rebinding with `[keys]`

```toml
[keys]
new_folder = "ctrl+alt+n"          # one chord: replaces the default
rename = ["f2", "ctrl+r"]          # several chords for one action
undo = []                          # unbound (`""` works too)
```

* **Chords** are modifiers and one key joined by `+`, case-insensitive:
  `ctrl+shift+n`, `alt+up`, `f2`, `menu`, `shift+delete`. Modifiers are
  `ctrl`, `shift`, `alt` (each once; Super/Logo is not supported). Keys are
  a single character (`n`, `1`, `,`; write the plus key as `plus`) or a name:
  `up down left right home end pageup pagedown enter backspace delete insert
  tab space menu f1`..`f12` (also `return`, `del`, `pgup`, `pgdn`, `esc`).
* **Layout:** chords name the *logical* key, the character your layout
  produces, not a physical position. `ctrl+z` is whichever key types "z" for
  you, so Ctrl+C stays Ctrl+C on Dvorak or AZERTY. On a layout that cannot
  type Latin letters, bind named keys or digits.
* A character key must carry `ctrl` or `alt` (bare letters are type-ahead),
  and `escape` cannot be bound.
* **Shifted symbols:** the app is told the key *without* Shift, so write
  the unshifted key plus `shift`. On a US layout `ctrl+plus` can never fire
  (the event is `=` with Ctrl+Shift): write `ctrl+shift+=`. Likewise `?` is
  `ctrl+shift+/`.
* Ctrl, Shift and Alt are matched exactly: `ctrl+a` does not fire when Shift
  is also held. Super is ignored (the compositor owns Super chords), so
  `alt+x` also fires with Super held.
* A value **replaces** that action's defaults. Names are the first column
  above.
* **Problems warn once, by name, on stderr, and never stop the app.** An
  unknown action name, a value that is not a string or array of strings, or
  a chord that does not parse affects only that entry; if an action's whole
  value is unusable it keeps its defaults.
* **Conflicts:** if you bind a chord that is another action's *default*,
  yours wins and that default is unbound, with a warning naming both. If you
  bind one chord to two actions, the action whose name sorts first
  alphabetically keeps it and the other loses that chord, with a warning.
* Keys are read at start-up; restart to apply changes.

The header's mouse-only controls (nav arrows, refresh, view switcher,
Hidden toggle, breadcrumb edit-pencil, the "⋯" overflow menu that opens the
context menu for the current selection) all dispatch the same `Action`
values as their keyboard equivalents — there's exactly one code path per
action, never a separate mouse-only branch.

## Architecture, for contributors

Three layers with a hard import rule: `core/` never imports `ui/`; `ui/`
never imports `integration/`; `integration/` reaches the app only through a
bounded event channel. See `CLAUDE.md` for the full binding conventions
(no-panic rule, OsString discipline, config resilience, one async runtime,
etc.) — that document, not this README, is the source of truth for
contributing code.

### Writing a protocol module

A new remote backend is one file in `explorer/src/modules/`, one feature in
`explorer/crate/Cargo.toml` (and one of the same name in the app's `Cargo.toml`
that turns it on), and one registry entry — `explorer/src/modules/sftp.rs`
(`feature = "sftp"`) is the reference implementation. The checklist:

1. **Implement [`core::vfs::Backend`](explorer/src/core/vfs.rs)** for a `Clone`-cheap
   struct (every field an `Arc` around the live session state).
   `#[async_trait]` on the `impl` block — the trait needs it for
   `dyn`-safety.
2. **`caps()` is where you're honest.** Set only the `Caps` bits your
   backend actually supports, and write down *why* each one is set or
   unset next to it — copy `SftpBackend::caps()`'s doc comment shape, not
   just its bits. No `WATCH` means no push notifications (the UI falls back
   to refresh-on-navigate + F5); no `TRASH` means "permanent delete" is
   worded as such, never disguised as a soft delete; no `LOCAL_PATH` means
   "open" downloads to a temp file with a read-only caveat.
3. **A real connection/handshake** (anything that isn't stateless like
   `local`) doesn't go behind `modules::resolve` directly. Write a
   `pub(crate) async fn connect(location: &Location, request:
   &remote::ConnectRequest, tx: &mut mpsc::Sender<remote::ConnectEvent>) ->
   Result<YourBackend, VfsError>` and wire it into
   `core::remote::dispatch_connect`'s `#[cfg(feature = "...")]` arm — one
   `if request.location.scheme == "..."` branch per protocol, feature-gated
   the same way the module declaration itself is gated in
   `modules::mod::resolve`.
4. **Non-UTF-8 filenames.** Check *before* picking a wire library whether it
   forces `String` (not raw bytes) for paths. If it does, that's a
   disclosed gap, not something to silently paper over — say so in the
   `explorer/crate/Cargo.toml` survey comment and the module's own doc comment, and route
   every `PathBuf → String` conversion through exactly one named function
   (mirror `modules::sftp::wire_path`) so the gap has one auditable spot.
5. **Errors.** Map the protocol's own error/status codes onto `VfsError` at
   one function. Use specific wording where the protocol distinguishes it
   (not-found, permission-denied); `VfsError::Unavailable` for anything
   transport-shaped — a dead network mid-operation must surface as a worded
   error, never a panic.
6. **Tests.** Pure parsing/mapping logic (authority parsing, path/error
   conversion) is fully unit-testable without a network. An actual
   handshake against a live server usually isn't — no fake server exists in
   the test binary — so that stays a manually-verified, documented gap
   rather than a `#[tokio::test]` that can't run in CI.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at
your option.
