# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.6.0] - 2026-12-25

unpakt now runs on ARM64 computers too, such as a Raspberry Pi with a 64-bit
system. Installed apps and their records are kept.

### Added

- ARM64 (aarch64): the `.deb`, `.rpm`, AppImage and command-line binary, also
  through `get.sh` and `unpakt self update`.

### Fixed

- On ARM64, a download that names no processor (usually an x86_64 build) is no
  longer chosen over a package built for ARM64, or suggested in place of one that
  cannot run.

## [0.5.0] - 2026-12-25

unpakt now comes as a system package for Fedora and openSUSE too. Installed apps
and their records are kept.

### Added

- An `.rpm` for Fedora and openSUSE Tumbleweed, with the desktop app and the
  command line. `unpakt self update` and `unpakt self uninstall` handle it with
  `dnf` or `zypper`. `get.sh` installs it on these systems, unless you already
  have unpakt as an AppImage or a single binary: that is updated with the
  AppImage, as before.

### Fixed

- The Arch package lists every package it uses itself (`glib2`, `libgcc` and
  `hicolor-icon-theme`), and no longer pulls in all of `gcc-libs`.

## [0.4.0] - 2026-12-25

Find apps by name, update apps you installed from a file, and more than thirty
fixes: updates that were missed, wrong files picked from a release, downloads that
could not be cancelled, and a desktop app that lost files, buttons and the keyboard
focus. Installed apps and their records are kept.

### Added

- Find apps by name: `unpakt search <name>` lists matches from the AppImage
  catalogue and GitHub and installs the one you pick, and the desktop app searches
  when you type a name instead of a link. An app without a published release, and
  a used-up GitHub request limit, are now explained in words.

### Changed

- An app installed from a local file can be updated: `unpakt add` with the newer
  file, or opening it in the app, installs the new version next to the old one and
  keeps the command and launcher choices, and `rollback` goes back. A file that
  gives the same app id counts as another version of that app, even if it is a
  different app; the summary names the version it replaces, and `--id` keeps the
  two apart.
- `add`, `inspect` and the app warn when a new command would run instead of one
  your system has. A package can no longer take `sudo`, `ssh`, `passwd` and
  similar commands by itself; pass `--command` or `--force` to allow it.
- An app installed from a download URL is reported as `check failed`, not as up
  to date, when there is no network or the link is gone (404, 410 or a server
  error). `update` still updates the other apps and exits with status 1.
- An AppImage for another processor is refused even when its name does not say so.

### Fixed

- A full disk or a crash at the very start of a change no longer makes unpakt
  refuse every later change until a journal file is deleted by hand.
- Removing or updating an app that made read-only folders inside its own
  directory deletes them. Leftovers that still cannot be deleted no longer block
  other apps; `unpakt doctor` lists them and the next change tries again.
- An app installed from a download URL is updated when the file is rebuilt under
  the same version; the new build is labelled `<version>+<content hash>`. When
  the server only changed its `ETag` or date, unpakt stops reporting an update.
  A system-wide app is still updated only when the package version is newer.
- Release assets named for macOS or Windows (`mac`, `win`), source archives and
  debug symbols are no longer picked over the Linux app.
- Sparse files in a tarball are installed instead of being left out. A tarball
  that stores them in the pax sparse format is refused with a message.
- Launcher actions such as New Window work after a rollback on systems without
  FUSE 2.
- Updating after a rollback keeps the version you had rolled back to, instead of
  deleting it once three newer versions exist.
- `get.sh` installs the command line for your user when the system has no `sudo`
  or `doas`, instead of stopping. It still stops when the unpakt package is
  already installed, because updating that needs root.
- A power cut soon after an install or update no longer leaves an app whose files
  are empty while unpakt calls it installed.
- Starting unpakt twice at the same time on a new account no longer fails with a
  database error.
- An AppImage whose desktop file is a link inside the image, as linuxdeploy makes
  it, gets its name, version, icon, categories and file types. A link that cannot
  be followed is reported.
- A tarball made with `tar -C folder -czf app.tar.gz .` that holds a single
  folder installs instead of being refused with `unsafe path: ./`.
- A tarball with a hard link to a symlink installs instead of being refused, as
  long as the link stays inside the app's own directory.
- The question before a system-wide install, and the compatibility check, list
  every install script of an rpm: also one that is only a program, such as
  `%post -p /sbin/ldconfig`, with its arguments, and `%preuntrans` and
  `%postuntrans`. For such a package unpakt could say "It has no install
  scripts". A `.deb`'s `config` script is listed too.
