mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::{Arc, Mutex};

use common::{Comp, E, MockForge, build_appimage, build_tarball, tree_snapshot};
use unpakt_core::cancel::Cancel;
use unpakt_core::engine::{AddOpts, Engine};
use unpakt_core::host::Host;
use unpakt_core::http::Http;
use unpakt_core::manifest::AppRecord;
use unpakt_core::model::FormatKind;
use unpakt_core::progress::{Progress, ProgressFn};
use unpakt_core::{Error, Layout};

const ELF: &[u8] = b"\x7fELF-fixture";
const TOOL_DESKTOP: &[u8] = b"[Desktop Entry]\nType=Application\nName=Unpakt Fixture Tool\nExec=unpakt-fixture-tool %U\nIcon=unpakt-fixture-tool\nCategories=Utility;\n";
const APP_DESKTOP: &[u8] = b"[Desktop Entry]\nType=Application\nName=Unpakt Fixture App\nExec=AppRun\nIcon=unpakt-fixture-app\nCategories=Utility;\n";

fn png(width: u32) -> Vec<u8> {
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
    data.extend_from_slice(b"IHDR");
    data.extend_from_slice(&width.to_be_bytes());
    data.extend_from_slice(&width.to_be_bytes());
    data
}

fn engine(root: &Path) -> Engine {
    let layout = Layout::under(root);
    let bin = layout.bin.clone();
    Engine::new(
        layout,
        Host {
            fuse2: true,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(OsString::from(bin))
}

fn tool_tarball(dir: &Path) -> PathBuf {
    let icon = png(128);
    build_tarball(
        dir,
        "unpakt-fixture-tool-1.0.tar.gz",
        Comp::Gz,
        &[
            E::File("unpakt-fixture-tool/bin/unpakt-fixture-tool", ELF, 0o755),
            E::File(
                "unpakt-fixture-tool/share/applications/unpakt-fixture-tool.desktop",
                TOOL_DESKTOP,
                0o644,
            ),
            E::File(
                "unpakt-fixture-tool/share/icons/hicolor/128x128/apps/unpakt-fixture-tool.png",
                &icon,
                0o644,
            ),
        ],
    )
}

fn app_image(dir: &Path) -> PathBuf {
    let icon = png(64);
    build_appimage(
        dir,
        "Unpakt-Fixture-App-2.1.AppImage",
        &[
            E::File("AppRun", ELF, 0o755),
            E::File("unpakt-fixture-app.desktop", APP_DESKTOP, 0o644),
            E::File("unpakt-fixture-app.png", &icon, 0o644),
        ],
    )
}

fn validate(desktop: &Path) {
    let Ok(out) = Command::new("desktop-file-validate").arg(desktop).output() else {
        eprintln!("desktop-file-validate not installed; skipping");
        return;
    };
    assert!(
        out.status.success(),
        "desktop-file-validate: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn inspected_id(input: &Path, opts: AddOpts) -> unpakt_core::Result<String> {
    let root = tempfile::tempdir().unwrap();
    let plan = engine(root.path()).inspect(input.to_str().unwrap(), opts)?;
    Ok(plan.plan.id)
}

const WECHAT_DESKTOP: &[u8] =
    "[Desktop Entry]\nType=Application\nName=微信\nExec=wechat\n".as_bytes();

fn wechat_deb(dir: &Path, package: &str, file_name: &str) -> PathBuf {
    let control = format!(
        "Package: {package}\nVersion: 1.0\nArchitecture: all\nMaintainer: t <t@example.org>\n"
    );
    common::build_deb(
        dir,
        file_name,
        &control,
        &[],
        &[
            E::File("usr/bin/wechat", ELF, 0o755),
            E::File("usr/share/applications/w.desktop", WECHAT_DESKTOP, 0o644),
        ],
    )
}

#[test]
fn id_falls_back_to_the_package_name() {
    let tmp = tempfile::tempdir().unwrap();
    let deb = wechat_deb(tmp.path(), "wechatx", "download_1.0_all.deb");
    assert_eq!(inspected_id(&deb, AddOpts::default()).unwrap(), "wechatx");
    let named = AddOpts {
        id: Some("mine".into()),
        ..AddOpts::default()
    };
    assert_eq!(inspected_id(&deb, named).unwrap(), "mine");
}

#[test]
fn id_falls_back_to_the_file_name() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = build_tarball(
        tmp.path(),
        &format!("WeChat-4.0-linux-{}.tar.gz", std::env::consts::ARCH),
        Comp::Gz,
        &[
            E::File("wechat", ELF, 0o755),
            E::File("w.desktop", WECHAT_DESKTOP, 0o644),
        ],
    );
    assert_eq!(
        inspected_id(&tarball, AddOpts::default()).unwrap(),
        "wechat"
    );
    let deb = wechat_deb(tmp.path(), "微信", "WeChat_4.0_all.deb");
    assert_eq!(inspected_id(&deb, AddOpts::default()).unwrap(), "wechat");
}

#[test]
fn id_is_never_made_of_a_file_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let deb = wechat_deb(tmp.path(), "微信", "微信.deb");
    let e = inspected_id(&deb, AddOpts::default()).unwrap_err();
    assert!(e.to_string().contains("pass --id"), "{e}");
}

fn install_and_remove(artifact: &Path, root: &Path, id: &str, command: &str) {
    let mut engine = engine(root);
    let layout = engine.layout().clone();
    let baseline = tree_snapshot(root);

    let plan = engine
        .inspect(artifact.to_str().unwrap(), AddOpts::default())
        .unwrap();
    assert_eq!(plan.plan.id, id);
    let app = engine.install(plan).unwrap();
    assert_eq!(app.id, id);

    let desktop = layout.applications.join(format!("unpakt-{id}.desktop"));
    assert!(desktop.is_file());
    validate(&desktop);
    assert!(
        std::fs::symlink_metadata(layout.bin.join(command)).is_ok(),
        "bin/{command} is missing"
    );
    assert!(layout.apps.join(id).join("current").exists());
    assert_eq!(engine.list().unwrap().len(), 1);
    let (_, versions, files) = engine.get(id).unwrap();
    assert_eq!(versions.len(), 1);
    assert!(files.len() >= 3);
    let checks = engine.doctor();
    let app_check = checks
        .iter()
        .find(|c| c.name == format!("app:{id}"))
        .unwrap();
    assert!(app_check.ok, "{}", app_check.detail);

    engine.remove(id).unwrap();
    assert!(engine.list().unwrap().is_empty());
    assert!(matches!(engine.get(id), Err(Error::NotFound(_))));
    assert_eq!(tree_snapshot(root), baseline);
}

#[test]
fn install_and_remove_tarball_leaves_zero_files() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    install_and_remove(
        &tarball,
        root.path(),
        "unpakt-fixture-tool",
        "unpakt-fixture-tool",
    );
}

