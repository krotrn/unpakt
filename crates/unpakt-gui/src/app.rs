//! The main window: install flow.

use std::cell::Cell;
use std::rc::Rc;

use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk::{self, gdk, gio, glib};
use relm4::{Component, ComponentParts, ComponentSender, SimpleComponent, WorkerController};
use unpakt_core::search::{SearchHit, is_search};

use crate::apps::{self, AppList, BusyArea, Detail};
use crate::review;
use crate::state::{
    Busy, Effect, Model, ReviewAction, app_rows, compat_findings, is_native, normalize_input,
    review_action, row_to_focus,
};
use crate::worker::{Cmd, EngineWorker, Event, ListedApp, Op};

/// The label of the button beside the entry, while that has no link or path.
const SEARCH: &str = "Search";

#[derive(Debug)]
pub enum Msg {
    /// What was typed: a name to search for, a link or a path.
    Submit(String),
    /// One of the apps a search found.
    Pick(SearchHit),
    CloseSearch,
    /// Files or links to review, as `opened_input` names them.
    Open(Vec<String>),
    BrowseClicked,
    Confirm,
    ConfirmRisky,
    RiskyAccepted,
    ConfirmNative,
    NativeAccepted,
    InstallForMeOnly,
    CancelReview,
    CancelOp,
    InspectAgain,
    InspectWithoutCommand,
    /// A dialog shown by `App::ask` is gone.
    DialogAnswered,
    WindowActivated,
    Worker(Event),
    CloseRequested,
    OpenApp(String),
    DetailClosed,
    UpdateApp(String),
    RollbackApp(String),
    UpdateAnyway,
    RemoveClicked(String),
    RemoveApp(String),
    NativeUpdateAnswered(bool),
}

pub struct App {
    model: Model,
    worker: WorkerController<EngineWorker>,
    /// Set once the window may close without asking the model again.
    may_close: Rc<Cell<bool>>,
    /// The installed apps behind the list.
    apps: Vec<ListedApp>,
    /// The list that shows them, once they are known.
    list: Option<AppList>,
    /// The widget that lost the focus when the running operation disabled it.
    unfocused: Option<gtk::Widget>,
    /// The app of the last update started, for accepting its risks.
    last_update: Option<String>,
    /// The detail page on top of the list, if one is open.
    detail: Option<Detail>,
    /// Says which opened files wait; out of date once the next one opens.
    waiting_toast: Option<adw::Toast>,
    ui: Ui,
}

/// Widgets the update step drives directly.
struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    nav: adw::NavigationView,
    entry: gtk::Entry,
    inspect: gtk::Button,
    browse: gtk::Button,
    found_slot: gtk::Box,
    list_slot: gtk::Box,
    scroll: gtk::ScrolledWindow,
    busy: BusyArea,
}

impl SimpleComponent for App {
    type Init = ();
    type Input = Msg;
    type Output = ();
    type Root = adw::ApplicationWindow;
    type Widgets = ();

    fn init_root() -> Self::Root {
        adw::ApplicationWindow::builder()
            .title("unpakt")
            .default_width(480)
            .default_height(640)
            .build()
    }

    fn init((): (), window: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let worker = EngineWorker::builder()
            .detach_worker(())
            .forward(sender.input_sender(), Msg::Worker);

        let entry = gtk::Entry::builder()
            .placeholder_text("App name, link or file path")
            .hexpand(true)
            .build();
        entry.connect_activate({
            let sender = sender.clone();
            move |entry| sender.input(Msg::Submit(entry.text().into()))
        });
        let inspect = gtk::Button::with_label(SEARCH);
        entry.connect_changed({
            let inspect = inspect.clone();
            move |entry| {
                let input = normalize_input(&entry.text());
                let search = input.is_none_or(|input| is_search(&input));
                inspect.set_label(if search { SEARCH } else { "Inspect" });
            }
        });
        inspect.add_css_class("suggested-action");
        inspect.connect_clicked({
            let sender = sender.clone();
            let entry = entry.clone();
            move |_| sender.input(Msg::Submit(entry.text().into()))
        });
        let browse = gtk::Button::with_label("Choose a local file");
        browse.connect_clicked({
            let sender = sender.clone();
            move |_| sender.input(Msg::BrowseClicked)
        });

        let input_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        input_row.append(&entry);
        input_row.append(&inspect);

        let busy = BusyArea::new(&sender);

        let found_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let list_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(16);
        content.set_margin_end(16);
        content.append(&input_row);
        content.append(&browse);
        content.append(&busy.root);
        content.append(&found_slot);
        content.append(&list_slot);
        let clamp = adw::Clamp::builder()
            .maximum_size(560)
            .child(&content)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp)
            .build();

