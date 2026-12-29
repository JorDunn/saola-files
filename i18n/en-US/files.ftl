# skidbladnir — English (en-US) message catalogue.
#
# One message per user-visible string in src/. Looked up with
# `tr!("id")` / `tr!("id", name = value)` (see src/i18n.rs). Rules:
#
# - Ids are kebab-case, prefixed by the surface that owns them. Strings that
#   several surfaces share use the `action-` / `status-` prefixes.
# - Filenames and paths are never written here; they arrive as arguments.
# - Plurals are selectors in the message, not branches in the code.
# - Wording is the user-facing contract: change it deliberately, not as a
#   side effect of a refactor.

## Window

window-title = Files

## Shared

action-cancel = Cancel
action-close = Close
status-loading = Loading…

## Header and breadcrumbs

header-hidden = Hidden
breadcrumb-path-placeholder = scheme://host/path or /a/local/path

## Sidebar

sidebar-removable = REMOVABLE
sidebar-connect = Connect to Server…

## Directory view

dirview-empty = This folder is empty
dirview-left-out = Some items in this folder could not be read, so they are not shown.
dirview-column-name = Name
dirview-column-size = Size
dirview-column-modified = Date modified
dirview-rename-placeholder = Name
dirview-rename-invalid = Enter a valid name
dirview-rename-taken = That name is taken
dirview-rename-inexact = This name can’t be shown exactly. If you change it, its unusual characters will be replaced by “�”.

# The names a new folder / file is created with, before the user renames it.
dirview-new-folder-name = New Folder
dirview-new-file-name = New File

# A name that is already taken gets a counter: "New Folder (2)".
dirview-name-with-counter = { $base } ({ $n })

## Errors that surface in the UI

error-no-backend = no backend for scheme "{ $scheme }"
error-create-left = { $reason }, and a file may be left under that name
error-trash-internal = internal error talking to the trash: { $detail }
error-op-busy = another file operation is still running
error-unsafe-entry-name = a folder entry has a name that cannot be used safely, so it was skipped
error-folder-moved = a folder on the way to it was moved or replaced while this was running, so it was left
error-picked-replaced = its path leads to something else now than what was picked, so it was left
items-left-out-copy = some items in it could not be read, so they were not copied
items-left-out-move = some items in it could not be read, so it was not removed from here, and what was copied from it is now in both places
items-left-out-delete = some items in it could not be read, so nothing in it was deleted, but items beside it may have been
error-unsupported-trash = moving items to the trash

## Context menu

menu-open = Open
menu-open-with = Open with…
menu-open-in-terminal = Open in terminal
menu-copy = Copy
menu-cut = Cut
menu-paste = Paste
menu-rename = Rename…
menu-rename-many = Rename selected…
menu-move-to-trash = Move to Trash
menu-delete = Delete
menu-new-folder = New Folder
menu-new-file = New File
menu-properties = Properties
menu-folder-properties = Folder properties
# Buttons of the toolbar, offered in its menu where a narrow window has no room
# for them.
menu-back = Back
menu-forward = Forward
menu-up = Up
menu-list-view = List view
menu-grid-view = Grid view
menu-show-hidden = Show hidden files
menu-hide-hidden = Hide hidden files
menu-refresh = Refresh
menu-nothing-selected = Nothing selected
menu-no-known-app = No known app for this file type

## Conflict dialog

conflict-title = “{ $name }” already exists
conflict-body = { $dest } is already there. What should happen to { $source }?
conflict-keep-both = Keep both
conflict-overwrite = Overwrite
conflict-skip = Skip
conflict-apply-to-all = Apply to all conflicts in this operation

# A folder is pasted where a link has its name (src/ui/dialogs/link_conflict.rs).
# The name comes last: in a small window the end of a long one is cut off.
link-conflict-title = A link has this name: “{ $name }”
# `$target` is where the link leads.
link-conflict-body = You are pasting a folder with the same name into { $folder }. The link leads to { $target }.
link-conflict-body-unknown = You are pasting a folder with the same name into { $folder }. It can't be read where the link leads.
link-conflict-about-merge = Merge puts the files into the folder the link leads to and keeps the link.
# Instead of the line above, when the link leads to a folder that won't do.
link-conflict-no-merge = Merge isn't possible: that folder can't be read, or it is, holds or is inside the one you are pasting.
link-conflict-about-overwrite = Overwrite replaces the link with your folder. What it leads to stays unchanged.
link-conflict-merge = Merge
link-conflict-apply-to-all = Do this for every folder that meets a link

## Connect dialog

connect-title = Connect to Server
connect-connecting = Connecting…
connect-uri-placeholder = sftp://user@host/path
connect-enter-uri = Enter a server URI, e.g. sftp://user@host/path
connect-no-saved-servers = No saved servers yet — add a [[server]] entry to files.toml.
connect-saved-servers = SAVED SERVERS
connect-connect = Connect
connect-host-key-heading = This server presented a new host key
connect-host-key-detail =
    { $key_type } { $fingerprint }
    This server has never been connected to before. Only trust it if you recognize this fingerprint.