#[test]
fn install_and_remove_appimage_leaves_zero_files() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let image = app_image(src.path());
    install_and_remove(
        &image,
        root.path(),
        "unpakt-fixture-app",
        "unpakt-fixture-app",
    );
}

/// Reverses the string escape, then the argument quoting, of the first
/// argument of an `Exec` value that starts with an absolute path.
fn first_exec_argv0(value: &str) -> String {
    let mut unescaped = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            unescaped.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => unescaped.push('\n'),
            Some('t') => unescaped.push('\t'),
            Some('r') => unescaped.push('\r'),
            Some('s') => unescaped.push(' '),
            Some(other) => unescaped.push(other),
            None => unescaped.push('\\'),
        }
    }
    let mut args: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut it = unescaped.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                if let Some(n) = it.next() {
                    cur.push(n);
                }
            }
            ' ' if !in_quotes => {
                if started {
                    args.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(cur);
    }
    args.into_iter()
        .map(|a| a.replace("%%", "%"))
        .find(|a| a.starts_with('/'))
        .expect("an absolute program path in Exec")
}

#[test]
fn install_under_root_with_spaces_validates() {
    let src = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("a b $c 100%");
    std::fs::create_dir_all(&root).unwrap();
    let image = app_image(src.path());

    let mut engine = engine(&root);
    let layout = engine.layout().clone();
    let plan = engine
        .inspect(image.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();

    let desktop = layout
        .applications
        .join("unpakt-unpakt-fixture-app.desktop");
    assert!(desktop.is_file());
    validate(&desktop);
    let text = std::fs::read_to_string(&desktop).unwrap();
    let exec = text
        .lines()
        .find_map(|l| l.strip_prefix("Exec="))
        .expect("Exec line");
    let program = PathBuf::from(first_exec_argv0(exec));
    assert!(
        program.starts_with(&root),
        "{} outside root",
        program.display()
    );
    assert!(program.exists(), "{} does not exist", program.display());
}

#[test]
fn second_add_same_id_conflicts() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let mut engine = engine(root.path());

    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();
    let after_first = tree_snapshot(root.path());

    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    let err = engine.install(plan).unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("remove it first")),
        "{err:?}"
    );
    assert_eq!(tree_snapshot(root.path()), after_first);
    assert_eq!(engine.list().unwrap().len(), 1);
}

#[test]
fn entry_override_selects_candidate() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = build_tarball(
        src.path(),
        "unpakt-fixture-multi-1.0.tar.gz",
        Comp::Gz,
        &[
            E::File("unpakt-fixture-multi/bin/unpakt-fixture-multi", ELF, 0o755),
            E::File("unpakt-fixture-multi/bin/unpakt-fixture-other", ELF, 0o755),
        ],
    );
    let mut engine = engine(root.path());

    let default_plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    let first = default_plan.plan.entry.clone().unwrap().path;
    let other = default_plan
        .plan
        .payload
        .entries
        .iter()
        .map(|e| e.path.clone())
        .find(|p| *p != first)
        .expect("a second candidate");

    let plan = engine
        .inspect(
            tarball.to_str().unwrap(),
            AddOpts {
                entry: Some(other.clone()),
                ..AddOpts::default()
            },
        )
        .unwrap();
    assert_eq!(plan.plan.entry.as_ref().unwrap().path, other);
    let stem = other.file_stem().unwrap().to_string_lossy().into_owned();
    assert_eq!(plan.command.as_deref(), Some(stem.as_str()));
    engine.install(plan).unwrap();
    let target = std::fs::read_link(engine.layout().bin.join(&stem)).unwrap();
    assert!(target.ends_with(&other), "{}", target.display());

    let err = engine
        .inspect(
            tarball.to_str().unwrap(),
            AddOpts {
                entry: Some(PathBuf::from("bin/does-not-exist")),
                ..AddOpts::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[test]
fn invalid_ids_are_refused() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let engine = engine(root.path());
    for id in ["", "Bad Id", "-x"] {
        let err = engine
            .inspect(
                tarball.to_str().unwrap(),
                AddOpts {
                    id: Some(id.into()),
                    ..AddOpts::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::Refused(_)), "{id:?}: {err:?}");
    }
}

#[test]
fn missing_input_is_not_found() {
    let root = tempfile::tempdir().unwrap();
    let engine = engine(root.path());
    let err = engine
        .inspect("/definitely/not/here.AppImage", AddOpts::default())
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
}

#[test]
fn install_never_runs_a_package_posing_as_a_helper() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let sys = tempfile::tempdir().unwrap();
    let marker = src.path().join("marker");
    let script = common::marker_script(&marker);
    let tarball = build_tarball(
        src.path(),
        "posing-1.0.tar.gz",
        Comp::Gz,
        &[E::File("posing/bin/posing", &script, 0o755)],
    );
    let layout = Layout::under(root.path());
    let path_var = std::env::join_paths([sys.path(), layout.bin.as_path()]).unwrap();
    let mut engine = Engine::new(
        layout,
        Host {
            fuse2: true,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(path_var);
    let plan = engine
        .inspect(
            tarball.to_str().unwrap(),
            AddOpts {
                command: Some("update-desktop-database".into()),
                ..AddOpts::default()
            },
        )
        .unwrap();
    engine.install(plan).unwrap();
    assert!(!marker.exists(), "the installed package was executed");
    let check = engine
        .doctor()
        .into_iter()
        .find(|c| c.name == "update-desktop-database")
        .unwrap();
    assert!(!check.ok, "{}", check.detail);
}

#[test]
fn install_rolls_back_when_db_write_fails() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let mut engine = engine(root.path());
    let baseline = tree_snapshot(root.path());

    let lock = rusqlite::Connection::open(&engine.layout().db).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    assert!(engine.install(plan).is_err());
    assert_eq!(tree_snapshot(root.path()), baseline);
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(engine.list().unwrap().is_empty());
}

#[test]
fn doctor_reports_problems() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let mut engine = engine(root.path());
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();
    let id = "unpakt-fixture-tool";
    let name = format!("app:{id}");
    let find =
        |engine: &Engine, n: &str| engine.doctor().into_iter().find(|c| c.name == n).unwrap();

    assert!(find(&engine, "bin-in-path").ok);
    assert!(find(&engine, &name).ok);
    std::fs::remove_file(
        engine
            .layout()
            .applications
            .join(format!("unpakt-{id}.desktop")),
    )
    .unwrap();
    assert!(!find(&engine, &name).ok);

    let other = Layout::under(root.path());
    let engine = Engine::new(
        other,
        Host {
            fuse2: true,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(OsString::from("/usr/bin"));
    assert!(!find(&engine, "bin-in-path").ok);
}

#[test]
fn hostile_command_is_refused_at_inspect() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let engine = engine(root.path());
    let before = tree_snapshot(root.path());
    for command in ["../../Documents", "/tmp/x", "a/b", "..", ""] {
        let opts = AddOpts {
            command: Some(command.into()),
            force: true,
            ..AddOpts::default()
        };
        let err = engine.inspect(tarball.to_str().unwrap(), opts).unwrap_err();
        assert!(matches!(err, Error::Refused(_)), "{command:?}: {err:?}");
    }
    assert_eq!(tree_snapshot(root.path()), before);
}

fn bundled_desktop(exec: &str) -> Vec<u8> {
    format!("[Desktop Entry]\nType=Application\nName=Unpakt Fixture Real\nExec={exec}\n")
        .into_bytes()
}

#[test]
fn appimage_command_follows_the_bundled_desktop_exec() {
    let src = tempfile::tempdir().unwrap();
    let plan_for = |exec: &str, opts: AddOpts| {
        let root = tempfile::tempdir().unwrap();
        let image = build_appimage(
            src.path(),
            "Unpakt-Fixture-Real-1.0.AppImage",
            &[
                E::File("AppRun", ELF, 0o755),
                E::File("real.desktop", &bundled_desktop(exec), 0o644),
            ],
        );
        let plan = engine(root.path())
            .inspect(image.to_str().unwrap(), opts)
            .unwrap();
        (plan.plan.id.clone(), plan.command.clone())
    };
    let (id, command) = plan_for("unpakt-fixture-nvim %F", AddOpts::default());
    assert_eq!(id, "unpakt-fixture-real");
    assert_eq!(command.as_deref(), Some("unpakt-fixture-nvim"));
    assert_eq!(
        plan_for("/usr/bin/unpakt-fixture-nvim --x", AddOpts::default())
            .1
            .as_deref(),
        Some("unpakt-fixture-nvim")
    );
    assert_eq!(
        plan_for("\"unpakt fixture nvim\" %U", AddOpts::default())
            .1
            .as_deref(),
        Some("unpakt fixture nvim")
    );
    for useless in ["AppRun %U", "env FOO=1 tool", "..", "\"\""] {
        assert_eq!(
            plan_for(useless, AddOpts::default()).1.as_deref(),
            Some("unpakt-fixture-real"),
            "{useless}"
        );
    }
    let explicit = AddOpts {
        command: Some("chosen".into()),
        ..AddOpts::default()
    };
    assert_eq!(
        plan_for("unpakt-fixture-nvim", explicit).1.as_deref(),
        Some("chosen")
    );
}

#[test]
fn tarball_command_is_the_entry_file_name() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = build_tarball(
        src.path(),
        "unpakt-fixture-pkg-1.0.tar.gz",
        Comp::Gz,
        &[E::File(
            "unpakt-fixture-pkg/bin/unpakt-fixture-real.sh",
            b"#!/bin/sh\n",
            0o755,
        )],
    );
    let engine = engine(root.path());
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    assert_eq!(plan.plan.id, "unpakt-fixture-pkg");
    assert_eq!(plan.command.as_deref(), Some("unpakt-fixture-real.sh"));
    engine.discard(plan);
}

