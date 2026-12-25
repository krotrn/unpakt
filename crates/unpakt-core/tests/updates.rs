mod common;

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use common::{Comp, E, MockForge, build_appimage, build_tarball, tree_snapshot};
use unpakt_core::cancel::Cancel;
use unpakt_core::engine::{AddOpts, Engine, KEEP_VERSIONS, UpdateInfo};
use unpakt_core::host::Host;
use unpakt_core::http::Http;
use unpakt_core::{Error, Layout};

const REPO: &str = "https://github.com/o/r";
const DESKTOP: &[u8] = b"[Desktop Entry]\nType=Application\nName=Unpakt Fixture Upd\nExec=AppRun %U\nIcon=unpakt-fixture-upd\nCategories=Utility;\n";

fn engine(root: &Path, forge: &MockForge) -> Engine {
    engine_with(root, forge, true)
}

fn engine_with(root: &Path, forge: &MockForge, fuse2: bool) -> Engine {
    let layout = Layout::under(root);
    let bin = OsString::from(layout.bin.clone());
    Engine::new(
        layout,
        Host {
            fuse2,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(bin)
    .with_http(Http::new(&forge.api_url(), None).unwrap())
}

/// Publishes an AppImage whose payload differs per `version`.
fn publish(forge: &MockForge, tmp: &Path, version: &str) -> Vec<u8> {
    let name = format!("Unpakt-Fixture-Upd-{version}.AppImage");
    let elf = format!("\x7fELF-fixture-{version}");
    let path = build_appimage(
        tmp,
        &name,
        &[
            E::File("AppRun", elf.as_bytes(), 0o755),
            E::File("unpakt-fixture-upd.desktop", DESKTOP, 0o644),
        ],
    );
    let bytes = std::fs::read(path).unwrap();
    forge.publish(version, vec![(name, bytes.clone())]);
    bytes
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

fn install_latest(engine: &mut Engine) -> String {
    let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
    engine.install(plan).unwrap().id
}

fn exec_of(layout: &Layout, id: &str) -> String {
    let text =
        std::fs::read_to_string(layout.applications.join(format!("unpakt-{id}.desktop"))).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("Exec="))
        .unwrap()
        .to_string()
}

fn download_dirs(layout: &Layout) -> usize {
    std::fs::read_dir(layout.cache.join("downloads"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn host_without_fuse_installs_a_wrapper_script() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine_with(root.path(), &forge, false);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);

    let entry = layout.bin.join(&id);
    assert!(
        !std::fs::symlink_metadata(&entry).unwrap().is_symlink(),
        "no-FUSE hosts get a wrapper, not a link"
    );
    let script = std::fs::read_to_string(&entry).unwrap();
    assert!(
        script.contains("exec env APPIMAGE_EXTRACT_AND_RUN=1 "),
        "{script}"
    );
    assert!(
        exec_of(&layout, &id).starts_with("env APPIMAGE_EXTRACT_AND_RUN=1 "),
        "{}",
        exec_of(&layout, &id)
    );
}

#[test]
fn launcher_actions_still_run_the_app_after_a_rollback_without_fuse() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let publish = |version: &str| {
        let name = format!("Unpakt-Fixture-Act-{version}.AppImage");
        let elf = format!("\x7fELF-fixture-{version}");
        let desktop = b"[Desktop Entry]\nType=Application\nName=Unpakt Fixture Act\nExec=AppRun %U\nActions=new;\n\n[Desktop Action new]\nName=New Window\nExec=AppRun --new-window %U\n";
        let path = build_appimage(
            src.path(),
            &name,
            &[
                E::File("AppRun", elf.as_bytes(), 0o755),
                E::File("unpakt-fixture-act.desktop", desktop, 0o644),
            ],
        );
        forge.publish(version, vec![(name, std::fs::read(path).unwrap())]);
    };
    let action = |engine: &Engine, id: &str| {
        let file = engine
            .layout()
            .applications
            .join(format!("unpakt-{id}.desktop"));
        let text = std::fs::read_to_string(file).unwrap();
        text.lines()
            .rfind(|l| l.starts_with("Exec="))
            .unwrap()
            .to_string()
    };

    let mut engine = engine_with(root.path(), &forge, false);
    publish("1.0.0");
    let id = install_latest(&mut engine);
    let app = engine.layout().apps.join(&id).join("current");
    let direct = format!("{}/{id}.AppImage --new-window %U", app.display());
    let extracting = format!("Exec=env APPIMAGE_EXTRACT_AND_RUN=1 {direct}");
    assert_eq!(action(&engine, &id), extracting);

    publish("2.0.0");
    engine.update(&id).unwrap();
    engine.rollback(&id).unwrap();
    assert_eq!(action(&engine, &id), extracting);

    // FUSE 2 was installed since: the next switch runs the AppImage directly.
    drop(engine);
    let mut engine = engine_with(root.path(), &forge, true);
    engine.update(&id).unwrap();
    assert_eq!(action(&engine, &id), format!("Exec={direct}"));
}

#[test]
fn a_version_is_started_with_its_own_arguments() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let publish = |version: &str, exec: &str| {
        let name = format!("Unpakt-Fixture-Arg-{version}.AppImage");
        let elf = format!("\x7fELF-fixture-{version}");
        let desktop =
            format!("[Desktop Entry]\nType=Application\nName=Unpakt Fixture Arg\nExec={exec}\n");
        let path = build_appimage(
            src.path(),
            &name,
            &[
                E::File("AppRun", elf.as_bytes(), 0o755),
                E::File("unpakt-fixture-arg.desktop", desktop.as_bytes(), 0o644),
            ],
        );
        forge.publish(version, vec![(name, std::fs::read(path).unwrap())]);
    };
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();
    publish("1.0.0", "AppRun --old %U");
    let id = install_latest(&mut engine);
    publish("2.0.0", "env NEW=1 AppRun gui --new %U");
    engine.update(&id).unwrap();
    let app = layout.apps.join(&id).join("current");
    let app = format!("{}/{id}.AppImage", app.display());
    assert_eq!(
        exec_of(&layout, &id),
        format!("env NEW=1 {app} gui --new %U")
    );

    engine.rollback(&id).unwrap();
    assert_eq!(exec_of(&layout, &id), format!("{app} --old %U"));
    // Forward again, to the version that is still installed.
    engine.update(&id).unwrap();
    assert_eq!(
        exec_of(&layout, &id),
        format!("env NEW=1 {app} gui --new %U")
    );

    // Installed by an unpakt that did not keep the launcher of each version:
    // the one in place may belong to the other version.
    let db = rusqlite::Connection::open(&layout.db).unwrap();
    db.execute("DELETE FROM options WHERE key LIKE 'launcher:%'", [])
        .unwrap();
    engine.rollback(&id).unwrap();
    assert_eq!(exec_of(&layout, &id), format!("{app} %U"));
}

#[test]
fn update_check_update_rollback() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    let v1_bytes = publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert!(engine.check_updates(Some(&id)).unwrap().updates.is_empty());
    assert_eq!(engine.update(&id).unwrap(), None);

    publish(&forge, src.path(), "2.0.0");
    assert_eq!(
        engine.check_updates(None).unwrap().updates,
        vec![UpdateInfo {
            id: id.clone(),
            current: "1.0.0".into(),
            latest: "2.0.0".into(),
        }]
    );

    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, "2.0.0");
    assert_eq!(versions.len(), 2);
    let desktop = layout.applications.join(format!("unpakt-{id}.desktop"));
    validate(&desktop);
    assert!(exec_of(&layout, &id).contains("apps"));
    assert!(
        layout
            .apps
            .join(&id)
            .join("current")
            .join(format!("{id}.AppImage"))
            .is_file()
    );
    assert_eq!(
        std::fs::read_link(layout.apps.join(&id).join("current")).unwrap(),
        Path::new("2.0.0")
    );
    assert!(std::fs::metadata(layout.bin.join(&id)).is_ok());
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert_eq!(download_dirs(&layout), 0, "downloads are cleaned up");

    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, "1.0.0");
    assert_eq!(versions.len(), 2, "rollback deletes nothing");
    assert!(layout.apps.join(&id).join("2.0.0").is_dir());
    assert!(std::fs::metadata(layout.bin.join(&id)).is_ok());
    validate(&desktop);
    assert!(exec_of(&layout, &id).contains("%U"));
    assert!(
        engine
            .doctor()
            .iter()
            .all(|c| c.ok || c.name != format!("app:{id}"))
    );

    assert_eq!(
        std::fs::read_link(layout.apps.join(&id).join("current")).unwrap(),
        Path::new("1.0.0")
    );
    assert_eq!(std::fs::read(layout.bin.join(&id)).unwrap(), v1_bytes);
    let (_, _, recorded) = engine.get(&id).unwrap();
    let mut on_disk: Vec<_> = [&layout.bin, &layout.applications]
        .into_iter()
        .flat_map(|d| std::fs::read_dir(d).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .contains(id.as_str())
        })
        .collect();
    on_disk.sort();
    let mut recorded: Vec<_> = recorded.into_iter().map(|f| f.path).collect();
    recorded.sort();
    assert_eq!(recorded, on_disk);

    assert!(matches!(engine.rollback(&id), Err(Error::NotFound(_))));
}