connect-trust = Trust & Connect
connect-dont-trust = Don't Trust
connect-passphrase-for = Passphrase for { $path }
connect-passphrase-placeholder = Passphrase
connect-password-heading = Password for this server
connect-password-placeholder = Password
connect-submit = Submit
connect-skip-key = Skip This Key
connect-port = Port { $port }
connect-server-label = Server
connect-user-label = User
address-colon = the server name has a colon in it, so where the port starts is not clear
address-connect-cancelled = the connection was cancelled
address-moved-on = you moved on before the server answered
address-overtaken = a newer request came before the server answered
address-port = the port after the server name is not a number up to 65535
address-invalid = it isn't a server address that can be opened
address-unsupported = this version can't open { $scheme } addresses

## Confirming a permanent delete

confirm-delete-title =
    { $count ->
        [one] Delete “{ $name }” permanently?
       *[other] Delete { $count } items permanently?
    }
confirm-delete-body = This cannot be undone. A folder is deleted with everything in it.
# Where the window is too short for the whole warning.
confirm-delete-body-short = This cannot be undone.
# In place of the question, with only a Cancel button.
confirm-delete-too-small = The window is too small to ask this.
confirm-delete-button = Delete permanently
confirm-delete-files-changed = files changed in the meantime; try again
folder-lost-unmounted = { $location } is not mounted. Press F5 to mount it.
folder-lost-reason = the folder was moved, removed or replaced
folder-lost-rename = the folder was moved, removed or replaced, so the new name “{ $name }” was not used

## Copy and move progress

progress-copying = Copying… { $done } of { $total }
progress-copying-named = Copying { $name }… { $done } of { $total }
progress-moving = Moving… { $done } of { $total }
progress-moving-named = Moving { $name }… { $done } of { $total }
progress-trashing = Moving to Trash… { $done } of { $total }
progress-trashing-named = Moving { $name } to Trash… { $done } of { $total }
progress-deleting = Deleting… { $done } of { $total }
progress-deleting-named = Deleting { $name }… { $done } of { $total }
# Finishes "Couldn't copy “x”: ...", and the same for moving.
cancel-partial-left = it was cancelled, and the partial copy “{ $name }” couldn't be removed
# A move to another disk, after the copy: the folder's originals are removed.
progress-removing-originals = Removing the copied originals… { $done } of { $total }. Cancel won't stop this, only later items.
progress-removing-originals-last = Removing the copied originals… { $done } of { $total }. This can't be cancelled.
progress-downloading = Downloading… { $done } of { $total }
progress-downloading-named = Downloading { $name }… { $done } of { $total }

# Reasons for an Overwrite on a server that can't replace a file in one
# step (src/core/fs/ops.rs, `place_over`). `$new` and `$old` are temporary
# file names in the destination folder.
copy-replace-stranded = the new copy couldn't be put in place; it is saved as “{ $new }”, and the file it was replacing as “{ $old }”
copy-replace-moved-aside = “{ $name }” couldn't be replaced, and what was there may now be under the name “{ $old }”
# A Move that can't tell whether the source is the destination file itself
# (src/core/fs/ops.rs); `$reason` is why the check failed.
copy-identity-unknown = it couldn't be checked whether this is the same file as the one already there, so it was left where it is ({ $reason })
# Copy, move, trash or delete died without saying how it went
# (src/core/fs/ops.rs, `run`).
op-stopped = the operation stopped unexpectedly, so check whether it was done
# A file in a folder being moved to another disk (src/core/fs/ops.rs).
move-source-changed = it was changed while it was being moved, so the original was kept
move-file-changed = it changed while it was being moved, so the original was kept and the copy is older than it
# A Move that replaced a file on a server, or with one from a server, and can't
# tell whether that file was the original under another name.
move-file-maybe-same = it may be the same file as the one it replaced, so the original was kept
# A folder pasted into itself or into a folder inside it (src/core/fs/ops.rs).
copy-into-itself = a folder can't be copied into itself
move-into-itself = a folder can't be moved into itself
# The same, when it can't be told whether the destination is inside the
# folder; `$reason` is why the check failed.
copy-into-itself-unknown = it couldn't be checked whether the destination is inside this folder, so it was left where it is ({ $reason })
# Copying a link itself, not what it leads to (src/core/fs/ops.rs), to a place
# that has no links.
copy-link-unsupported = this is a link, and links can't be saved there
# A server answered that it made a link, but nothing is there.
copy-link-missing = the link was reported as made, but it isn't there
# The same, when it is there for all we know but can't be looked at; `$name` is
# the link that was made.
copy-link-unchecked = the link “{ $name }” was made, but it couldn't be checked afterwards ({ $reason })
# The items were copied or moved, but the place refused to set their
# permissions. One message for the whole operation, about the first of them;
# `$count` is how many there are.
copy-mode-not-set =
    { $count ->
        [one] it is there, but its permissions couldn't be set
       *[other] it is there, but the permissions of { $count } items couldn't be set
    }