        let header = adw::HeaderBar::new();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&scroll));

        let root_page = adw::NavigationPage::new(&toolbar, "unpakt");
        let nav = adw::NavigationView::new();
        nav.add(&root_page);
        nav.connect_popped({
            let sender = sender.clone();
            move |_, page| {
                if page.tag().as_deref() == Some(apps::DETAIL_TAG) {
                    sender.input(Msg::DetailClosed);
                }
            }
        });
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&nav));
        // On the overlay, so that a drop works on every page.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        drop.connect_drop({
            let sender = sender.clone();
            move |_, value, _, _| match value.get::<gdk::FileList>() {
                Ok(list) => {
                    sender.input(Msg::Open(list.files().iter().map(opened_input).collect()));
                    true
                }
                Err(_) => false,
            }
        });
        toasts.add_controller(drop);
        window.set_content(Some(&toasts));

        // The model decides whether the window may close; this handler only
        // forwards the request and keeps the window open until it says so.
        let may_close = Rc::new(Cell::new(false));
        window.connect_close_request({
            let sender = sender.clone();
            let may_close = may_close.clone();
            move |_| {
                if may_close.get() {
                    glib::Propagation::Proceed
                } else {
                    sender.input(Msg::CloseRequested);
                    glib::Propagation::Stop
                }
            }
        });

        // The first activation is the window appearing; startup loads the list itself.
        let first_activation = Cell::new(true);
        window.connect_is_active_notify({
            let sender = sender.clone();
            move |window| {
                if window.is_active() && !first_activation.replace(false) {
                    sender.input(Msg::WindowActivated);
                }
            }
        });

        let app = App {
            model: Model::default(),
            worker,
            may_close,
            apps: Vec::new(),
            list: None,
            unfocused: None,
            last_update: None,
            detail: None,
            waiting_toast: None,
            ui: Ui {
                window: window.clone(),
                toasts,
                nav,
                entry,
                inspect,
                browse,
                found_slot,
                list_slot,
                scroll,
                busy,
            },
        };
        app.worker.emit(Cmd::List);
        app.worker.emit(Cmd::CheckUpdates);
        ComponentParts {
            model: app,
            widgets: (),
        }
    }

    fn update(&mut self, msg: Msg, sender: ComponentSender<Self>) {
        match msg {
            Msg::Submit(raw) => {
                if self.model.busy == Busy::Idle
                    && let Some(input) = normalize_input(&raw)
                {
                    let cmd = self.model.submit(input);
                    self.worker.emit(cmd);
                }
            }
            Msg::Pick(hit) => {
                if let Some(cmd) = self.model.pick(&hit) {
                    self.worker.emit(cmd);
                }
            }
            Msg::CloseSearch => {
                self.model.found = None;
                self.render_found(&sender);
            }
            Msg::Open(inputs) => self.open(inputs),
            Msg::BrowseClicked => {
                let sender = sender.clone();
                gtk::FileDialog::new().open(
                    Some(&self.ui.window),
                    None::<&gio::Cancellable>,
                    move |chosen| {
                        if let Ok(file) = chosen {
                            sender.input(Msg::Open(vec![opened_input(&file)]));
                        }
                    },
                );
            }
            Msg::InspectAgain => {
                if let Some(cmd) = self.model.inspect_again() {
                    self.worker.emit(cmd);
                }
            }
            Msg::InspectWithoutCommand => {
                if let Some(cmd) = self.model.inspect_without_command() {
                    self.worker.emit(cmd);
                }
            }
            Msg::DialogAnswered => self.model.dialog_answered(),
            Msg::WindowActivated => {
                if let Some(cmd) = self.model.refresh_list() {
                    self.worker.emit(cmd);
                }
            }
            Msg::Confirm => {
                if self.model.busy != Busy::Idle {
                    return;
                }
                if let Some(plan) = self.model.review.take() {
                    let cancel = self.model.start(Op::Install);
                    self.worker.emit(Cmd::Install { plan, cancel });
                    self.ui.nav.pop();
                }
            }
            Msg::ConfirmRisky => {
                if self.model.busy != Busy::Idle {
                    return;
                }
                if let Some(plan) = &self.model.review {
                    let body = compat_findings(plan)
                        .into_iter()
                        .filter(|(blocking, _)| *blocking)
                        .map(|(_, detail)| detail)
                        .collect::<Vec<_>>()
                        .join("\n");
                    let dialog = adw::AlertDialog::new(Some("Install anyway?"), Some(&body));
                    dialog.add_response("cancel", "Cancel");
                    dialog.add_response("install", "Install anyway");
                    dialog.set_response_appearance("install", adw::ResponseAppearance::Destructive);
                    dialog.set_close_response("cancel");
                    self.ask(&dialog, &sender, |answer| {
                        (answer == "install").then_some(Msg::RiskyAccepted)
                    });
                }
            }
            Msg::RiskyAccepted => {
                if let Some(plan) = self.model.review.as_mut() {
                    plan.opts.allow_risky = true;
                }
                sender.input(Msg::Confirm);
            }
            Msg::ConfirmNative => {
                if self.model.busy != Busy::Idle {
                    return;
                }
                if let Some(plan) = &self.model.review
                    && let ReviewAction::InstallSystemWide { consent, .. } = review_action(plan)
                {
                    let dialog =
                        adw::AlertDialog::new(Some("Install system-wide?"), Some(&consent));
                    dialog.add_response("cancel", "Cancel");
                    dialog.add_response("install", "Install system-wide");
                    dialog.set_response_appearance("install", adw::ResponseAppearance::Destructive);
                    dialog.set_default_response(Some("cancel"));
                    dialog.set_close_response("cancel");
                    self.ask(&dialog, &sender, |answer| {
                        (answer == "install").then_some(Msg::NativeAccepted)
                    });
                }
            }
            Msg::NativeAccepted => {
                if let Some(plan) = self.model.review.as_mut() {
                    plan.native_consent = true;
                }
                sender.input(Msg::Confirm);
            }
            Msg::InstallForMeOnly => {
                if let Some(cmd) = self.model.inspect_for_me_only() {
                    self.close_review();
                    self.worker.emit(cmd);
                }
            }
            Msg::CancelReview => self.close_review(),
            Msg::CancelOp => self.model.cancel_op(),
            Msg::Worker(event) => self.on_event(event, &sender),
            Msg::OpenApp(id) => self.open_detail(&id, &sender),
            Msg::DetailClosed => {
                if let (Some(detail), Some(list)) = (self.detail.take(), &self.list) {
                    self.focus_in_place(|| list.focus_app(&detail.id));
                }
            }
            Msg::UpdateApp(id) => self.start_update(id, false),
            Msg::UpdateAnyway => {
                if let Some(id) = self.last_update.clone() {
                    self.start_update(id, true);
                }
            }
            Msg::RollbackApp(id) => {
                if self.model.busy == Busy::Idle {
                    self.model.start(Op::Rollback);
                    self.worker.emit(Cmd::Rollback { id });
                }
            }
            Msg::RemoveClicked(id) => {
                if self.model.busy == Busy::Idle {
                    let app = self.apps.iter().find(|a| a.record.id == id);
                    let name = app.map_or_else(|| id.clone(), |a| a.record.name.clone());
                    let native = app.is_some_and(|a| is_native(&a.record));
                    self.ask(
                        &apps::remove_dialog(&name, native),
                        &sender,
                        move |answer| (answer == "remove").then(|| Msg::RemoveApp(id.clone())),
                    );
                }
            }
            Msg::RemoveApp(id) => {
                if self.model.busy == Busy::Idle {
                    self.model.start(Op::Remove);
                    self.worker.emit(Cmd::Remove { id });
                }
            }
            Msg::NativeUpdateAnswered(yes) => self.model.answer_native(yes),
            Msg::CloseRequested => {
                if self.model.request_close() {
                    self.close_review();
                    self.close();
                }
            }
        }
        if let Some(cmd) = self.model.open_next() {
            if let Some(toast) = self.waiting_toast.take() {
                toast.dismiss();
            }
            self.worker.emit(cmd);
        }
        self.refresh();
    }
}

