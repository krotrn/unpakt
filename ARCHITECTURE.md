# Architecture

This is a map of the code for contributors. For how to build and test, see
[CONTRIBUTING.md](CONTRIBUTING.md).

## Crates

```mermaid
flowchart LR
    cli["unpakt-cli<br/>the unpakt command"] --> core
    gui["unpakt-gui<br/>GTK 4 / libadwaita app"] --> core
    core["unpakt-core<br/>the engine"]
```

- `crates/unpakt-core` holds everything that touches the system: sources,
  format detection, backends, the transaction and journal, the manifest
  (SQLite), desktop integration and the `Engine` that ties them together.
- `crates/unpakt-cli` is a thin `clap` front end. It parses arguments, asks for
  confirmation, handles Ctrl-C and prints results (`main.rs`, `output.rs`).
- `crates/unpakt-gui` is a relm4 / GTK 4 / libadwaita front end over the same
  `Engine`.

The rule: `unpakt-core` has no GUI dependencies, so the CLI builds (and the
static musl binary links) without GTK. CI runs `cargo tree -p unpakt-core` and
fails if `gtk`, `glib`, `relm4` or `adw` appear.

## On-disk layout

`Layout` (`paths.rs`) maps every location from a root. The root is the home
directory, or `$UNPAKT_ROOT` when set (tests and experiments use this).

| Path under the root | Holds |
| --- | --- |
| `.local/share/unpakt/apps/<id>/<label>/` | one installed version |
| `.local/share/unpakt/apps/<id>/current` | symlink to the active `<label>` |
| `.local/share/unpakt/db.sqlite` | the manifest |
| `.local/share/unpakt/lock` | the write lock file |
| `.local/share/unpakt/journal/*.jsonl` | one journal per unfinished operation |
| `.local/share/applications/unpakt-<id>.desktop` | launcher entry |
| `.local/share/icons/hicolor/...` | icons, named `unpakt-<id>` |
| `.local/bin/<command>` | symlink (or small wrapper script) to the executable |
| `.cache/unpakt/downloads/dl-*/` | downloads; directories older than a day are swept |

The manifest (schema version 1, WAL mode) has four tables: `apps`, `versions`
(label, version, change marker, entry path, exec kind), `options` (the `--entry`
and `--pattern` an app was installed with) and `files` (every launcher, icon and
command unpakt created, so removal and update touch exactly those).

## How an install flows

```mermaid
flowchart TD
    A[input: file, URL or GitHub repo] --> B[source::resolve]
    B --> C[plugin.latest: a Release with assets]
    C --> D[select::choose: best asset for this host]
    D --> E[download into cache, or use the local file]
    E --> F[format::detect and inspect: Payload]
    F --> G[backend::for_payload]
    G --> H[InstallPlan returned to the front end]
    H -->|user confirms| I[Engine::install]
    I --> J[take lock, recover old journals]
    J --> K[journaled Txn: backend install, current symlink, integrate]
    K --> L[Manifest commit]
    L --> M[txn.commit, refresh desktop database]
```

`Engine::inspect` does everything up to the plan and changes nothing under the
data directory; `Engine::install` consumes the plan. A front end can therefore
show a review step in between, or drop the plan with `Engine::discard`.

1. Source resolution (`source/`). `resolve` tries three plugins in order.
   GitHub accepts `https://github.com/<owner>/<repo>` (the latest release from
   the GitHub API, with the tag as version and marker). A direct `http(s)` URL
   is a single asset, with the `ETag` or `Last-Modified` from a HEAD request as
   its marker. When that request fails the update check fails, but an install or
   update still tries the download; a server that only refuses HEAD (403, 405,
   501) counts as having no marker. A local file is a single asset with no update source. Other
   github.com pages are refused. `GITHUB_TOKEN` or `GH_TOKEN` is sent to the
   API only.
2. Asset selection (`select.rs`). Names are scored: checksum and signature
   files, other operating systems and other architectures are rejected;
   `.AppImage` beats a tarball; names that mention the host architecture and
   `linux` score higher. Of equal names, one that names the host's distribution
   wins, then the one with the fewest words. `--pattern` filters by regex first.
   When inspection finds that the choice is source code, the next best is tried.
3. Download (`http.rs`, `Engine::download_asset`). Streamed to a fresh `dl-*`
   directory in the cache, checking the length. A silent server blocks a read, so requests run on their
   own thread while the caller polls the cancel flag (`Cancel::run`, `Cancel::recv`).