#[test]
fn update_after_rollback_switches_back_without_downloading() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    publish(&forge, src.path(), "2.0.0");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");

    let asset = "/dl/Unpakt-Fixture-Upd-2.0.0.AppImage";
    let downloads = forge.request_count(asset);
    let found = engine.check_updates(None).unwrap().updates;
    assert_eq!(
        found,
        vec![UpdateInfo {
            id: id.clone(),
            current: "1.0.0".into(),
            latest: "2.0.0".into(),
        }]
    );
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(
        forge.request_count(asset),
        downloads,
        "nothing is fetched again"
    );
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, "2.0.0");
    assert_eq!(versions.len(), 2);
    assert_eq!(
        std::fs::read_link(layout.apps.join(&id).join("current")).unwrap(),
        Path::new("2.0.0")
    );
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert_eq!(engine.update(&id).unwrap(), None);
    assert_eq!(download_dirs(&layout), 0);
}

#[test]
fn keeps_three_versions() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    for v in ["2.0.0", "3.0.0", "4.0.0"] {
        publish(&forge, src.path(), v);
        assert_eq!(engine.update(&id).unwrap(), Some(v.into()));
    }
    let (app, versions, files) = engine.get(&id).unwrap();
    assert_eq!(KEEP_VERSIONS, 3);
    let labels: Vec<_> = versions.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(labels, ["4.0.0", "3.0.0", "2.0.0"]);
    assert_eq!(app.current, "4.0.0");
    assert!(!layout.apps.join(&id).join("1.0.0").exists());
    assert!(layout.apps.join(&id).join("2.0.0").is_dir());
    assert!(
        files
            .iter()
            .all(|f| std::fs::symlink_metadata(&f.path).is_ok())
    );
    let leftovers: Vec<_> = std::fs::read_dir(layout.apps.join(&id))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn prune_keeps_the_version_that_was_in_use() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    publish(&forge, src.path(), "2.0.0");
    engine.update(&id).unwrap();
    publish(&forge, src.path(), "3.0.0");
    engine.update(&id).unwrap();
    engine.rollback(&id).unwrap();
    engine.rollback(&id).unwrap();
    assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");

    publish(&forge, src.path(), "4.0.0");
    engine.update(&id).unwrap();
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, "4.0.0");
    let labels: Vec<_> = versions.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(labels, ["4.0.0", "3.0.0", "1.0.0"]);
    assert_eq!(versions.len(), KEEP_VERSIONS);
    assert!(!layout.apps.join(&id).join("2.0.0").exists());
    for v in &versions {
        assert!(layout.apps.join(&id).join(&v.label).is_dir(), "{}", v.label);
    }
    assert!(
        layout
            .apps
            .join(&id)
            .join("current")
            .join(format!("{id}.AppImage"))
            .is_file()
    );
}