#[test]
fn remove_with_cancel_set_is_undone() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let cancel = Cancel::new();
    let mut engine = engine(root.path()).with_cancel(cancel.clone());
    let plan = engine
        .inspect(
            tool_tarball(src.path()).to_str().unwrap(),
            AddOpts::default(),
        )
        .unwrap();
    let id = engine.install(plan).unwrap().id;
    let installed = tree_snapshot(root.path());

    cancel.cancel();
    assert!(matches!(engine.remove(&id), Err(Error::Interrupted)));
    assert_eq!(tree_snapshot(root.path()), installed);
    assert!(engine.get(&id).is_ok(), "the app is still recorded");
}

fn recorder() -> (ProgressFn, Arc<Mutex<Vec<Progress>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let f: ProgressFn = Arc::new(move |p| sink.lock().unwrap().push(p));
    (f, events)
}

#[test]
fn inspect_reports_progress_in_order() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let bytes = std::fs::read(&tarball).unwrap();
    let n_bytes = bytes.len() as u64;
    forge.publish(
        "1.0.0",
        vec![("unpakt-fixture-tool-1.0.tar.gz".into(), bytes)],
    );
    let (recorder, events) = recorder();
    let engine = engine(root.path())
        .with_http(Http::new(&forge.api_url(), None).unwrap())
        .with_progress(recorder);

    engine
        .inspect("https://github.com/o/r", AddOpts::default())
        .unwrap();

    let events = events.lock().unwrap();
    assert_eq!(events.first(), Some(&Progress::Fetching));
    let downloads: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Progress::Downloading { done, total, .. } => Some((*done, *total)),
            _ => None,
        })
        .collect();
    assert!(!downloads.is_empty());
    assert!(downloads.windows(2).all(|w| w[0].0 <= w[1].0));
    assert_eq!(downloads.last().unwrap().0, n_bytes);
    assert_eq!(events.last(), Some(&Progress::Inspecting));
}

#[test]
fn install_reports_installing() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let (recorder, events) = recorder();
    let mut engine = engine(root.path()).with_progress(recorder);

    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();

    let events = events.lock().unwrap();
    let installing = events
        .iter()
        .filter(|e| **e == Progress::Installing)
        .count();
    assert_eq!(installing, 1);
    assert!(!events.contains(&Progress::Fetching));
}

#[test]
fn set_cancel_replaces_a_tripped_flag() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = tool_tarball(src.path());
    let tripped = Cancel::new();
    let mut engine = engine(root.path()).with_cancel(tripped.clone());
    tripped.cancel();
    engine.set_cancel(Cancel::new());

    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();
    assert_eq!(engine.list().unwrap().len(), 1);
}

#[test]
fn engine_is_send() {
    fn send<T: Send>() {}
    send::<Engine>();
}