/// A toast that shows `text` as it is; names may hold characters of markup.
fn plain_toast(text: &str) -> adw::Toast {
    let toast = adw::Toast::new(text);
    toast.set_use_markup(false);
    toast
}

/// What to inspect for a file or link from the desktop: its path, or its URI
/// when it is not a local file.
pub fn opened_input(file: &gio::File) -> String {
    match file.path() {
        Some(path) => path.to_string_lossy().into_owned(),
        None => file.uri().into(),
    }
}

impl App {
    fn open(&mut self, inputs: Vec<String>) {
        let reviewing = self.model.review.is_some();
        let opened = self.model.open(inputs);
        if reviewing && self.model.review.is_none() {
            self.ui.nav.pop();
        }
        for cmd in opened.cmds {
            self.worker.emit(cmd);
        }
        if let Some(notice) = opened.notice {
            let toast = plain_toast(&notice);
            self.ui.toasts.add_toast(toast.clone());
            self.waiting_toast = Some(toast);
        }
    }

    fn close_review(&mut self) {
        if let Some(discard) = self.model.end_review() {
            self.worker.emit(discard);
            self.ui.nav.pop();
        }
    }

    fn close(&self) {
        self.may_close.set(true);
        self.ui.window.close();
    }

    fn open_detail(&mut self, id: &str, sender: &ComponentSender<Self>) {
        if self.detail.is_some() {
            return;
        }
        if let Some(app) = self.apps.iter().find(|a| a.record.id == id) {
            let detail = Detail::new(app, self.model.has_update(id), sender);
            self.ui.nav.push(&detail.page);
            detail.set_idle(self.model.busy == Busy::Idle);
            detail
                .busy
                .show(&self.model.busy, self.model.close_requested);
            self.detail = Some(detail);
        }
    }