4. Format detection (`format/`). Plugins sniff the file by magic bytes, not
   extension: an AppImage (ELF with the AppImage marker and a squashfs image,
   read in-process) or a tarball (gzip, xz, zstd, bzip2 or plain). Inspection
   reads untrusted bytes and never executes anything. The result is a
   `Payload`: name, version, entries (executables), bundled `.desktop` file
   and icon, and warnings. Links inside an AppImage are followed only as long as
   they stay in the image.
5. Backend (`backend/`). `appimage-direct` copies the AppImage to
   `<id>.AppImage`. `extract` unpacks a tarball into a staging directory and
   renames it into place, refusing absolute and `..` paths.
6. Defaults (`Engine::inspect`). The app id is `--id` or the slug of the name;
   a name without Latin letters or digits falls back to the package name, then
   to the name in the file name. The label is the version, or a SHA-256 prefix
   when the package has none; the entry is `--entry` or the best candidate (the
   program the bundled desktop file starts, then by name and place); the command
   name comes from the bundled desktop file or the entry, falling back to the id.
7. Transaction and journal, then desktop integration and the manifest write,
   described next.

## Transactions, journal and the lock

`Txn` (`txn.rs`) is a list of filesystem changes that is undone when dropped
unless `commit()` is called. Every operation (create a directory, write a file,
rename, remove, swap a symlink) records its undo step first. Replaced or removed
files are moved aside to `.unpakt-bak-*` siblings (same filesystem, so a rename)
and purged only on commit. Long loops poll a `Cancel` flag; cancelling returns
`Error::Interrupted` and the drop undoes everything.

A journaled `Txn` also writes each undo step to `journal/<pid>-<n>.jsonl` and
syncs it before acting. The first line is the `Intent`: the app, and what its
manifest `current` must be (`Current(label)` or `Absent`) once the operation
has committed.

`lock.rs` is an exclusive file lock on `<data>/lock`. Every mutating engine call
takes it (`Engine::begin`); reads never do. If another process holds it, the
engine reports `Progress::WaitingForLock` and blocks. The OS drops the lock if
the process dies.

```mermaid
sequenceDiagram
    participant E as Engine
    participant L as lock
    participant J as journal
    participant F as filesystem
    participant M as manifest
    E->>L: acquire (wait if held)
    E->>E: recover leftover journals
    E->>J: create journal with intent
    loop every change
        E->>J: record undo step, fsync
        E->>F: apply the change
    end
    E->>F: flush the filesystems it changed
    E->>M: commit rows (one SQLite transaction)
    E->>F: commit: purge backups
    E->>J: journal removed
```

`Engine::finish` owns the last steps. The flush (`Txn::persist`) comes before the
manifest commit, which SQLite makes durable on its own: otherwise a power cut
could keep the record of an app and lose its files. `scripts/power_cut.sh`
simulates one on a scratch ext4 image.

Crash recovery (`recover.rs`) runs under the lock at the start of every mutating
operation. For each journal it compares the manifest with the intent. If the
manifest already shows the outcome, the operation committed and only the
backups are purged. Otherwise the recorded steps are undone in reverse order.
Paths in a journal must be absolute, contain no `..` and lie inside the apps,
launcher, icon or bin directories. Anything unsafe, corrupt (other than a torn
last line) or unrecoverable stops recovery with `Error::Refused` and leaves the
file for the user. `unpakt doctor` reports journals that are still present.

## Search

`search.rs` (`Engine::search`) finds apps by name. It asks two sources at once:
the AppImage catalogue, which knows what has a Linux build but not every app, and
GitHub's repository search, which knows everything but not which repository is the
app. Hits are merged by repository and ranked by how well the name matches, then
listed apps first, then stars. One source failing is reported next to the other's
hits. The catalogue is cached for a day in `catalogue.json`; an older copy is used
when it cannot be downloaded. Queries are reduced to words, so they cannot carry
GitHub's search operators, and a hit is always a `github.com` repository that goes
through `inspect` like a pasted link. When the catalogue has several apps in one
repository, the hit also carries the asset pattern that selects the picked one. `is_search` tells a name from a link or path.

## Desktop integration

