//! The installed-apps list and the per-app detail page.

use relm4::ComponentSender;
use relm4::adw;
use relm4::adw::prelude::*;
use relm4::gtk;

use crate::app::{App, Msg};
use crate::state::{AppRow, Busy, DETAIL_TITLES, Found, detail_rows, has_update_source, is_native};
use crate::worker::ListedApp;

/// The label, progress bar and Cancel button shown while an operation runs.
/// The root page and the detail page each own one.
pub struct BusyArea {
    pub root: gtk::Box,
    label: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
}

impl BusyArea {
    pub fn new(sender: &ComponentSender<App>) -> Self {
        let label = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let progress = gtk::ProgressBar::new();
        progress.set_pulse_step(0.1);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_halign(gtk::Align::End);
        cancel.connect_clicked({
            let sender = sender.clone();
            move |_| sender.input(Msg::CancelOp)
        });
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_visible(false);
        root.append(&label);
        root.append(&progress);
        root.append(&cancel);
        BusyArea {
            root,
            label,
            progress,
            cancel,
        }
    }

    /// Shows `busy`: hidden when idle, otherwise its label and progress, with
    /// Cancel only when the operation can be cancelled.
    pub fn show(&self, busy: &Busy, close_requested: bool) {
        self.root.set_visible(*busy != Busy::Idle);
        if let Busy::Working {
            label, fraction, ..
        } = busy
        {
            self.label.set_label(label);
            if let Some(share) = fraction {
                self.progress.set_fraction(*share);
            }
        }
        self.cancel.set_visible(busy.cancellable());
        self.cancel
            .set_sensitive(busy.cancellable() && !close_requested);
    }

    pub fn pulse(&self) {
        self.progress.pulse();
    }
}

/// The installed apps, or a status page when nothing is installed.
pub struct AppList {
    pub root: gtk::Widget,
    pub rows: Vec<AppRow>,
    /// The widgets of `rows`, in the same order.
    items: Vec<adw::ActionRow>,
}

impl AppList {
    pub fn new(rows: Vec<AppRow>, sender: &ComponentSender<App>) -> Self {
        if rows.is_empty() {
            let status = adw::StatusPage::builder()
                .title("No applications installed yet")
                .icon_name("application-x-executable-symbolic")
                .build();
            return AppList {
                root: status.upcast(),
                rows,
                items: Vec::new(),
            };
        }
        let group = adw::PreferencesGroup::builder()
            .title("Installed applications")
            .build();
        let items: Vec<_> = rows.iter().map(|row| item(row, sender)).collect();
        for item in &items {
            group.add(item);
        }
        AppList {
            root: group.upcast(),
            rows,
            items,
        }
    }

    /// The index of the row that has the focus.
    pub fn focused(&self) -> Option<usize> {
        self.items.iter().position(|item| item.is_focus())
    }

    pub fn focus(&self, index: usize) {
        if let Some(item) = self.items.get(index) {
            item.grab_focus();
        }
    }

    /// Focuses the row of the app `id`, if it is listed.
    pub fn focus_app(&self, id: &str) {
        if let Some(index) = self.rows.iter().position(|row| row.id == id) {
            self.focus(index);
        }
    }
}

fn item(row: &AppRow, sender: &ComponentSender<App>) -> adw::ActionRow {
    let item = adw::ActionRow::new();
    item.set_use_markup(false);
    item.set_title(&row.name);
    item.set_subtitle(&format!("{} · {}", row.version, row.format));
    item.set_activatable(true);
    if row.update.is_some() {
        item.add_suffix(&update_pill());
    }
    item.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    let id = row.id.clone();
    item.connect_activated({
        let sender = sender.clone();
        move |_| sender.input(Msg::OpenApp(id.clone()))
    });
    item
}

/// The apps a search found, each opening its review page.
pub fn found(found: &Found, sender: &ComponentSender<App>) -> gtk::Widget {
    let clear = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .tooltip_text("Close the search results")
        .valign(gtk::Align::Center)
        .build();
    clear.add_css_class("flat");
    clear.connect_clicked({
        let sender = sender.clone();
        move |_| sender.input(Msg::CloseSearch)
    });
    let query = gtk::glib::markup_escape_text(&found.query);
    let group = adw::PreferencesGroup::builder()
        .title(if found.results.hits.is_empty() {
            format!("No apps found for “{query}”")
        } else {
            format!("Apps found for “{query}”")
        })
        .header_suffix(&clear)
        .build();
    if !found.results.problems.is_empty() {
        let problems = found.results.problems.join("\n");
        group.set_description(Some(&gtk::glib::markup_escape_text(&problems)));
    }
    for hit in &found.results.hits {
        let item = adw::ActionRow::new();
        item.set_use_markup(false);
        item.set_title(&hit.name);
        item.set_subtitle(&if hit.description.is_empty() {
            hit.facts()
        } else {
            format!("{}\n{}", hit.facts(), hit.description)
        });
        item.set_subtitle_lines(3);
        item.set_activatable(true);
        item.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        item.connect_activated({
            let sender = sender.clone();
            let hit = hit.clone();
            move |_| sender.input(Msg::Pick(hit.clone()))
        });
        group.add(&item);
    }
    group.upcast()
}