mod package_gate {
    use super::common::{MockForge, deb_with_elf, electron_like};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use unpakt_core::compat::{HostLibs, Verdict};
    use unpakt_core::engine::{AddOpts, Engine};
    use unpakt_core::http::Http;
    use unpakt_core::manifest::Manifest;
    use unpakt_core::model::{Arch, FormatKind};
    use unpakt_core::{Error, Layout, host::Host};

    fn libs() -> HostLibs {
        HostLibs::from_parts(
            BTreeMap::from([("libc.so.6".to_string(), PathBuf::from("/lib/libc.so.6"))]),
            BTreeMap::from([(
                "libc.so.6".to_string(),
                BTreeSet::from(["GLIBC_2.34".to_string()]),
            )]),
            true,
        )
    }

    fn engine_on(root: &Path, host: Host, forge: Option<&MockForge>) -> Engine {
        let layout = Layout::under(root);
        let bin = OsString::from(layout.bin.clone());
        let engine = Engine::new(layout, host)
            .unwrap()
            .with_path_var(bin)
            .with_host_libs(libs());
        match forge {
            Some(f) => engine.with_http(Http::new(&f.api_url(), None).unwrap()),
            None => engine,
        }
    }

    fn engine(root: &Path) -> Engine {
        engine_on(root, Host::detect(), None)
    }

    fn option(root: &Path, id: &str, key: &str) -> Option<String> {
        Manifest::open(&Layout::under(root).db)
            .unwrap()
            .option(id, key)
            .unwrap()
    }

    fn missing_lib_deb(dir: &Path) -> PathBuf {
        deb_with_elf(dir, "1.0.0", &["libnotthere.so.9"], &[], false).1
    }

    #[test]
    fn risky_package_refused_without_override() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let deb = missing_lib_deb(src.path());
        let plan = engine
            .inspect(deb.to_str().unwrap(), AddOpts::default())
            .unwrap();
        assert!(matches!(plan.compat, Some(Verdict::Risky(_))));
        match engine.install(plan) {
            Err(Error::NeedsAcceptance(m)) => assert!(m.contains("libnotthere.so.9"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(engine.list().unwrap().is_empty());
    }

    #[test]
    fn risky_package_installs_with_override() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let deb = missing_lib_deb(src.path());
        let opts = AddOpts {
            allow_risky: true,
            ..AddOpts::default()
        };
        let plan = engine.inspect(deb.to_str().unwrap(), opts).unwrap();
        let id = engine.install(plan).unwrap().id;
        assert_eq!(
            option(root.path(), &id, "compat.accepted").as_deref(),
            Some("missing-library")
        );
    }

    #[test]
    fn needs_container_has_no_override() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let deb = deb_with_elf(
            src.path(),
            "1.0.0",
            &["libc.so.6"],
            &[("libc.so.6", "GLIBC_9.99")],
            false,
        )
        .1;
        let opts = AddOpts {
            allow_risky: true,
            ..AddOpts::default()
        };
        let plan = engine.inspect(deb.to_str().unwrap(), opts).unwrap();
        assert!(matches!(plan.compat, Some(Verdict::NeedsContainer(_))));
        assert!(matches!(engine.install(plan), Err(Error::Refused(_))));
        assert!(engine.list().unwrap().is_empty());
    }

    #[test]
    fn same_family_plan_carries_native_hint() {
        let src = tempfile::tempdir().unwrap();
        let deb = electron_like(src.path(), FormatKind::Deb);
        let host = |os: &str| Host {
            arch: Arch::current(),
            os_id: Some(os.to_string()),
            os_like: vec![],
            immutable_root: false,
            fuse2: true,
        };
        let root = tempfile::tempdir().unwrap();
        let ubuntu = engine_on(root.path(), host("ubuntu"), None)
            .inspect(deb.to_str().unwrap(), AddOpts::default())
            .unwrap();
        assert!(ubuntu.native_hint.unwrap().starts_with("sudo apt install"),);
        let root = tempfile::tempdir().unwrap();
        let arch = engine_on(root.path(), host("arch"), None)
            .inspect(deb.to_str().unwrap(), AddOpts::default())
            .unwrap();
        assert_eq!(arch.native_hint, None);
    }

