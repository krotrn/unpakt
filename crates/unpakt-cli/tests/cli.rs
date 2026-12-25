use std::fs::File;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use flate2::Compression;
use flate2::write::GzEncoder;

fn fixture_tarball(dir: &Path) -> PathBuf {
    fixture_tarball_named(dir, "unpakt-fixture-tool-1.0.tar.gz")
}

fn fixture_tarball_named(dir: &Path, file_name: &str) -> PathBuf {
    fixture_tarball_with(dir, file_name, "unpakt-fixture-tool")
}

/// A tarball named `file_name` whose one program is `command`.
fn fixture_tarball_with(dir: &Path, file_name: &str, command: &str) -> PathBuf {
    let path = dir.join(file_name);
    let enc = GzEncoder::new(File::create(&path).unwrap(), Compression::fast());
    let mut builder = tar::Builder::new(enc);
    let body = b"#!/bin/sh\necho hi\n";
    let mut header = tar::Header::new_gnu();
    header.set_size(body.len() as u64);
    header.set_mode(0o755);
    header.set_entry_type(tar::EntryType::Regular);
    builder
        .append_data(
            &mut header,
            format!("unpakt-fixture-tool/bin/{command}"),
            &body[..],
        )
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap();
    path
}

fn ar_member(out: &mut Vec<u8>, name: &str, data: &[u8]) {
    out.extend_from_slice(
        format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0,
            0,
            0,
            "100644",
            data.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(b'\n');
    }
}

fn gz_tar(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, body, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(*mode);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, format!("./{path}"), *body)
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A deb whose postinst creates an account, which the compatibility check
/// reports as risky.
fn risky_deb(dir: &Path) -> PathBuf {
    test_deb(dir, "riskyfoo", Some(b"#!/bin/sh\nuseradd riskyfoo\n"))
}

/// A deb named `name` holding one shell entry, with an optional postinst.
fn test_deb(dir: &Path, name: &str, postinst: Option<&[u8]>) -> PathBuf {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let control = format!(
        "Package: {name}\nVersion: 1.0\nArchitecture: {arch}\nMaintainer: t <t@example.org>\n"
    );
    let mut control_tar = vec![("control", control.as_bytes(), 0o644)];
    if let Some(script) = postinst {
        control_tar.push(("postinst", script, 0o755));
    }
    let entry = format!("opt/{name}/{name}");
    let mut bytes = b"!<arch>\n".to_vec();
    ar_member(&mut bytes, "debian-binary", b"2.0\n");
    ar_member(&mut bytes, "control.tar.gz", &gz_tar(&control_tar));
    ar_member(
        &mut bytes,
        "data.tar.gz",
        &gz_tar(&[(entry.as_str(), b"#!/bin/sh\necho hi\n", 0o755)]),
    );
    let path = dir.join(format!("{name}_1.0_pkg.deb"));
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The built binary with `args`, confined to `root`.
fn unpakt(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_unpakt"));
    cmd.env_clear()
        .env("UNPAKT_ROOT", root)
        .env("UNPAKT_PACKAGEKIT", "0")
        .env("HOME", root)
        .env(
            "PATH",
            format!("{}/.local/bin:/usr/bin:/bin", root.display()),
        )
        .args(args)
        .stdin(Stdio::null());
    cmd
}

fn run(root: &Path, args: &[&str]) -> Output {
    unpakt(root, args).output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn add_without_yes_on_non_tty_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["add", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
    let list = run(tmp.path(), &["list"]);
    assert_eq!(list.status.code(), Some(0));
    assert_eq!(stdout(&list), "");
    let apps = tmp.path().join(".local/share/unpakt/apps");
    let entries: Vec<_> = std::fs::read_dir(&apps).unwrap().collect();
    assert!(entries.is_empty(), "no app dir was created: {entries:?}");
}

#[test]
fn add_list_info_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let list = stdout(&run(tmp.path(), &["list"]));
    let id = list.split_whitespace().next().expect("one listed app");
    assert!(id.contains("fixture"), "{list}");
    assert!(list.contains("tarball"), "{list}");
    let source = tarball.canonicalize().unwrap();
    assert!(list.contains(source.to_str().unwrap()), "{list}");
    assert!(list.contains("unpakt-fixture-tool"), "{list}");

    let info = run(tmp.path(), &["info", id]);
    assert_eq!(info.status.code(), Some(0));
    let label = list.split_whitespace().nth(1).unwrap();
    assert!(stdout(&info).contains(label), "{}", stdout(&info));

    let again = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(again.status.code(), Some(1));
    assert!(stderr(&again).starts_with("error: "), "{}", stderr(&again));

    let refused = run(tmp.path(), &["remove", id]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(!stdout(&run(tmp.path(), &["list"])).is_empty());

    let removed = run(tmp.path(), &["remove", id, "--yes"]);
    assert_eq!(removed.status.code(), Some(0), "{}", stderr(&removed));
    assert_eq!(stdout(&run(tmp.path(), &["list"])), "");
}

#[test]
fn inspect_prints_candidates_without_installing() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["inspect", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("bin/unpakt-fixture-tool"), "{text}");
    let source = tarball.canonicalize().unwrap();
    assert!(
        text.contains(&format!("source:  {}", source.display())),
        "{text}"
    );
    assert!(
        text.contains("asset:   unpakt-fixture-tool-1.0.tar.gz"),
        "{text}"
    );
    assert_eq!(stdout(&run(tmp.path(), &["list"])), "");
}

#[test]
fn doctor_reports_checks_and_exits_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("bin-in-path"), "{}", stdout(&out));
}