fn update_pill() -> gtk::Label {
    let pill = gtk::Label::new(Some("Update available"));
    pill.add_css_class("caption");
    pill.add_css_class("accent");
    pill.set_valign(gtk::Align::Center);
    pill
}

/// Tells the detail page apart from the review page that can lie on top of it.
pub const DETAIL_TAG: &str = "detail";

/// The detail page of one installed app. Its widgets are updated in place
/// when the list changes.
pub struct Detail {
    pub id: String,
    pub page: adw::NavigationPage,
    /// One row for each of `DETAIL_TITLES`; those without a value are hidden.
    rows: Vec<adw::ActionRow>,
    update: gtk::Button,
    rollback: gtk::Button,
    actions: gtk::Box,
    pub busy: BusyArea,
}

impl Detail {
    pub fn new(app: &ListedApp, has_update: bool, sender: &ComponentSender<App>) -> Self {
        let list = gtk::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk::SelectionMode::None);
        let rows = DETAIL_TITLES.map(|title| {
            let row = adw::ActionRow::new();
            row.set_use_markup(false);
            row.set_title(title);
            row.set_subtitle_selectable(true);
            list.append(&row);
            row
        });

        let update = gtk::Button::with_label("Update");
        update.connect_clicked({
            let sender = sender.clone();
            let id = app.record.id.clone();
            move |_| sender.input(Msg::UpdateApp(id.clone()))
        });
        let rollback = gtk::Button::with_label("Rollback");
        rollback.connect_clicked({
            let sender = sender.clone();
            let id = app.record.id.clone();
            move |_| sender.input(Msg::RollbackApp(id.clone()))
        });
        let remove = gtk::Button::with_label("Remove");
        remove.add_css_class("destructive-action");
        remove.connect_clicked({
            let sender = sender.clone();
            let id = app.record.id.clone();
            move |_| sender.input(Msg::RemoveClicked(id.clone()))
        });
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_halign(gtk::Align::End);
        actions.append(&update);
        actions.append(&rollback);
        actions.append(&remove);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
        content.set_margin_top(18);
        content.set_margin_bottom(18);
        content.set_margin_start(16);
        content.set_margin_end(16);
        let busy = BusyArea::new(sender);
        content.append(&list);
        content.append(&busy.root);
        content.append(&actions);
        let clamp = adw::Clamp::builder()
            .maximum_size(560)
            .child(&content)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&clamp)
            .build();
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        toolbar.set_content(Some(&scroll));

        let page = adw::NavigationPage::new(&toolbar, &app.record.name);
        page.set_tag(Some(DETAIL_TAG));

        let detail = Detail {
            id: app.record.id.clone(),
            page,
            rows: rows.into(),
            update,
            rollback,
            actions,
            busy,
        };
        detail.refresh(app, has_update);
        detail
    }

    /// Shows the app as it is now, with only the buttons that can work.
    pub fn refresh(&self, app: &ListedApp, has_update: bool) {
        let focused = [&self.update, &self.rollback]
            .into_iter()
            .find(|button| button.is_focus());
        self.page.set_title(&app.record.name);
        let values = detail_rows(app);
        for row in &self.rows {
            let value = values.iter().find(|(title, _)| row.title() == *title);
            row.set_visible(value.is_some());
            if let Some((_, value)) = value {
                row.set_subtitle(value);
            }
        }
        self.update.set_visible(has_update_source(&app.record));
        self.rollback.set_visible(!is_native(&app.record));
        self.rollback.set_sensitive(app.older.is_some());
        self.set_update_known(has_update);
        if focused.is_some_and(|button| !button.get_visible() || !button.get_sensitive()) {
            self.park_focus();
        }
    }

    /// Puts the focus on something that is always usable, so that the keys for
    /// going back work when the focused button is not.
    pub fn park_focus(&self) {
        self.rows[0].grab_focus();
    }

    pub fn is_focus_parked(&self) -> bool {
        self.rows[0].is_focus()
    }

    /// The buttons are usable only while no operation runs.
    pub fn set_idle(&self, idle: bool) {
        self.actions.set_sensitive(idle);
    }

    fn set_update_known(&self, known: bool) {
        if known {
            self.update.add_css_class("suggested-action");
        } else {
            self.update.remove_css_class("suggested-action");
        }
    }
}

/// What the remove dialog says is removed.
pub fn remove_body(native: bool) -> &'static str {
    if native {
        "It is removed from the system with your package manager."
    } else {
        "The application and its launcher entry are removed."
    }
}

/// Asks whether to remove `name`; the answer `remove` does. Cancel is the default.
pub fn remove_dialog(name: &str, native: bool) -> adw::AlertDialog {
    let dialog = adw::AlertDialog::new(Some(&format!("Remove {name}?")), Some(remove_body(native)));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_remove_names_the_package_manager() {
        assert_eq!(
            remove_body(true),
            "It is removed from the system with your package manager."
        );
        assert!(remove_body(false).contains("launcher entry"));
    }
}