    #[test]
    fn format_option_stored() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let deb = electron_like(src.path(), FormatKind::Deb);
        let opts = AddOpts {
            format: Some(FormatKind::Deb),
            ..AddOpts::default()
        };
        let plan = engine.inspect(deb.to_str().unwrap(), opts).unwrap();
        let id = engine.install(plan).unwrap().id;
        assert_eq!(option(root.path(), &id, "format").as_deref(), Some("deb"));
    }

    #[test]
    fn blocked_message_names_alternative() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let engine = engine_on(root.path(), Host::detect(), Some(&forge));
        let (name, path) = deb_with_elf(src.path(), "1.0.0", &["libnotthere.so.9"], &[], false);
        let portable = format!("foo-1.0-{}.AppImage", std::env::consts::ARCH);
        forge.publish(
            "1.0.0",
            vec![
                (name, std::fs::read(path).unwrap()),
                (portable.clone(), b"x".to_vec()),
            ],
        );
        let opts = AddOpts {
            format: Some(FormatKind::Deb),
            ..AddOpts::default()
        };
        let plan = engine.inspect("https://github.com/o/r", opts).unwrap();
        let alternative = plan.alternative.clone().unwrap();
        assert_eq!(alternative.asset, portable);
        assert_eq!(alternative.format, FormatKind::AppImage);
        let m = plan.blocked().unwrap();
        assert!(!m.contains("--"), "front-end flags leaked into {m}");
        assert!(matches!(plan.refusal(), Some(Error::NeedsAcceptance(_))));
        engine.discard(plan);
    }

    #[test]
    fn downloaded_package_hint_names_the_asset_not_the_cache() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let host = Host {
            arch: Arch::current(),
            os_id: Some("ubuntu".to_string()),
            os_like: vec![],
            immutable_root: false,
            fuse2: true,
        };
        let engine = engine_on(root.path(), host, Some(&forge));
        let (name, path) = deb_with_elf(src.path(), "1.0.0", &["libnotthere.so.9"], &[], false);
        forge.publish("1.0.0", vec![(name.clone(), std::fs::read(path).unwrap())]);
        let plan = engine
            .inspect("https://github.com/o/r", AddOpts::default())
            .unwrap();
        let hint = plan.native_hint.clone().unwrap();
        assert!(hint.contains(&name), "{hint}");
        assert!(hint.contains("sudo apt install ./"), "{hint}");
        assert!(!hint.contains("/.cache/"), "{hint}");
        engine.discard(plan);
    }

    #[test]
    fn unversioned_download_label_keeps_the_package_version() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let engine = engine_on(root.path(), Host::detect(), Some(&forge));
        let (_, path) = deb_with_elf(src.path(), "1.0.0", &[], &[], false);
        forge.publish(
            "1.0.0",
            vec![("foo.deb".into(), std::fs::read(path).unwrap())],
        );
        let plan = engine
            .inspect(&forge.download_url("foo.deb"), AddOpts::default())
            .unwrap();
        let (version, hash) = plan.plan.label.split_once('+').unwrap();
        assert_eq!(version, "1.0.0");
        assert_eq!(hash.len(), 12, "{}", plan.plan.label);
        engine.discard(plan);
    }

    #[test]
    fn up_to_date_app_ignores_a_changed_host() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (name, path) = deb_with_elf(
            src.path(),
            "1.0.0",
            &["libnotthere.so.9", "libc.so.6"],
            &[("libc.so.6", "GLIBC_9.99")],
            false,
        );
        forge.publish("1.0.0", vec![(name, std::fs::read(path).unwrap())]);
        let newer_libc = HostLibs::from_parts(
            BTreeMap::from([("libc.so.6".to_string(), PathBuf::from("/lib/libc.so.6"))]),
            BTreeMap::from([(
                "libc.so.6".to_string(),
                BTreeSet::from(["GLIBC_2.34".to_string(), "GLIBC_9.99".to_string()]),
            )]),
            true,
        );
        let layout = Layout::under(root.path());
        let mut first = Engine::new(layout.clone(), Host::detect())
            .unwrap()
            .with_path_var(OsString::from(layout.bin.clone()))
            .with_host_libs(newer_libc)
            .with_http(Http::new(&forge.api_url(), None).unwrap());
        let opts = AddOpts {
            allow_risky: true,
            ..AddOpts::default()
        };
        let plan = first.inspect("https://github.com/o/r", opts).unwrap();
        assert!(matches!(plan.compat, Some(Verdict::Risky(_))));
        let id = first.install(plan).unwrap().id;

        let mut second = engine_on(root.path(), Host::detect(), Some(&forge));
        assert_eq!(second.update(&id).unwrap(), None);
    }

    #[test]
    fn format_option_must_match_the_package() {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let engine = engine(root.path());
        let pkg = super::common::build_pacman(
            src.path(),
            "foo-1.0.tar.zst",
            &format!(
                "pkgname = foo\npkgver = 1.0-1\narch = {}\n",
                super::common::host_rpm_arch()
            ),
            None,
            &[super::common::E::File("opt/foo/foo", b"#!/bin/sh\n", 0o755)],
            super::common::Comp::Zst,
        );
        let opts = AddOpts {
            format: Some(FormatKind::Tarball),
            ..AddOpts::default()
        };
        let r = engine.inspect(pkg.to_str().unwrap(), opts);
        assert!(
            matches!(&r, Err(Error::Refused(m)) if m.contains("pacman")),
            "{:?}",
            r.map(|_| ())
        );
    }

    #[test]
    fn command_is_the_bin_link_name() {
        use super::common::{E, build_deb, build_elf, host_package_arch};
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let engine = engine(root.path());
        let elf = build_elf(&["libc.so.6"], None, &[], &[]);
        let control = format!(
            "Package: discord\nVersion: 1.0\nArchitecture: {}\nMaintainer: t <t@example.org>\n",
            host_package_arch()
        );
        let deb = build_deb(
            src.path(),
            "discord_1.0_pkg.deb",
            &control,
            &[],
            &[
                E::File("usr/share/discord/Discord", &elf, 0o755),
                E::Link("usr/bin/discord", "/usr/share/discord/Discord"),
            ],
        );
        let plan = engine
            .inspect(deb.to_str().unwrap(), AddOpts::default())
            .unwrap();
        assert_eq!(plan.command.as_deref(), Some("discord"));
    }
}

#[test]
fn sparse_files_in_a_tarball_are_installed_whole() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut data = [7u8; 512];
    data[..ELF.len()].copy_from_slice(ELF);
    let tarball = src.path().join("unpakt-fixture-sparse-1.0.tar");
    let size = 64 * 1024 * 1024;
    let tar = common::sparse_tar("top/bin/unpakt-fixture-sparse", &data, size);
    std::fs::write(&tarball, tar).unwrap();

    let mut engine = engine(root.path());
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    let id = engine.install(plan).unwrap().id;

    let installed = engine
        .layout()
        .apps
        .join(id)
        .join("current/bin/unpakt-fixture-sparse");
    let mut want = data.to_vec();
    want.resize(size as usize, 0);
    assert!(std::fs::read(&installed).unwrap() == want);
    // A few bytes of archive must not be able to fill the disk.
    let on_disk = std::os::unix::fs::MetadataExt::blocks(&std::fs::metadata(installed).unwrap());
    assert!(on_disk * 512 < size / 8, "{on_disk} blocks");
}

#[test]
fn a_pax_value_with_a_newline_does_not_block_the_install() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    let xattr: [(&str, &[u8]); 1] = [("SCHILY.xattr.user.x", b"a\nb\n")];
    builder.append_pax_extensions(xattr).unwrap();
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o755);
    header.set_size(ELF.len() as u64);
    builder
        .append_data(&mut header, "top/bin/unpakt-fixture-xattr", ELF)
        .unwrap();
    let tarball = src.path().join("unpakt-fixture-xattr-1.0.tar");
    std::fs::write(&tarball, builder.into_inner().unwrap()).unwrap();

    let mut engine = engine(root.path());
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();
}

#[test]
fn pax_sparse_files_are_refused_not_installed_garbled() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, sparse: bool| {
        if sparse {
            let keys: [(&str, &[u8]); 3] = [
                ("GNU.sparse.major", b"1"),
                ("GNU.sparse.minor", b"0"),
                ("GNU.sparse.name", b"top/data.bin"),
            ];
            builder.append_pax_extensions(keys).unwrap();
        }
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o755);
        header.set_size(ELF.len() as u64);
        builder.append_data(&mut header, path, ELF).unwrap();
    };
    add("top/bin/unpakt-fixture-pax", false);
    add("top/GNUSparseFile.0/data.bin", true);
    let tarball = src.path().join("unpakt-fixture-pax-1.0.tar");
    std::fs::write(&tarball, builder.into_inner().unwrap()).unwrap();

    let err = engine(root.path())
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .err();
    assert!(
        matches!(&err, Some(Error::Unsupported(m)) if m.contains("sparse") && m.contains("data.bin")),
        "{err:?}"
    );
}