#[test]
fn truncated_download_leaves_current_intact() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    let before = tree_snapshot(root.path());

    publish(&forge, src.path(), "2.0.0");
    forge.set_truncate(true);
    assert!(engine.update(&id).is_err());

    assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");
    assert_eq!(engine.get(&id).unwrap().1.len(), 1);
    assert_eq!(tree_snapshot(root.path()), before);
    assert_eq!(download_dirs(&layout), 0);

    forge.set_truncate(false);
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
}

#[test]
fn failed_install_step_restores_everything() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    // A stray file with the new label (never cleared as a stale version
    // directory) makes the backend refuse.
    std::fs::write(layout.apps.join(&id).join("2.0.0"), "stray").unwrap();
    let before = tree_snapshot(root.path());

    publish(&forge, src.path(), "2.0.0");
    assert!(matches!(engine.update(&id), Err(Error::Conflict(_))));
    assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");
    assert_eq!(tree_snapshot(root.path()), before);
    assert_eq!(download_dirs(&layout), 0);
}

#[test]
fn direct_url_marker_change_triggers_update() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);

    let name = "Unpakt-Fixture-Dir.AppImage";
    let build = |content: &str| {
        let path = build_appimage(
            src.path(),
            name,
            &[
                E::File("AppRun", content.as_bytes(), 0o755),
                E::File("unpakt-fixture-upd.desktop", DESKTOP, 0o644),
            ],
        );
        std::fs::read(path).unwrap()
    };
    forge.publish("-", vec![(name.into(), build("\x7fELF-one"))]);
    let url = forge.download_url(name);
    let plan = engine.inspect(&url, AddOpts::default()).unwrap();
    let id = engine.install(plan).unwrap().id;
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert_eq!(engine.update(&id).unwrap(), None);

    forge.publish("-", vec![(name.into(), build("\x7fELF-two"))]);
    let found = engine.check_updates(None).unwrap().updates;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, id);
    let label = engine.update(&id).unwrap().expect("a new version");
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, label);
    assert_eq!(versions.len(), 2);
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
}

/// An AppImage served as `name`, whose program is `content`.
fn publish_direct(forge: &MockForge, tmp: &Path, name: &str, content: &str) -> Vec<u8> {
    let path = build_appimage(
        tmp,
        name,
        &[
            E::File("AppRun", content.as_bytes(), 0o755),
            E::File("unpakt-fixture-upd.desktop", DESKTOP, 0o644),
        ],
    );
    let bytes = std::fs::read(path).unwrap();
    forge.publish("-", vec![(name.into(), bytes.clone())]);
    bytes
}

#[test]
fn direct_url_rebuilt_under_the_same_version_is_installed() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Dir-1.2.AppImage";
    publish_direct(&forge, src.path(), name, "one");
    let plan = engine
        .inspect(&forge.download_url(name), AddOpts::default())
        .unwrap();
    let id = engine.install(plan).unwrap().id;
    assert_eq!(engine.get(&id).unwrap().0.current, "1.2");
    let program = engine
        .layout()
        .apps
        .join(&id)
        .join("current")
        .join(format!("{id}.AppImage"));

    let second = publish_direct(&forge, src.path(), name, "two");
    assert_eq!(engine.check_updates(None).unwrap().updates.len(), 1);
    let label = engine.update(&id).unwrap().expect("the rebuild");
    assert!(label.starts_with("1.2+"), "{label}");
    assert_eq!(std::fs::read(&program).unwrap(), second);
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert_eq!(engine.update(&id).unwrap(), None);

    // After a rollback the installed rebuild is switched to, not downloaded.
    assert_eq!(engine.rollback(&id).unwrap(), "1.2");
    let path = format!("/dl/{name}");
    let before = forge.request_count(&path);
    assert_eq!(engine.update(&id).unwrap(), Some(label.clone()));
    assert_eq!(forge.request_count(&path), before + 1, "only a HEAD");
    assert_eq!(std::fs::read(&program).unwrap(), second);
    assert!(engine.check_updates(None).unwrap().updates.is_empty());

    // The next rebuild is a new version, not the old `1.2`.
    let third = publish_direct(&forge, src.path(), name, "three");
    let next = engine.update(&id).unwrap().expect("another rebuild");
    assert!(next.starts_with("1.2+") && next != label, "{next}");
    assert_eq!(std::fs::read(&program).unwrap(), third);
    assert_eq!(engine.get(&id).unwrap().1.len(), 3);

    // With the plain `1.2` pruned, unchanged content is still no update.
    publish_direct(&forge, src.path(), name, "four");
    let last = engine.update(&id).unwrap().expect("a third rebuild");
    let kept = engine.get(&id).unwrap().1;
    assert!(kept.iter().all(|v| v.label != "1.2"), "{kept:?}");
    assert_eq!(engine.update(&id).unwrap(), None);
    assert_eq!(engine.get(&id).unwrap().0.current, last);
}

#[test]
fn direct_url_that_gains_a_marker_is_not_assumed_unchanged() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Late-1.2.AppImage";
    publish_direct(&forge, src.path(), name, "one");
    forge.set_head_status(405);
    let plan = engine
        .inspect(&forge.download_url(name), AddOpts::default())
        .unwrap();
    let id = engine.install(plan).unwrap().id;

    publish_direct(&forge, src.path(), name, "two");
    forge.clear_head_status();
    let label = engine.update(&id).unwrap().expect("the rebuild");
    assert!(label.starts_with("1.2+"), "{label}");
    assert_eq!(engine.update(&id).unwrap(), None);
}

/// Installs `name` from its direct URL and returns the app id.
fn install_direct(engine: &mut Engine, forge: &MockForge, name: &str) -> String {
    let plan = engine
        .inspect(&forge.download_url(name), AddOpts::default())
        .unwrap();
    engine.install(plan).unwrap().id
}

#[test]
fn update_after_rolling_back_to_a_version_without_a_marker_switches_back() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Nul-1.2.AppImage";
    publish_direct(&forge, src.path(), name, "one");
    let id = install_direct(&mut engine, &forge, name);
    publish_direct(&forge, src.path(), name, "two");
    let label = engine.update(&id).unwrap().expect("the rebuild");
    let db = rusqlite::Connection::open(&engine.layout().db).unwrap();
    db.execute("UPDATE versions SET marker = NULL WHERE label = '1.2'", [])
        .unwrap();
    drop(db);

    assert_eq!(engine.rollback(&id).unwrap(), "1.2");
    assert_eq!(engine.update(&id).unwrap(), Some(label));
}