- The program picked from a tarball is the one its desktop file starts, or the
  one named like the app in any spelling (`MongoDB Compass` for
  `mongodb-compass`). Crash handlers and `chrome-sandbox` are no longer picked
  over the app; `--entry` still accepts them.
- `unpakt list | head -1` no longer crashes, and `add`, `update`, `remove` and
  `rollback` finish their work when nothing reads their output any more. Output
  that cannot be written for another reason, such as a full disk, is reported
  with exit status 1 after the work is done.
- The desktop app checks for updates again after a rollback, so "Update
  available" appears without a restart, and it no longer shows an old update for
  an app that was just updated.
- An app whose name has no Latin letters or digits (`微信`) can be added without
  `--id`: the id comes from the package name, or from the file name.
- Launcher entries keep the arguments and environment variables an app is meant
  to start with, such as `--profile default` or `env GDK_BACKEND=x11`. Actions
  such as New Window no longer pass the original program's path to the app.
- `remove`, `update` and `rollback` no longer delete or overwrite a command or
  launcher entry that you replaced with your own file; they leave it, say so and
  carry on, also when a folder is in its place. `unpakt doctor` reports it.
- Installing an app whose command another app already has names that app and
  suggests `--command`. With `--force` the new app takes the command over, and
  removing or updating the old app no longer deletes or changes it.
- `unpakt doctor` reports an app whose program is missing, empty or not
  executable, for example after a power cut, instead of calling it intact.
- Updates are found for release tags that are not plain versions. `1.27.1b` after
  `1.27b` (Zen Browser) and releases named after a commit (RPCS3) were taken for
  no update.
- The right file is chosen in releases with several builds: the plain one instead
  of an add-on such as `-mlx` (Ollama) or a side tool such as `-cli`, the build for
  your distribution when there is one, and the AppImage when it is as good a match
  as the tarball. A tarball that turns out to be source code (Strawberry) is
  skipped for the next best file.
- Cancel and Ctrl-C work while a server is silent, before it answers or in the
  middle of a download. A server that stays silent for a minute is given up,
  instead of after 30 minutes.
- Opening a file with the desktop app, or starting it again, while its window is
  open no longer leaves a process behind that never exits.
- A file opened while the desktop app shows an install review replaces that
  review and deletes what was downloaded for it. Before, the first review came
  back after installing, with an Install button that did nothing.
- The desktop app no longer ignores files it cannot open right away. A file
  opened while it is busy or asks a question, and the rest of several files
  opened together, are reviewed one after the other, and a message says so. A
  file can be dropped on every page, and `unpakt-gui <link>` opens the link.
- A file or download link is no longer refused for a word in its name, such as
  `android-studio-1.0.tar.gz`: whoever names one file has chosen already. In a
  GitHub release, only tarballs that do not also say Linux are skipped for it.
- Download links that do not end in a file name work, such as `/download/latest`:
  the name comes from the server, from the end of its redirects or from the
  contents. A link to a web page, a `.zip` file and a plain executable are each
  named as what they are.
- The desktop app keeps the keyboard focus after an update or a rollback, so
  Escape and Alt+Left go back again. The installed list keeps its position and
  the selected app when you return to the window, also when an app was added or
  removed in the meantime.
- The desktop app no longer offers Update for an app from a local file or
  Rollback without an older version; both could only fail. The app's page says how
  to update it and which version a rollback goes back to.

### Security

- Updated `serde_json` and `url` to versions that fix published advisories,
  including stack overflows on crafted input (RUSTSEC-2026-0592,
  RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659).

## [0.3.0] - 2026-10-27

### Added

- Install a `.deb` or `.rpm` system-wide through PackageKit when it matches
  your system's package family. unpakt shows the compatibility verdict and the
  package's install scripts, which run as root, and asks before installing;
  `--yes` agrees for non-interactive use. Without PackageKit, on an image-based
  system, or with `add --extract`, the package is unpacked into your home
  directory as before.
- `update` updates system-wide apps through PackageKit after asking again;
  `update --yes` agrees without asking. If the system already has the same or a
  newer version, unpakt records it and skips the update.
- `remove` removes a system-wide app with your package manager. `remove
  --forget` drops only unpakt's record and leaves the package installed.