#[test]
fn rollback_without_older_version_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let list = stdout(&run(tmp.path(), &["list"]));
    let id = list.split_whitespace().next().unwrap();
    let label = list.split_whitespace().nth(1).unwrap();

    let out = run(tmp.path(), &["rollback", id]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(stderr(&out).starts_with("error: "), "{}", stderr(&out));
    let info = stdout(&run(tmp.path(), &["info", id]));
    assert!(info.contains(&format!("current: {label}")), "{info}");
}

#[test]
fn update_of_local_file_app_is_reported_not_attempted() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    let id = stdout(&run(tmp.path(), &["list"]))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    let all = run(tmp.path(), &["update", "--check"]);
    assert_eq!(all.status.code(), Some(0), "{}", stderr(&all));
    assert_eq!(stdout(&all), "no apps with an update source\n");
    let all = run(tmp.path(), &["update"]);
    assert_eq!(all.status.code(), Some(0), "{}", stderr(&all));

    let one = run(tmp.path(), &["update", &id]);
    assert_eq!(one.status.code(), Some(1));
    assert!(stderr(&one).contains("local file"), "{}", stderr(&one));
}

#[test]
fn adding_a_newer_file_updates_an_app_from_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let add = |version: &str| {
        let path = src.path().join(format!("lamp-{version}.tar.gz"));
        let script = format!("#!/bin/sh\necho {version}\n");
        let bytes = gz_tar(&[("lamp/lamp", script.as_bytes(), 0o755)]);
        std::fs::write(&path, bytes).unwrap();
        run(tmp.path(), &["add", "--yes", path.to_str().unwrap()])
    };
    let first = add("1.0");
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    assert!(!stdout(&first).contains("replaces:"), "{}", stdout(&first));

    // The same version again would change nothing.
    let again = add("1.0");
    assert_eq!(again.status.code(), Some(1));
    assert!(
        stderr(&again).contains("remove it first"),
        "{}",
        stderr(&again)
    );
    let update = run(tmp.path(), &["update", "lamp"]);
    assert!(
        stderr(&update).contains("add the newer file"),
        "{}",
        stderr(&update)
    );

    let second = add("2.0");
    assert_eq!(second.status.code(), Some(0), "{}", stderr(&second));
    assert!(
        stdout(&second).contains("replaces: 1.0, which is kept"),
        "{}",
        stdout(&second)
    );
    assert!(installed(tmp.path()).contains("2.0"));
    let back = run(tmp.path(), &["rollback", "lamp"]);
    assert_eq!(back.status.code(), Some(0), "{}", stderr(&back));
    assert!(installed(tmp.path()).contains("1.0"));
}