    /// Closes the detail page, also from under an open review.
    fn leave_detail(&mut self) {
        let Some(detail) = self.detail.take() else {
            return;
        };
        let nav = &self.ui.nav;
        if self.model.review.is_none() {
            nav.pop();
            return;
        }
        let pages: Vec<adw::NavigationPage> = nav
            .navigation_stack()
            .iter()
            .flatten()
            .filter(|page| *page != detail.page)
            .collect();
        nav.replace(&pages);
    }

    /// Redraws the search results.
    fn render_found(&self, sender: &ComponentSender<Self>) {
        let slot = &self.ui.found_slot;
        while let Some(child) = slot.first_child() {
            slot.remove(&child);
        }
        if let Some(found) = &self.model.found {
            slot.append(&apps::found(found, sender));
        }
    }

    /// Redraws the list and the open detail page from the current data.
    fn render_apps(&mut self, sender: &ComponentSender<Self>) {
        let rows = app_rows(self.apps.iter().map(|app| &app.record), &self.model.updates);
        if self.list.as_ref().is_none_or(|list| list.rows != rows) {
            self.replace_list(AppList::new(rows, sender));
        }
        if let Some(detail) = &self.detail {
            match self.apps.iter().find(|a| a.record.id == detail.id) {
                Some(app) => detail.refresh(app, self.model.has_update(&detail.id)),
                None => self.leave_detail(),
            }
        }
    }

