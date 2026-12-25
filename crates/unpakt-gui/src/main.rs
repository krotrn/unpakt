use relm4::adw;
use relm4::gtk::{gio, glib, prelude::*};
use relm4::{Component, ComponentController, MessageBroker};
use unpakt_gui::APP_ID;
use unpakt_gui::app::{App, Msg};

static BROKER: MessageBroker<Msg> = MessageBroker::new();

/// `RelmApp::run` is not used: it waits for one more event after the
/// application has ended, and in a second launch, which only hands its files to
/// the running app, none ever comes.
fn main() -> glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let app = adw::Application::new(Some(APP_ID), gio::ApplicationFlags::HANDLES_OPEN);
    app.connect_startup(|app| {
        let mut window = App::builder().launch_with_broker((), &BROKER).detach();
        app.add_window(window.widget());
        window.detach_runtime();
    });
    app.connect_activate(show_window);
    // Files opened from a file manager arrive here instead of through activate.
    app.connect_open(|app, files, _hint| {
        show_window(app);
        if let Some(path) = files.first().and_then(|f| f.path()) {
            BROKER.send(Msg::FileChosen(path));
        }
    });
    app.run()
}

fn show_window(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        window.present();
    }
}
