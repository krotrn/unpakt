//! Ties inspection, backends, integration, the manifest and the undo journal
//! together. Installs and removals are all-or-nothing.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use sha2::{Digest, Sha256};
use url::Url;

use crate::backend::{Plan, for_payload};
use crate::cancel::Cancel;
use crate::compat::{Verdict, check as check_compat};
use crate::desktop::{DesktopEntry, exec_argv0};
use crate::error::{Error, IoResultExt, Result};
use crate::format::package::resolve_in_payload;
use crate::format::{detect, read_head};
use crate::host::{Host, native_download_hint, native_install_hint};
use crate::http::Http;
use crate::integrate::{
    IntegrateReq, find_hidden, integrate, is_replaced, is_sensitive_command, remove_integration,
    replaced_files,
};
use crate::journal::{Expect, Intent};
use crate::lock::{self, WriteLock};
use crate::manifest::{
    AppRecord, Changes, FileKind, FileRecord, Manifest, VersionRecord, format_option,
    launcher_option,
};
use crate::model::{
    Artifact, Asset, EntryCandidate, FormatKind, Icon, PackageFamily, Payload, PayloadIndex,
    Release, SourceCfg, SourceKind,
};
use crate::naming::{
    derive_id, file_version, has_package_extension, slug, validate_command, version_label,
};
use crate::packagekit::dbus::Dbus;
use crate::packagekit::journal::{NativeJournal, recover_native};
use crate::packagekit::{PackageKit, Unavailable};
use crate::progress::{Progress, ProgressFn};
use crate::recover::{Recovered, done_journals, journals, recover};
use crate::search::{self, SearchResults};
use crate::select::{
    ELF_MACHINE_END, check_machine, check_processor, choose, likely_fits_processor,
};
use crate::source::{latest, resolve, to_download};
use crate::version::is_newer;
use crate::{Layout, Txn};

mod native;

const UPDATE_DESKTOP_DATABASE: &str = "update-desktop-database";

/// Shortest gap between two download progress events.
const DOWNLOAD_EVENT_INTERVAL: Duration = Duration::from_millis(100);

/// How many versions of one app stay on disk.
pub const KEEP_VERSIONS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub id: String,
    pub current: String,
    pub latest: String,
}

/// The outcome of looking for updates.
#[derive(Debug, Default)]
pub struct UpdateCheck {
    pub updates: Vec<UpdateInfo>,
    /// Apps whose release could not be fetched, with the reason.
    pub failed: Vec<(String, Error)>,
}

/// The write lock plus the state of one app read while holding it.
struct Locked {
    lock: WriteLock,
    versions: Vec<VersionRecord>,
    files: Vec<FileRecord>,
}

/// Removes a per-operation download directory when dropped.
struct DownloadGuard(Option<PathBuf>);

impl DownloadGuard {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot remove download dir {}: {e}", dir.display());
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct AddOpts {
    pub id: Option<String>,
    pub entry: Option<PathBuf>,
    pub command: Option<String>,
    pub desktop: Option<bool>,
    pub no_bin: bool,
    pub force: bool,
    pub pattern: Option<String>,
    /// Restricts the release asset to this format.
    pub format: Option<FormatKind>,
    /// Installs a package judged risky anyway.
    pub allow_risky: bool,
    /// Installs into the user directory even when the system package manager
    /// could install it.
    pub extract: bool,
}

/// Options for [`Engine::update_opts`].
#[derive(Default)]
pub struct UpdateOpts<'a> {
    /// Accepts compatibility problems the installed version had not accepted.
    pub allow_risky: bool,
    /// Asked before a native update with the new version's consent. `None`
    /// refuses native updates with `NeedsConsent`.
    pub confirm_native: Option<&'a mut dyn FnMut(&NativeConsent) -> bool>,
}

/// The backend id of apps installed through the system package manager.
pub const NATIVE_BACKEND: &str = "packagekit";

/// How a package will be installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// System-wide, through PackageKit.
    Native,
    /// Into the user directory.
    Extract,
    /// Not installable here.
    Refused,
}

/// What a person must agree to before a native install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConsent {
    pub name: String,
    pub version: String,
    pub scripts: Vec<String>,
    pub verdict: Option<Verdict>,
}

impl NativeConsent {
    pub fn message(&self) -> String {
        let mut out = format!(
            "This installs {} {} system-wide with your package manager. Its install scripts will run as root.\n",
            self.name, self.version
        );
        if self.scripts.is_empty() {
            out.push_str("It has no install scripts.");
        } else {
            out.push_str(&format!("Scripts: {}", self.scripts.join(", ")));
        }
        if let Some(verdict) = &self.verdict {
            out.push_str(&format!("\nCompatibility: {}", verdict.label()));
            for finding in verdict.findings() {
                let prefix = if finding.note { "note:" } else { "-" };
                out.push_str(&format!("\n  {prefix} {}", finding.detail));
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub plan: Plan,
    pub source: SourceCfg,
    pub marker: Option<String>,
    /// The marker a direct URL sent along with the downloaded bytes. `marker`
    /// comes from an earlier request, which a CDN may answer from another copy.
    pub served_marker: Option<String>,
    pub backend: &'static str,
    pub want_desktop: bool,
    pub command: Option<String>,
    pub opts: AddOpts,
    /// Whether the extracted package is expected to run here; `Some` for packages.
    pub compat: Option<Verdict>,
    /// The host's own package manager command for the same file, when the
    /// package is of the host's family.
    pub native_hint: Option<String>,
    /// Why a package of the host's family is not installed natively; `None`
    /// when it is, or when extracting was asked for.
    pub native_skipped: Option<String>,
    /// Whether the person agreed to a native install; front-ends set it.
    pub native_consent: bool,
    /// What happens to the installed version, for an app that came from a local
    /// file and so has no updates of its own.
    pub replaces: Option<Replaces>,
    /// Another asset of the release that would install without these problems.
    pub alternative: Option<Alternative>,
}

/// A portable asset of the same release, offered when a package is not
/// expected to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternative {
    pub asset: String,
    pub format: FormatKind,
}

/// The installed version whose place a newer file takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaces {
    pub current: String,
    /// Whether the file has an older version than the one in use.
    pub with_older: bool,
}

impl InstallPlan {
    /// What happens to the installed version, in words.
    pub fn replaces_text(&self) -> Option<String> {
        let replaces = self.replaces.as_ref()?;
        let newer = if replaces.with_older {
            "the newer version "
        } else {
            ""
        };
        // The package manager keeps no older version.
        let kept = if self.backend == NATIVE_BACKEND {
            ""
        } else {
            ", which is kept for a rollback"
        };
        Some(format!("{newer}{}{kept}", replaces.current))
    }

    /// Why this plan must not be installed, or `None` when it may proceed.
    pub fn blocked(&self) -> Option<String> {
        if self.backend == NATIVE_BACKEND {
            return None;
        }
        let name = &self.plan.name;
        let mut message = match &self.compat {
            Some(Verdict::NeedsContainer(_)) => format!(
                "{name} needs newer system libraries than this machine has; nothing was installed"
            ),
            Some(Verdict::Risky(_)) if !self.opts.allow_risky => {
                format!("{name} may not run here")
            }
            _ => return None,
        };
        if let Some(verdict) = &self.compat {
            for finding in verdict.findings().iter().filter(|f| !f.note) {
                message.push_str("\n  - ");
                message.push_str(&finding.detail);
            }
        }
        Some(message)
    }

    /// How this plan will be installed; `None` for anything but a package.
    pub fn route(&self) -> Option<Route> {
        self.plan.payload.package.as_ref()?;
        Some(if self.backend == NATIVE_BACKEND {
            Route::Native
        } else if self.blocked().is_some() {
            Route::Refused
        } else {
            Route::Extract
        })
    }

    /// The agreement to ask for; `Some` only on the native route.
    pub fn consent(&self) -> Option<NativeConsent> {
        if self.route()? != Route::Native {
            return None;
        }
        let meta = self.plan.payload.package.as_ref()?;
        Some(NativeConsent {
            name: meta.name.clone(),
            version: meta.version.clone(),
            scripts: meta.scripts.iter().map(|s| s.name.clone()).collect(),
            verdict: self.compat.clone(),
        })
    }

    /// The security-sensitive command this plan would add without the user
    /// having named or forced it.
    fn unasked_sensitive_command(&self) -> Option<&str> {
        let asked = self.opts.force || self.opts.command.is_some();
        self.command
            .as_deref()
            .filter(|c| !asked && self.backend != NATIVE_BACKEND && is_sensitive_command(c))
    }