# The same, when that left the copy open to more people than the original.
copy-left-open =
    { $count ->
        [one] it is there, but its permissions couldn't be set, so others may be able to open it who couldn't open the original
       *[other] it is there, but the permissions of { $count } items couldn't be set, so others may be able to open them who couldn't open the originals
    }
# The same for a move, which then removes none of those originals.
move-left-open =
    { $count ->
        [one] it is at the new place, but its permissions couldn't be set, so others may be able to open it there; the original was kept
       *[other] it is at the new place, but the permissions of { $count } items couldn't be set, so others may be able to open them there; the originals were kept
    }
# The original, a file or a folder with what was still in it, lost access for
# group or others after it was copied. The copy was closed to match.
move-made-private = it was made more private while it was being moved, so what was still at the old place was left there
# The same, when the copy couldn't be closed, or it can't be told.
move-made-private-open = it was made more private while it was being moved, so what was still at the old place was left there; others may be able to open the copy at the new place
# A folder meets a link of the same name (src/core/fs/ops/links.rs). The link
# appeared just now, so nobody was asked:
link-in-the-way = a link named “{ $name }” has appeared there; paste again to choose what to do with it
# It changed after the person was asked:
link-changed = the link “{ $name }” was changed in the meantime, so nothing was done with it; paste again to choose
# Merge was the answer.
link-merge-into-itself = the link leads to this folder, into it or to a folder around it, so they can't be merged
# Overwrite was the answer. First what stops it before anything is changed:
link-overwrite-unsupported = a link can't be replaced safely there, because items there can't be renamed
link-overwrite-path-unknown = the link was not replaced, because the server doesn't say where its folders really are
# Not all of the folder could be copied, for the reasons beside this one.
link-overwrite-incomplete = not everything in it could be copied, so the link “{ $name }” was kept and the copy removed
# `$new` and `$old` are the names the folder and the link have now.
link-overwrite-stranded = the folder couldn't take the place of the link “{ $name }”, and it isn't certain that the link is back; look for the folder under “{ $new }” and for the link under “{ $old }”
# The folder is in place, but the link it replaced couldn't be removed.
link-kept = it is in place, but the old link couldn't be removed and is still there as “{ $old }”
# Keep both, but every "(copy)" name up to 999 is in use.
copy-names-taken = no free name for a second “{ $name }” was found
# A rename that only changes upper and lower case on a case-insensitive folder
# goes through a temporary name (src/modules/local.rs) and got stuck there.
rename-stranded = the new name couldn't be set, and neither could the old one; the item is saved as “{ $temp }”
copy-replaced-file-kept =the copy is in place, but the file it replaced couldn't be removed and is still there as “{ $old }”

## Opening a file that has no local path (a downloaded read-only copy)

notice-opened-copy = Opened a read-only copy of “{ $name }” — changes won't be saved to the server.
notice-opened-copy-many =
    { $count ->
        [one] Opened a read-only copy of { $count } item — changes won't be saved to the server.
       *[other] Opened read-only copies of { $count } items — changes won't be saved to the server.
    }
open-busy = another file operation is still running
open-cancelled = the download was cancelled
open-unsafe-name = its name can't be used as a file name here
open-terminal-operation = opening a terminal here
open-no-cache = there is no cache folder to keep the downloaded copy in
open-slot-not-private = the folder for downloaded copies is not private to this user
open-slot-no-name = a folder for the download could not be created
open-slot-location = the folder for downloaded copies
open-truncated = the download did not come out complete
open-no-space = there is not enough free space to download it
open-duplicate-name = another file with the same name is being opened with it
open-conflict = a file with that name was already downloaded
# After a Copy or Cut of something on a server; `{ $name }` is an item there.
notice-pastes-here-only = “{ $name }” is on a server, so what you copied or cut can only be pasted in this window.
notice-pastes-here-only-many =
    { $count ->
        [one] { $count } item is on a server, so what you copied or cut can only be pasted in this window.
       *[other] { $count } items are on a server, so what you copied or cut can only be pasted in this window.
    }
# A paste of cut items after the clipboard stopped holding the Cut.
notice-cut-dropped = “{ $name }” wasn’t moved: the clipboard no longer holds the cut, so it may have been pasted already. Cut it again to move it.
notice-cut-dropped-many =
    { $count ->
        [one] { $count } item wasn’t moved: the clipboard no longer holds the cut, so it may have been pasted already. Cut it again to move it.
       *[other] { $count } items weren’t moved: the clipboard no longer holds the cut, so they may have been pasted already. Cut them again to move them.
    }
notice-cut-unchecked = “{ $name }” wasn’t moved: the clipboard can’t be read, so it may have been pasted already. Try pasting again.
notice-cut-unchecked-many =
    { $count ->
        [one] { $count } item wasn’t moved: the clipboard can’t be read, so it may have been pasted already. Try pasting again.
       *[other] { $count } items weren’t moved: the clipboard can’t be read, so they may have been pasted already. Try pasting again.
    }