#[test]
fn add_accepts_a_pattern_and_validates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let bad = run(
        tmp.path(),
        &["add", "--yes", "--pattern", "(", tarball.to_str().unwrap()],
    );
    assert_eq!(bad.status.code(), Some(1), "{}", stderr(&bad));
    assert!(
        stderr(&bad).contains("invalid --pattern"),
        "{}",
        stderr(&bad)
    );

    let good = run(
        tmp.path(),
        &[
            "add",
            "--yes",
            "--pattern",
            "fixture-tool",
            tarball.to_str().unwrap(),
        ],
    );
    assert_eq!(good.status.code(), Some(0), "{}", stderr(&good));
    assert!(!stdout(&run(tmp.path(), &["list"])).is_empty());
}

/// A pseudo-terminal: the master, which the caller keeps alive and types
/// into, and the end to hand to a child.
fn terminal() -> (File, Stdio) {
    use std::os::fd::{FromRawFd, OwnedFd};

    let (mut master, mut slave) = (0, 0);
    // SAFETY: both out-pointers are valid; the null pointers request defaults.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    // SAFETY: openpty returned two fresh descriptors that nothing else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    (File::from(master), Stdio::from(slave))
}

/// Spawns `add` on a pseudo-terminal so the confirmation prompt is shown, and
/// returns the child plus the pty master, which the caller keeps alive.
fn spawn_at_prompt(root: &Path, input: &Path) -> (std::process::Child, File) {
    let (master, slave) = terminal();
    let child = unpakt(root, &["add", input.to_str().unwrap()])
        .stdin(slave)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (child, master)
}

/// Kills and reaps the child on every path, including a panicking test.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn single_interrupt_at_the_prompt_exits_130_and_installs_nothing() {
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let (child, _master) = spawn_at_prompt(tmp.path(), &tarball);
    let mut child = KillOnDrop(child);

    let mut err = child.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !seen.contains("[y/N]") {
        let left = deadline.saturating_duration_since(Instant::now());
        let chunk = rx.recv_timeout(left).expect("prompt never appeared");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }

    // SAFETY: plain signal delivery to our own child.
    unsafe { libc::kill(child.0.id() as i32, libc::SIGINT) };
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = child.0.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            panic!("still running 5s after a single interrupt");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(130));
    let list = run(tmp.path(), &["list"]);
    assert_eq!(stdout(&list), "");
    let apps = tmp.path().join(".local/share/unpakt/apps");
    let entries: Vec<_> = std::fs::read_dir(&apps).unwrap().collect();
    assert!(entries.is_empty(), "no app dir was created: {entries:?}");
}

#[test]
fn update_check_says_so_when_nothing_is_installed() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &["update", "--check"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "no apps installed\n");
}

#[test]
fn update_check_of_a_local_file_app_says_it_has_no_source() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    let id = stdout(&run(tmp.path(), &["list"]))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let out = run(tmp.path(), &["update", "--check", &id]);
    assert_eq!(stdout(&out), "");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(&format!(
            "{id} was installed from a local file and has no update source"
        )),
        "{}",
        stderr(&out)
    );
}

#[test]
fn summary_version_matches_info_format() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let id = stdout(&run(tmp.path(), &["list"]))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let info = stdout(&run(tmp.path(), &["info", &id]));
    let line = |text: &str| {
        text.lines()
            .find(|l| l.starts_with("version:"))
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(line(&stdout(&out)), line(&info), "{}\n{info}", stdout(&out));
}