    /// The error to refuse this plan with: a risky plan can still be accepted,
    /// one that needs a container cannot, and one that takes a sensitive
    /// command needs another name or the user's word for it.
    pub fn refusal(&self) -> Option<Error> {
        let Some(message) = self.blocked() else {
            let command = self.unasked_sensitive_command()?.to_string();
            return Some(Error::SensitiveCommand { command });
        };
        Some(match self.compat {
            Some(Verdict::Risky(_)) => Error::NeedsAcceptance(message),
            _ => Error::Refused(message),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// An asset that was fetched and read.
struct Fetched {
    asset: Asset,
    artifact: Artifact,
    payload: Payload,
    /// See [`InstallPlan::served_marker`].
    served_marker: Option<String>,
    download: DownloadGuard,
}

pub struct Engine {
    layout: Layout,
    manifest: Manifest,
    host: Host,
    path_var: OsString,
    http: Http,
    cancel: Cancel,
    progress: ProgressFn,
    host_libs: std::cell::OnceCell<crate::compat::HostLibs>,
    packagekit: Box<dyn PackageKit>,
    pk_ready: std::cell::OnceCell<bool>,
}

/// Whether the real PackageKit client is used; only `UNPAKT_PACKAGEKIT=0`
/// turns it off.
pub fn packagekit_enabled(var: Option<&OsStr>) -> bool {
    var != Some(OsStr::new("0"))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Whether `release` is newer than the installed `current` version of `app`.
/// GitHub compares release tags; direct URLs compare their change markers.
fn newer_release(
    app: &AppRecord,
    current: &VersionRecord,
    release: &Release,
) -> Option<UpdateInfo> {
    let (shown_current, latest) = match app.source.kind {
        SourceKind::Github => {
            let tag = release.version.as_deref()?;
            let installed = current
                .marker
                .as_deref()
                .or(current.version.as_deref())
                .unwrap_or(&current.label);
            if !is_newer(tag, installed) {
                return None;
            }
            (installed.to_string(), tag.to_string())
        }
        SourceKind::DirectUrl => {
            let fresh = release.marker.as_deref()?;
            let stored = current.marker.as_deref()?;
            if fresh == stored {
                return None;
            }
            (
                current
                    .version
                    .clone()
                    .unwrap_or_else(|| current.label.clone()),
                release.version.clone().unwrap_or_else(|| fresh.to_string()),
            )
        }
        SourceKind::LocalFile => return None,
    };
    Some(UpdateInfo {
        id: app.id.clone(),
        current: shown_current,
        latest,
    })
}

/// Whether the GitHub release just fetched, tagged `marker`, is no newer than
/// the installed version. Other sources are never downgrades.
fn fetched_is_downgrade(app: &AppRecord, current: &VersionRecord, marker: Option<&str>) -> bool {
    if app.source.kind != SourceKind::Github {
        return false;
    }
    let fetched = Release {
        version: marker.map(String::from),
        marker: marker.map(String::from),
        assets: Vec::new(),
    };
    newer_release(app, current, &fetched).is_none()
}

/// Why an app installed from a local file has no updates, and how to get them.
pub fn no_update_source(id: &str) -> Error {
    Error::Unsupported(format!(
        "{id} was installed from a local file and has no update source; to update it, add the \
         newer file"
    ))
}

fn changed_meanwhile(id: &str) -> Error {
    Error::Conflict(format!(
        "{id} was changed by another unpakt process; try again"
    ))
}

/// Why `p` cannot be installed over `app`, and what to do instead.
fn already_installed(app: &AppRecord, p: &InstallPlan) -> Error {
    let id = &app.id;
    if app.source.kind != SourceKind::LocalFile {
        return Error::Conflict(format!(
            "{id} is already installed; use `unpakt update {id}`"
        ));
    }
    let installed = match (app.backend == NATIVE_BACKEND, p.backend == NATIVE_BACKEND) {
        (true, false) => "for the whole system",
        (false, true) => "for you only",
        _ => &app.current,
    };
    Error::Conflict(format!(
        "{id} is already installed ({installed}); remove it first to install this instead"
    ))
}

/// The version that names say the file behind a direct URL has. A link that does
/// not end in a file name can hold any number, so there the file itself decides;
/// a package is then labelled by its own version and content.
fn named_version(release: &Release, artifact: &Artifact, payload: &Payload) -> Option<String> {
    let linked = release.assets.first();
    if linked.is_some_and(|a| has_package_extension(&a.name)) {
        return release.version.clone();
    }
    if payload.package.is_some() {
        return None;
    }
    file_version(&artifact.file_name).or_else(|| payload.version.clone())
}

/// The file name extension that package managers expect.
fn package_extension(format: FormatKind) -> Option<&'static str> {
    match format {
        FormatKind::Deb => Some(".deb"),
        FormatKind::Rpm => Some(".rpm"),
        _ => None,
    }
}

/// The options of [`package_options`].
const PACKAGE_OPTIONS: [&str; 3] = ["entry", "pattern", "format"];

/// The choices about the package itself that later updates follow.
fn package_options(p: &InstallPlan) -> Vec<(&'static str, String)> {
    let [entry, pattern, format] = PACKAGE_OPTIONS;
    let path = p.opts.entry.as_ref();
    [
        (entry, path.map(|e| e.to_string_lossy().into_owned())),
        (pattern, p.opts.pattern.clone()),
        (format, p.opts.format.map(|f| f.as_str().to_string())),
    ]
    .into_iter()
    .filter_map(|(key, value)| Some((key, value?)))
    .collect()
}

/// The command name an app is known by: the binary the package itself runs,
/// falling back to the app id when that is unknown or unusable.
fn default_command(id: &str, entry: Option<&EntryCandidate>, payload: &Payload) -> String {
    let named = match payload.format {
        FormatKind::AppImage => payload
            .desktop
            .as_deref()
            .and_then(|text| DesktopEntry::parse(text).ok())
            .and_then(|d| d.get("Exec").and_then(exec_argv0)),
        FormatKind::Tarball => entry
            .and_then(|e| e.path.file_name())
            .map(|n| n.to_string_lossy().into_owned()),
        FormatKind::Deb | FormatKind::Rpm | FormatKind::Pacman => entry.and_then(|e| {
            payload
                .package
                .as_ref()
                .and_then(|meta| bin_link_name(&meta.index, &e.path))
                .or_else(|| e.path.file_name().map(|n| n.to_string_lossy().into_owned()))
        }),
    };
    named
        .and_then(|n| {
            Path::new(&n)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
        })
        .filter(|n| !["AppRun", "env"].contains(&n.as_str()) && validate_command(n).is_ok())
        .unwrap_or_else(|| id.to_string())
}

/// The name of a `usr/bin` or `bin` link that points at `entry`, which is what
/// the package's own users type to start it.
fn bin_link_name(index: &PayloadIndex, entry: &Path) -> Option<String> {
    bin_link(index, entry)
        .and_then(|link| link.file_name().map(|n| n.to_string_lossy().into_owned()))
}

/// The `usr/bin` or `bin` link, with a usable command name, that resolves to `entry`.
fn bin_link<'a>(index: &'a PayloadIndex, entry: &Path) -> Option<&'a PathBuf> {
    index
        .links
        .keys()
        .filter(|link| {
            link.parent()
                .is_some_and(|d| d == Path::new("usr/bin") || d == Path::new("bin"))
        })
        .filter(|link| resolve_in_payload(index, link).as_deref() == Some(entry))
        .find(|link| {
            link.file_name()
                .is_some_and(|n| validate_command(&n.to_string_lossy()).is_ok())
        })
}

/// An update refusal: `message`, the blocking findings (only those tagged
/// `only`, when given), and the release's portable alternative, if any.
fn update_refusal(
    mut message: String,
    verdict: &Verdict,
    only: Option<&[&str]>,
    p: &InstallPlan,
) -> String {
    for finding in verdict
        .findings()
        .iter()
        .filter(|f| !f.note && only.is_none_or(|tags| tags.contains(&f.tag)))
    {
        message.push_str("\n  - ");
        message.push_str(&finding.detail);
    }
    if let Some(a) = &p.alternative {
        message.push_str(&format!(
            "\nThis release also has {}, which may avoid these problems; switching to it means removing the app and adding that file.",
            a.asset
        ));
    }
    message
}

fn join_tags(tags: &std::collections::BTreeSet<&'static str>) -> String {
    tags.iter().copied().collect::<Vec<_>>().join(",")
}

/// Why the installed `program` cannot run, or `None` when nothing is wrong
/// with the file itself.
fn program_problem(program: &Path) -> Option<&'static str> {
    let Ok(meta) = std::fs::metadata(program) else {
        return Some("is missing");
    };
    if !meta.is_file() {
        Some("is not a file")
    } else if meta.len() == 0 {
        Some("is empty")
    } else if meta.permissions().mode() & 0o111 == 0 {
        Some("is not executable")
    } else {
        None
    }
}

/// The paths of `files` as a list for a message; `None` when there are none.
fn join_paths<'a>(files: impl Iterator<Item = &'a FileRecord>) -> Option<String> {
    let paths: Vec<String> = files.map(|f| f.path.display().to_string()).collect();
    (!paths.is_empty()).then(|| paths.join(", "))
}

fn sha256_prefix(path: &Path, cancel: &Cancel) -> Result<String> {
    let mut file = std::fs::File::open(path).at(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        cancel.check()?;
        let n = file.read(&mut buf).at(path)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize())[..12].to_string())
}