fn check_of(engine: &Engine, id: &str) -> unpakt_core::engine::Check {
    let name = format!("app:{id}");
    engine
        .doctor()
        .into_iter()
        .find(|c| c.name == name)
        .unwrap()
}

fn install_tool(engine: &mut Engine, src: &Path) -> String {
    let tarball = tool_tarball(src);
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap().id
}

#[test]
fn remove_leaves_files_the_user_put_in_place_of_ours() {
    type Replace = fn(&Path);
    let script: Replace = |p| std::fs::write(p, "#!/bin/sh\necho mine\n").unwrap();
    let link: Replace = |p| std::os::unix::fs::symlink("/usr/bin/true", p).unwrap();
    let dir: Replace = |p| {
        std::fs::create_dir(p).unwrap();
        std::fs::write(p.join("keep"), "precious").unwrap();
    };
    let launcher: Replace = |p| {
        std::fs::write(
            p,
            "[Desktop Entry]\nType=Application\nName=Mine\nExec=mine\n",
        )
        .unwrap()
    };
    let bin = ".local/bin/unpakt-fixture-tool";
    let desktop = ".local/share/applications/unpakt-unpakt-fixture-tool.desktop";
    for (path, replace) in [
        (bin, script),
        (bin, link),
        (bin, dir),
        (desktop, launcher),
        (desktop, dir),
    ] {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let mut expected = tree_snapshot(root.path());
        let id = install_tool(&mut engine, src.path());

        let path = root.path().join(path);
        std::fs::remove_file(&path).unwrap();
        replace(&path);
        let check = check_of(&engine, &id);
        assert!(!check.ok);
        assert!(
            check.detail.contains(&path.display().to_string()) && check.detail.contains("replaced"),
            "{}",
            check.detail
        );

        let mine = tree_snapshot(root.path())
            .into_iter()
            .filter(|(p, _)| root.path().join(p).starts_with(&path));
        expected.extend(mine);
        engine.remove(&id).unwrap();
        assert!(engine.list().unwrap().is_empty());
        assert_eq!(tree_snapshot(root.path()), expected);
    }
}

/// A tarball with one program, `bin/<command>`.
fn single_command_tarball(dir: &Path, command: &str) -> PathBuf {
    build_tarball(
        dir,
        "unpakt-fixture-one-1.0.tar.gz",
        Comp::Gz,
        &[E::File(&format!("one/bin/{command}"), ELF, 0o755)],
    )
}

fn engine_on_path(root: &Path, path: &[&Path]) -> Engine {
    engine(root).with_path_var(std::env::join_paths(path).unwrap())
}

#[test]
fn hiding_a_system_command_is_shown_in_the_plan() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let bin = Layout::under(root.path()).bin;
    let system = root.path().join("system-bin");
    std::fs::create_dir(&system).unwrap();
    std::fs::write(system.join("unpakt-fixture-one"), "x").unwrap();
    let tarball = single_command_tarball(src.path(), "unpakt-fixture-one");
    let warnings = |engine: &Engine, opts: AddOpts| {
        engine
            .inspect(tarball.to_str().unwrap(), opts)
            .unwrap()
            .plan
            .payload
            .warnings
    };
    let named = |command: &str| AddOpts {
        command: Some(command.into()),
        ..AddOpts::default()
    };

    let mut engine = engine_on_path(root.path(), &[&bin, &system]);
    let hidden = system.join("unpakt-fixture-one");
    let shown = warnings(&engine, AddOpts::default());
    assert!(
        matches!(&shown[..], [w] if w.contains(&hidden.display().to_string())),
        "{shown:?}"
    );
    assert_eq!(warnings(&engine, named("unpakt-fixture-one")), shown);
    assert!(warnings(&engine, named("unpakt-fixture-two")).is_empty());
    let no_bin = AddOpts {
        no_bin: true,
        ..AddOpts::default()
    };
    assert!(warnings(&engine, no_bin).is_empty());

    // It is allowed, and not said again on every update.
    let plan = engine
        .inspect(tarball.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap();
    assert!(warnings(&engine, named("unpakt-fixture-one")).is_empty());

    // A directory before ours is the shadowing case, refused at install.
    let other = tempfile::tempdir().unwrap();
    let bin = Layout::under(other.path()).bin;
    let engine = engine_on_path(other.path(), &[&system, &bin]);
    assert!(warnings(&engine, AddOpts::default()).is_empty());
}

#[test]
fn a_package_cannot_take_a_sensitive_command_by_itself() {
    for command in [
        "sudo", "su", "doas", "pkexec", "ssh", "passwd", "login", "sftp", "gpg2", "pinentry",
    ] {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        // Refused whether or not this machine has the command.
        let mut engine = engine(root.path());
        let before = tree_snapshot(root.path());
        let tarball = single_command_tarball(src.path(), command);
        let input = tarball.to_str().unwrap();

        let plan = engine.inspect(input, AddOpts::default()).unwrap();
        let warnings = &plan.plan.payload.warnings;
        assert!(
            warnings.iter().any(|w| w.contains(&format!("`{command}`"))),
            "{warnings:?}"
        );
        assert!(plan.refusal().is_some());
        let err = engine.install(plan).unwrap_err().to_string();
        assert!(
            err.contains(&format!("`{command}`")) && err.contains("--command"),
            "{err}"
        );
        assert_eq!(tree_snapshot(root.path()), before);

        for opts in [
            AddOpts {
                force: true,
                ..AddOpts::default()
            },
            AddOpts {
                command: Some(command.into()),
                ..AddOpts::default()
            },
            AddOpts {
                no_bin: true,
                ..AddOpts::default()
            },
        ] {
            let plan = engine.inspect(input, opts).unwrap();
            assert!(plan.plan.payload.warnings.is_empty());
            let id = engine.install(plan).unwrap().id;
            engine.remove(&id).unwrap();
        }
    }
}