#[test]
fn summary_version_has_no_parentheses_when_label_is_the_raw_version() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("\nversion: 1.0\n"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn update_check_of_an_unknown_id_fails_naming_it() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &["update", "--check", "no-such-app"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("no-such-app"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
}

#[test]
fn remove_reports_waiting_for_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let added = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(added.status.code(), Some(0), "{}", stderr(&added));
    let list = stdout(&run(tmp.path(), &["list"]));
    let id = list.split_whitespace().next().expect("one listed app");

    let held =
        unpakt_core::lock::acquire(&tmp.path().join(".local/share/unpakt/lock"), || {}).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_unpakt"))
        .env_clear()
        .env("UNPAKT_ROOT", tmp.path())
        .env("UNPAKT_PACKAGEKIT", "0")
        .env("HOME", tmp.path())
        .env("PATH", "/usr/bin:/bin")
        .args(["remove", id, "--yes"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held until it says so: how long it takes to start depends on the machine.
    let mut messages = std::io::BufReader::new(child.stderr.take().unwrap()).lines();
    let waiting = messages
        .by_ref()
        .map(Result::unwrap)
        .any(|line| line.contains("waiting for another unpakt operation to finish…"));
    drop(held);
    let rest: Vec<String> = messages.map(Result::unwrap).collect();
    let out = child.wait_with_output().unwrap();
    assert!(waiting, "{rest:?}");
    assert!(out.status.success(), "{rest:?}");
}

#[test]
fn completion_scripts_cover_every_command() {
    let tmp = tempfile::tempdir().unwrap();
    for (shell, marker) in [
        ("bash", "complete -F _unpakt"),
        ("zsh", "#compdef unpakt"),
        ("fish", "complete -c unpakt"),
    ] {
        let out = run(tmp.path(), &["completion", shell]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        let script = stdout(&out);
        assert!(script.contains(marker), "{shell}: {script}");
        for command in [
            "add", "search", "inspect", "list", "info", "update", "rollback", "remove", "doctor",
            "self",
        ] {
            assert!(script.contains(command), "{shell} misses {command}");
        }
    }
    let data = tmp.path().join(".local/share/unpakt");
    assert!(!data.exists(), "completion must not create unpakt's data");
}

#[test]
fn adding_a_bare_name_points_at_search() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &["add", "--yes", "obsidian"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unpakt search obsidian"),
        "{}",
        stderr(&out)
    );
    let out = run(tmp.path(), &["add", "--yes", "gone.AppImage"]);
    assert!(!stderr(&out).contains("unpakt search"), "{}", stderr(&out));
}

#[test]
fn search_needs_a_name() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(run(tmp.path(), &["search"]).status.code(), Some(2));
    let out = run(tmp.path(), &["search", "&"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("name of an app"), "{}", stderr(&out));
}

#[test]
fn update_reports_a_download_url_it_cannot_check_and_updates_the_rest() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let deb = |script: &[u8]| {
        let path = test_deb(src.path(), "stays", Some(script));
        std::fs::read(path).unwrap()
    };
    let gone = std::fs::read(test_deb(src.path(), "gone", None)).unwrap();
    let files: ServedFiles = Arc::new(Mutex::new(vec![
        ("/gone.deb".into(), gone),
        ("/stays.deb".into(), deb(b"#!/bin/sh\n")),
    ]));
    let base = serve_shared(Arc::clone(&files));
    for name in ["gone", "stays"] {
        let url = format!("{base}/{name}.deb");
        let out = run(
            tmp.path(),
            &["add", "--yes", "--extract", "--allow-risky", &url],
        );
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    }
    *files.lock().unwrap() = vec![("/stays.deb".into(), deb(b"#!/bin/sh\n# rebuilt\n"))];

    let failed_once = |out: &Output| {
        let err = stderr(out);
        assert_eq!(out.status.code(), Some(1), "{}{err}", stdout(out));
        assert!(err.contains("gone: check failed: "), "{err}");
        assert_eq!(err.matches("status 404").count(), 1, "{err}");
        assert!(!stdout(out).contains("gone"), "{}", stdout(out));
    };
    let check = run(tmp.path(), &["update", "--check"]);
    failed_once(&check);
    assert!(stdout(&check).contains("stays  1.0"), "{}", stdout(&check));

    let update = run(tmp.path(), &["update"]);
    failed_once(&update);
    assert!(
        stdout(&update).contains("stays: 1.0"),
        "{}",
        stdout(&update)
    );

    // Asked for by name, the download says why, and nothing repeats it.
    let one = run(tmp.path(), &["update", "gone"]);
    assert_eq!(one.status.code(), Some(1));
    assert_eq!(
        stderr(&one).matches("status 404").count(),
        1,
        "{}",
        stderr(&one)
    );
}

// ── output that cannot be written ────────────────────────────────────────────

/// A pipe whose reader is gone, as after `| head -1`.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

fn run_with_stdout(root: &Path, args: &[&str], stdout: Stdio) -> Output {
    unpakt(root, args).stdout(stdout).output().unwrap()
}

fn installed(root: &Path) -> String {
    stdout(&run(root, &["list"]))
}

#[test]
fn read_only_commands_end_quietly_on_a_closed_pipe() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let tarball = tarball.to_str().unwrap();
    run(tmp.path(), &["add", "--yes", tarball]);
    let id = "unpakt-fixture-tool";
    for args in [
        &["list"][..],
        &["info", id],
        &["inspect", tarball],
        &["doctor"],
        &["update", "--check"],
        &["completion", "bash"],
    ] {
        let out = run_with_stdout(tmp.path(), args, closed_pipe());
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{args:?}");
    }
}

#[test]
fn changes_finish_on_a_closed_pipe() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let names = ["one", "two"];
    let publish = |script: &[u8]| {
        names
            .map(|n| {
                let deb = test_deb(src.path(), n, Some(script));
                (format!("/{n}.deb"), std::fs::read(deb).unwrap())
            })
            .to_vec()
    };
    let files: ServedFiles = Arc::new(Mutex::new(publish(b"#!/bin/sh\n")));
    let base = serve_shared(Arc::clone(&files));
    let quietly = |args: &[&str]| {
        let out = run_with_stdout(tmp.path(), args, closed_pipe());
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{args:?}");
    };
    let versions = |id: &str| {
        let info = stdout(&run(tmp.path(), &["info", id]));
        let current = info.lines().find(|l| l.starts_with("current: ")).unwrap();
        let kept = info.lines().filter(|l| l.starts_with("version: ")).count();
        (current.to_string(), kept)
    };

    for name in names {
        let url = format!("{base}/{name}.deb");
        quietly(&["add", "--yes", "--extract", "--allow-risky", &url]);
        assert_eq!(versions(name).1, 1);
    }
    let first = versions("two").0;
    *files.lock().unwrap() = publish(b"#!/bin/sh\n# rebuilt\n");
    quietly(&["update"]);
    for name in names {
        assert_eq!(versions(name).1, 2, "{name} was updated");
    }
    quietly(&["rollback", "two"]);
    assert_eq!(versions("two").0, first);
    quietly(&["remove", "--yes", "two"]);
    assert!(!installed(tmp.path()).contains("two"));
}