    /// Runs `grab`, which focuses a row, without moving the list: GTK scrolls to
    /// a new row before it knows where that row is.
    fn focus_in_place(&self, grab: impl FnOnce()) {
        let position = self.ui.scroll.vadjustment();
        let value = position.value();
        grab();
        position.set_value(value);
    }

    fn replace_list(&mut self, new: AppList) {
        self.ui.list_slot.append(&new.root);
        if let Some(old) = &self.list {
            let focus = old
                .focused()
                .and_then(|index| row_to_focus(&old.rows, &new.rows, index));
            self.ui.list_slot.remove(&old.root);
            if let Some(index) = focus {
                self.focus_in_place(|| new.focus(index));
            }
        }
        self.list = Some(new);
    }

    fn toast(&self, text: &str) {
        self.ui.toasts.add_toast(plain_toast(text));
    }

    /// Shows `dialog` and sends the message `on_answer` makes of the response.
    /// Every dialog goes through here: opened files wait until it is answered.
    fn ask(
        &mut self,
        dialog: &adw::AlertDialog,
        sender: &ComponentSender<Self>,
        on_answer: impl Fn(&str) -> Option<Msg> + 'static,
    ) {
        let sender = sender.clone();
        dialog.connect_response(None, move |_, answer| {
            if let Some(msg) = on_answer(answer) {
                sender.input(msg);
            }
            sender.input(Msg::DialogAnswered);
        });
        self.model.dialog_opened();
        dialog.present(Some(&self.ui.window));
    }

    fn on_event(&mut self, event: Event, sender: &ComponentSender<Self>) {
        let effect = self.model.on_event(&event);
        if let Some(cmd) = self.model.check_after(&event) {
            self.worker.emit(cmd);
        }
        match &event {
            Event::Found(_) | Event::Installed(_) => self.render_found(sender),
            Event::Apps(apps) => {
                self.apps = apps.clone();
                self.render_apps(sender);
            }
            Event::Updates { failed, .. } => {
                self.render_apps(sender);
                if *failed > 0 {
                    self.toast(&format!("Could not check {failed} app(s) for updates"));
                }
            }
            Event::Updated { id, label } => match label {
                Some(label) => self.toast(&format!("Updated {id} to {label}")),
                None => self.toast(&format!("{id} is up to date")),
            },
            Event::RolledBack { id, label } => {
                self.toast(&format!("Rolled back {id} to {label}"));
            }
            Event::Removed { id } => {
                self.toast(&format!("Removed {id}"));
                if self.detail.as_ref().is_some_and(|d| &d.id == id) {
                    self.leave_detail();
                }
            }
            _ => {}
        }
        if matches!(event, Event::Progress(_))
            && matches!(self.model.busy, Busy::Working { fraction: None, .. })
        {
            self.ui.busy.pulse();
            if let Some(detail) = &self.detail {
                detail.busy.pulse();
            }
        }
        match effect {
            Effect::None => {}
            Effect::ShowReview => {
                if let Some(plan) = &self.model.review {
                    self.ui.nav.push(&review::page(plan, sender));
                }
            }
            Effect::ShowError {
                title,
                body,
                inspect_again,
            } => self.show_error(&title, &body, inspect_again, sender),
            Effect::OfferWithoutCommand { title, body } => {
                self.show_shadowed(&title, &body, sender);
            }
            Effect::OfferUpdateAnyway { body } => self.offer_update_anyway(&body, sender),
            Effect::AskNativeUpdate { message } => self.ask_native_update(&message, sender),
            Effect::Toast(text) => self.toast(&text),
            Effect::Close => {
                self.close_review();
                self.close();
            }
        }
    }