#[test]
fn direct_url_update_without_a_head_answer_keeps_a_marker() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Head-1.2.AppImage";
    publish_direct(&forge, src.path(), name, "one");
    let id = install_direct(&mut engine, &forge, name);
    publish_direct(&forge, src.path(), name, "two");
    engine.update(&id).unwrap().expect("the rebuild");

    publish_direct(&forge, src.path(), name, "three");
    forge.set_head_status(500);
    engine.update(&id).unwrap().expect("another rebuild");
    forge.clear_head_status();
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    publish_direct(&forge, src.path(), name, "four");
    assert_eq!(engine.check_updates(None).unwrap().updates.len(), 1);
}

#[test]
fn direct_url_still_serving_the_old_file_stays_an_update() {
    for name in [
        "Unpakt-Fixture-Cdn.AppImage",
        "Unpakt-Fixture-Cdn-1.2.AppImage",
    ] {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        publish_direct(&forge, src.path(), name, "one");
        let id = install_direct(&mut engine, &forge, name);

        forge.set_head_etag(Some("new"));
        assert_eq!(engine.update(&id).unwrap(), None, "{name}");
        assert_eq!(engine.get(&id).unwrap().1.len(), 1, "{name}");
        assert_eq!(engine.check_updates(None).unwrap().updates.len(), 1);

        publish_direct(&forge, src.path(), name, "two");
        forge.set_etag("new");
        engine.update(&id).unwrap().expect("the new file");
        assert!(engine.check_updates(None).unwrap().updates.is_empty());
    }
}

#[test]
fn direct_url_serving_the_same_content_under_a_new_marker_settles() {
    for (name, installs) in [
        ("Unpakt-Fixture-Same.AppImage", 1),
        // Which content `1.2` holds is not recorded, so it is installed once more.
        ("Unpakt-Fixture-Same-1.2.AppImage", 2),
    ] {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        publish_direct(&forge, src.path(), name, "same");
        let plan = engine
            .inspect(&forge.download_url(name), AddOpts::default())
            .unwrap();
        let id = engine.install(plan).unwrap().id;
        for etag in ["redeploy-1", "redeploy-2", "redeploy-3"] {
            forge.set_etag(etag);
            assert_eq!(engine.check_updates(None).unwrap().updates.len(), 1);
            engine.update(&id).unwrap();
            assert!(
                engine.check_updates(None).unwrap().updates.is_empty(),
                "{name} {etag}"
            );
        }
        assert_eq!(engine.get(&id).unwrap().1.len(), installs, "{name}");
    }
}

#[test]
fn direct_url_without_marker_reports_nothing() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);

    let name = "Unpakt-Fixture-Nomark.AppImage";
    let path = build_appimage(
        src.path(),
        name,
        &[
            E::File("AppRun", b"\x7fELF-a", 0o755),
            E::File("unpakt-fixture-upd.desktop", DESKTOP, 0o644),
        ],
    );
    forge.publish("-", vec![(name.into(), std::fs::read(path).unwrap())]);
    let plan = engine
        .inspect(&forge.download_url(name), AddOpts::default())
        .unwrap();
    let id = engine.install(plan).unwrap().id;
    forge.set_head_status(405);
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    // The content is unchanged, so the label already exists.
    assert_eq!(engine.update(&id).unwrap(), None);
}

#[test]
fn local_file_apps_are_skipped() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let path = build_appimage(
        src.path(),
        "Unpakt-Fixture-Local-1.0.AppImage",
        &[E::File("AppRun", b"\x7fELF-l", 0o755)],
    );
    let plan = engine
        .inspect(path.to_str().unwrap(), AddOpts::default())
        .unwrap();
    let id = engine.install(plan).unwrap().id;
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert!(matches!(engine.update(&id), Err(Error::Unsupported(_))));
    assert!(path.is_file(), "a local source file is never deleted");
}

#[test]
fn older_latest_release_is_not_a_downgrade() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "2.0.0");
    let id = install_latest(&mut engine);
    publish(&forge, src.path(), "1.5.0");
    assert!(engine.check_updates(None).unwrap().updates.is_empty());
    assert_eq!(engine.update(&id).unwrap(), None);
    let (app, versions, _) = engine.get(&id).unwrap();
    assert_eq!(app.current, "2.0.0");
    assert_eq!(versions.len(), 1);
    assert_eq!(download_dirs(&layout), 0);
}

#[test]
fn failed_check_is_reported_not_up_to_date() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine(root.path(), &forge));

    // Nothing listens on this API address.
    let layout = Layout::under(root.path());
    let bin = OsString::from(layout.bin.clone());
    let broken = Engine::new(
        layout,
        Host {
            fuse2: true,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(bin)
    .with_http(Http::new("http://127.0.0.1:1", None).unwrap());
    for which in [None, Some(id.as_str())] {
        let check = broken.check_updates(which).unwrap();
        assert!(check.updates.is_empty());
        assert_eq!(check.failed.len(), 1);
        assert_eq!(check.failed[0].0, id);
    }
}

#[test]
fn direct_url_that_cannot_be_checked_is_a_failed_check() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Gone.AppImage";
    publish_direct(&forge, src.path(), name, "one");
    let id = install_direct(&mut engine, &forge, name);

    for status in [404, 410, 500, 503] {
        forge.set_head_status(status);
        for which in [None, Some(id.as_str())] {
            let check = engine.check_updates(which).unwrap();
            assert!(check.updates.is_empty(), "{status}");
            let [(failed, reason)] = &check.failed[..] else {
                panic!("{status}: {:?}", check.failed);
            };
            assert_eq!(*failed, id);
            assert!(reason.to_string().contains(&status.to_string()), "{reason}");
        }
    }
    for status in [403, 405, 501] {
        forge.set_head_status(status);
        let check = engine.check_updates(None).unwrap();
        assert!(check.failed.is_empty(), "{status}: {:?}", check.failed);
    }

    // Nothing listens on the port once the forge is gone.
    drop(forge);
    let check = engine.check_updates(None).unwrap();
    assert_eq!(check.failed.len(), 1);
    assert_eq!(check.failed[0].0, id);
}

