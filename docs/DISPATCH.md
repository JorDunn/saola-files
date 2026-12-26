# Dispatch

Repo-specific settings for the GitHub issue-and-PR workflow. The loop itself
lives in the `github-orchestrator` skill; keep only this repo's facts here.

## Board

-   Owner: JorDunn
-   Project: 2
-   Repo: JorDunn/saola-files
-   Promotion: epic
-   Waiting: #127

## Branches

-   Integration: dev
-   Release: main
-   Release merge: confirm

## Gate

-   Read first: AGENTS.md

<!-- The gate every task runs before every push. This repo does not use the
house CI files, so CI runs these same checks in full on every pull request
and on every push to `dev` and `main`. -->

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --all-features
cargo build --no-default-features
```

## Labels

| Label                | Meaning                                                             |
| -------------------- | ------------------------------------------------------------------- |
| `lock:backend-trait` | Changes the `Backend` trait; never concurrent with another holder.  |
| `lock:config`        | Changes config reading or writing; never concurrent with another holder. |
| `lock:keymap`        | Changes the keymap; never concurrent with another holder.           |
| `area:archives`      | Archive browsing, extraction and creation. Informational.           |
| `area:ci`            | CI and release workflows. Informational.                            |
| `area:config`        | `files.toml` and settings. Informational.                           |
| `area:core`          | `src/core/`. Informational.                                         |
| `area:dnd`           | Drag and drop. Informational.                                       |
| `area:docs`          | Documentation. Informational.                                       |
| `area:i18n`          | Message catalogue and translation. Informational.                   |
| `area:network`       | Network protocols and servers. Informational.                       |
| `area:ops`           | The file operations engine. Informational.                          |
| `area:search`        | Filtering and search. Informational.                                |
| `area:terminal`      | The embedded terminal. Informational.                               |
| `area:theme`         | Use of the theme crate and the style guide. Informational.          |
| `area:ui`            | `src/ui/` and `src/app/`. Informational.                            |
| `area:vfs`           | The `Backend` layer and protocol modules. Informational.            |

## Needs human

-   action: the admin helper design and threat model;
-   action: a drag-and-drop approach that requires forking iced;
-   action: any new style-guide exception;
-   action: any change to the Boundaries section of `AGENTS.md`;
-   action: anything that needs `sudo`, or that edits the maintainer's niri or user config;
-   action: recurring automation (CI workflows, cron jobs, hooks, scheduled tasks);
-   action: outward-facing actions beyond the task's own branch and PR (releases, publishing, messages, production changes).

## Post-merge checks

After a merge that has live-check items (the PR's "Post-merge checks"
section), run the live GUI recipe in `AGENTS.md` on an up-to-date `dev`
build and write a worded result as a comment on the issue. The live check is
serialized: one niri session and one pointer, so the orchestrator alone runs
it, one check at a time, never a task agent. The repo is public, so
screenshots stay in the local scratchpad and are never attached to GitHub. A
failed check becomes a `Bug` issue (the `bug` label while the owner is in
legacy mode).

## Procedures

### Theme requests

When a task needs something the theme crate (`saola-theme`, now
`JorDunn/libmidgard`) does not have (token, style, glyph, style-guide
exception):

1.  File an issue in `JorDunn/libmidgard`, label `theme-request`, and add it
    to the board.
2.  Link it as a blocker of the task here (`Blocked by:` body line if the
    native link fails).
3.  Send one message to the session named `saola-theme` naming the issue.
4.  Unassign the blocked task and carry on with other ready tasks.

Never style locally instead. A new style-guide exception is also the
maintainer's decision (see "Needs human").

### External crates

When a task needs a crate that does not exist in pure Rust (see the
dependency rule in `AGENTS.md`):

1.  Write a brief under `docs/external-crates/` in the format in its
    `README.md`, as its own small `docs:` PR.
2.  Label the task `blocked:external` and note the brief in its body.
3.  Carry on. The crate is built outside the Saola project; when it is
    published, remove the label.

## Sibling repos

| Repo                 | Path                      | Worked by     |
| -------------------- | ------------------------- | ------------- |
| `JorDunn/libmidgard` | `~/Developer/saola-theme` | `saola-theme` |

## Release notes

-   **Releases are held until the GitHub repository is renamed to
    `JorDunn/skidbladnir`.** The package's source URL and folder name use that
    name, so a PKGBUILD made earlier cannot be built. Leave any
    `chore: release` PR on `main` unmerged until then. Once the repository is
    renamed, delete this item and set `Repo:` above to the new name.
-   release-plz runs only on `main`. Each push there that holds a commit for
    the changelog makes it open or update its `chore: release` PR (version
    bump and changelog). Merging that PR creates the `v*` tag and
    the GitHub release, and `pkgbuild-release.yml` attaches the PKGBUILD.
    Never bump the version or edit `CHANGELOG.md` by hand.
-   Jordan merges the `dev` to `main` release PR with a merge commit, and then
    the `chore: release` PR. Level `dev` with `main` once the tag exists.
-   If nothing merged reaches the changelog (docs or CI only), no
    `chore: release` PR opens and no tag is coming. Level `dev` and stop.
-   **Levelling `dev`.** `dev`'s ruleset requires a pull request, so a direct
    ref fast-forward is refused. Cut `sync/main-into-dev-<date>` at `main`'s
    head, open a PR from it into `dev` titled
    `chore: bring dev level with main after <version>`, and merge it with a
    merge commit, never a squash.