#[test]
fn add_does_not_ask_about_a_plan_it_could_not_show() {
    use std::io::Write;

    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let (mut master, slave) = terminal();
    master.write_all(b"y\n").unwrap();
    let out = unpakt(tmp.path(), &["add", tarball.to_str().unwrap()])
        .stdin(slave)
        .stdout(closed_pipe())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("[y/N]"), "{}", stderr(&out));
    assert_eq!(installed(tmp.path()), "");
}

#[test]
fn a_question_that_cannot_be_shown_is_not_answered() {
    use std::io::Write;

    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    let (mut master, slave) = terminal();
    master.write_all(b"y\n").unwrap();
    let out = unpakt(tmp.path(), &["remove", "unpakt-fixture-tool"])
        .stdin(slave)
        .stderr(closed_pipe())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(installed(tmp.path()).contains("unpakt-fixture-tool"));
}

#[test]
fn closed_stderr_does_not_stop_a_change() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = unpakt(
        tmp.path(),
        &["-vvv", "add", "--yes", tarball.to_str().unwrap()],
    )
    .stderr(closed_pipe())
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(installed(tmp.path()).contains("unpakt-fixture-tool"));
}

#[test]
fn a_full_disk_is_an_error_but_does_not_stop_a_change() {
    let full = || Stdio::from(File::options().write(true).open("/dev/full").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    for args in [
        &["add", "--yes", tarball.to_str().unwrap()][..],
        &["list"],
        &["completion", "bash"],
    ] {
        let out = run_with_stdout(tmp.path(), args, full());
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(
            err.starts_with("error: cannot write to standard output: ") && err.lines().count() == 1,
            "{args:?}: {err}"
        );
    }
    assert!(installed(tmp.path()).contains("unpakt-fixture-tool"));
}

// ── unpakt self ──────────────────────────────────────────────────────────────

const NEW_VERSION: &str = "99.0.0";
const ARCH: &str = std::env::consts::ARCH;

type ServedFiles = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// Serves `files` (URL path -> body) on a local port until the test ends.
fn serve(files: Vec<(String, Vec<u8>)>) -> String {
    serve_shared(Arc::new(Mutex::new(files)))
}

/// Like [`serve`], for files the test changes while they are served. The
/// `ETag` follows the content.
fn serve_shared(files: ServedFiles) -> String {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let reply = match files.lock().unwrap().iter().find(|(p, _)| p == path) {
                Some((_, body)) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"{}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        hex::encode(Sha256::digest(body)),
                        body.len()
                    );
                    [head.as_bytes(), body].concat()
                }
                None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            };
            let _ = stream.write_all(&reply);
        }
    });
    base
}