# Addresses another program put on the clipboard that aren't local files.
notice-not-pasted = An item on the clipboard isn’t a file on this computer, so it wasn’t pasted.
notice-not-pasted-many =
    { $count ->
        [one] { $count } item on the clipboard isn’t a file on this computer, so it wasn’t pasted.
       *[other] { $count } items on the clipboard aren’t files on this computer, so they weren’t pasted.
    }

## Properties dialog

properties-calculating = Calculating…
properties-size-and-count =
    { $size } — { $count ->
        [one] { $count } item
       *[other] { $count } items
    }
properties-size-partial = { $size } (some items could not be read)
properties-items-selected = { $count } items selected
properties-location = Location
properties-kind = Kind
properties-size = Size
properties-modified = Modified
properties-permissions = Permissions
properties-kind-symlink = Symlink
properties-kind-folder = Folder
properties-mode = { $symbolic } ({ $octal })

## Undo toast

undo-button = Undo
undo-bulk-rename =
    { $count ->
        [one] Renamed { $count } item
       *[other] Renamed { $count } items
    }
undo-bulk-rename-skipped =
    { $count ->
        [one] “{ $name }” has changed since it was renamed, or its disk was mounted again, so it was left as it is
       *[other] { $count } items have changed since they were renamed, or their disk was mounted again, so they were left as they are (starting with “{ $name }”)
    }

undo-folder-gone = the folder “{ $name }” isn't there any more
# A disk that was mounted again can't be told apart from a replaced item.
undo-item-replaced = “{ $name }” has been replaced since then, or its disk was mounted again, so it was left alone
undo-item-unsure = “{ $name }” may be a different item by now, so it was left alone
# What an undo of a move leaves where it is.
undo-move-copied =
    { $count ->
        [one] “{ $name }” was copied to another place and its original removed, so it was left where it is
       *[other] { $count } items were copied to another place and their originals removed, so they were left where they are (starting with “{ $name }”)
    }
undo-move-replaced =
    { $count ->
        [one] “{ $name }” replaced another item when it was moved, so it was left where it is
       *[other] { $count } items replaced others when they were moved, so they were left where they are (starting with “{ $name }”)
    }
# Two picked folders with one name were put together, say, and something in them was replaced or copied.
undo-move-tangled = that move replaced or copied items that it had moved itself, so nothing was put back
# A folder, or a link that leads to one, was changed or taken away while the move was running, by another program or by the move itself. Or it couldn't be looked up.
undo-move-unsure = a folder or link on the way to the moved items changed during the move or couldn't be looked up, so it isn't certain where they belong and nothing was put back
# Beside the reason for the first of several items.
undo-move-left = { $count } items in all were not put back
# What `{ $name }` is now leads to another folder.
undo-folder-elsewhere = “{ $name }” leads to another folder now, so nothing was put into it
undo-new-file-changed = “{ $name }” is no longer empty and there is no trash here, so it was left alone
undo-new-file-not-trashed = “{ $name }” couldn't be moved to the trash, so it was left where it is ({ $reason })
undo-new-folder-not-empty = the folder “{ $name }” isn't empty, so it was left alone
undo-new-replaced = “{ $name }” is no longer what was created, so it was left alone
# Two reasons for one undo.
undo-reasons = { $first }; { $second }
notice-undo-kept-in-trash = “{ $name }” was moved to the trash because it was no longer empty.
notice-undo-kept-in-trash-many =
    { $count ->
        [one] { $count } item was moved to the trash because it was no longer empty.
       *[other] { $count } items were moved to the trash because they were no longer empty.
    }

## Bulk rename dialog

bulk-rename-title =
    { $count ->
        [one] Rename { $count } item
       *[other] Rename { $count } items
    }
bulk-rename-mode-find = Find and replace
bulk-rename-mode-affix = Prefix and suffix
bulk-rename-mode-number = Numbering
bulk-rename-mode-case = Change case
bulk-rename-find-placeholder = Find
bulk-rename-replace-placeholder = Replace with
bulk-rename-regex = Regular expression
bulk-rename-match-case = Match case
bulk-rename-prefix-placeholder = Add before the name
bulk-rename-suffix-placeholder = Add after the name
bulk-rename-pattern-placeholder = Holiday {"{"}n:03{"}"}
bulk-rename-start-label = Start at
bulk-rename-number-hint = {"{"}n{"}"} is the number, {"{"}n:03{"}"} pads it to 3 digits, {"{"}name{"}"} is the old name.
bulk-rename-case-lower = lowercase
bulk-rename-case-upper = UPPERCASE
bulk-rename-case-title = Title Case
bulk-rename-keep-extension = Keep file extensions
bulk-rename-preview-label = Preview
bulk-rename-unchanged = no change
bulk-rename-apply =
    { $count ->
        [one] Rename { $count } item
       *[other] Rename { $count } items
    }
