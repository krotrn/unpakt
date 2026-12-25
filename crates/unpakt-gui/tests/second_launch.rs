//! A second launch hands its files to the running app and exits.

use std::cell::RefCell;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use relm4::gtk::{gio, glib, prelude::*};
use unpakt_gui::APP_ID;

/// Needs `dbus-daemon`, but no display: the running app is a stand-in without
/// a window, and a second launch never opens one.
#[test]
fn a_second_launch_forwards_its_file_and_exits() {
    let bus = gio::TestDBus::new(gio::TestDBusFlags::NONE);
    bus.up();
    let opened = Rc::new(RefCell::new(Vec::new()));
    let running = gio::Application::new(Some(APP_ID), gio::ApplicationFlags::HANDLES_OPEN);
    running.connect_open({
        let opened = opened.clone();
        move |_, files, _| {
            let mut opened = opened.borrow_mut();
            opened.extend(files.iter().map(|file| file.uri().to_string()));
        }
    });
    running.register(None::<&gio::Cancellable>).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let mut second = Command::new(env!("CARGO_BIN_EXE_unpakt-gui"))
        .arg("/x/app.deb")
        .env("UNPAKT_ROOT", tmp.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        while glib::MainContext::default().iteration(false) {}
        let status = second.try_wait().unwrap();
        if status.is_some() || Instant::now() > deadline {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if status.is_none() {
        second.kill().unwrap();
        second.wait().unwrap();
    }
    bus.stop();

    assert_eq!(*opened.borrow(), ["file:///x/app.deb"]);
    let status = status.expect("the second launch is still running");
    assert!(status.success(), "{status}");
}