#[test]
fn doctor_reports_a_program_that_cannot_run() {
    use std::os::unix::fs::PermissionsExt;
    type Damage = fn(&Path);
    let gone: Damage = |p| std::fs::remove_file(p).unwrap();
    let empty: Damage = |p| std::fs::write(p, "").unwrap();
    let dir: Damage = |p| {
        std::fs::remove_file(p).unwrap();
        std::fs::create_dir(p).unwrap();
    };
    let dangling: Damage = |p| {
        std::fs::remove_file(p).unwrap();
        std::os::unix::fs::symlink("gone", p).unwrap();
    };
    let not_executable: Damage =
        |p| std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
    for (damage, problem) in [
        (gone, "is missing"),
        (empty, "is empty"),
        (dir, "is not a file"),
        (dangling, "is missing"),
        (not_executable, "is not executable"),
    ] {
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path());
        let id = install_tool(&mut engine, src.path());
        assert!(check_of(&engine, &id).ok);

        let program = engine
            .layout()
            .apps
            .join(&id)
            .join("current/bin/unpakt-fixture-tool");
        damage(&program);
        let check = check_of(&engine, &id);
        assert!(!check.ok, "{problem}: {}", check.detail);
        assert!(
            check
                .detail
                .contains(&format!("{} {problem}", program.display()))
                && check.detail.contains(&format!("`unpakt remove {id}`")),
            "{}",
            check.detail
        );
    }

    // A program reached through a link inside the app is fine.
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    let id = install_tool(&mut engine, src.path());
    let bin = engine.layout().apps.join(&id).join("current/bin");
    std::fs::rename(bin.join("unpakt-fixture-tool"), bin.join("real")).unwrap();
    std::os::unix::fs::symlink("real", bin.join("unpakt-fixture-tool")).unwrap();
    assert!(check_of(&engine, &id).ok);
}

/// `beacon-<version>.tar.gz` holding `beacon` and the program `extra`.
fn beacon(dir: &Path, version: &str, extra: &str) -> PathBuf {
    let elf = format!("\x7fELF-beacon-{version}");
    build_tarball(
        dir,
        &format!("beacon-{version}.tar.gz"),
        Comp::Gz,
        &[
            E::File("beacon/beacon", elf.as_bytes(), 0o755),
            E::File(&format!("beacon/{extra}"), b"\x7fELF-extra", 0o755),
        ],
    )
}

fn add(engine: &mut Engine, input: &Path, opts: AddOpts) -> unpakt_core::Result<AppRecord> {
    let plan = engine.inspect(input.to_str().unwrap(), opts)?;
    engine.install(plan)
}

#[test]
fn a_newer_local_file_replaces_the_installed_one() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    let bin = engine.layout().bin.clone();
    let running = |command: &str| std::fs::read(bin.join(command)).unwrap();

    let one = beacon(src.path(), "1.0", "tool");
    let named = AddOpts {
        command: Some("bc".into()),
        desktop: Some(true),
        ..AddOpts::default()
    };
    let plan = engine.inspect(one.to_str().unwrap(), named).unwrap();
    assert_eq!(plan.replaces, None);
    let id = engine.install(plan).unwrap().id;

    let two = beacon(src.path(), "2.0", "tool");
    let plan = engine
        .inspect(two.to_str().unwrap(), AddOpts::default())
        .unwrap();
    assert_eq!(
        plan.replaces_text().unwrap(),
        "1.0, which is kept for a rollback"
    );
    assert_eq!(plan.command.as_deref(), Some("bc"), "keeps the choices");
    assert!(plan.want_desktop);
    let app = engine.install(plan).unwrap();
    assert_eq!(
        (app.id.as_str(), app.current.as_str()),
        (id.as_str(), "2.0")
    );
    assert_eq!(
        app.source.location,
        two.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(running("bc"), b"\x7fELF-beacon-2.0");

    assert_eq!(engine.rollback(&id).unwrap(), "1.0");
    assert_eq!(running("bc"), b"\x7fELF-beacon-1.0");
    // The same version may be another build by now, so the file itself counts.
    let rebuilt = build_tarball(
        src.path(),
        "beacon-2.0.tar.gz",
        Comp::Gz,
        &[E::File("beacon/beacon", b"\x7fELF-rebuilt", 0o755)],
    );
    let app = add(&mut engine, &rebuilt, AddOpts::default()).unwrap();
    assert!(app.current.starts_with("2.0+"), "{}", app.current);
    assert_eq!(running("bc"), b"\x7fELF-rebuilt");
    // Going back and adding that very file again switches to it.
    let label = app.current;
    assert_eq!(engine.rollback(&id).unwrap(), "2.0");
    let app = add(&mut engine, &rebuilt, AddOpts::default()).unwrap();
    assert_eq!(app.current, label);
    assert_eq!(engine.get(&id).unwrap().1.len(), 3);
    // From 1.0 it is a jump over 2.0, and still back to where it came from.
    engine.rollback(&id).unwrap();
    assert_eq!(engine.rollback(&id).unwrap(), "1.0");
    add(&mut engine, &rebuilt, AddOpts::default()).unwrap();
    assert_eq!(engine.rollback(&id).unwrap(), "1.0");
    add(&mut engine, &rebuilt, AddOpts::default()).unwrap();

    // Choices made now win over the earlier ones.
    let renamed = AddOpts {
        command: Some("lamp".into()),
        desktop: Some(false),
        ..AddOpts::default()
    };
    let three = beacon(src.path(), "3.0", "tool");
    add(&mut engine, &three, renamed).unwrap();
    assert_eq!(running("lamp"), b"\x7fELF-beacon-3.0");
    assert!(!bin.join("bc").exists());
    assert!(check_of(&engine, &id).ok);

    engine.remove(&id).unwrap();
    assert!(!bin.join("lamp").exists());
}