bulk-rename-status-nothing = Nothing to rename yet.
bulk-rename-status-ready =
    { $count ->
        [one] { $count } item will be renamed.
       *[other] { $count } items will be renamed.
    }
bulk-rename-problem-empty = “{ $name }” would have no name.
bulk-rename-problem-dot = “{ $name }” would be named “.” or “..”, which isn't allowed.
bulk-rename-problem-character = “{ $name }” would contain a “/” or a null character, which a name can't have.
bulk-rename-problem-long = “{ $name }” would be too long for a file name.
bulk-rename-problem-duplicate = More than one item would be named “{ $name }”.
bulk-rename-problem-exists = “{ $name }” already exists in this folder.
bulk-rename-problem-count =
    { $count ->
        [one] Nothing is renamed until this is fixed: { $reason }
       *[other] Nothing is renamed until these { $count } problems are fixed. First: { $reason }
    }
bulk-rename-error-regex = That isn't a valid regular expression: { $detail }.
bulk-rename-error-unknown-token = “{ $token }” isn't a known placeholder. Use {"{"}n{"}"}, {"{"}n:03{"}"} or {"{"}name{"}"}.
bulk-rename-error-unclosed = A “{"{"}” is missing its closing “{"}"}”.
bulk-rename-error-stray = A “{"}"}” has no opening “{"{"}”. Write “{"}}"}” for a literal one.
bulk-rename-error-width = “{ $width }” isn't a valid width. Use a number from 1 to 32.
bulk-rename-error-start = The starting number must be a whole number.
bulk-rename-cancel = Cancel
bulk-rename-preview-more =
    { $count ->
        [one] and { $count } more item not shown here (it is still checked and renamed)
       *[other] and { $count } more items not shown here (they are still checked and renamed)
    }
bulk-rename-regex-hint = In the replacement, ${"{"}name{"}"} or $1 inserts a matched group. Write ${"{"}1{"}"}abc when letters follow the number.
bulk-rename-parked = it is now stored as “{ $temp }”, a hidden file in the same folder
undo-bulk-rename-stuck = { $reason }; for “{ $name }”, { $parked }
bulk-rename-busy = another operation is still running; try again when it has finished
# Shown in the dialog itself when Apply did not start.
bulk-rename-refused-busy = Nothing was renamed, because another file operation is still running. Try again when it has finished.
bulk-rename-refused-files-changed = Nothing was renamed, because files were changed while this window was open. Press Cancel, then select the items and open it again.
bulk-rename-operation = renaming items
bulk-rename-no-backend = nothing is connected for “{ $scheme }” locations

## Trash

trash-title = Trash
trash-empty-state = Trash is empty
trash-empty-button = Empty Trash
trash-confirm-empty = Permanently delete everything in the trash?
# Asked instead of trash-confirm-empty when other disks are included.
# { $disks } is one of the three trash-disks-* messages.
trash-confirm-empty-disks =
    { $count ->
        [one] Permanently delete { $count } item in the trash? This includes { $disks }.
       *[other] Permanently delete { $count } items in the trash? This includes { $disks }.
    }
# Asked when something may be in the trash that is not listed: a disk is still
# being read or can't be, or one that was included has been unplugged since.
trash-confirm-empty-listed =
    { $count ->
        [one] Permanently delete the { $count } item that was listed?
       *[other] Permanently delete the { $count } items that were listed?
    }
trash-disks-one = the disk “{ $name }”
trash-disks-two = the disks “{ $name }” and “{ $other }”
trash-disks-many =
    { $count ->
        [one] the disk “{ $name }” and { $count } other
       *[other] the disk “{ $name }” and { $count } others
    }
trash-disk-silent = The trash of “{ $name }” is not shown, because the disk doesn't answer.
trash-disk-unreadable = The trash of “{ $name }” is not shown: { $reason }.
trash-disk-partly-unreadable = Part of the trash of “{ $name }” is not shown: { $reason }.
trash-home-unreadable = The trash in your home folder is not shown: { $reason }.
trash-files-changed = files changed in the meantime; check the list and try again
trash-restore = Restore
# Finishes "Couldn't delete “x”: ..." after Empty Trash.
trash-item-too-deep = its folders are nested too deeply, so it can be restored but not emptied from this app

## Failures
##
## Sentences for operations that didn't work (src/core/failure.rs). Severity
## is carried by the wording alone: no colour. `{ $reason }` is one of the
## `failure-reason-*` phrases below.