`integrate.rs` and `desktop.rs` create the launcher entry, icon and command.
The bundled `.desktop` file is parsed and rewritten: `Exec` runs
`apps/<id>/current/<entry>`, `Icon` becomes `unpakt-<id>`,
`X-Unpakt-Id` is added, and `DBusActivatable` and `TryExec` are dropped. Icons go
to the nearest `hicolor` size (or `scalable` for SVG). The command is a symlink
in `~/.local/bin`, or a `#!/bin/sh` wrapper for scripts and for AppImages when
FUSE 2 is missing (`APPIMAGE_EXTRACT_AND_RUN=1`). Before touching anything it
refuses when a path exists and is not owned by the app (`--force` overrides),
and when another program earlier on `PATH` would shadow the command.

The opposite case, a command that hides one in a later `PATH` directory, is a
warning in the plan (`find_hidden`), shown once and not on updates. For a short
list of commands used with passwords or keys (`SENSITIVE_COMMANDS`) the plan is
refused (`InstallPlan::refusal`, `Error::SensitiveCommand`) unless the user gave
`--command` or `--force`, whether or not this machine has the command.

A command belongs to one app. Installing another app under the same name fails with
the owner's name (`Error::CommandTaken`); with `--force` the new app's manifest
commit also takes the file record and the command away from the old one, which
stays installed without a command.

A recorded file is only replaced or removed while it is still unpakt's
(`is_replaced`): a command that links to or wraps a program under `apps/<id>`, a
launcher with the app's `X-Unpakt-Id`, an icon by its name. Anything else is the
user's own: update, rollback and remove warn, leave it and carry on, and `doctor`
reports it. The record stays, so the app's file comes back with the next update or
rollback once the user's is gone.

`launch.rs` rewrites the `Exec` of the main entry and of every action by the same
rule. Variables set by a leading `env` and all arguments are kept when the
program it names is the app itself: a file under `apps/<id>`, `AppRun`, a program
with the entry's file name, or any other name (an alias) that is neither a known
runner (a shell, an interpreter such as `java` or `python3`, `env` with options,
a terminal, a tool that starts other programs), nor told to start the app by one
of its arguments, nor a different file of the same package. For those, only the
file arguments (`%f %F %u %U`) are kept, because the rest is not meant for the
app. The same goes for the arguments when one is a path below `/opt` or `/usr`
that does not exist, or a relative path in a launcher with a working folder
(`Path`), since the app's data is not at its original place. Variables naming
such a missing place are dropped. `APPIMAGE_EXTRACT_AND_RUN=1` is dropped and added again as the system needs
it, so rewriting unpakt's own launcher, as a rollback does, changes nothing else.

## Update and rollback

`Engine::update` asks the source for the latest release and compares it with the
installed version (GitHub: tags compared by `version.rs`, and any other tag when they have no order; direct URL: the stored
marker versus the new one; local files have no updates). If that version is
already on disk, for example after a rollback, it only switches to it. Otherwise
it re-runs `inspect` with the app's stored options, then under the lock
(`lock_unchanged` fails with a conflict if the app changed meanwhile) installs
the new version next to the old one, swaps `current`, re-integrates, prunes
versions beyond `KEEP_VERSIONS` (3), and commits. A failure leaves the old
version exactly as it was.

`Engine::install` takes the same path (`install_version`) when the app is there
already but came from a local file: nothing else could update it. `inspect` sets
`InstallPlan::replaces` to the version in use and fills in the choices made for the
app earlier. A file with the version of one still on disk gets a content hash in
its label. Versions of one app can then differ in format, which `format:<label>`
keeps for a rollback.

`Engine::rollback` points `current` at the next older version (`activate`) and
re-integrates with the launcher that version came with, because the arguments of
another version may not suit it. The option `launcher:<label>` keeps its text. A
version installed before that was kept gets the launcher in place, without
arguments in its main entry. The icon stays. Nothing is deleted.

## How the GUI drives the engine

```mermaid
flowchart LR
    ui["relm4 App component<br/>(GTK main thread)"] -- "Cmd" --> w["EngineWorker<br/>(worker thread, owns the Engine)"]
    w -- "Event" --> ui
    w --> core["unpakt-core Engine"]
```

