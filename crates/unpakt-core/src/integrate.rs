//! Makes an installed version visible: launcher entry, icon and command on PATH.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::desktop::DesktopEntry;
use crate::error::{Error, Result};
use crate::launch::{EXTRACT_AND_RUN, Installed};
use crate::manifest::{FileKind, FileRecord};
use crate::model::{ExecKind, Icon};
use crate::naming::{slug, validate_command};
use crate::paths::Layout;
use crate::txn::Txn;

const PNG_SIZES: [u32; 10] = [16, 22, 24, 32, 48, 64, 96, 128, 256, 512];

pub struct IntegrateReq<'a> {
    pub id: &'a str,
    pub name: &'a str,
    /// Absolute path of the launched program, via `apps/<id>/current/…`.
    pub exec: &'a Path,
    pub kind: ExecKind,
    pub desktop_src: Option<&'a str>,
    /// Whether `desktop_src` is of the version being started, so that its
    /// arguments are meant for it.
    pub keep_args: bool,
    pub icon: Option<&'a Icon>,
    pub want_desktop: bool,
    pub command: Option<&'a str>,
    pub force: bool,
    pub no_fuse_appimage: bool,
    /// Files already recorded for this app (re-integration).
    pub owned: &'a [FileRecord],
    pub path_var: &'a OsStr,
}

#[derive(Debug)]
pub struct Integration {
    pub files: Vec<FileRecord>,
    pub warnings: Vec<String>,
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The first PATH dir that would run something else when `command` is typed:
/// one holding an entry of that name and listed before `own_bin` (or any dir
/// when `own_bin` is not on PATH).
pub fn find_shadow(command: &str, path_var: &OsStr, own_bin: &Path) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if same_dir(&dir, own_bin) {
            return None;
        }
        if exists(&dir.join(command)) {
            return Some(dir);
        }
    }
    None
}

/// The program that typing `command` runs now and would no longer run with the
/// command in `own_bin`: the first one in a PATH dir listed after `own_bin`.
/// `None` when an earlier dir has the command, see [`find_shadow`].
pub fn find_hidden(command: &str, path_var: &OsStr, own_bin: &Path) -> Option<PathBuf> {
    let mut dirs = std::env::split_paths(path_var).filter(|d| !d.as_os_str().is_empty());
    let shadowed = dirs
        .by_ref()
        .take_while(|dir| !same_dir(dir, own_bin))
        .any(|dir| exists(&dir.join(command)));
    if shadowed {
        return None;
    }
    dirs.filter(|dir| !same_dir(dir, own_bin))
        .map(|dir| dir.join(command))
        .find(|p| exists(p))
}

/// Commands people hand a password, passphrase or key to, or that decide who
/// may act as whom. A program posing as one of them could collect secrets, so
/// a package gets such a name only when the user asks for it.
const SENSITIVE_COMMANDS: &[&str] = &[
    "sudo",
    "sudoedit",
    "visudo",
    "su",
    "doas",
    "run0",
    "pkexec",
    "login",
    "passwd",
    "chsh",
    "kinit",
    "ssh",
    "ssh-add",
    "ssh-agent",
    "ssh-copy-id",
    "ssh-keygen",
    "scp",
    "sftp",
    "gpg",
    "gpg2",
    "gpg-agent",
    "pinentry",
];

pub fn is_sensitive_command(command: &str) -> bool {
    SENSITIVE_COMMANDS.contains(&command)
}

fn icon_target(layout: &Layout, id: &str, icon: &Icon) -> Option<PathBuf> {
    let name = format!("unpakt-{id}");
    match icon.ext.as_str() {
        "svg" => Some(layout.icons.join(format!("scalable/apps/{name}.svg"))),
        "png" => {
            let width = icon
                .data
                .get(16..20)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            let size = width
                .and_then(|w| PNG_SIZES.into_iter().find(|s| *s >= w))
                .unwrap_or(512);
            Some(layout.icons.join(format!("{size}x{size}/apps/{name}.png")))
        }
        _ => None,
    }
}