/// A release server offering the static binary `body` as `NEW_VERSION`.
fn release_server(body: &[u8], sum: Option<String>) -> String {
    use sha2::{Digest, Sha256};

    let name = format!("unpakt-{NEW_VERSION}-{ARCH}-linux-musl");
    let sum = sum.unwrap_or_else(|| hex::encode(Sha256::digest(body)));
    serve(vec![
        (
            "/releases/latest/download/SHA256SUMS".into(),
            format!("{sum}  {name}\n").into_bytes(),
        ),
        (
            format!("/releases/download/v{NEW_VERSION}/{name}"),
            body.to_vec(),
        ),
    ])
}

/// Copies the built binary to where get.sh puts the command-line install.
fn install_binary_copy(root: &Path) -> PathBuf {
    let bin = root.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("unpakt");
    std::fs::copy(env!("CARGO_BIN_EXE_unpakt"), &exe).unwrap();
    exe
}

fn run_exe(exe: &Path, root: &Path, repo: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .env("UNPAKT_ROOT", root)
        .env("UNPAKT_PACKAGEKIT", "0")
        .env("HOME", root)
        .env(
            "PATH",
            format!("{}/.local/bin:/usr/bin:/bin", root.display()),
        )
        .args(args)
        .stdin(Stdio::null());
    if let Some(repo) = repo {
        cmd.env("UNPAKT_REPO_URL", repo);
    }
    loop {
        match cmd.output() {
            // Another test that starts a program at the moment `exe` is copied
            // holds the copy open for writing until its own program runs.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            out => return out.unwrap(),
        }
    }
}

#[test]
fn self_update_check_prints_versions_and_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = release_server(b"new", None);
    let out = run_exe(
        Path::new(env!("CARGO_BIN_EXE_unpakt")),
        tmp.path(),
        Some(&repo),
        &["self", "update", "--check"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains(&format!("current: {}", env!("CARGO_PKG_VERSION"))),
        "{text}"
    );
    assert!(text.contains(&format!("latest:  {NEW_VERSION}")), "{text}");
    assert!(!tmp.path().join(".local/share/unpakt").exists());
}