failure-copy-to = Couldn't copy “{ $name }” to “{ $destination }”: { $reason }.
failure-copy = Couldn't copy “{ $name }”: { $reason }.
failure-move-to = Couldn't move “{ $name }” to “{ $destination }”: { $reason }.
failure-move = Couldn't move “{ $name }”: { $reason }.
failure-rename-to = Couldn't rename “{ $name }” to “{ $destination }”: { $reason }.
failure-rename-in = Couldn't rename “{ $name }” to “{ $destination }” in “{ $folder }”: { $reason }.
failure-rename = Couldn't rename “{ $name }”: { $reason }.
failure-trash = Couldn't move “{ $name }” to the trash: { $reason }.
failure-delete = Couldn't delete “{ $name }”: { $reason }.
failure-create-in = Couldn't create “{ $name }” in “{ $destination }”: { $reason }.
failure-create = Couldn't create “{ $name }”: { $reason }.
failure-open = Couldn't open “{ $name }”: { $reason }.
failure-open-with = Couldn't open “{ $name }” with { $destination }: { $reason }.
failure-open-terminal = Couldn't open a terminal in “{ $name }”: { $reason }.
failure-run-action = Couldn't run “{ $name }”: { $reason }.
failure-undo = Couldn't undo that: { $reason }.
# Some items went back and some didn't.
failure-undo-partly = That was undone only in part: { $reason }.
# A file name inside a reason, such as “a.txt” already exists.
failure-quoted-name = “{ $name }”
failure-restore = Couldn't restore “{ $name }” from the trash: { $reason }.
failure-restore-unnamed = Couldn't restore an item from the trash: { $reason }.
failure-empty-trash = Couldn't empty the trash: { $reason }.
failure-clipboard = Couldn't share the copied items with other apps: { $reason }.
# Under the errors of an operation that was also cancelled. `{ $name }` is
# the folder things were going to.
notice-cancelled-copy = You cancelled the copy. What it had copied by then is in “{ $name }”, and the rest was not copied.
notice-cancelled-move = You cancelled the move. What it had moved or copied by then is in “{ $name }”, and the rest is where it was.
notice-cancelled-delete = You cancelled the delete. What it had not reached is still there.
notice-cancelled-trash = You cancelled moving to the trash. What it had not reached is where it was.
# The app stopped an operation because a folder it worked in is gone, with its
# disk or on its own. `{ $name }` is that folder. What had arrived there may be
# out of reach, so nothing is said about it. A move adds the second form where
# the originals are somewhere else.
notice-stopped-copy = The copy stopped because the folder “{ $name }” is gone: it was moved, removed or replaced.
notice-stopped-move = The move stopped because the folder “{ $name }” is gone: it was moved, removed or replaced.
notice-stopped-move-originals-stay = The move stopped because the folder “{ $name }” is gone: it was moved, removed or replaced. What had not been moved is still where it was.
notice-stopped-delete = The delete stopped because the folder “{ $name }” is gone: it was moved, removed or replaced.
notice-stopped-trash = Moving to the trash stopped because the folder “{ $name }” is gone: it was moved, removed or replaced.
failure-show = Couldn't show “{ $name }”: { $reason }.
failure-show-unnamed = Couldn't show what was asked for: { $reason }.

failure-reason-permission-denied = permission denied
failure-reason-not-found = it no longer exists
failure-reason-already-exists = something with that name already exists
failure-reason-no-space = there isn't enough space
failure-reason-cross-device = the folders are on different drives
failure-reason-read-only = the location is read-only
failure-reason-disconnected = the connection was lost
failure-reason-not-a-folder = it isn't a folder
failure-reason-is-a-folder = it is a folder
failure-reason-no-default-app = no app is set up to open this kind of file
failure-reason-app-uninstalled = that app is no longer installed
failure-reason-program-missing = the app couldn't be found
failure-reason-other = { $message }
failure-reason-unknown = something went wrong
failure-reason-unsupported = this location doesn't support { $operation }

## Why another program's "show in folder" request wasn't carried out. Each
## completes a failure-show sentence.

show-reason-connecting = the connection dialog is open. Finish or cancel it, then ask again
show-reason-left = you went elsewhere before it was listed
show-reason-missing = there is no item with that name in the folder
show-reason-not-connected = that server isn't connected
show-reason-one-folder = only one folder can be shown at a time
show-reason-typing = a name or an address is being typed. Finish or cancel it, then ask again
show-reason-unreadable = the address can't be read

failure-summary-copy =
    { $count ->
        [one] { $count } item couldn't be copied
       *[other] { $count } items couldn't be copied
    }
failure-summary-move =
    { $count ->
        [one] { $count } item couldn't be moved
       *[other] { $count } items couldn't be moved
    }
failure-summary-rename =
    { $count ->
        [one] { $count } item couldn't be renamed
       *[other] { $count } items couldn't be renamed
    }
failure-summary-trash =
    { $count ->
        [one] { $count } item couldn't be moved to the trash
       *[other] { $count } items couldn't be moved to the trash
    }
failure-summary-delete =
    { $count ->
        [one] { $count } item couldn't be deleted
       *[other] { $count } items couldn't be deleted
    }
failure-summary-create =
    { $count ->
        [one] { $count } item couldn't be created
       *[other] { $count } items couldn't be created
    }
failure-summary-open =
    { $count ->
        [one] { $count } item couldn't be opened
       *[other] { $count } items couldn't be opened
    }
failure-summary-restore =
    { $count ->
        [one] { $count } item couldn't be restored
       *[other] { $count } items couldn't be restored
    }