#[test]
fn an_app_stays_without_a_command_when_its_file_is_replaced() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    let none = AddOpts {
        no_bin: true,
        ..AddOpts::default()
    };
    add(&mut engine, &beacon(src.path(), "1.0", "tool"), none).unwrap();
    let app = add(
        &mut engine,
        &beacon(src.path(), "2.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    assert_eq!((app.current.as_str(), app.command), ("2.0", None));
}

#[test]
fn a_replacement_cannot_take_the_command_of_another_app() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    add(
        &mut engine,
        &beacon(src.path(), "1.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    add(&mut engine, &tool_tarball(src.path()), AddOpts::default()).unwrap();
    let before = tree_snapshot(root.path());

    let greedy = AddOpts {
        command: Some("unpakt-fixture-tool".into()),
        ..AddOpts::default()
    };
    let err = add(&mut engine, &beacon(src.path(), "2.0", "tool"), greedy).unwrap_err();
    assert!(matches!(err, Error::CommandTaken { .. }), "{err:?}");
    assert_eq!(tree_snapshot(root.path()), before);
    assert_eq!(engine.get("beacon").unwrap().0.current, "1.0");
}

#[test]
fn a_plan_made_before_the_app_changed_is_not_installed() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    add(
        &mut engine,
        &beacon(src.path(), "1.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    let two = beacon(src.path(), "2.0", "tool");
    let stale = engine
        .inspect(two.to_str().unwrap(), AddOpts::default())
        .unwrap();
    add(
        &mut engine,
        &beacon(src.path(), "3.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    let err = engine.install(stale).unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("changed")),
        "{err:?}"
    );
    assert_eq!(engine.get("beacon").unwrap().0.current, "3.0");

    let stale = engine
        .inspect(two.to_str().unwrap(), AddOpts::default())
        .unwrap();
    engine.remove("beacon").unwrap();
    let err = engine.install(stale).unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("changed")),
        "{err:?}"
    );
}

#[test]
fn an_older_file_is_called_older() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    add(
        &mut engine,
        &beacon(src.path(), "2.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    let one = beacon(src.path(), "1.0", "tool");
    let plan = engine
        .inspect(one.to_str().unwrap(), AddOpts::default())
        .unwrap();
    assert_eq!(
        plan.replaces_text().unwrap(),
        "the newer version 2.0, which is kept for a rollback"
    );
}

#[test]
fn a_forced_command_moves_to_the_replacement() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    let one = beacon(src.path(), "1.0", "tool");
    add(&mut engine, &one, AddOpts::default()).unwrap();
    let other = add(&mut engine, &tool_tarball(src.path()), AddOpts::default()).unwrap();
    let forced = AddOpts {
        command: other.command.clone(),
        force: true,
        ..AddOpts::default()
    };
    let two = beacon(src.path(), "2.0", "tool");
    let app = add(&mut engine, &two, forced).unwrap();
    assert_eq!(app.command, other.command);
    assert_eq!(engine.get(&other.id).unwrap().0.command, None);
    assert!(check_of(&engine, &other.id).ok);
}

/// The chosen program may be gone, or the new format may have none to choose.
#[test]
fn a_kept_entry_gives_way_when_the_new_file_lacks_it() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path());
    let chosen = AddOpts {
        entry: Some("tool".into()),
        ..AddOpts::default()
    };
    let one = beacon(src.path(), "1.0", "tool");
    let id = add(&mut engine, &one, chosen).unwrap().id;
    let entry = |engine: &Engine| engine.get(&id).unwrap().1[0].entry.clone();

    add(
        &mut engine,
        &beacon(src.path(), "2.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    assert!(entry(&engine).ends_with("tool"));
    add(
        &mut engine,
        &beacon(src.path(), "3.0", "other"),
        AddOpts::default(),
    )
    .unwrap();
    assert!(entry(&engine).ends_with("beacon"));
    // It is forgotten, not only skipped.
    add(
        &mut engine,
        &beacon(src.path(), "4.0", "tool"),
        AddOpts::default(),
    )
    .unwrap();
    assert!(entry(&engine).ends_with("beacon"));
}

#[test]
fn a_rollback_to_an_appimage_still_starts_it_without_fuse() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let layout = Layout::under(root.path());
    let host = Host {
        fuse2: false,
        ..Host::detect()
    };
    let mut engine = Engine::new(layout.clone(), host)
        .unwrap()
        .with_path_var(layout.bin.clone().into());
    let image = build_appimage(
        src.path(),
        "beacon-1.0.AppImage",
        &[E::File("AppRun", b"\x7fELF-image", 0o755)],
    );
    let app = add(&mut engine, &image, AddOpts::default()).unwrap();
    let command = layout.bin.join(app.command.unwrap());
    let wrapper = std::fs::read_to_string(&command).unwrap();
    assert!(wrapper.contains("APPIMAGE_EXTRACT_AND_RUN"), "{wrapper}");

    let two = beacon(src.path(), "2.0", "tool");
    let app = add(&mut engine, &two, AddOpts::default()).unwrap();
    assert_eq!(
        (app.id.as_str(), app.format),
        ("beacon", FormatKind::Tarball)
    );
    engine.rollback("beacon").unwrap();
    assert_eq!(engine.get("beacon").unwrap().0.format, FormatKind::AppImage);
    assert_eq!(std::fs::read_to_string(&command).unwrap(), wrapper);
}

/// Whoever names one file has chosen already, so its name decides nothing.
#[test]
fn a_file_is_not_judged_by_the_words_in_its_name() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(Layout::under(root.path()), Host::detect()).unwrap();
    let inspect = |name: &str| {
        let program = E::File("app/tool", b"#!/bin/sh\n", 0o755);
        let built = build_tarball(src.path(), "built.tar.gz", Comp::Gz, &[program]);
        let file = src.path().join(name);
        std::fs::rename(built, &file).unwrap();
        engine.inspect(file.to_str().unwrap(), AddOpts::default())
    };
    let plan = inspect("android-studio-1.0.tar.gz").unwrap();
    assert_eq!(plan.plan.id, "android-studio");
    for name in ["windows-tools-debug.tgz", "download"] {
        assert!(inspect(name).is_ok(), "{name}");
    }
    let err = inspect("app-1.0-riscv64.tar.gz").unwrap_err();
    assert!(
        matches!(&err, Error::Unsupported(m) if m.contains("processor")),
        "{err:?}"
    );

    let opts = |pattern: &str| AddOpts {
        pattern: Some(pattern.into()),
        ..AddOpts::default()
    };
    let named = src.path().join("android-studio-1.0.tar.gz");
    let named = named.to_str().unwrap();
    assert!(engine.inspect(named, opts("studio")).is_ok());
    let err = engine.inspect(named, opts("stable")).unwrap_err();
    assert!(
        matches!(&err, Error::NotFound(m) if m.contains("--pattern")),
        "{err:?}"
    );

    // An AppImage for another processor, under a name that does not say so.
    let image = build_appimage(src.path(), "a.AppImage", &[]);
    let mut bytes = std::fs::read(image).unwrap();
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes());
    let foreign = src.path().join("latest");
    std::fs::write(&foreign, bytes).unwrap();
    let err = engine
        .inspect(foreign.to_str().unwrap(), AddOpts::default())
        .unwrap_err();
    assert!(
        matches!(&err, Error::Unsupported(m) if m.contains("processor")),
        "{err:?}"
    );

    let zip = src.path().join("app.zip");
    std::fs::write(&zip, b"PK\x03\x04rest").unwrap();
    let err = engine
        .inspect(zip.to_str().unwrap(), AddOpts::default())
        .unwrap_err();
    assert!(
        matches!(&err, Error::Unsupported(m) if m.contains("zip")),
        "{err:?}"
    );
}