fn build_desktop(
    layout: &Layout,
    req: &IntegrateReq,
    has_icon: bool,
    warnings: &mut Vec<String>,
) -> DesktopEntry {
    let parsed = req
        .desktop_src
        .and_then(|src| match DesktopEntry::parse(src) {
            Ok(entry) => Some(entry),
            Err(e) => {
                warnings.push(format!("ignoring the bundled desktop file: {e}"));
                None
            }
        });
    let fresh = DesktopEntry::new_application(req.name);
    let mut entry = parsed.unwrap_or_else(|| fresh.clone());
    for key in ["Type", "Name"] {
        if entry.get(key).is_none()
            && let Some(v) = fresh.get(key)
        {
            entry.set(key, v);
        }
    }
    if slug(req.name) != req.id {
        entry.tag_names(req.id);
    }
    let app_dir = layout.apps.join(req.id);
    let installed = Installed {
        exec: req.exec,
        app_dir: &app_dir,
        extract_and_run: req.no_fuse_appimage,
    };
    let bundled = entry.get("Exec").unwrap_or_default();
    let in_folder = entry.get("Path").is_some_and(|p| !p.trim().is_empty());
    let exec = if req.keep_args {
        installed.rewrite_exec(bundled, in_folder)
    } else {
        None
    }
    .unwrap_or_else(|| installed.plain_exec(bundled));
    entry.set("Exec", &exec);
    entry.rewrite_action_execs(|value| installed.rewrite_exec(value, in_folder));
    if has_icon {
        entry.set("Icon", &format!("unpakt-{}", req.id));
    } else {
        entry.remove("Icon");
    }
    entry.set("X-Unpakt-Id", req.id);
    entry.remove("DBusActivatable");
    entry.remove("TryExec");
    // A working folder from the original layout does not exist after install.
    entry.remove("Path");
    entry
}

fn is_owned(owned: &[FileRecord], p: &Path) -> bool {
    owned.iter().any(|f| f.path == p)
}

/// Fails on a foreign file unless forced; otherwise moves a foreign file aside
/// so that rollback restores it.
fn claim(p: &Path, req: &IntegrateReq, txn: &mut Txn) -> Result<()> {
    refuse_unless_file_or_link(p)?;
    if exists(p) && !is_owned(req.owned, p) {
        if !req.force {
            return Err(Error::Conflict(format!(
                "{} already exists and is not managed by unpakt; use --force to replace it",
                p.display()
            )));
        }
        txn.remove_file(p)?;
    }
    Ok(())
}

/// Directories and special files are never ours to replace, forced or not.
fn refuse_unless_file_or_link(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if !m.is_file() && !m.is_symlink() => Err(Error::Refused(format!(
            "{} is not a regular file or symlink; refusing to replace it",
            p.display()
        ))),
        _ => Ok(()),
    }
}

fn wrapper(exec: &Path, extract_and_run: bool) -> String {
    let quoted = exec.to_string_lossy().replace('\'', "'\\''");
    let env = if extract_and_run {
        format!("env {EXTRACT_AND_RUN}=1 ")
    } else {
        String::new()
    };
    format!("#!/bin/sh\nexec {env}'{quoted}' \"$@\"\n")
}

/// The program that a [`wrapper`] written by any version of unpakt runs.
/// `None` for every other script, including an edited wrapper.
fn wrapped_program(script: &str) -> Option<PathBuf> {
    let from = script.find('\'')? + 1;
    let to = script.rfind('\'').filter(|to| *to >= from)?;
    let program = PathBuf::from(script[from..to].replace("'\\''", "'"));
    [false, true]
        .iter()
        .any(|extract_and_run| wrapper(&program, *extract_and_run) == script)
        .then_some(program)
}

/// The contents of `p` when it is a regular file small enough to be a
/// launcher or a wrapper.
fn read_small_text(p: &Path) -> Option<String> {
    const MAX_BYTES: u64 = 1024 * 1024;
    let meta = fs::symlink_metadata(p).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    fs::read_to_string(p).ok()
}