#[test]
fn a_failed_check_does_not_hide_the_updates_of_other_apps() {
    let gone = MockForge::start();
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let name = "Unpakt-Fixture-Gone.AppImage";
    publish_direct(&gone, src.path(), name, "one");
    let opts = AddOpts {
        id: Some("gone".into()),
        no_bin: true,
        ..AddOpts::default()
    };
    let plan = engine.inspect(&gone.download_url(name), opts).unwrap();
    let broken = engine.install(plan).unwrap().id;
    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    publish(&forge, src.path(), "2.0.0");
    drop(gone);

    let check = engine.check_updates(None).unwrap();
    assert_eq!(check.failed.len(), 1);
    assert_eq!(check.failed[0].0, broken);
    assert_eq!(check.updates.len(), 1);
    assert_eq!(check.updates[0].id, id);
}

fn publish_tool(forge: &MockForge, tmp: &Path, version: &str, body: &[u8]) {
    let name = format!("unpakt-fixture-sw-{version}.tar.gz");
    let path = build_tarball(
        tmp,
        &name,
        Comp::Gz,
        &[E::File(
            "unpakt-fixture-sw/bin/unpakt-fixture-sw",
            body,
            0o755,
        )],
    );
    forge.publish(version, vec![(name, std::fs::read(path).unwrap())]);
}

#[test]
fn rollback_restores_script_wrapper_and_update_restores_symlink() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish_tool(&forge, src.path(), "1.0.0", b"#!/bin/sh\necho one\n");
    let id = install_latest(&mut engine);
    let command = layout.bin.join("unpakt-fixture-sw");
    let is_link = |p: &Path| std::fs::symlink_metadata(p).unwrap().is_symlink();
    assert!(!is_link(&command), "a script gets a wrapper");

    publish_tool(&forge, src.path(), "2.0.0", b"\x7fELF-fixture-two");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert!(is_link(&command), "an ELF entry is linked");
    assert_eq!(
        std::fs::read(&command).unwrap(),
        b"\x7fELF-fixture-two".to_vec()
    );

    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");
    assert!(!is_link(&command));
    let mode = std::fs::metadata(&command).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o755);
    let text = std::fs::read_to_string(&command).unwrap();
    let through_current = layout.apps.join(&id).join("current");
    assert!(
        text.contains(&format!("exec '{}/", through_current.display())),
        "{text}"
    );
    assert!(text.contains("bin/unpakt-fixture-sw"), "{text}");
    assert!(
        std::fs::read_to_string(through_current.join("bin/unpakt-fixture-sw"))
            .unwrap()
            .contains("echo one")
    );
}

#[test]
fn forced_shadowed_command_survives_update_and_rollback() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let layout = Layout::under(root.path());
    let other = root.path().join("other-bin");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("unpakt-fixture-upd"), "system tool").unwrap();
    let path_var = std::env::join_paths([&other, &layout.bin]).unwrap();
    let mut engine = Engine::new(
        layout.clone(),
        Host {
            fuse2: true,
            ..Host::detect()
        },
    )
    .unwrap()
    .with_path_var(path_var)
    .with_http(Http::new(&forge.api_url(), None).unwrap());

    publish(&forge, src.path(), "1.0.0");
    let plain = engine.inspect(REPO, AddOpts::default()).unwrap();
    assert!(matches!(engine.install(plain), Err(Error::Shadowed { .. })));
    let forced = AddOpts {
        force: true,
        ..AddOpts::default()
    };
    let plan = engine.inspect(REPO, forced).unwrap();
    let id = engine.install(plan).unwrap().id;

    publish(&forge, src.path(), "2.0.0");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");
    assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");
}

fn png(width: u32) -> Vec<u8> {
    let mut data = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
    data.extend_from_slice(b"IHDR");
    data.extend_from_slice(&width.to_be_bytes());
    data.extend_from_slice(&width.to_be_bytes());
    data
}

fn publish_with_icon(forge: &MockForge, tmp: &Path, version: &str, icon: Option<&[u8]>) {
    let name = format!("Unpakt-Fixture-Upd-{version}.AppImage");
    let elf = format!("\x7fELF-fixture-{version}");
    let mut files = vec![
        E::File("AppRun", elf.as_bytes(), 0o755),
        E::File("unpakt-fixture-upd.desktop", DESKTOP, 0o644),
    ];
    if let Some(icon) = icon {
        files.push(E::File("unpakt-fixture-upd.png", icon, 0o644));
    }
    let path = build_appimage(tmp, &name, &files);
    forge.publish(version, vec![(name, std::fs::read(path).unwrap())]);
}

fn icon_files(layout: &Layout) -> Vec<String> {
    tree_snapshot(&layout.icons)
        .into_iter()
        .filter(|(_, v)| v.starts_with("file:"))
        .map(|(p, _)| p.display().to_string())
        .collect()
}

#[test]
fn update_drops_files_the_new_version_no_longer_ships() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();
    // Downloads create the cache dir, which stays behind by design.
    std::fs::create_dir_all(&layout.cache).unwrap();
    let baseline = tree_snapshot(root.path());

    publish_with_icon(&forge, src.path(), "1.0.0", Some(&png(16)));
    let id = install_latest(&mut engine);
    assert_eq!(icon_files(&layout).len(), 1);

    publish_with_icon(&forge, src.path(), "2.0.0", Some(&png(256)));
    engine.update(&id).unwrap();
    let icons = icon_files(&layout);
    assert_eq!(icons.len(), 1, "{icons:?}");
    assert!(icons[0].contains("256x256"), "{icons:?}");
    assert!(!layout.icons.join("16x16").exists());
    let recorded = engine.get(&id).unwrap().2;
    assert!(
        recorded
            .iter()
            .all(|f| std::fs::symlink_metadata(&f.path).is_ok())
    );

    publish_with_icon(&forge, src.path(), "3.0.0", None);
    engine.update(&id).unwrap();
    assert!(icon_files(&layout).is_empty(), "{:?}", icon_files(&layout));
    assert!(!layout.icons.join("256x256").exists());

    engine.remove(&id).unwrap();
    assert_eq!(tree_snapshot(root.path()), baseline);
}