failure-summary-show =
    { $count ->
        [one] { $count } item couldn't be shown
       *[other] { $count } items couldn't be shown
    }
failure-summary-other =
    { $count ->
        [one] { $count } thing went wrong
       *[other] { $count } things went wrong
    }
failure-address = Couldn't open a server address.
failure-address-reason = Reason: { $reason }.
failure-summary-address =
    { $count ->
        [one] { $count } server address couldn't be opened
       *[other] { $count } server addresses couldn't be opened
    }

## Error notice

error-notice-dismiss = Dismiss
error-notice-details = Details
error-notice-hide-details = Hide details
error-notice-more = …and { $count } more
error-notice-earlier =
    { $count ->
        [one] …and { $count } earlier notice
       *[other] …and { $count } earlier notices
    }

## Status bar

## The window's bottom band: what the folder holds, what is selected, and the
## free space. Sizes are formatted by `core::fs::format::human_size`. A
## selection's size counts files only: a folder's size is not known without
## walking it, and the bar never does.

statusbar-items =
    { $count ->
        [0] No items
        [one] { $count } item
       *[other] { $count } items
    }
statusbar-items-hidden =
    { $count ->
        [one] { $count } item, { $hidden } hidden
       *[other] { $count } items, { $hidden } hidden
    }
statusbar-selected = { $count } of { $total } selected
statusbar-selected-size = { $count } of { $total } selected, { $size }
statusbar-selected-size-files = { $count } of { $total } selected, { $size } in files
statusbar-waiting-rename = Nothing selected while a rename is running
statusbar-rename-running = Nothing opens while a rename is running
statusbar-unavailable = Couldn't list this folder
statusbar-free = { $size } free
statusbar-trash-items =
    { $count ->
        [0] Trash is empty
        [one] { $count } item in the trash
       *[other] { $count } items in the trash
    }
statusbar-trash-unavailable = Couldn't read the trash

## Sidebar places
##
## Built in `src/core/places.rs`. Bookmarks and saved servers keep the names
## the person gave them.

place-home = Home
place-desktop = Desktop
place-downloads = Downloads
place-documents = Documents
place-music = Music
place-pictures = Pictures
place-videos = Videos
place-trash = Trash

## What the undo toast says was done

undo-label-nothing = Nothing to undo
undo-label-moved = Moved “{ $name }”
undo-label-moved-many =
    { $count ->
        [one] Moved { $count } item
       *[other] Moved { $count } items
    }
undo-label-renamed = Renamed “{ $name }”
undo-label-deleted = Deleted “{ $name }”
undo-label-created = Created “{ $name }”

## What the notice says after an undo, and where

undo-done-moved = Undone: moved “{ $name }” back
undo-done-moved-many =
    { $count ->
        [one] Undone: moved { $count } item back
       *[other] Undone: moved { $count } items back
    }
undo-done-renamed = Undone: renamed “{ $name }”
undo-done-bulk-rename =
    { $count ->
        [one] Undone: renamed { $count } item
       *[other] Undone: renamed { $count } items
    }
undo-done-deleted = Undone: deleted “{ $name }”
undo-done-created = Undone: created “{ $name }”
# Added when the folder is not the one on screen. `{ $what }` is one of the
# sentences above, or one from before the undo; `{ $place }` is one of the
# `undo-place-` texts.
undo-told-in = { $what } in { $place }
undo-told-from = { $what } from { $place }
undo-told-to = { $what } to { $place }
undo-place-folder = “{ $folder }”
undo-place-server = “{ $folder }” on { $server }
undo-place-several = several folders
undo-delete-internal = internal error undoing a delete: { $detail }

## File sizes
##
## `{ $size }` is already formatted: whole bytes below 1024, one decimal
## place above (src/core/fs/format.rs).

size-bytes = { $size } B
size-kilobytes = { $size } KB
size-megabytes = { $size } MB
size-gigabytes = { $size } GB
size-terabytes = { $size } TB

## Errors from a backend (src/core/vfs.rs, src/modules/)
##
## `{ $location }` is a path or address and `{ $detail }` is what the system
## or the server said; neither is translated. `{ $detail }` stays at the end:
## src/core/failure.rs reads the OS error number there.

vfs-not-found = { $location } doesn't exist
vfs-permission-denied = You don't have permission to open { $location }
vfs-already-exists = { $location } already exists
vfs-not-a-folder = { $location } isn't a folder
vfs-is-a-folder = { $location } is a folder
# These two finish "Couldn't copy “x”: ...", and the same for moving, deleting
# and emptying the trash.
vfs-too-deep = its folders are nested too deeply
vfs-path-too-long = a name in it, or a path, is too long
vfs-unsupported = This location doesn't support { $operation }

# The `{ $operation }` of the two "doesn't support" sentences.
vfs-operation-links = creating links
vfs-operation-read-links = reading links
vfs-operation-real-path = finding the real path
vfs-operation-permissions = changing permissions
vfs-operation-free-space = reporting free space
vfs-operation-other = that operation