#[test]
fn self_uninstall_without_yes_on_non_tty_refuses() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    let out = run_exe(&exe, tmp.path(), None, &["self", "uninstall"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
    assert!(exe.exists());
}

#[test]
fn self_update_replaces_the_command_line_binary() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    let fish = tmp.path().join(".config/fish/completions/unpakt.fish");
    std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
    std::fs::write(&fish, "# old\n").unwrap();
    let repo = release_server(b"#!/bin/sh\necho new unpakt\n", None);
    let out = run_exe(&exe, tmp.path(), Some(&repo), &["self", "update"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // The new binary's output replaces the stale completion.
    assert_eq!(std::fs::read_to_string(&fish).unwrap(), "new unpakt\n");
    assert_eq!(
        std::fs::read_to_string(&exe).unwrap(),
        "#!/bin/sh\necho new unpakt\n"
    );
    assert_eq!(
        std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let leftovers: Vec<_> = std::fs::read_dir(exe.parent().unwrap()).unwrap().collect();
    assert_eq!(leftovers.len(), 1, "temp file left behind: {leftovers:?}");
}

#[test]
fn self_update_with_a_bad_checksum_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    let before = std::fs::read(&exe).unwrap();
    let repo = release_server(b"tampered", Some("0".repeat(64)));
    let out = run_exe(&exe, tmp.path(), Some(&repo), &["self", "update"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("checksum"), "{}", stderr(&out));
    assert_eq!(std::fs::read(&exe).unwrap(), before);
}

/// Puts programs into the directory `run_exe` searches first that stand in for
/// an openSUSE system on which an .rpm owns unpakt. `zypper` writes down how it
/// was called, and keeps a copy of the file it is given last.
fn fake_rpm_system(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    for (name, body) in [
        ("rpm", "exit 0"),
        ("sudo", "exec \"$@\""),
        (
            "zypper",
            "echo \"$@\" > \"$HOME/called\"\nfor last; do :; done\n\
             if [ -f \"$last\" ]; then cp \"$last\" \"$HOME/installed\"; fi",
        ),
    ] {
        let file = bin.join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn self_update_and_uninstall_of_an_rpm_go_through_the_package_manager() {
    use sha2::{Digest, Sha256};

    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    fake_rpm_system(exe.parent().unwrap());
    let rpm = format!("unpakt-{NEW_VERSION}-1.{ARCH}.rpm");
    let sums = format!(
        "{}  unpakt-{NEW_VERSION}-{ARCH}-linux-musl\n{}  {rpm}\n",
        "0".repeat(64),
        hex::encode(Sha256::digest(b"new package"))
    );
    let repo = serve(vec![
        (
            "/releases/latest/download/SHA256SUMS".into(),
            sums.into_bytes(),
        ),
        (
            format!("/releases/download/v{NEW_VERSION}/{rpm}"),
            b"new package".to_vec(),
        ),
    ]);
    let called = || std::fs::read_to_string(tmp.path().join("called")).unwrap();

    let out = run_exe(&exe, tmp.path(), Some(&repo), &["self", "update", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        called().starts_with("--non-interactive install --allow-unsigned-rpm /"),
        "{}",
        called()
    );
    assert_eq!(
        std::fs::read(tmp.path().join("installed")).unwrap(),
        b"new package"
    );

    let out = run_exe(&exe, tmp.path(), None, &["self", "uninstall", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(called(), "--non-interactive remove unpakt\n");
}

#[test]
fn self_uninstall_removes_the_binary_and_keeps_the_data() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    let bash = tmp
        .path()
        .join(".local/share/bash-completion/completions/unpakt");
    let fish = tmp.path().join(".config/fish/completions/unpakt.fish");
    for f in [&bash, &fish] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "# completion\n").unwrap();
    }
    let tarball = fixture_tarball(tmp.path());
    let added = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(added.status.code(), Some(0), "{}", stderr(&added));

    let out = run_exe(&exe, tmp.path(), None, &["self", "uninstall", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!exe.exists() && !bash.exists() && !fish.exists());
    assert!(tmp.path().join(".local/share/unpakt/db.sqlite").exists());
    assert!(stdout(&out).contains("--purge"), "{}", stdout(&out));
}

#[test]
fn self_uninstall_purge_removes_apps_and_data() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = install_binary_copy(tmp.path());
    let tarball = fixture_tarball(tmp.path());
    let added = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(added.status.code(), Some(0), "{}", stderr(&added));
    let command = tmp.path().join(".local/bin/unpakt-fixture-tool");
    assert!(command.exists(), "the app's command was placed");

    let out = run_exe(
        &exe,
        tmp.path(),
        None,
        &["self", "uninstall", "--purge", "--yes"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!exe.exists());
    assert!(!command.exists(), "the app's command is gone");
    assert!(!tmp.path().join(".local/share/unpakt").exists());
}

#[test]
fn self_uninstall_fails_when_the_install_is_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    // The built binary sits in target/, which is no install location.
    let out = run(tmp.path(), &["self", "uninstall", "--yes"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("#install"), "{}", stderr(&out));
}

#[test]
fn add_risky_deb_is_refused_and_installs_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let deb = risky_deb(tmp.path());
    let out = run(tmp.path(), &["add", "--yes", deb.to_str().unwrap()]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(stderr(&out).contains("--allow-risky"), "{}", stderr(&out));
    let list = run(tmp.path(), &["list"]);
    assert!(!stdout(&list).contains("riskyfoo"), "{}", stdout(&list));
}

#[test]
fn extract_flag_is_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let out = run(
        tmp.path(),
        &["add", "--extract", "--yes", tarball.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

#[test]
fn update_yes_flag_is_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(tmp.path(), &["update", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("no apps installed"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn forget_refuses_extract_apps() {
    let tmp = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball(tmp.path());
    let add = run(tmp.path(), &["add", "--yes", tarball.to_str().unwrap()]);
    assert_eq!(add.status.code(), Some(0), "{}", stderr(&add));
    let id = stdout(&run(tmp.path(), &["list"]))
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let out = run(tmp.path(), &["remove", "--forget", "--yes", &id]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("use `unpakt remove"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&run(tmp.path(), &["list"])).contains(&id));
}

#[test]
fn same_family_deb_without_packagekit_says_why() {
    use unpakt_core::host::Host;
    use unpakt_core::model::PackageFamily;
    if Host::detect().family() != Some(PackageFamily::Deb) {
        return;
    }
    // A package with no install scripts: with PackageKit it would install
    // system-wide, so the extract route has to name why it was skipped.
    let tmp = tempfile::tempdir().unwrap();
    let deb = test_deb(tmp.path(), "plainfoo", None);
    let out = run(tmp.path(), &["inspect", deb.to_str().unwrap()]);
    assert!(
        stdout(&out).contains("(PackageKit is not available)"),
        "{}{}",
        stdout(&out),
        stderr(&out)
    );
}

#[test]
fn a_package_that_takes_sudo_is_refused_until_another_name_is_given() {
    let src = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let tarball = fixture_tarball_with(src.path(), "unpakt-fixture-tool-1.0.tar.gz", "sudo");
    let input = tarball.to_str().unwrap();

    let out = run(root.path(), &["inspect", input]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("warning: `sudo`"), "{}", stdout(&out));

    let out = run(root.path(), &["add", "--yes", input]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--command"), "{}", stderr(&out));
    assert!(std::fs::symlink_metadata(root.path().join(".local/bin/sudo")).is_err());

    let out = run(root.path(), &["add", "--yes", "--command", "mysudo", input]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(root.path().join(".local/bin/mysudo").exists());
}