    fn show_error(
        &mut self,
        title: &str,
        body: &str,
        inspect_again: bool,
        sender: &ComponentSender<Self>,
    ) {
        let dialog = adw::AlertDialog::new(Some(title), Some(body));
        dialog.add_response("close", "Close");
        dialog.set_close_response("close");
        if inspect_again {
            dialog.add_response("again", "Inspect again");
            dialog.set_response_appearance("again", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("again"));
        }
        self.ask(&dialog, sender, |answer| {
            (answer == "again").then_some(Msg::InspectAgain)
        });
    }

    fn start_update(&mut self, id: String, accept_risks: bool) {
        if self.model.busy == Busy::Idle {
            let cancel = self.model.start(Op::Update);
            self.last_update = Some(id.clone());
            self.worker.emit(Cmd::Update {
                id,
                cancel,
                accept_risks,
            });
        }
    }

    fn offer_update_anyway(&mut self, body: &str, sender: &ComponentSender<Self>) {
        let dialog = adw::AlertDialog::new(Some("Update anyway?"), Some(body));
        dialog.add_response("cancel", "Keep current version");
        dialog.add_response("update", "Update anyway");
        dialog.set_response_appearance("update", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        self.ask(&dialog, sender, |answer| {
            (answer == "update").then_some(Msg::UpdateAnyway)
        });
    }

    fn ask_native_update(&mut self, message: &str, sender: &ComponentSender<Self>) {
        let dialog = adw::AlertDialog::new(Some("Update system-wide?"), Some(message));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("update", "Update system-wide");
        dialog.set_response_appearance("update", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        self.ask(&dialog, sender, |answer| {
            Some(Msg::NativeUpdateAnswered(answer == "update"))
        });
    }

    fn show_shadowed(&mut self, title: &str, body: &str, sender: &ComponentSender<Self>) {
        let dialog = adw::AlertDialog::new(Some(title), Some(body));
        dialog.add_response("close", "Close");
        dialog.add_response("without", "Install without command");
        dialog.set_response_appearance("without", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("without"));
        dialog.set_close_response("close");
        self.ask(&dialog, sender, |answer| {
            (answer == "without").then_some(Msg::InspectWithoutCommand)
        });
    }

    /// Shows the model's busy state: progress area and input sensitivity.
    fn refresh(&mut self) {
        let focus = self.focus();
        self.show_busy();
        if self.model.busy != Busy::Idle {
            if focus.is_some() && self.focus().is_none() {
                self.unfocused = focus;
                if let Some(detail) = &self.detail {
                    detail.park_focus();
                }
            }
        } else if !self.model.is_asking() {
            self.restore_focus();
        }
    }

    fn focus(&self) -> Option<gtk::Widget> {
        gtk::prelude::GtkWindowExt::focus(&self.ui.window)
    }

    /// Gives the focus back to the widget that lost it to an operation, unless
    /// the user has moved it since.
    fn restore_focus(&mut self) {
        let Some(widget) = self.unfocused.take() else {
            return;
        };
        let parked = self.detail.as_ref().is_some_and(Detail::is_focus_parked);
        let page = self.ui.nav.visible_page();
        if (parked || self.focus().is_none())
            && widget.is_sensitive()
            && page.is_some_and(|page| widget.is_ancestor(&page))
        {
            widget.grab_focus();
        }
    }

    fn show_busy(&self) {
        let ui = &self.ui;
        let idle = self.model.busy == Busy::Idle;
        ui.entry.set_sensitive(idle);
        ui.inspect.set_sensitive(idle);
        ui.browse.set_sensitive(idle);
        ui.found_slot.set_sensitive(idle);
        let close_requested = self.model.close_requested;
        ui.busy.show(&self.model.busy, close_requested);
        if let Some(detail) = &self.detail {
            detail.set_idle(idle);
            detail.busy.show(&self.model.busy, close_requested);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_opened_as_well_as_a_file() {
        let input = |arg: &str| opened_input(&gio::File::for_commandline_arg(arg));
        assert_eq!(input("/x/My App.deb"), "/x/My App.deb");
        assert_eq!(input("file:///x/My%20App.deb"), "/x/My App.deb");
        assert_eq!(input("https://h/o/a.deb?v=1"), "https://h/o/a.deb?v=1");
    }
}