vfs-internal-working = internal error working on { $location }: { $detail }
vfs-internal-writing = internal error writing { $location }: { $detail }
vfs-write-channel-closed = write channel to { $location } closed
vfs-write-failed = writing { $location } failed

## Connecting to a server (src/core/remote.rs, src/modules/sftp.rs)

remote-cancelled = connection cancelled
remote-not-compiled = no backend for scheme "{ $scheme }" (this build was compiled without it)
sftp-connection-lost = { $location }: the connection to the server was lost
# Finishes "Couldn't copy “x”: ...", and stands alone when a folder can't open.
# At most 115 characters, so that it is whole in a small window.
sftp-name-not-exact = a name isn’t UTF-8 or has “�”, so it can’t be used. Rename it on the server with another program, or here to upload
sftp-unreachable = could not reach { $host }:{ $port }: { $detail }
sftp-timed-out = timed out connecting to { $host }:{ $port }
sftp-subsystem-failed = sftp subsystem on { $host } failed to start: { $detail }
sftp-known-hosts-failed = known_hosts check failed: { $detail }
sftp-known-hosts-internal = internal error checking known_hosts: { $detail }
sftp-no-host-key-listener = nobody was listening for the host-key prompt
sftp-host-key-rejected = the host key was not trusted
sftp-host-key-timed-out = timed out waiting for host-key confirmation
sftp-no-password-listener = nobody was listening for the password prompt

## The local trash (src/core/fs/trash.rs)

trash-no-home = no $HOME to resolve a trash directory from
trash-bad-record = { $path } isn't a valid .trashinfo file
trash-no-file-name = { $path } has no file name to trash
trash-no-directory = couldn't create a trash directory on { $path } ({ $reason }) — delete permanently instead
trash-not-a-directory = { $path } exists and isn't a directory
trash-not-yours = { $path } belongs to another user
# Why an item was not restored. Follows "Couldn't undo that: " and
# "Couldn't restore “a.txt” from the trash: ".
trash-kept = the item is still in the trash, because { $reason }
trash-kept-folder-gone = its old folder “{ $folder }” no longer exists
trash-kept-name-taken = another “{ $name }” is in its old folder now
trash-kept-no-record = nothing says which folder it came from
trash-item-gone = the item is no longer in the trash
trash-item-replaced = another item has its place in the trash now, so nothing was restored
trash-item-unsure = it could not be confirmed that the item in the trash is still the same one; you can restore it from the Trash view
# Why an item was not deleted. Follows "Couldn't delete “a.txt”: ".
trash-changed-since-listed = it may have changed since it was listed, so it was left in the trash
trash-disk-away = the disk with its trash is not connected
trash-not-there = the trash it was in is not there now
trash-no-free-slot = couldn't find a free trash slot for { $name }
trash-status-unreadable = couldn't read /proc/self/status: { $detail }
trash-no-user-id = couldn't parse the current user id from /proc/self/status

## Other errors and names from the file engine

# The name of the second file when a person keeps both. `{ $extension }`
# includes its dot and is empty when the file has none.
copy-name = { $stem } (copy){ $extension }
copy-name-numbered = { $stem } (copy { $n }){ $extension }
clipboard-internal = internal error talking to the Wayland clipboard: { $detail }

## Keyboard shortcuts
##
## Labels for the rows of `keymap::BINDINGS`, one per action, id `keys-` plus
## the action's name with `-` for `_`. Read by a shortcut editor, not shown
## in the app today.

keys-move-cursor-up = Move cursor up
keys-move-cursor-down = Move cursor down
keys-move-cursor-left = Move cursor left
keys-move-cursor-right = Move cursor right
keys-move-cursor-home = Move cursor to first item
keys-move-cursor-end = Move cursor to last item
keys-move-cursor-page-up = Move cursor up a page
keys-move-cursor-page-down = Move cursor down a page
keys-extend-selection-up = Extend selection up
keys-extend-selection-down = Extend selection down
keys-extend-selection-left = Extend selection left
keys-extend-selection-right = Extend selection right
keys-extend-selection-home = Extend selection to first item
keys-extend-selection-end = Extend selection to last item
keys-extend-selection-page-up = Extend selection up a page
keys-extend-selection-page-down = Extend selection down a page
keys-toggle-cursor-selected = Toggle selection of the cursor item
keys-select-all = Select all
keys-descend = Open selection
keys-ascend = Go to parent folder
keys-history-back = Back
keys-history-forward = Forward
keys-edit-path = Edit location
keys-refresh = Refresh
keys-toggle-hidden = Show or hide hidden files
keys-set-view-list = List view
keys-set-view-grid = Grid view
keys-copy = Copy
keys-cut = Cut
keys-paste = Paste
keys-rename = Rename
keys-new-folder = New folder
keys-delete = Move to Trash or delete
keys-permanent-delete = Delete permanently
keys-undo = Undo
keys-properties = Properties
keys-open-context-menu = Open context menu