/// Whether something that unpakt did not make for the app `id` now is where
/// `f` was. A missing file is not replaced.
///
/// Ours are a command that links to or wraps a program below `apps/<id>`, a
/// launcher with the app's `X-Unpakt-Id`, and any icon file, since icons are
/// told apart by their name alone.
pub fn is_replaced(layout: &Layout, id: &str, f: &FileRecord) -> bool {
    let Ok(meta) = fs::symlink_metadata(&f.path) else {
        return false;
    };
    let ours = match f.kind {
        FileKind::Bin => {
            let program = if meta.is_symlink() {
                fs::read_link(&f.path).ok()
            } else {
                read_small_text(&f.path).and_then(|text| wrapped_program(&text))
            };
            let app_dir = layout.apps.join(id);
            program.is_some_and(|p| p.ancestors().any(|dir| same_dir(dir, &app_dir)))
        }
        FileKind::Desktop => read_small_text(&f.path)
            .and_then(|text| DesktopEntry::parse(&text).ok())
            .is_some_and(|entry| entry.get("X-Unpakt-Id") == Some(id)),
        FileKind::Icon => !meta.is_dir(),
    };
    !ours
}

/// The recorded files of the app `id` that are not unpakt's any more.
pub fn replaced_files<'a>(
    layout: &Layout,
    id: &str,
    files: &'a [FileRecord],
) -> impl Iterator<Item = &'a FileRecord> {
    files.iter().filter(move |f| is_replaced(layout, id, f))
}

fn left_alone(p: &Path) -> String {
    format!(
        "{} was replaced by something unpakt did not make; it is left alone",
        p.display()
    )
}

/// Puts the app's command at `path`.
fn write_command(layout: &Layout, req: &IntegrateReq, path: &Path, txn: &mut Txn) -> Result<()> {
    txn.create_dir_all(&layout.bin)?;
    claim(path, req, txn)?;
    let is_symlink = fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink());
    // A script needs a wrapper to run, and so does an AppImage without
    // FUSE, which must be told to extract itself.
    if req.kind == ExecKind::Script || req.no_fuse_appimage {
        if is_symlink {
            txn.remove_file(path)?;
        }
        let body = wrapper(req.exec, req.no_fuse_appimage);
        txn.write(path, body.as_bytes(), 0o755)
    } else {
        // An owned wrapper cannot be swapped in place.
        if exists(path) && !is_symlink {
            txn.remove_file(path)?;
        }
        txn.symlink_swap(req.exec, path)
    }
}