#[test]
fn rollback_with_cancel_set_is_undone() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let cancel = Cancel::new();
    let mut engine = engine(root.path(), &forge).with_cancel(cancel.clone());

    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    publish(&forge, src.path(), "2.0.0");
    engine.update(&id).unwrap();
    let before = tree_snapshot(root.path());

    cancel.cancel();
    assert!(matches!(engine.rollback(&id), Err(Error::Interrupted)));
    assert_eq!(tree_snapshot(root.path()), before);
    assert_eq!(engine.get(&id).unwrap().0.current, "2.0.0");
}

fn name_of(layout: &Layout, id: &str) -> String {
    let text =
        std::fs::read_to_string(layout.applications.join(format!("unpakt-{id}.desktop"))).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("Name="))
        .unwrap()
        .to_string()
}

#[test]
fn id_suffix_survives_rollback_and_reactivation_once() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();

    publish(&forge, src.path(), "1.0.0");
    let opts = AddOpts {
        id: Some("fixture-alt".into()),
        ..AddOpts::default()
    };
    let plan = engine.inspect(REPO, opts).unwrap();
    let id = engine.install(plan).unwrap().id;
    let want = "Unpakt Fixture Upd (fixture-alt)";
    assert_eq!(name_of(&layout, &id), want);

    publish(&forge, src.path(), "2.0.0");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(name_of(&layout, &id), want);
    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");
    assert_eq!(name_of(&layout, &id), want);
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(name_of(&layout, &id), want);
    validate(&layout.applications.join(format!("unpakt-{id}.desktop")));
}

mod package_updates {
    use super::common::{Comp, E, MockForge, build_appimage, build_tarball, deb_with_elf};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use unpakt_core::compat::HostLibs;
    use unpakt_core::engine::{AddOpts, Engine};
    use unpakt_core::http::Http;
    use unpakt_core::manifest::Manifest;
    use unpakt_core::model::FormatKind;
    use unpakt_core::{Error, Layout, host::Host};

    const REPO: &str = "https://github.com/o/r";

    fn engine(root: &Path, forge: &MockForge) -> Engine {
        let layout = Layout::under(root);
        let bin = OsString::from(layout.bin.clone());
        let libs = HostLibs::from_parts(
            BTreeMap::from([("libc.so.6".to_string(), PathBuf::from("/lib/libc.so.6"))]),
            BTreeMap::from([(
                "libc.so.6".to_string(),
                BTreeSet::from(["GLIBC_2.34".to_string()]),
            )]),
            true,
        );
        Engine::new(
            layout,
            Host {
                fuse2: true,
                ..Host::detect()
            },
        )
        .unwrap()
        .with_path_var(bin)
        .with_host_libs(libs)
        .with_http(Http::new(&forge.api_url(), None).unwrap())
    }

    fn option(root: &Path, id: &str, key: &str) -> Option<String> {
        Manifest::open(&Layout::under(root).db)
            .unwrap()
            .option(id, key)
            .unwrap()
    }

    fn tarball(dir: &Path, version: &str) -> (String, Vec<u8>) {
        let name = format!("app-{version}.tar.gz");
        let body = format!("\x7fELF-{version}");
        let path = build_tarball(
            dir,
            &name,
            Comp::Gz,
            &[E::File("app/app", body.as_bytes(), 0o755)],
        );
        (name, std::fs::read(path).unwrap())
    }

    fn appimage(dir: &Path, version: &str) -> (String, Vec<u8>) {
        let name = format!("app-{version}.AppImage");
        let body = format!("\x7fELF-{version}");
        let path = build_appimage(dir, &name, &[E::File("AppRun", body.as_bytes(), 0o755)]);
        (name, std::fs::read(path).unwrap())
    }

    fn deb(dir: &Path, version: &str, unit: bool, needs: &[&str]) -> (String, Vec<u8>) {
        let (name, path) = deb_with_elf(dir, version, needs, &[], unit);
        (name, std::fs::read(path).unwrap())
    }

    fn install_risky(engine: &mut Engine) -> String {
        let opts = AddOpts {
            allow_risky: true,
            ..AddOpts::default()
        };
        let plan = engine.inspect(REPO, opts).unwrap();
        engine.install(plan).unwrap().id
    }

    /// A release as Strawberry publishes it: the source has the plainest name.
    #[test]
    fn a_source_tarball_gives_way_to_the_next_best_file() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let engine = engine(root.path(), &forge);
        let source = build_tarball(
            src.path(),
            "tool-1.0.tar.gz",
            Comp::Gz,
            &[
                E::File("tool-1.0/configure", b"#!/bin/sh\n", 0o755),
                E::File("tool-1.0/src/main.c", b"int main(){}", 0o644),
            ],
        );
        let source = (
            "tool-1.0.tar.gz".to_string(),
            std::fs::read(source).unwrap(),
        );
        let deb = deb(src.path(), "1.0", false, &["GLIBC_2.34"]);
        let deb_name = deb.0.clone();
        forge.publish("1.0", vec![source.clone(), deb]);

        let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
        assert_eq!(plan.plan.artifact.file_name, deb_name);
        assert_eq!(plan.alternative, None, "the source is no alternative");
        engine.discard(plan);
        assert_eq!(super::download_dirs(engine.layout()), 0);