The engine blocks, so `worker.rs` runs it on a relm4 `Worker` thread. The UI
sends `Cmd` values (`Search`, `Inspect`, `Install`, `Update`, `Rollback`, `Remove`, `List`,
`CheckUpdates`, `Discard`) and gets `Event` values back (`Progress`, `Found`,
`Inspected`, `Installed`, `Apps`, `Updates`, `Failed`, and so on). Each long command carries a
`Cancel`; the Cancel button sets it and the engine unwinds. After every
successful mutation the worker sends a fresh app list, in which each app comes
with the version a rollback would go to. The model in `state.rs`
is plain data (busy state, review rows, app rows) that is tested without GTK;
`app.rs`, `apps.rs` and `review.rs` build the widgets. The app lists apps at
startup and when the window is focused, and checks for updates at startup and
after an update or a rollback. Until that check answers, the changed app shows
no update.

Only one instance runs. A second launch hands its files to the first over D-Bus
and exits. `main.rs` therefore starts the component itself: relm4's
`RelmApp::run` waits for another event after the application has ended, which
never comes in a second launch.

Files and links opened from outside (arguments, a drop, the file chooser) go
through `Model::open`. The first one replaces the open review. While an
operation runs or a dialog waits for an answer they queue instead, so an answer
never reaches another app's review, and `Model::open_next` starts the next one
once no review is open. Every dialog is shown with `App::ask`, which keeps that
count.

## CLI behaviour worth knowing

`add` calls `inspect`, prints the plan, asks to confirm (or `--yes`), and then
`install`. The interrupt handler exits at once while nothing is being changed;
while a mutating call runs, the first Ctrl-C sets the cancel flag so the
engine undoes its work, and a second one exits immediately. Exit codes: 1 for
errors, 2 for refusals (including a declined confirmation), 130 for an
interrupt.

All output goes through `console.rs` (`say!` and `note!`; clippy denies
`println!`, which panics when a write fails). A reader that goes away, as in
`unpakt list | head -1`, never stops a command or makes it fail. Any other write
failure, such as a full disk, is reported once the work is done, with exit code
1. If the plan of an `add` or a question could not be written, unpakt does not
ask; only `--yes` lets it go on.

## Packaging and distribution

- `packaging/arch/`: `PKGBUILD` (installs both binaries, desktop file, metainfo,
  icon, licenses and completions), plus `ci-build.sh` and `ci-repo.sh`, which
  turn built packages into the `unpakt` pacman repository published on the
  `arch-repo` release (signed when a key is configured).
- `packaging/deb/`: `build.sh` and `control.in` build the `.deb` for Debian 13+ /
  Ubuntu 24.04+.
- `packaging/rpm/`: `build.sh` and `unpakt.spec.in` build one `.rpm` for Fedora
  and openSUSE, on Ubuntu 24.04 like the `.deb`. It asks for libraries by
  soname, because the two name their packages differently.
- The `.deb`, `.rpm`, AppImage and static CLI are built for x86_64 and ARM64, each
  on a runner of that kind; the Arch package for x86_64 only.
- `packaging/appimage/`: `build.sh` builds the AppImage with linuxdeploy and
  the GTK plugin (pinned by checksum); `AppRun` starts the GUI, or the CLI when
  invoked as `unpakt` or with `cli` as the first argument.
- `get.sh` is the one-command installer. It picks the pacman repository, the
  `.deb`, the `.rpm`, the AppImage or the static CLI binary for the system and checks
  downloads against `SHA256SUMS`. Its tests are in `scripts/tests`.
- `install.sh` builds a source tree with cargo and installs it into `PREFIX`
  (`/usr/local` by default), keeping a copy of itself in `PREFIX/lib/unpakt` so
  `--uninstall` (and `unpakt self uninstall`) removes exactly what it wrote.
  `get.sh --source` runs it for the latest release.
- `unpakt self update` / `self uninstall` (`crates/unpakt-cli/src/selfmgmt.rs`)
  detect which of these routes installed the running binary and update or
  remove it the same way.
- The static CLI binaries (`x86_64` and `aarch64-unknown-linux-musl`) are built by the `musl` CI
  job.

Workflows in `.github/workflows`: `ci.yml` (lint, tests with coverage, Arch
build, minimum Rust version, musl), `packages.yml` (package builds, install
checks, and the desktop app started on a headless display on several
distributions with `scripts/gui_smoke.py`), `codeql.yml`, `docs.yml` (this
site),
`version-bump.yml` and `release.yml` (see CONTRIBUTING.md).