- The desktop app asks before a system-wide install or update, offers Install
  for me only, and shows Waiting for authorization… while the system asks for
  your password. Cancel works until the package manager starts changing the
  system.
- An interrupted system-wide install, update or removal is settled on the next
  run by asking PackageKit what is actually installed.

### Changed

- Pacman packages are always unpacked into your home directory, because
  PackageKit cannot install local `.pkg.tar.zst` or unsigned pacman packages.
  unpakt prints the `sudo pacman -U` command if you want a system-wide install.
- An app keeps the way it was installed when it updates: an app unpacked into
  your home directory keeps updating that way even after PackageKit is
  installed.
- Missing consent for a system-wide install or update exits with status 2, like
  other refusals.
- Updated dependencies, including zbus 6 and rusqlite 0.41 (SQLite 3.54.1).

### Security

- AppImages compressed with zstd are now decoded with zstd 0.14.3, which fixes
  RUSTSEC-2026-0391, RUSTSEC-2026-0398 and RUSTSEC-2026-0403 (and the related
  unsoundness advisories) in the zstd 0.13 previously pulled in through
  backhand.

## [0.2.0] - 2026-10-25

### Added

- Install `.deb`, `.rpm` and pacman packages for your user, from a file, a URL
  or a GitHub release. The package is unpacked into your home directory; its
  install scripts are never run.
- A compatibility check for packages: `inspect`, `add` and `update` report
  `ok` (expected to run), `risky` or `needs-container`. A risky package is
  refused with exit status 2 unless you pass `--allow-risky`; the reasons you
  accepted are remembered per app. `needs-container` cannot be overridden.
- `unpakt add --format appimage|tarball|deb|rpm|pacman` limits the release
  assets considered, and `--allow-risky` on `add` and `update`.
- The desktop app shows the verdict in the install review and asks for
  confirmation before a risky install, and offers Update anyway when an update
  brings a new risk.
- File managers offer unpakt for `.deb`, `.rpm` and pacman packages (package
  MIME types in the launcher entry).

### Changed

- `update` keeps the format an app was installed in, and stops when a new
  version has a risk reason you have not accepted.
- Inspecting large packages is several times faster: xz payloads are decoded
  on several threads. Cancel now stops an inspect that is in progress.
- Desktop entries no longer keep a `Path=` working folder from the original
  layout, which could stop an app from starting.

## [0.1.3] - 2026-10-24

### Added

- File managers now offer unpakt for AppImages and tarballs (`.tar.gz`,
  `.tar.xz`, `.tar.zst`, `.tar.bz2`, `.tar`); opening one starts the install
  review in the desktop app.

## [0.1.2] - 2026-10-24

### Fixed

- `unpakt self uninstall` and `self update` on Arch no longer stop at
  pacman's own question after you have already confirmed (or passed `--yes`).
- The installers' closing hint no longer suggests `unpakt add owner/repo`,
  which isn't supported; use the repository's GitHub URL.

## [0.1.1] - 2026-10-24

### Added

- `unpakt self update` and `unpakt self uninstall` update or remove unpakt
  itself the way it was installed: the pacman repository, the `.deb`, the
  AppImage or static binary from `get.sh`, or `install.sh`. `self update
  --check` only checks; `self uninstall --purge` also removes the installed
  apps and unpakt's data.
- `unpakt completion bash|zsh|fish|elvish|powershell` prints a completion
  script generated from the command definitions. The Arch and Debian/Ubuntu
  packages install the bash, zsh and fish ones; `get.sh` installs bash and fish
  completions for your user.
- `get.sh`, a one-command installer that picks the pacman repository, the
  release `.deb`, the AppImage or the command-line binary for your system.
- `install.sh` builds unpakt from source and installs it into `/usr/local`
  (or any `PREFIX`); `install.sh --uninstall` removes it again. `get.sh
  --source` installs the build dependencies and runs it for the latest release.

## [0.1.0] - 2026-10-24

### Added

- Command line: `add`, `inspect`, `list`, `info`, `update`, `rollback`,
  `remove` and `doctor`. Apps install from a file, a download URL or a GitHub
  repository.
- GUI install flow with a review step, progress and cancel.
- App list with update, rollback and remove.
- A cross-process lock and crash recovery, so an interrupted install or update
  is undone.
- Desktop integration: launcher entries and a command on `PATH` for installed
  apps.

### Known limitations

- unpakt does not verify checksums or signatures of the apps it installs yet.
- unpakt does not check for updates in the background yet.
- x86_64 only.