        // Nothing else fits: the reason is the source code, not a missing file.
        for opts in [
            AddOpts {
                format: Some(FormatKind::Tarball),
                ..AddOpts::default()
            },
            AddOpts {
                pattern: Some(r"tar\.gz$".into()),
                ..AddOpts::default()
            },
        ] {
            let err = engine.inspect(REPO, opts).unwrap_err();
            assert!(matches!(err, Error::SourceTarball), "{err:?}");
        }
    }

    #[test]
    fn update_keeps_installed_format() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        forge.publish("1.0.0", vec![tarball(src.path(), "1.0")]);
        let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
        let id = engine.install(plan).unwrap().id;

        forge.publish(
            "2.0.0",
            vec![tarball(src.path(), "2.0"), appimage(src.path(), "2.0")],
        );
        assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
        assert_eq!(engine.get(&id).unwrap().0.format, FormatKind::Tarball);
    }

    #[test]
    fn update_reports_missing_format() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        forge.publish("1.0.0", vec![tarball(src.path(), "1.0")]);
        let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
        let id = engine.install(plan).unwrap().id;

        forge.publish("2.0.0", vec![appimage(src.path(), "2.0")]);
        match engine.update(&id) {
            Err(Error::NotFound(m)) => assert!(m.contains("tarball"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");
    }

    #[test]
    fn risky_update_with_accepted_tags_proceeds() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        forge.publish(
            "1.0.0",
            vec![deb(src.path(), "1.0.0", false, &["libnotthere.so.9"])],
        );
        let id = install_risky(&mut engine);

        forge.publish(
            "2.0.0",
            vec![deb(src.path(), "2.0.0", false, &["libnotthere.so.9"])],
        );
        assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    }

    #[test]
    fn risky_update_with_new_tag_keeps_current() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        forge.publish(
            "1.0.0",
            vec![deb(src.path(), "1.0.0", false, &["libnotthere.so.9"])],
        );
        let id = install_risky(&mut engine);

        let portable_name = format!("app-2.0-{}.tar.gz", std::env::consts::ARCH);
        let portable = (portable_name.clone(), tarball(src.path(), "2.0").1);
        forge.publish(
            "2.0.0",
            vec![
                deb(src.path(), "2.0.0", true, &["libnotthere.so.9"]),
                portable,
            ],
        );
        match engine.update(&id) {
            Err(Error::NeedsAcceptance(m)) => {
                assert!(m.contains("usr/lib/systemd/system/"), "{m}");
                assert!(!m.contains("libnotthere"), "accepted finding repeated: {m}");
                assert!(m.contains(&portable_name), "{m}");
                assert!(!m.contains("--"), "front-end flags leaked into {m}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");

        assert_eq!(engine.update_with(&id, true).unwrap(), Some("2.0.0".into()));
        assert_eq!(
            option(root.path(), &id, "compat.accepted").as_deref(),
            Some("missing-library,system-integration")
        );
    }

    #[test]
    fn needs_container_update_keeps_current() {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        forge.publish(
            "1.0.0",
            vec![deb(src.path(), "1.0.0", false, &["libc.so.6"])],
        );
        let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
        let id = engine.install(plan).unwrap().id;

        let (name, path) = deb_with_elf(
            src.path(),
            "2.0.0",
            &["libc.so.6"],
            &[("libc.so.6", "GLIBC_9.99")],
            false,
        );
        forge.publish("2.0.0", vec![(name, std::fs::read(path).unwrap())]);
        for allow in [false, true] {
            match engine.update_with(&id, allow) {
                Err(Error::Refused(m)) => assert!(m.contains("current version kept"), "{m}"),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(engine.get(&id).unwrap().0.current, "1.0.0");
    }
}

#[test]
fn update_and_rollback_leave_a_command_the_user_replaced() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();
    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    let command = layout.bin.join(&id);
    let mine = "#!/bin/sh\necho mine\n";
    std::fs::remove_file(&command).unwrap();
    std::fs::write(&command, mine).unwrap();

    publish(&forge, src.path(), "2.0.0");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert_eq!(std::fs::read_to_string(&command).unwrap(), mine);
    assert_eq!(engine.rollback(&id).unwrap(), "1.0.0");
    assert_eq!(std::fs::read_to_string(&command).unwrap(), mine);
    assert_eq!(
        engine.get(&id).unwrap().0.command.as_deref(),
        Some(id.as_str())
    );

    // A directory in its place does not stop an update either.
    std::fs::remove_file(&command).unwrap();
    std::fs::create_dir(&command).unwrap();
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert!(command.is_dir());

    // Once the user's own is gone, the app's command comes back.
    std::fs::remove_dir(&command).unwrap();
    engine.rollback(&id).unwrap();
    assert!(
        std::fs::read_link(&command)
            .unwrap()
            .starts_with(layout.apps.join(&id))
    );
}

/// Installs a local tarball app `other` whose command is `command`.
fn install_other(engine: &mut Engine, src: &Path, command: &str, force: bool) -> Result<(), Error> {
    let tarball = build_tarball(
        src,
        "unpakt-fixture-other-1.0.tar.gz",
        Comp::Gz,
        &[E::File("other/bin/other", b"\x7fELF-other", 0o755)],
    );
    let opts = AddOpts {
        id: Some("other".into()),
        command: Some(command.into()),
        force,
        ..AddOpts::default()
    };
    let plan = engine.inspect(tarball.to_str().unwrap(), opts).unwrap();
    engine.install(plan).map(|_| ())
}

#[test]
fn a_command_of_another_app_is_named_and_can_be_taken_over() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    let layout = engine.layout().clone();
    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    let command = layout.bin.join(&id);

    let err = install_other(&mut engine, src.path(), &id, false).unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains(&format!("belongs to the app {id}")) && message.contains("--command"),
        "{message}"
    );
    // The name stays taken while the file is missing.
    std::fs::rename(&command, root.path().join("away")).unwrap();
    let err = install_other(&mut engine, src.path(), &id, false).unwrap_err();
    assert_eq!(err.to_string(), message);
    std::fs::rename(root.path().join("away"), &command).unwrap();

    install_other(&mut engine, src.path(), &id, true).unwrap();
    let runs_other = || {
        std::fs::read_link(&command)
            .unwrap()
            .starts_with(layout.apps.join("other"))
    };
    assert!(runs_other());
    let (app, _, files) = engine.get(&id).unwrap();
    assert_eq!(app.command, None);
    assert!(files.iter().all(|f| f.path != command));
    for check in engine.doctor() {
        assert!(
            !check.name.starts_with("app:") || check.ok,
            "{}: {}",
            check.name,
            check.detail
        );
    }

    publish(&forge, src.path(), "2.0.0");
    assert_eq!(engine.update(&id).unwrap(), Some("2.0.0".into()));
    assert!(runs_other());
    engine.rollback(&id).unwrap();
    assert!(runs_other());
    engine.remove(&id).unwrap();
    assert!(runs_other());
    engine.remove("other").unwrap();
    assert!(std::fs::symlink_metadata(&command).is_err());
}