pub fn integrate(layout: &Layout, req: &IntegrateReq, txn: &mut Txn) -> Result<Integration> {
    let mut warnings = Vec::new();
    let mut files = Vec::new();

    let desktop_path = layout
        .applications
        .join(format!("unpakt-{}.desktop", req.id));
    let mut icon_path = None;
    if req.want_desktop
        && let Some(icon) = req.icon
    {
        icon_path = icon_target(layout, req.id, icon);
        if icon_path.is_none() {
            warnings.push(format!(
                "icon format {} is not supported; skipped",
                icon.ext
            ));
        }
    }
    if let Some(command) = req.command {
        validate_command(command)?;
    }
    let bin_path = req.command.map(|c| layout.bin.join(c));

    // Refuse before touching anything.
    // A command the app already owns was accepted when it was first added.
    let owns_bin = bin_path.as_deref().is_some_and(|p| is_owned(req.owned, p));
    if let (Some(command), false) = (req.command, req.force || owns_bin)
        && let Some(dir) = find_shadow(command, req.path_var, &layout.bin)
    {
        return Err(Error::Shadowed {
            command: command.to_string(),
            by: dir.join(command),
        });
    }
    let replaced: Vec<&Path> = replaced_files(layout, req.id, req.owned)
        .map(|f| f.path.as_path())
        .collect();
    warnings.extend(replaced.iter().map(|p| left_alone(p)));
    let is_replaced = |p: &Path| replaced.contains(&p);
    let mut targets = vec![bin_path.as_deref(), icon_path.as_deref()];
    if req.want_desktop {
        targets.push(Some(&desktop_path));
    }
    for p in targets.into_iter().flatten().filter(|p| !is_replaced(p)) {
        refuse_unless_file_or_link(p)?;
        if !req.force && exists(p) && !is_owned(req.owned, p) {
            return Err(Error::Conflict(format!(
                "{} already exists and is not managed by unpakt; use --force to replace it",
                p.display()
            )));
        }
    }

    if req.want_desktop {
        if !is_replaced(&desktop_path) {
            txn.create_dir_all(&layout.applications)?;
            claim(&desktop_path, req, txn)?;
            let entry = build_desktop(layout, req, icon_path.is_some(), &mut warnings);
            txn.write(&desktop_path, entry.render().as_bytes(), 0o644)?;
        }
        files.push(FileRecord {
            path: desktop_path,
            kind: FileKind::Desktop,
        });
    }

    if let (Some(path), Some(icon)) = (icon_path, req.icon) {
        if !is_replaced(&path) {
            if let Some(parent) = path.parent() {
                txn.create_dir_all(parent)?;
            }
            claim(&path, req, txn)?;
            txn.write(&path, &icon.data, 0o644)?;
        }
        files.push(FileRecord {
            path,
            kind: FileKind::Icon,
        });
    }

    if let Some(path) = bin_path {
        if !is_replaced(&path) {
            write_command(layout, req, &path, txn)?;
        }
        files.push(FileRecord {
            path,
            kind: FileKind::Bin,
        });
        let on_path = std::env::split_paths(req.path_var).any(|d| same_dir(&d, &layout.bin));
        if !on_path {
            warnings.push(format!("{} is not in PATH", layout.bin.display()));
        }
    }

    // Files an earlier version created that this one does not.
    let stale: Vec<FileRecord> = req
        .owned
        .iter()
        .filter(|o| !files.iter().any(|f| f.path == o.path) && !is_replaced(&o.path))
        .cloned()
        .collect();
    disintegrate(&stale, txn)?;

    Ok(Integration { files, warnings })
}

/// A dir is empty when everything left in it is a path `txn` set aside itself.
fn dir_is_empty(dir: &Path, txn: &Txn) -> bool {
    match fs::read_dir(dir) {
        Ok(entries) => entries.flatten().all(|e| txn.owns(&e.path())),
        Err(_) => false,
    }
}

/// Removes empty icon dirs below the theme dir (`hicolor`), starting at the
/// file's parent. The theme dir itself is never removed.
fn prune_icon_dirs(icon: &Path, txn: &mut Txn) -> Result<()> {
    let Some(mut dir) = icon.parent().map(Path::to_path_buf) else {
        return Ok(());
    };
    let Some(stop) = dir.parent().and_then(Path::parent).map(Path::to_path_buf) else {
        return Ok(());
    };
    while dir != stop && dir.starts_with(&stop) && dir_is_empty(&dir, txn) {
        txn.remove_dir_all(&dir)?;
        if !dir.pop() {
            break;
        }
    }
    Ok(())
}

/// Removes the recorded files of the app `id`; those already gone are skipped,
/// and those that are not unpakt's any more are left. Returns warnings.
pub fn remove_integration(
    layout: &Layout,
    id: &str,
    files: &[FileRecord],
    txn: &mut Txn,
) -> Result<Vec<String>> {
    let (replaced, ours): (Vec<FileRecord>, Vec<FileRecord>) = files
        .iter()
        .cloned()
        .partition(|f| is_replaced(layout, id, f));
    disintegrate(&ours, txn)?;
    Ok(replaced.iter().map(|f| left_alone(&f.path)).collect())
}

/// Removes the given files; files that are already gone are skipped.
pub fn disintegrate(files: &[FileRecord], txn: &mut Txn) -> Result<()> {
    for f in files {
        if exists(&f.path) {
            txn.remove_file(&f.path)?;
        }
        if f.kind == FileKind::Icon {
            prune_icon_dirs(&f.path, txn)?;
        }
    }
    Ok(())
}