/// Finds a system helper tool. Directories unpakt itself writes into (the bin
/// dir) and anything resolving into the data dir are never trusted, so an
/// installed package cannot masquerade as a helper.
fn find_helper(program: &str, path_var: &std::ffi::OsStr, layout: &Layout) -> Option<PathBuf> {
    let data = layout.data.canonicalize().unwrap_or(layout.data.clone());
    std::env::split_paths(path_var)
        .filter(|d| !d.as_os_str().is_empty() && !same_dir(d, &layout.bin))
        .map(|d| d.join(program))
        .filter(|p| p.is_file())
        .find(|p| p.canonicalize().is_ok_and(|c| !c.starts_with(&data)))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

impl Engine {
    pub fn new(layout: Layout, host: Host) -> Result<Engine> {
        let manifest = Manifest::open(&layout.db)?;
        let mut txn = Txn::new();
        for dir in [
            &layout.apps,
            &layout.applications,
            &layout.icons,
            &layout.bin,
        ] {
            txn.create_dir_all(dir)?;
        }
        txn.commit();
        Ok(Engine {
            layout,
            manifest,
            host,
            path_var: std::env::var_os("PATH").unwrap_or_default(),
            http: Http::from_env()?,
            cancel: Cancel::new(),
            progress: Arc::new(|_| {}),
            host_libs: std::cell::OnceCell::new(),
            packagekit: Box::new(Unavailable),
            pk_ready: std::cell::OnceCell::new(),
        })
    }

    /// Uses `pk` as the system package manager.
    pub fn with_packagekit(self, pk: Box<dyn PackageKit>) -> Engine {
        Engine {
            packagekit: pk,
            pk_ready: std::cell::OnceCell::new(),
            ..self
        }
    }

    /// Whether PackageKit can install local files; asked once.
    pub(crate) fn packagekit_ready(&self) -> bool {
        *self
            .pk_ready
            .get_or_init(|| self.packagekit.can_install_files())
    }

    /// Uses `libs` instead of probing the running system.
    pub fn with_host_libs(self, libs: crate::compat::HostLibs) -> Engine {
        let cell = std::cell::OnceCell::new();
        let _ = cell.set(libs);
        Engine {
            host_libs: cell,
            ..self
        }
    }

    fn host_libs(&self) -> &crate::compat::HostLibs {
        self.host_libs.get_or_init(crate::compat::HostLibs::probe)
    }

    pub fn with_path_var(mut self, path_var: OsString) -> Engine {
        self.path_var = path_var;
        self
    }

    /// Makes downloads and installs stop with `Interrupted` once `cancel` is set.
    pub fn with_cancel(mut self, cancel: Cancel) -> Engine {
        self.cancel = cancel;
        self
    }

    /// Replaces the cancel flag used by the operations that follow.
    pub fn set_cancel(&mut self, cancel: Cancel) {
        self.cancel = cancel;
    }

    /// Reports the stages of each operation to `f`.
    pub fn with_progress(mut self, f: ProgressFn) -> Engine {
        self.progress = f;
        self
    }

    fn emit(&self, event: Progress) {
        (self.progress)(event);
    }

    /// Takes the write lock, reporting `WaitingForLock` if it has to wait.
    fn take_lock(&self) -> Result<WriteLock> {
        lock::acquire(&self.layout.data.join("lock"), || {
            self.emit(Progress::WaitingForLock)
        })
    }

    /// Takes the write lock, then recovers any operation a crashed process
    /// left unfinished. Fails if a journal cannot be recovered safely.
    fn begin(&mut self) -> Result<WriteLock> {
        let lock = self.take_lock()?;
        recover(&lock, &self.layout, &self.manifest)?;
        self.recover_native(&lock)?;
        self.cancel.check()?;
        Ok(lock)
    }

    /// Undoes or finishes the operations that crashed processes left behind.
    pub fn recover(&mut self) -> Result<Recovered> {
        let lock = self.take_lock()?;
        let mut recovered = recover(&lock, &self.layout, &self.manifest)?;
        recovered.native = self.recover_native(&lock)?;
        Ok(recovered)
    }

    /// Settles the system package operations a crashed process left behind.
    fn recover_native(&mut self, lock: &WriteLock) -> Result<usize> {
        recover_native(
            lock,
            &self.layout.data.join("native"),
            &mut self.manifest,
            self.packagekit.as_ref(),
        )
    }

    /// A transaction whose steps are journaled for `app`, which must show
    /// `expect` in the manifest once the operation has committed.
    fn journaled(&self, app: &str, expect: Expect) -> Result<Txn> {
        Txn::journaled(
            self.cancel.clone(),
            &self.layout.data.join("journal"),
            Intent {
                app: app.to_string(),
                expect,
            },
        )
    }

    /// Finishes a change: makes its files durable, lets `record` write the
    /// outcome to the manifest, then drops the backups. Until `record` succeeds
    /// everything is undone on failure. The order matters after a power cut:
    /// the manifest must never vouch for files that did not reach the disk.
    fn finish(
        &mut self,
        mut txn: Txn,
        record: impl FnOnce(&mut Manifest) -> Result<()>,
    ) -> Result<()> {
        txn.persist()?;
        txn.cancel().check()?;
        record(&mut self.manifest)?;
        txn.commit();
        self.refresh_desktop_database();
        Ok(())
    }

    /// Takes the write lock and fails if `app` is no longer what the caller
    /// read before it started working. Returns the versions and files as
    /// they are under the lock; those read earlier may be stale.
    fn lock_unchanged(&mut self, app: &AppRecord) -> Result<Locked> {
        let lock = self.begin()?;
        match self.manifest.get(&app.id)? {
            Some(now) if now.current == app.current && now.command == app.command => {}
            _ => return Err(changed_meanwhile(&app.id)),
        }
        Ok(Locked {
            lock,
            versions: self.manifest.versions(&app.id)?,
            files: self.manifest.files(&app.id)?,
        })
    }

    /// The label for the package `p` just fetched to update `app`. A direct URL
    /// with a version in its file name yields that same label for every rebuild,
    /// so a rebuild is told apart by its content.
    fn fetched_label(
        &self,
        app: &AppRecord,
        current: &VersionRecord,
        release: &Release,
        p: &InstallPlan,
    ) -> Result<String> {
        let label = &p.plan.label;
        let named = app.source.kind == SourceKind::DirectUrl
            && named_version(release, &p.plan.artifact, &p.plan.payload).is_some();
        let rebuilt = (p.marker.is_some() && p.marker != current.marker)
            || current.label.starts_with(&format!("{label}+"));
        if !named || !rebuilt {
            return Ok(label.clone());
        }
        let hash = sha256_prefix(&p.plan.artifact.path, &self.cancel)?;
        Ok(version_label(&format!("{label}+{hash}")))
    }

    /// Whether a direct URL answered with a new marker but still sent the file
    /// that is installed, as a CDN does until all its copies are replaced.
    fn still_serves_current(current: &VersionRecord, p: &InstallPlan) -> bool {
        p.served_marker.is_some() && p.served_marker == current.marker && p.marker != current.marker
    }

    /// Records that a direct URL now serves the installed content of `app` under
    /// `marker`, so the next check does not report it again.
    fn keep_marker(
        &mut self,
        app: &AppRecord,
        current: &VersionRecord,
        marker: Option<&str>,
    ) -> Result<()> {
        if app.source.kind != SourceKind::DirectUrl || marker == current.marker.as_deref() {
            return Ok(());
        }
        let Some(marker) = marker else {
            return Ok(());
        };
        let _locked = self.lock_unchanged(app)?;
        self.manifest.set_marker(&app.id, &current.label, marker)
    }

    pub fn with_http(mut self, http: Http) -> Engine {
        self.http = http;
        self
    }

    /// Finds apps by name. A hit's `url` can be inspected like a
    /// pasted link, together with its `pattern`.
    pub fn search(&self, query: &str) -> Result<SearchResults> {
        search::search(query, &self.http, &self.layout.cache, &self.cancel)
    }

    pub fn open_default() -> Result<Engine> {
        let engine = Engine::new(Layout::user()?, Host::detect())?;
        if packagekit_enabled(std::env::var_os("UNPAKT_PACKAGEKIT").as_deref()) {
            Ok(engine.with_packagekit(Box::new(Dbus::new())))
        } else {
            Ok(engine)
        }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Removes what an interrupted run left under `apps/<id>`, through `txn`
    /// so a failing install puts it back. With no `known` versions the app is
    /// absent from the manifest, so the whole directory is stale. Otherwise
    /// only version and staging directories the manifest does not list go.
    /// Backups and trash of a transaction (`.unpakt-*`) are never touched,
    /// since they may hold original files.
    fn clear_stale(&self, id: &str, known: &[&str], txn: &mut Txn) -> Result<()> {
        validate_command(id)?;
        let app_dir = self.layout.apps.join(id);
        let Ok(meta) = std::fs::symlink_metadata(&app_dir) else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Ok(());
        }
        if known.is_empty() {
            tracing::warn!("removing leftover {}", app_dir.display());
            return txn.remove_dir_all(&app_dir);
        }
        let mut stale = Vec::new();
        for entry in std::fs::read_dir(&app_dir).at(&app_dir)? {
            let entry = entry.at(&app_dir)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().at(entry.path())?.is_dir();
            let ours = name.starts_with(".staging-") || !name.starts_with('.');
            if is_dir && ours && name != "current" && !known.contains(&name.as_str()) {
                stale.push(entry.path());
            }
        }
        stale.sort();
        for dir in stale {
            tracing::warn!("removing leftover {}", dir.display());
            txn.remove_dir_all(&dir)?;
        }
        Ok(())
    }

    /// Leftover download directories older than this are removed.
    const STALE_DOWNLOAD_AGE: Duration = Duration::from_secs(24 * 3600);

    fn sweep_old_downloads(root: &Path) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry.file_name().to_string_lossy().starts_with("dl-")
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > Self::STALE_DOWNLOAD_AGE);
            if old && let Err(e) = std::fs::remove_dir_all(entry.path()) {
                tracing::warn!("cannot remove old download {}: {e}", entry.path().display());
            }
        }
    }

    /// Downloads into a fresh directory under the cache, so equal file names
    /// from different URLs never collide. Downloads are not installed state.
    /// Returns the file and the change marker sent with it.
    fn download_asset(&self, url: &str) -> Result<(PathBuf, Option<String>)> {
        let root = self.layout.cache.join("downloads");
        std::fs::create_dir_all(&root).at(&root)?;
        Self::sweep_old_downloads(&root);
        let dir = tempfile::Builder::new()
            .prefix("dl-")
            .tempdir_in(&root)
            .at(&root)?
            .keep();
        let guard = DownloadGuard(Some(dir.clone()));
        let file = Url::parse(url)
            .ok()
            .and_then(|u| {
                let name = u.path_segments()?.next_back()?.to_string();
                // Some links have no file name; the site says as much.
                Some(name)
                    .filter(|n| !n.is_empty())
                    .or_else(|| u.host_str().map(String::from))
            })
            .unwrap_or_default();
        // At most one event per interval, plus the last chunk's.
        let mut last_emit: Option<Instant> = None;
        let mut pending: Option<(u64, Option<u64>)> = None;
        let download = self
            .http
            .download_with(url, &dir, &self.cancel, &mut |done, total| {
                if last_emit.is_none_or(|t| t.elapsed() >= DOWNLOAD_EVENT_INTERVAL) {
                    last_emit = Some(Instant::now());
                    pending = None;
                    self.emit(Progress::Downloading {
                        file: file.clone(),
                        done,
                        total,
                    });
                } else {
                    pending = Some((done, total));
                }
            })?;
        if let Some((done, total)) = pending {
            self.emit(Progress::Downloading { file, done, total });
        }
        guard.keep();
        Ok((download.path, download.etag.or(download.last_modified)))
    }

    /// Fetches and reads the best asset of `release`. Source code often has the
    /// plainest name, and only its content tells; such an asset is dropped from
    /// `release` and the next best one tried.
    fn fetch_app(
        &self,
        source: &SourceCfg,
        release: &mut Release,
        pattern: Option<&Regex>,
        format: Option<FormatKind>,
    ) -> Result<Fetched> {
        if source.kind != SourceKind::Github
            && let [only] = release.assets.as_slice()
        {
            check_processor(&only.name, &self.host)?;
            let fetched = self.fetch(source, only.clone())?;
            let names = [&only.name, &fetched.artifact.file_name];
            if pattern.is_some_and(|p| !names.iter().any(|name| p.is_match(name))) {
                return Err(Error::NotFound(format!(
                    "{} does not match --pattern",
                    fetched.artifact.file_name
                )));
            }
            return Ok(fetched);
        }
        let mut source_found = false;
        loop {
            let asset = match choose(&release.assets, &self.host, pattern, format) {
                Ok(asset) => asset.clone(),
                Err(_) if source_found => return Err(Error::SourceTarball),
                Err(e) => return Err(e),
            };
            match self.fetch(source, asset.clone()) {
                Err(Error::SourceTarball) => {
                    source_found = true;
                    release.assets.retain(|a| a.name != asset.name);
                }
                fetched => return fetched,
            }
        }
    }

    fn fetch(&self, source: &SourceCfg, asset: Asset) -> Result<Fetched> {
        let (path, served_marker) = match source.kind {
            SourceKind::LocalFile => (PathBuf::from(&asset.url), None),
            SourceKind::Github => (self.download_asset(&asset.url)?.0, None),
            SourceKind::DirectUrl => self.download_asset(&asset.url)?,
        };
        let download = self.download_guard(&path);
        let mut artifact = Artifact {
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path,
        };
        if source.kind == SourceKind::DirectUrl {
            check_processor(&artifact.file_name, &self.host)?;
        }
        self.emit(Progress::Inspecting);
        self.cancel.check()?;
        let format = detect(&artifact)?;
        if source.kind == SourceKind::DirectUrl
            && let Some(extension) = package_extension(format.kind())
            && !artifact.file_name.ends_with(extension)
        {
            let file_name = artifact.file_name + extension;
            let path = artifact.path.with_file_name(&file_name);
            std::fs::rename(&artifact.path, &path).at(&artifact.path)?;
            artifact = Artifact { path, file_name };
        }
        if format.kind() == FormatKind::AppImage {
            let head = read_head(&artifact.path, ELF_MACHINE_END)?;
            check_machine(&artifact.file_name, &head, &self.host)?;
        }
        let payload = format.inspect(&artifact, &self.cancel)?;
        Ok(Fetched {
            asset,
            artifact,
            payload,
            served_marker,
            download,
        })
    }

    pub fn inspect(&self, input: &str, mut opts: AddOpts) -> Result<InstallPlan> {
        if let Some(command) = &opts.command {
            validate_command(command)?;
        }
        let (_, source) = resolve(input)?;
        let pattern = opts
            .pattern
            .as_deref()
            .map(Regex::new)
            .transpose()
            .map_err(|e| Error::Parse(format!("invalid --pattern: {e}")))?;
        if source.kind != SourceKind::LocalFile {
            self.emit(Progress::Fetching);
        }
        let (mut release, unread_marker) = to_download(&source, &self.http, &self.cancel)?;
        let Fetched {
            asset,
            artifact,
            payload,
            served_marker,
            download,
        } = self.fetch_app(&source, &mut release, pattern.as_ref(), opts.format)?;
        // Only now: a failed download has already said why.
        if let Some(e) = unread_marker {
            tracing::warn!("could not read a version marker: {e}");
        }
        let canonical = artifact.path.clone();
        if let Some(wanted) = opts.format
            && payload.format != wanted
        {
            return Err(Error::Refused(format!(
                "{} is a {} file, not {}",
                artifact.file_name,
                payload.format.as_str(),
                wanted.as_str()
            )));
        }
        let backend = for_payload(&payload).ok_or_else(|| {
            Error::Unsupported(format!(
                "no backend can install a {}",
                payload.format.as_str()
            ))
        })?;

        let id = match &opts.id {
            Some(id) => {
                if id.is_empty() || slug(id) != *id {
                    return Err(Error::Refused(format!(
                        "invalid app id `{id}`: use lowercase letters, digits and `-`"
                    )));
                }
                id.clone()
            }
            None => derive_id(
                &payload.name,
                payload.package.as_ref().map(|meta| meta.name.as_str()),
                &artifact.file_name,
            )
            .ok_or_else(|| Error::Refused("cannot derive an app id; pass --id".into()))?,
        };

        let label_version = match source.kind {
            SourceKind::LocalFile => payload.version.clone(),
            SourceKind::DirectUrl => named_version(&release, &artifact, &payload),
            SourceKind::Github => release.version.clone(),
        };
        let mut label = match (label_version.as_deref(), payload.version.as_deref()) {
            (Some(v), _) => version_label(v),
            // A download without a version in its name: the content hash tells
            // rebuilds apart, the package's own version makes it readable.
            (None, Some(v)) if payload.package.is_some() => {
                version_label(&format!("{v}+{}", sha256_prefix(&canonical, &self.cancel)?))
            }
            (None, _) => sha256_prefix(&canonical, &self.cancel)?,
        };

        let existing = self.manifest.get(&id)?;
        let from_files = |app: &AppRecord| {
            app.source.kind == SourceKind::LocalFile && source.kind == SourceKind::LocalFile
        };
        let replaced = existing.filter(from_files);
        if let Some(app) = &replaced {
            self.keep_choices(app, &payload, &mut opts)?;
            label = self.label_beside(app, label, &canonical)?;
        }

        let entry = match &opts.entry {
            Some(wanted) => Some(
                payload
                    .entries
                    .iter()
                    .find(|e| e.path == *wanted)
                    .cloned()
                    .ok_or_else(|| {
                        Error::NotFound(format!("no entry {} in the package", wanted.display()))
                    })?,
            ),
            None => payload.entries.first().cloned(),
        };

        let want_desktop = opts.desktop.unwrap_or(
            payload.format == FormatKind::AppImage
                || payload.desktop.is_some()
                || payload.icon.is_some(),
        );
        let command = if opts.no_bin {
            None
        } else if let Some(c) = &opts.command {
            Some(c.clone())
        } else {
            Some(default_command(&id, entry.as_ref(), &payload))
        };

        let compat = payload.package.as_ref().map(|meta| {
            let path = entry.as_ref().map(|e| e.path.clone()).unwrap_or_default();
            check_compat(meta, &path, self.host_libs())
        });
        let native_hint = payload
            .package
            .as_ref()
            .filter(|meta| Some(meta.family) == self.host.family())
            .map(|meta| match source.kind {
                SourceKind::LocalFile => native_install_hint(meta.family, &canonical),
                _ => native_download_hint(meta.family, &asset.url, &artifact.file_name),
            });
        let same_family = payload
            .package
            .as_ref()
            .is_some_and(|meta| Some(meta.family) == self.host.family());
        // PackageKit's alpm backend rejects local pacman packages and enforces
        // the repository SigLevel on unsigned files, so they are always extracted.
        let pk_family = same_family
            && payload
                .package
                .as_ref()
                .is_some_and(|meta| meta.family != PackageFamily::Pacman);
        // Package managers go by the extension of a local file.
        let lacks_extension = package_extension(payload.format)
            .filter(|_| source.kind == SourceKind::LocalFile)
            .filter(|extension| !artifact.file_name.ends_with(extension));
        let native_hint = native_hint.filter(|_| lacks_extension.is_none());
        let native = pk_family
            && lacks_extension.is_none()
            && !opts.extract
            && !self.host.immutable_root
            && self.packagekit_ready();
        let native_skipped = (same_family && !native && !opts.extract).then(|| {
            if self.host.immutable_root {
                "the system is image-based".to_string()
            } else if !pk_family {
                "PackageKit cannot install local pacman packages".to_string()
            } else if let Some(extension) = lacks_extension {
                format!("the file name does not end in {extension}")
            } else {
                "PackageKit is not available".to_string()
            }
        });
        let native_hint = if native { None } else { native_hint };
        let alternative = if payload.package.is_some() {
            [FormatKind::AppImage, FormatKind::Tarball]
                .into_iter()
                .find_map(|kind| {
                    choose(&release.assets, &self.host, pattern.as_ref(), Some(kind))
                        .ok()
                        .filter(|a| likely_fits_processor(a, &self.host))
                        .map(|a| Alternative {
                            asset: a.name.clone(),
                            format: kind,
                        })
                })
        } else {
            None
        };

        let plan = Plan {
            id,
            name: payload.name.clone(),
            artifact,
            payload,
            label,
            entry,
        };
        let mut plan = InstallPlan {
            plan,
            source,
            marker: release.marker,
            served_marker,
            backend: if native { NATIVE_BACKEND } else { backend.id() },
            want_desktop,
            command,
            opts,
            compat,
            native_hint,
            native_skipped,
            native_consent: false,
            replaces: None,
            alternative,
        };
        if let Some(app) = &replaced {
            plan.replaces = self.replaces(app, &plan)?;
        }
        let warning = self.command_warning(&plan)?;
        plan.plan.payload.warnings.extend(warning);
        self.cancel.check()?;
        download.keep();
        Ok(plan)
    }

    /// The label for the file `path` of version `label`, next to the versions of
    /// `app` on disk. One of them can have the same version but another content,
    /// so then the content decides.
    fn label_beside(&self, app: &AppRecord, label: String, path: &Path) -> Result<String> {
        let versions = self.manifest.versions(&app.id)?;
        let taken = |label: &str| versions.iter().any(|v| v.label == label);
        if app.backend == NATIVE_BACKEND || !taken(&label) {
            return Ok(label);
        }
        let hash = sha256_prefix(path, &self.cancel)?;
        let rebuilt = version_label(&format!("{label}+{hash}"));
        // Most likely the version in use is this very file.
        if label == app.current && !taken(&rebuilt) {
            return Ok(label);
        }
        Ok(rebuilt)
    }

    /// What `p` replaces of `app`, when both come from a local file: such an app
    /// cannot be updated in any other way. `None` when `p` cannot take its place.
    fn replaces(&self, app: &AppRecord, p: &InstallPlan) -> Result<Option<Replaces>> {
        let same_place = (app.backend == NATIVE_BACKEND) == (p.backend == NATIVE_BACKEND);
        if !same_place || p.plan.label == app.current {
            return Ok(None);
        }
        let current = self.current_version(app)?;
        let in_use = current.version.as_deref().unwrap_or(&current.label);
        let order = crate::version::compare(&p.plan.label, in_use);
        Ok(Some(Replaces {
            current: app.current.clone(),
            with_older: order == Some(std::cmp::Ordering::Less),
        }))
    }

    /// Fills in what the user chose for `app` earlier and does not say now.
    fn keep_choices(&self, app: &AppRecord, payload: &Payload, opts: &mut AddOpts) -> Result<()> {
        if app.backend == NATIVE_BACKEND {
            return Ok(());
        }
        opts.extract = true;
        if opts.entry.is_none() {
            opts.entry = self
                .manifest
                .option(&app.id, "entry")?
                .map(PathBuf::from)
                .filter(|kept| payload.entries.iter().any(|e| e.path == *kept));
        }
        if opts.command.is_none() {
            opts.command = app.command.clone().filter(|_| !opts.no_bin);
            opts.no_bin = opts.command.is_none();
        }
        opts.desktop = opts.desktop.or(Some(app.desktop));
        Ok(())
    }

    /// What to tell the user about the command `p` adds, if anything.
    fn command_warning(&self, p: &InstallPlan) -> Result<Option<String>> {
        if let Some(command) = p.unasked_sensitive_command() {
            return Ok(Some(format!(
                "`{command}` is a security-sensitive command; the app is not installed under \
                 that name unless you ask for it"
            )));
        }
        let Some(command) = p.command.as_deref().filter(|_| p.backend != NATIVE_BACKEND) else {
            return Ok(None);
        };
        // A command the app already has was accepted when it was added.
        let known = self.manifest.get(&p.plan.id)?;
        if known.is_some_and(|app| app.command.as_deref() == Some(command)) {
            return Ok(None);
        }
        Ok(
            find_hidden(command, &self.path_var, &self.layout.bin).map(|hidden| {
                format!(
                    "the command `{command}` will run this app instead of {}",
                    hidden.display()
                )
            }),
        )
    }

    /// A guard for the download directory holding `artifact`; inert for files
    /// that were not downloaded by this engine.
    fn download_guard(&self, artifact: &Path) -> DownloadGuard {
        let root = self.layout.cache.join("downloads");
        DownloadGuard(
            artifact
                .parent()
                .filter(|dir| dir.parent() == Some(root.as_path()))
                .map(Path::to_path_buf),
        )
    }

    /// Drops a plan that will not be installed, deleting its download.
    pub fn discard(&self, plan: InstallPlan) {
        drop(self.download_guard(&plan.plan.artifact.path));
    }

    /// The app whose command `command` is. A file the user put in its place
    /// belongs to no app.
    fn command_owner(&self, command: &str) -> Result<Option<String>> {
        let file = FileRecord {
            path: self.layout.bin.join(command),
            kind: FileKind::Bin,
        };
        let owners = self.manifest.owners(&file.path)?;
        Ok(owners
            .into_iter()
            .find(|id| !is_replaced(&self.layout, id, &file)))
    }

    /// The other app that loses its command to `p`, if any. Fails unless that
    /// was asked for.
    fn claim_command(&self, p: &InstallPlan) -> Result<Option<String>> {
        let Some(command) = &p.command else {
            return Ok(None);
        };
        let owner = self.command_owner(command)?.filter(|id| *id != p.plan.id);
        match owner {
            Some(app) if !p.opts.force => Err(Error::CommandTaken {
                command: command.clone(),
                app,
            }),
            owner => Ok(owner),
        }
    }

    /// Installs `p` as the next version of `app`.
    fn replace(&mut self, app: &AppRecord, p: InstallPlan) -> Result<AppRecord> {
        let Some(replaces) = &p.replaces else {
            return Err(already_installed(app, &p));
        };
        if replaces.current != app.current {
            return Err(changed_meanwhile(&app.id));
        }
        let versions = self.manifest.versions(&app.id)?;
        if versions.iter().any(|v| v.label == p.plan.label) {
            // The label has the hash of this very file.
            if p.command != app.command || p.want_desktop != app.desktop {
                return Err(Error::Conflict(format!(
                    "{} {} is still installed; its command and launcher can only be chosen \
                     when it is added for the first time",
                    app.id, p.plan.label
                )));
            }
            self.switch_to(app, &p.plan.label)?;
            // A rollback then goes back to the version in use until now.
            self.manifest
                .reorder(&app.id, &[&app.current, &p.plan.label])?;
        } else {
            let label = p.plan.label.clone();
            let source = p.source.clone();
            let chosen = Some(package_options(&p));
            let allow_risky = p.opts.allow_risky;
            self.install_version(app, p, label, source, chosen, allow_risky)?;
        }
        Ok(self.get(&app.id)?.0)
    }

    pub fn install(&mut self, p: InstallPlan) -> Result<AppRecord> {
        if p.backend == NATIVE_BACKEND {
            return self.install_native(p);
        }
        let _download = self.download_guard(&p.plan.artifact.path);
        if let Some(error) = p.refusal() {
            return Err(error);
        }
        let id = p.plan.id.clone();
        if let Some(app) = self.manifest.get(&id)? {
            return self.replace(&app, p);
        }
        if p.replaces.is_some() {
            return Err(changed_meanwhile(&id));
        }
        let _lock = self.begin()?;
        if let Some(app) = self.manifest.get(&id)? {
            return Err(already_installed(&app, &p));
        }
        let owner = self.claim_command(&p)?;
        let backend = for_payload(&p.plan.payload)
            .ok_or_else(|| Error::Unsupported("no backend can install this package".into()))?;

        self.emit(Progress::Installing);
        let mut txn = self.journaled(&id, Expect::Current(p.plan.label.clone()))?;
        self.clear_stale(&id, &[], &mut txn)?;
        let installed = backend.install(&p.plan, &self.layout, &mut txn)?;
        let current = self.layout.apps.join(&id).join("current");
        txn.symlink_swap(Path::new(&p.plan.label), &current)?;

        let exec = current.join(&installed.entry);
        let integration = integrate(
            &self.layout,
            &IntegrateReq {
                id: &id,
                name: &p.plan.name,
                exec: &exec,
                kind: installed.kind,
                desktop_src: p.plan.payload.desktop.as_deref(),
                keep_args: true,
                icon: p.plan.payload.icon.as_ref(),
                want_desktop: p.want_desktop,
                command: p.command.as_deref(),
                force: p.opts.force,
                no_fuse_appimage: p.plan.payload.format == FormatKind::AppImage && !self.host.fuse2,
                owned: &[],
                path_var: &self.path_var,
            },
            &mut txn,
        )?;
        for warning in integration.warnings.iter().chain(&p.plan.payload.warnings) {
            tracing::warn!("{id}: {warning}");
        }

        let app = AppRecord {
            id: id.clone(),
            name: p.plan.name.clone(),
            format: p.plan.payload.format,
            backend: p.backend.to_string(),
            source: p.source.clone(),
            current: p.plan.label.clone(),
            desktop: p.want_desktop,
            command: p.command.clone(),
        };
        let version = VersionRecord {
            label: p.plan.label.clone(),
            version: p.plan.payload.version.clone(),
            marker: p.marker.clone(),
            entry: installed.entry,
            exec_kind: installed.kind,
            installed_at: now(),
        };
        let chosen = package_options(&p);
        let mut options: Vec<(&str, &str)> = chosen.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let accepted = match &p.compat {
            Some(verdict @ Verdict::Risky(_)) if p.opts.allow_risky => {
                Some(join_tags(&verdict.risk_tags()))
            }
            _ => None,
        };
        if let Some(accepted) = &accepted {
            options.push(("compat.accepted", accepted));
        }
        let launcher = launcher_option(&version.label);
        options.push((&launcher, p.plan.payload.desktop.as_deref().unwrap_or("")));
        self.finish(txn, |manifest| {
            manifest.commit_install_with(&app, &version, &integration.files, &options, &[])
        })?;
        if let (Some(owner), Some(command)) = (owner, &app.command) {
            tracing::warn!("the command `{command}` now runs {id}; {owner} is left without one");
        }
        Ok(app)
    }

    /// Apps with a newer release than the installed one. Local-file apps have
    /// no origin to ask and are skipped. Apps that could not be checked are
    /// reported in `failed`, never as up to date.
    pub fn check_updates(&self, id: Option<&str>) -> Result<UpdateCheck> {
        let apps = match id {
            Some(id) => vec![self.get(id)?.0],
            None => self.manifest.list()?,
        };
        let mut check = UpdateCheck::default();
        for app in apps {
            if app.source.kind == SourceKind::LocalFile {
                continue;
            }
            match self.check_app_update(&app) {
                Ok(Some(info)) => check.updates.push(info),
                Ok(None) => {}
                Err(e @ Error::Interrupted) => return Err(e),
                Err(e) => check.failed.push((app.id.clone(), e)),
            }
        }
        Ok(check)
    }

    fn check_app_update(&self, app: &AppRecord) -> Result<Option<UpdateInfo>> {
        let current = self.current_version(app)?;
        let release = latest(&app.source, &self.http, &self.cancel)?;
        Ok(newer_release(app, &current, &release))
    }

    fn current_version(&self, app: &AppRecord) -> Result<VersionRecord> {
        self.manifest
            .versions(&app.id)?
            .into_iter()
            .find(|v| v.label == app.current)
            .ok_or_else(|| Error::NotFound(format!("{} {}", app.id, app.current)))
    }

    /// Installs the latest release next to the current version and switches to
    /// it. Returns the new label, or `None` when already up to date. Any
    /// failure leaves the current version exactly as it was.
    pub fn update(&mut self, id: &str) -> Result<Option<String>> {
        self.update_with(id, false)
    }

    /// Like [`Engine::update`]. With `allow_risky`, compatibility problems the
    /// installed version had not accepted are accepted too.
    pub fn update_with(&mut self, id: &str, allow_risky: bool) -> Result<Option<String>> {
        self.update_opts(
            id,
            UpdateOpts {
                allow_risky,
                confirm_native: None,
            },
        )
    }

    /// Like [`Engine::update_with`], and able to update a system-wide app once
    /// `opts.confirm_native` agrees to it.
    pub fn update_opts(&mut self, id: &str, opts: UpdateOpts<'_>) -> Result<Option<String>> {
        let allow_risky = opts.allow_risky;
        let (app, versions, _) = self.get(id)?;
        if app.source.kind == SourceKind::LocalFile {
            return Err(no_update_source(id));
        }
        let current = self.current_version(&app)?;
        if app.backend == NATIVE_BACKEND {
            return self.update_native(&app, &current, opts);
        }
        // A direct URL that could not be asked is settled by the download below.
        let (release, _) = to_download(&app.source, &self.http, &self.cancel)?;
        let newer = newer_release(&app, &current, &release);
        if app.source.kind == SourceKind::Github && newer.is_none() {
            return Ok(None);
        }
        // The release may already be installed (after a rollback): switch to
        // it instead of fetching it again.
        if newer.is_some() {
            // Every build behind a direct URL can carry the same version, so
            // there the marker says which one it is.
            let released = release.version.as_deref().map(version_label);
            let installed = versions.iter().find(|v| match app.source.kind {
                SourceKind::DirectUrl => v.marker.is_some() && v.marker == release.marker,
                _ => Some(&v.label) == released.as_ref(),
            });
            if let Some(target) = installed
                && target.label != current.label
            {
                let label = target.label.clone();
                self.switch_to(&app, &label)?;
                return Ok(Some(label));
            }
        }

        let entry = self.manifest.option(id, "entry")?.map(PathBuf::from);
        let pattern = self
            .manifest
            .option(id, "pattern")?
            .or_else(|| app.source.pattern.clone());
        let opts = AddOpts {
            id: Some(id.to_string()),
            entry,
            command: app.command.clone(),
            desktop: Some(app.desktop),
            no_bin: app.command.is_none(),
            force: false,
            pattern,
            format: Some(app.format),
            allow_risky: false,
            extract: true,
        };
        let mut p = self.inspect(&app.source.location, opts)?;
        let _download = self.download_guard(&p.plan.artifact.path);
        // An update recorded without a marker would never be followed by another.
        p.marker = p.marker.or_else(|| p.served_marker.clone());
        if Self::still_serves_current(&current, &p) {
            return Ok(None);
        }
        let label = self.fetched_label(&app, &current, &release, &p)?;
        p.plan.label = label.clone();
        if label == current.label {
            self.keep_marker(&app, &current, p.marker.as_deref())?;
            return Ok(None);
        }
        if versions.iter().any(|v| v.label == label) {
            let fetched = Release {
                version: p.plan.payload.version.clone(),
                marker: p.marker.clone(),
                assets: Vec::new(),
            };
            // Content served by a direct URL is the latest, whatever was recorded
            // about the version in use.
            if app.source.kind == SourceKind::DirectUrl
                || newer_release(&app, &current, &fetched).is_some()
            {
                self.switch_to(&app, &label)?;
                if app.source.kind == SourceKind::DirectUrl
                    && let Some(marker) = &p.marker
                {
                    self.manifest.set_marker(id, &label, marker)?;
                }
                return Ok(Some(label));
            }
            return Ok(None);
        }
        // The release that was just fetched may differ from the one checked
        // above, so the downgrade guard applies to what is about to be installed.
        if fetched_is_downgrade(&app, &current, p.marker.as_deref()) {
            return Ok(None);
        }
        let source = app.source.clone();
        self.install_version(&app, p, label.clone(), source, None, allow_risky)?;
        Ok(Some(label))
    }

    /// The options that tell the format of each version, so that a rollback
    /// finds the one it goes back to. All `versions` without one are in the
    /// format `app` has now.
    fn version_formats(
        &self,
        app: &AppRecord,
        versions: &[VersionRecord],
        label: &str,
        format: FormatKind,
    ) -> Result<Vec<(String, &'static str)>> {
        let mut out = vec![(format_option(label), format.as_str())];
        for v in versions {
            let key = format_option(&v.label);
            if self.manifest.option(&app.id, &key)?.is_none() {
                out.push((key, app.format.as_str()));
            }
        }
        Ok(out)
    }

    /// Makes the version `label`, which is still on disk, the current one.
    fn switch_to(&mut self, app: &AppRecord, label: &str) -> Result<()> {
        let locked = self.lock_unchanged(app)?;
        let target = locked
            .versions
            .iter()
            .find(|v| v.label == label)
            .ok_or_else(|| changed_meanwhile(&app.id))?;
        self.activate(app, target, &locked.files)
    }

    /// Installs `p` next to the current version of `app` and switches to it.
    /// `chosen` takes the place of the options about the package, if given.
    /// Any failure leaves the current version exactly as it was.
    fn install_version(
        &mut self,
        app: &AppRecord,
        mut p: InstallPlan,
        label: String,
        source: SourceCfg,
        chosen: Option<Vec<(&'static str, String)>>,
        allow_risky: bool,
    ) -> Result<()> {
        let id = app.id.as_str();
        p.plan.label = label.clone();
        let mut accepted_tags: Option<std::collections::BTreeSet<String>> = None;
        match &p.compat {
            Some(verdict @ Verdict::NeedsContainer(_)) => {
                let message = format!(
                    "{id} {label} needs newer system libraries than this machine has; current version kept"
                );
                return Err(Error::Refused(update_refusal(message, verdict, None, &p)));
            }
            Some(verdict @ Verdict::Risky(_)) => {
                let mut accepted: std::collections::BTreeSet<String> = self
                    .manifest
                    .option(id, "compat.accepted")?
                    .map(|text| {
                        text.split(',')
                            .filter(|t| !t.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let new: Vec<&str> = verdict
                    .risk_tags()
                    .into_iter()
                    .filter(|t| !accepted.contains(*t))
                    .collect();
                if !new.is_empty() && !allow_risky {
                    let message = format!(
                        "{id} {label} adds new compatibility problems; current version kept"
                    );
                    return Err(Error::NeedsAcceptance(update_refusal(
                        message,
                        verdict,
                        Some(&new),
                        &p,
                    )));
                }
                p.opts.allow_risky = true;
                accepted.extend(new.into_iter().map(String::from));
                accepted_tags = Some(accepted);
            }
            _ => {}
        }
        let backend = for_payload(&p.plan.payload)
            .ok_or_else(|| Error::Unsupported("no backend can install this package".into()))?;

        let Locked {
            lock: _lock,
            versions,
            files,
        } = self.lock_unchanged(app)?;
        let claims_command = p.command != app.command;
        let owner = if claims_command {
            self.claim_command(&p)?
        } else {
            None
        };
        self.emit(Progress::Installing);
        let mut txn = self.journaled(id, Expect::Current(label.clone()))?;
        let known: Vec<&str> = versions.iter().map(|v| v.label.as_str()).collect();
        self.clear_stale(id, &known, &mut txn)?;
        let installed = backend.install(&p.plan, &self.layout, &mut txn)?;
        let link = self.layout.apps.join(id).join("current");
        txn.symlink_swap(Path::new(&label), &link)?;
        let exec = link.join(&installed.entry);
        let integration = integrate(
            &self.layout,
            &IntegrateReq {
                id,
                name: &p.plan.name,
                exec: &exec,
                kind: installed.kind,
                desktop_src: p.plan.payload.desktop.as_deref(),
                keep_args: true,
                icon: p.plan.payload.icon.as_ref(),
                want_desktop: p.want_desktop,
                command: p.command.as_deref(),
                force: p.opts.force,
                no_fuse_appimage: p.plan.payload.format == FormatKind::AppImage && !self.host.fuse2,
                owned: &files,
                path_var: &self.path_var,
            },
            &mut txn,
        )?;
        for warning in integration.warnings.iter().chain(&p.plan.payload.warnings) {
            tracing::warn!("{id}: {warning}");
        }

        // `versions` is newest first. The new version and the one in use until
        // now, which a rollback may have made an old one, always stay.
        let pruned: Vec<&VersionRecord> = versions
            .iter()
            .filter(|v| v.label != label && v.label != app.current)
            .skip(KEEP_VERSIONS - 2)
            .collect();
        for v in &pruned {
            let dir = self.layout.apps.join(id).join(&v.label);
            if std::fs::symlink_metadata(&dir).is_ok() {
                txn.remove_dir_all(&dir)?;
            }
        }

        let pruned_labels: Vec<&str> = pruned.iter().map(|v| v.label.as_str()).collect();
        let record = AppRecord {
            id: id.to_string(),
            name: p.plan.name.clone(),
            format: p.plan.payload.format,
            backend: p.backend.to_string(),
            source,
            current: label.clone(),
            desktop: p.want_desktop,
            command: p.command.clone(),
        };
        let version = VersionRecord {
            label: label.clone(),
            version: p.plan.payload.version.clone(),
            marker: p.marker.clone(),
            entry: installed.entry,
            exec_kind: installed.kind,
            installed_at: now(),
        };
        let accepted_text = accepted_tags.map(|tags| {
            tags.iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
        });
        let launcher = launcher_option(&label);
        let mut options = vec![(
            launcher.as_str(),
            p.plan.payload.desktop.as_deref().unwrap_or(""),
        )];
        let forget: &[&str] = if chosen.is_some() {
            &PACKAGE_OPTIONS
        } else {
            &[]
        };
        let chosen = chosen.unwrap_or_default();
        options.extend(chosen.iter().map(|(k, v)| (*k, v.as_str())));
        let formats = self.version_formats(app, &versions, &label, p.plan.payload.format)?;
        options.extend(formats.iter().map(|(k, v)| (k.as_str(), *v)));
        options.extend(accepted_text.as_deref().map(|t| ("compat.accepted", t)));
        self.finish(txn, |manifest| {
            manifest.commit_changes(
                &record,
                &version,
                &integration.files,
                &Changes {
                    options: &options,
                    forget,
                    prune: &pruned_labels,
                    take_commands: claims_command,
                },
            )
        })?;
        if let (Some(owner), Some(command)) = (owner, &record.command) {
            tracing::warn!("the command `{command}` now runs {id}; {owner} is left without one");
        }
        Ok(())
    }

    /// Makes the next-older installed version current again. Nothing is deleted.
    pub fn rollback(&mut self, id: &str) -> Result<String> {
        let _lock = self.begin()?;
        let (app, versions, files) = self.get(id)?;
        if app.backend == NATIVE_BACKEND {
            return Err(Error::Unsupported(format!(
                "{id} was installed system-wide with PackageKit; native installs can't be rolled back"
            )));
        }
        let pos = versions
            .iter()
            .position(|v| v.label == app.current)
            .ok_or_else(|| Error::NotFound(format!("{id} {}", app.current)))?;
        let target = versions
            .get(pos + 1)
            .ok_or_else(|| Error::NotFound(format!("{id} has no older version to roll back to")))?;
        self.activate(&app, target, &files)?;
        Ok(target.label.clone())
    }

    /// Points `current` at the already installed `target` and re-integrates
    /// it, with the launcher entry that version came with. The icon stays as
    /// installed.
    fn activate(
        &mut self,
        app: &AppRecord,
        target: &VersionRecord,
        files: &[FileRecord],
    ) -> Result<()> {
        let id = app.id.as_str();
        let version_dir = self.layout.apps.join(id).join(&target.label);
        if std::fs::symlink_metadata(&version_dir).is_err() {
            return Err(Error::NotFound(format!(
                "{} is missing on disk",
                version_dir.display()
            )));
        }

        self.emit(Progress::Installing);
        // Versions installed before launchers were kept have only the one in
        // place, whose arguments may be meant for another version.
        let own = self.manifest.option(id, &launcher_option(&target.label))?;
        let keep_args = own.is_some();
        let desktop_src = match own {
            Some(text) => Some(text).filter(|text| !text.is_empty()),
            None => files
                .iter()
                .find(|f| f.kind == FileKind::Desktop)
                .and_then(|f| std::fs::read_to_string(&f.path).ok()),
        };
        let icon = files
            .iter()
            .find(|f| f.kind == FileKind::Icon)
            .and_then(|f| {
                Some(Icon {
                    ext: f.path.extension()?.to_string_lossy().into_owned(),
                    data: std::fs::read(&f.path).ok()?,
                })
            });

        let format = match self.manifest.option(id, &format_option(&target.label))? {
            Some(format) => format.parse()?,
            None => app.format,
        };
        let mut txn = self.journaled(id, Expect::Current(target.label.clone()))?;
        let link = self.layout.apps.join(id).join("current");
        txn.symlink_swap(Path::new(&target.label), &link)?;
        let exec = link.join(&target.entry);
        let integration = integrate(
            &self.layout,
            &IntegrateReq {
                id,
                name: &app.name,
                exec: &exec,
                kind: target.exec_kind,
                desktop_src: desktop_src.as_deref(),
                keep_args,
                icon: icon.as_ref(),
                want_desktop: app.desktop,
                command: app.command.as_deref(),
                force: false,
                no_fuse_appimage: format == FormatKind::AppImage && !self.host.fuse2,
                owned: files,
                path_var: &self.path_var,
            },
            &mut txn,
        )?;
        for warning in &integration.warnings {
            tracing::warn!("{id}: {warning}");
        }
        self.finish(txn, |manifest| {
            manifest.set_current(id, &target.label, &integration.files)
        })
    }

    pub fn list(&self) -> Result<Vec<AppRecord>> {
        self.manifest.list()
    }

    pub fn get(&self, id: &str) -> Result<(AppRecord, Vec<VersionRecord>, Vec<FileRecord>)> {
        let app = self
            .manifest
            .get(id)?
            .ok_or_else(|| Error::NotFound(id.to_string()))?;
        let versions = self.manifest.versions(id)?;
        let files = self.manifest.files(id)?;
        Ok((app, versions, files))
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        let _lock = self.begin()?;
        let (app, _, files) = self.get(id)?;
        if app.backend == NATIVE_BACKEND {
            return self.remove_native(&app);
        }
        self.emit(Progress::Installing);
        let mut txn = self.journaled(id, Expect::Absent)?;
        for warning in remove_integration(&self.layout, id, &files, &mut txn)? {
            tracing::warn!("{id}: {warning}");
        }
        let dir = self.layout.apps.join(id);
        if std::fs::symlink_metadata(&dir).is_ok() {
            txn.remove_dir_all(&dir)?;
        }
        self.finish(txn, |manifest| manifest.remove(id))
    }

    /// Drops the record of a system-wide app and leaves its package installed.
    pub fn forget(&mut self, id: &str) -> Result<()> {
        let _lock = self.begin()?;
        let (app, _, _) = self.get(id)?;
        if app.backend != NATIVE_BACKEND {
            return Err(Error::Unsupported(format!(
                "{id} has files in your user directory; use `unpakt remove {id}`"
            )));
        }
        self.manifest.remove(id)
    }

    pub fn doctor(&self) -> Vec<Check> {
        let mut checks = Vec::new();

        let bin_in_path = std::env::split_paths(&self.path_var)
            .any(|d| !d.as_os_str().is_empty() && same_dir(&d, &self.layout.bin));
        checks.push(Check {
            name: "bin-in-path".into(),
            ok: bin_in_path,
            detail: if bin_in_path {
                format!("{} is in PATH", self.layout.bin.display())
            } else {
                format!("{} is not in PATH", self.layout.bin.display())
            },
        });

        checks.push(Check {
            name: "fuse2".into(),
            ok: self.host.fuse2,
            detail: if self.host.fuse2 {
                "libfuse.so.2 found".into()
            } else {
                "libfuse.so.2 not found; AppImages run with APPIMAGE_EXTRACT_AND_RUN=1".into()
            },
        });

        let udd = find_helper(UPDATE_DESKTOP_DATABASE, &self.path_var, &self.layout);
        checks.push(Check {
            name: UPDATE_DESKTOP_DATABASE.into(),
            ok: udd.is_some(),
            detail: match &udd {
                Some(p) => format!("found at {}", p.display()),
                None => "not found in PATH; launcher entries may appear late".into(),
            },
        });

        checks.push(self.check_journal());

        match self.manifest.list() {
            Ok(apps) => {
                for app in apps {
                    checks.push(self.check_app(&app));
                }
            }
            Err(e) => checks.push(Check {
                name: "manifest".into(),
                ok: false,
                detail: e.to_string(),
            }),
        }
        checks
    }

    fn check_journal(&self) -> Check {
        let name = "journal".to_string();
        let mut problems = Vec::new();
        match journals(&self.layout.data.join("journal")) {
            Ok(files) if files.is_empty() => {}
            Ok(files) => {
                let list: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
                problems.push(format!(
                    "unfinished operations are recorded in {}; the next change tries to recover them and is refused until they are repaired or removed",
                    list.join(", ")
                ));
            }
            Err(e) => problems.push(format!("cannot read the journal directory: {e}")),
        }
        if let Ok(files) = done_journals(&self.layout.data.join("journal"))
            && !files.is_empty()
        {
            let list: Vec<String> = files.iter().map(|f| f.display().to_string()).collect();
            problems.push(format!(
                "leftovers of finished operations could not be deleted; they are listed in {} and tried again on the next change",
                list.join(", ")
            ));
        }
        match NativeJournal::pending(&self.layout.data.join("native")) {
            Ok(pending) if pending.is_empty() => {}
            Ok(pending) => {
                let list: Vec<String> = pending
                    .iter()
                    .map(|(path, _)| path.display().to_string())
                    .collect();
                problems.push(format!(
                    "unfinished system package operations are recorded in {}; they are settled once PackageKit is reachable",
                    list.join(", ")
                ));
            }
            Err(e) => problems.push(format!("cannot read the native journals: {e}")),
        }
        if problems.is_empty() {
            Check {
                name,
                ok: true,
                detail: "no unfinished operations".into(),
            }
        } else {
            Check {
                name,
                ok: false,
                detail: problems.join("; "),
            }
        }
    }

    fn check_app(&self, app: &AppRecord) -> Check {
        let name = format!("app:{}", app.id);
        if app.backend == NATIVE_BACKEND {
            let (ok, detail) = match self.manifest.versions(&app.id) {
                Ok(versions) => match versions.iter().find(|v| v.label == app.current) {
                    Some(v) => native::native_check(&v.entry),
                    None => (false, format!("{} has no recorded version", app.id)),
                },
                Err(e) => (false, e.to_string()),
            };
            return Check { name, ok, detail };
        }
        let current = self.layout.apps.join(&app.id).join("current");
        if std::fs::metadata(&current).is_err() {
            return Check {
                name,
                ok: false,
                detail: format!("{} does not resolve", current.display()),
            };
        }
        let recorded = self
            .current_version(app)
            .and_then(|version| Ok((version, self.manifest.files(&app.id)?)));
        let (version, files) = match recorded {
            Ok(recorded) => recorded,
            Err(e) => {
                return Check {
                    name,
                    ok: false,
                    detail: e.to_string(),
                };
            }
        };
        let mut problems = Vec::new();
        let program = current.join(&version.entry);
        if let Some(problem) = program_problem(&program) {
            problems.push(format!(
                "the program {} {problem}; remove the app with `unpakt remove {}` and add it again, \
                 or use `unpakt rollback {}` if an older version is installed",
                program.display(),
                app.id,
                app.id
            ));
        }
        let missing = files
            .iter()
            .filter(|f| std::fs::symlink_metadata(&f.path).is_err());
        if let Some(paths) = join_paths(missing) {
            problems.push(format!("missing: {paths}"));
        }
        if let Some(paths) = join_paths(replaced_files(&self.layout, &app.id, &files)) {
            problems.push(format!(
                "replaced by something unpakt did not make, which it leaves alone: {paths}"
            ));
        }
        Check {
            name,
            ok: problems.is_empty(),
            detail: if problems.is_empty() {
                format!("version {} is intact", app.current)
            } else {
                problems.join("; ")
            },
        }
    }

    /// Asks the desktop to re-read launcher entries. Never runs anything from
    /// an installed package; failures are only logged.
    fn refresh_desktop_database(&self) {
        let Some(tool) = find_helper(UPDATE_DESKTOP_DATABASE, &self.path_var, &self.layout) else {
            return;
        };
        match Command::new(&tool)
            .arg(&self.layout.applications)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => tracing::warn!("{UPDATE_DESKTOP_DATABASE} exited with {status}"),
            Err(e) => tracing::warn!("could not run {UPDATE_DESKTOP_DATABASE}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packagekit_switch() {
        use std::ffi::OsStr;
        assert!(packagekit_enabled(None));
        assert!(packagekit_enabled(Some(OsStr::new("1"))));
        assert!(!packagekit_enabled(Some(OsStr::new("0"))));
    }

    fn big_file(dir: &Path) -> PathBuf {
        let path = dir.join("big.bin");
        std::fs::write(&path, vec![7u8; 200 * 1024]).unwrap();
        path
    }

    #[test]
    fn sha256_prefix_stops_when_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let path = big_file(dir.path());
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(matches!(
            sha256_prefix(&path, &cancel),
            Err(Error::Interrupted)
        ));
    }

    #[test]
    fn sha256_prefix_returns_twelve_hex_chars() {
        let dir = tempfile::tempdir().unwrap();
        let path = big_file(dir.path());
        let prefix = sha256_prefix(&path, &Cancel::new()).unwrap();
        assert_eq!(prefix.len(), 12);
        assert!(prefix.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