#[test]
fn a_command_the_user_replaced_is_not_called_another_apps() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    publish(&forge, src.path(), "1.0.0");
    let id = install_latest(&mut engine);
    let command = engine.layout().bin.join(&id);
    std::fs::remove_file(&command).unwrap();
    std::fs::write(&command, "mine").unwrap();
    let err = install_other(&mut engine, src.path(), &id, false).unwrap_err();
    assert!(err.to_string().contains("not managed by unpakt"), "{err}");
}

#[test]
fn releases_whose_tags_are_not_plain_versions_are_offered() {
    for (old, new) in [
        ("1.27b", "1.27.1b"),
        ("build-ffeb16fe0c2a", "build-127867be4d1c"),
    ] {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);

        publish(&forge, src.path(), old);
        let id = install_latest(&mut engine);
        assert!(engine.check_updates(None).unwrap().updates.is_empty());

        publish(&forge, src.path(), new);
        let updates = engine.check_updates(None).unwrap().updates;
        assert_eq!(updates.len(), 1, "{old} -> {new}");
        assert_eq!(updates[0].latest, new);
        assert_eq!(engine.update(&id).unwrap().as_deref(), Some(new));
        assert_eq!(engine.update(&id).unwrap(), None);
        assert_eq!(engine.rollback(&id).unwrap(), old);
    }
}

/// Its files and those of a repository are not mixed.
#[test]
fn a_repository_does_not_replace_an_app_installed_from_a_file() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut engine = engine(root.path(), &forge);
    publish(&forge, src.path(), "1.0.0");
    let file = src.path().join("Unpakt-Fixture-Upd-1.0.0.AppImage");
    let file = file.to_str().unwrap();
    let plan = engine.inspect(file, AddOpts::default()).unwrap();
    let id = engine.install(plan).unwrap().id;

    publish(&forge, src.path(), "2.0.0");
    let plan = engine.inspect(REPO, AddOpts::default()).unwrap();
    assert_eq!(plan.replaces, None);
    let err = engine.install(plan).unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("remove it first")),
        "{err:?}"
    );

    // Nor the other way round, which would end the updates.
    engine.remove(&id).unwrap();
    install_latest(&mut engine);
    let plan = engine.inspect(file, AddOpts::default()).unwrap();
    assert_eq!(plan.replaces, None);
    let err = engine.install(plan).unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("unpakt update")),
        "{err:?}"
    );
}

/// The version is in the name the server gives, not in the link.
#[test]
fn a_link_without_a_file_name_installs_and_updates() {
    for link in ["get", "latest"] {
        let forge = MockForge::start();
        let src = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut engine = engine(root.path(), &forge);
        let url = format!("{}/{link}?file=", forge.api_url());
        let name = "unpakt-fixture-link-1.0.0.tar.gz";
        let publish = |body: &[u8]| {
            let program = E::File("unpakt-fixture-link/tool", body, 0o755);
            let file = build_tarball(src.path(), name, Comp::Gz, &[program]);
            forge.publish("v1", vec![(name.into(), std::fs::read(file).unwrap())]);
        };

        publish(b"#!/bin/sh\n");
        let plan = engine
            .inspect(&format!("{url}{name}"), AddOpts::default())
            .unwrap();
        assert_eq!(plan.plan.artifact.file_name, name);
        let app = engine.install(plan).unwrap();
        assert_eq!(app.id, "unpakt-fixture-link");
        assert_eq!(app.current, "1.0.0");

        assert_eq!(engine.update(&app.id).unwrap(), None);
        publish(b"#!/bin/sh\necho rebuilt\n");
        let label = engine.update(&app.id).unwrap().unwrap();
        assert!(label.starts_with("1.0.0+"), "{label}");
        assert_eq!(engine.update(&app.id).unwrap(), None);
    }
}

#[test]
fn a_web_page_is_named_as_one() {
    let forge = MockForge::start();
    let root = tempfile::tempdir().unwrap();
    let engine = engine(root.path(), &forge);
    let err = engine
        .inspect(&format!("{}/page", forge.api_url()), AddOpts::default())
        .unwrap_err();
    assert!(
        matches!(&err, Error::Unsupported(m) if m.contains("web page")),
        "{err:?}"
    );
}

/// The first asset of the forge, served without a name.
#[test]
fn a_nameless_tarball_is_named_after_its_contents() {
    let forge = MockForge::start();
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let engine = engine(root.path(), &forge);
    for (program, id, label) in [
        ("tool-1.4.0/run", "tool", Some("1.4.0")),
        ("loose", "loose", None),
        ("tool-1.4.0-linux-amd64", "tool", Some("1.4.0")),
        ("usr/bin/paint", "paint", None),
        ("linux-x64/paint", "paint", None),
    ] {
        let entries = [E::File(program, b"#!/bin/sh\n", 0o755)];
        let file = build_tarball(src.path(), "x.tar.gz", Comp::Gz, &entries);
        forge.publish("v1", vec![("x".into(), std::fs::read(file).unwrap())]);
        // The number in the link is not the version of the app.
        for link in ["raw/latest", "raw/ubuntu-22.04", "stored"] {
            let url = format!("{}/{link}", forge.api_url());
            let plan = engine.inspect(&url, AddOpts::default()).unwrap().plan;
            assert_eq!(plan.id, id, "{link}");
            if let Some(label) = label {
                assert_eq!(plan.label, label, "{link}");
            }
            assert_ne!(plan.label, "22.04");
        }
    }
}

#[test]
fn a_link_without_a_file_name_has_no_version() {
    use unpakt_core::source::resolve;
    let version = |url: &str| {
        let (plugin, cfg) = resolve(url).unwrap();
        plugin.without_latest(&cfg).unwrap().version
    };
    assert_eq!(version("https://h/app-1.2.deb"), Some("1.2.deb".into()));
    assert_eq!(version("https://h/raw/ubuntu-22.04"), None);
}
