use std::collections::VecDeque;
use std::path::Path;

use percent_encoding::percent_decode_str;
use unpakt_core::Error;
use unpakt_core::cancel::Cancel;
use unpakt_core::compat::Verdict;
use unpakt_core::engine::{AddOpts, InstallPlan, NATIVE_BACKEND, Route, UpdateInfo};
use unpakt_core::manifest::{AppRecord, VersionRecord};
use unpakt_core::model::SourceKind;
use unpakt_core::progress::Progress;
use unpakt_core::search::{SearchHit, SearchResults, is_search};

use crate::worker::{Cmd, Event, ListedApp, Op};

/// Turns pasted or typed input into the URL or path it names. Surrounding
/// whitespace is dropped, `file://` URIs are decoded to a path, and empty
/// input yields `None`.
pub fn normalize_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.strip_prefix("file://") {
        Some(path) => percent_decode_str(path)
            .decode_utf8()
            .ok()
            .map(|decoded| decoded.into_owned()),
        None => Some(trimmed.to_string()),
    }
}

/// Download progress as a share of the total, clamped to `0.0..=1.0`. `None`
/// when the total is unknown, so the view shows indeterminate progress.
pub fn fraction(done: u64, total: Option<u64>) -> Option<f64> {
    match total {
        None | Some(0) => None,
        Some(total) => Some((done as f64 / total as f64).clamp(0.0, 1.0)),
    }
}

/// The installed label, followed by the package's own version string in
/// parentheses when that differs. Same rule as the CLI summary.
fn version_text(label: &str, raw: Option<&str>) -> String {
    match raw {
        Some(raw) if raw != label && !label.starts_with(&format!("{raw}+")) => {
            format!("{label} ({raw})")
        }
        _ => label.to_string(),
    }
}

/// The rows of the review screen, in display order. Warnings are not rows;
/// the view lists them separately.
pub fn review_rows(p: &InstallPlan) -> Vec<(&'static str, String)> {
    let plan = &p.plan;
    let mut rows = vec![
        ("Name", plan.name.clone()),
        (
            "Version",
            version_text(&plan.label, plan.payload.version.as_deref()),
        ),
        ("App id", plan.id.clone()),
        ("Source", p.source.location.clone()),
        ("File", plan.artifact.file_name.clone()),
        (
            "Format",
            format!("{} → {}", plan.payload.format.as_str(), p.backend),
        ),
        (
            "Command",
            p.command.clone().unwrap_or_else(|| "none".into()),
        ),
        (
            "Launcher entry",
            if p.want_desktop { "yes" } else { "no" }.into(),
        ),
    ];
    if let Some(text) = p.replaces_text() {
        rows.insert(2, ("Replaces", text));
    }
    if let Some(verdict) = &p.compat {
        rows.push(("Compatibility", verdict.label().into()));
    }
    match p.route() {
        Some(Route::Native) => rows.push(("Install", "system-wide with PackageKit".into())),
        Some(Route::Extract) => rows.push((
            "Install",
            match &p.native_skipped {
                Some(why) => format!("for you only ({why})"),
                None => "for you only".into(),
            },
        )),
        Some(Route::Refused) | None => {}
    }
    rows
}

/// The compatibility findings as `(blocking, detail)`; notes do not block.
pub fn compat_findings(p: &InstallPlan) -> Vec<(bool, String)> {
    p.compat
        .as_ref()
        .map(|v| {
            v.findings()
                .iter()
                .map(|f| (!f.note, f.detail.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// What the review page offers for a plan.
#[derive(Debug, PartialEq)]
pub enum ReviewAction {
    Install,
    InstallAnyway,
    /// A native install: ask for `consent` first. `for_me_only` says whether
    /// extracting into the user directory is an alternative.
    InstallSystemWide {
        consent: String,
        for_me_only: bool,
    },
    Blocked(String),
}

pub fn review_action(p: &InstallPlan) -> ReviewAction {
    if let Some(consent) = p.consent() {
        return ReviewAction::InstallSystemWide {
            // An app is either for the whole system or for one user, not both.
            for_me_only: p.replaces.is_none()
                && !matches!(consent.verdict, Some(Verdict::NeedsContainer(_))),
            consent: consent.message(),
        };
    }
    match &p.compat {
        Some(Verdict::Risky(_)) => ReviewAction::InstallAnyway,
        Some(Verdict::NeedsContainer(_)) => ReviewAction::Blocked(
            p.blocked()
                .unwrap_or_else(|| "this package cannot be installed here".into()),
        ),
        _ => ReviewAction::Install,
    }
}

/// One line of the installed-apps list.
#[derive(Debug, Clone, PartialEq)]
pub struct AppRow {
    pub id: String,
    pub name: String,
    pub version: String,
    pub format: String,
    /// The latest version, when it differs from the installed one.
    pub update: Option<String>,
}

/// The installed apps for the list view, sorted by name ignoring case.
pub fn app_rows<'a>(
    apps: impl IntoIterator<Item = &'a AppRecord>,
    updates: &[UpdateInfo],
) -> Vec<AppRow> {
    let mut rows: Vec<AppRow> = apps
        .into_iter()
        .map(|app| AppRow {
            id: app.id.clone(),
            name: app.name.clone(),
            version: app.current.clone(),
            format: app.format.as_str().to_string(),
            update: updates
                .iter()
                .find(|u| u.id == app.id)
                .map(|u| u.latest.clone()),
        })
        .collect();
    rows.sort_by_key(|row| row.name.to_lowercase());
    rows
}

/// Whether the system package manager owns this app.
pub fn is_native(app: &AppRecord) -> bool {
    app.backend == NATIVE_BACKEND
}

/// Whether there is somewhere to look for updates.
pub fn has_update_source(app: &AppRecord) -> bool {
    app.source.kind != SourceKind::LocalFile
}

/// The version a rollback of `app` goes to: the one before the version in use.
/// `versions` has the newest first, as the engine returns them.
pub fn older_version(app: &AppRecord, versions: &[VersionRecord]) -> Option<String> {
    if is_native(app) {
        return None;
    }
    let mut from_current = versions.iter().skip_while(|v| v.label != app.current);
    from_current.nth(1).map(|v| v.label.clone())
}

/// The titles of all rows a detail page can have, in display order.
pub const DETAIL_TITLES: [&str; 7] = [
    "Name",
    "Version",
    "Format",
    "Source",
    "Installation",
    "Updates",
    "Rollback",
];

/// The rows of an app's detail page. Those about updates and rollback say why
/// a button is missing or disabled.
pub fn detail_rows(app: &ListedApp) -> Vec<(&'static str, String)> {
    let record = &app.record;
    let mut rows = vec![
        ("Name", record.name.clone()),
        ("Version", record.current.clone()),
        ("Format", record.format.as_str().into()),
        ("Source", record.source.location.clone()),
    ];
    let native = is_native(record);
    if native {
        rows.push((
            "Installation",
            "Installed system-wide with PackageKit".into(),
        ));
    }
    if !has_update_source(record) {
        let how = "Installed from a local file. To update it, open the newer file.";
        rows.push(("Updates", how.into()));
    }
    let rollback = match &app.older {
        _ if native => "Not possible for an app that is installed system-wide".into(),
        Some(label) => format!("Goes back to {label}"),
        None => "There is no older version to go back to".into(),
    };
    rows.push(("Rollback", rollback));
    rows
}

/// The row that gets the focus when `new` takes the place of `old`, whose row at
/// `focused` had it: the same app, or its neighbour when that app is gone.
pub fn row_to_focus(old: &[AppRow], new: &[AppRow], focused: usize) -> Option<usize> {
    let id = &old.get(focused)?.id;
    let same = new.iter().position(|row| row.id == *id);
    same.or_else(|| new.len().checked_sub(1).map(|last| focused.min(last)))
}

/// What the engine is doing right now, for the progress view.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Busy {
    #[default]
    Idle,
    Working {
        op: Op,
        label: String,
        fraction: Option<f64>,
        waiting: bool,
        /// The system package manager is changing the system; it cannot be stopped.
        system: bool,
    },
}

impl Busy {
    /// Whether Cancel can stop what is running. Rolling back and removing run
    /// with a token nothing can cancel.
    pub fn cancellable(&self) -> bool {
        matches!(
            self,
            Busy::Working { op, system: false, .. } if !matches!(op, Op::Rollback | Op::Remove)
        )
    }
}

/// The answer to a search.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub query: String,
    pub results: SearchResults,
}

/// The window's state. The view sends the command returned by `start` and
/// applies the `Effect` returned by `on_event`.
#[derive(Debug, Default)]
pub struct Model {
    pub busy: Busy,
    pub close_requested: bool,
    /// The updates found by the last check that still apply.
    pub updates: Vec<UpdateInfo>,
    /// The search shown above the installed apps.
    pub found: Option<Found>,
    /// The inspected plan waiting on the review page.
    pub review: Option<Box<InstallPlan>>,
    /// Opened files and links whose review has not started, the next one first.
    waiting: VecDeque<String>,
    /// How many dialogs wait for an answer.
    dialogs: usize,
    /// What the running search looks for.
    searching: String,
    /// Cancels the running operation.
    cancel: Option<Cancel>,
    /// A change succeeded and its fresh list has not arrived yet.
    list_pending: bool,
    /// The last inspected input and its options, for retries.
    last_inspect: Option<(String, AddOpts)>,
    /// Where the answer to the native update question goes.
    native_reply: Option<std::sync::mpsc::Sender<bool>>,
    /// The last native update question was answered no.
    native_declined: bool,
}

/// What the view must do after files or links were opened.
#[derive(Debug, Default)]
pub struct Opened {
    /// The commands to send now.
    pub cmds: Vec<Cmd>,
    /// What to tell the user about those that did not open right away.
    pub notice: Option<String>,
}

/// What the view must do after an event.
#[derive(Debug, PartialEq)]
pub enum Effect {
    None,
    ShowReview,
    ShowError {
        title: String,
        body: String,
        inspect_again: bool,
    },
    /// The install failed because the command name is taken on the system.
    OfferWithoutCommand {
        title: String,
        body: String,
    },
    /// The update brings compatibility problems the user has not accepted.
    OfferUpdateAnyway {
        body: String,
    },
    /// A native update waits for consent; answer with `answer_native`.
    AskNativeUpdate {
        message: String,
    },
    Toast(String),
    Close,
}

impl Model {
    /// Marks `op` as running and returns the cancel handle to send with its command.
    pub fn start(&mut self, op: Op) -> Cancel {
        let cancel = Cancel::new();
        self.busy = Busy::Working {
            op,
            label: starting_label(op).into(),
            fraction: None,
            waiting: false,
            system: false,
        };
        self.cancel = Some(cancel.clone());
        self.list_pending = false;
        cancel
    }

    /// Searches for `input` when it is a name, and inspects it otherwise. The
    /// caller checks that nothing else is running.
    pub fn submit(&mut self, input: String) -> Cmd {
        if !is_search(&input) {
            return self.inspect(input);
        }
        self.searching = input.clone();
        let cancel = self.start(Op::Search);
        Cmd::Search {
            query: input,
            cancel,
        }
    }

    /// Starts inspecting an app that a search found.
    pub fn pick(&mut self, hit: &SearchHit) -> Option<Cmd> {
        let opts = AddOpts {
            pattern: hit.pattern.clone(),
            ..AddOpts::default()
        };
        self.idle().then(|| self.inspect_with(hit.url(), opts))
    }

    /// Keeps the shown search in step with `e`: installing an app ends it.
    fn track_search(&mut self, e: &Event) {
        match e {
            Event::Found(results) => {
                self.found = Some(Found {
                    query: std::mem::take(&mut self.searching),
                    results: results.clone(),
                });
            }
            Event::Installed(_) => self.found = None,
            _ => {}
        }
    }

    /// Starts inspecting `input` and returns the command to send. The caller
    /// checks that nothing else is running.
    pub fn inspect(&mut self, input: String) -> Cmd {
        self.inspect_with(input, AddOpts::default())
    }

    /// Opens files or links from outside, one at a time: the first one replaces
    /// the open review. All of them wait instead while an operation runs or a
    /// dialog is open, whose answer must not reach another app's review.
    pub fn open(&mut self, inputs: Vec<String>) -> Opened {
        let mut opened = Opened::default();
        if self.close_requested {
            opened.notice = inputs.first().map(|input| {
                format!(
                    "unpakt is closing. Open {} again afterwards",
                    quoted_name(input)
                )
            });
            return opened;
        }
        let mut inputs = VecDeque::from(inputs);
        if self.idle()
            && !self.is_asking()
            && let Some(first) = inputs.pop_front()
        {
            self.waiting.retain(|input| *input != first);
            opened.cmds.extend(self.end_review());
            opened.cmds.push(self.inspect(first));
        }
        let mut added = 0;
        for input in &inputs {
            if !self.is_open(input) && !self.waiting.contains(input) {
                self.waiting.push_back(input.clone());
                added += 1;
            }
        }
        opened.notice = match (added, self.waiting.back(), inputs.front()) {
            (0, _, None) => None,
            (0, _, Some(input)) => Some(format!("{} is already being opened", quoted_name(input))),
            (1, Some(input), _) => Some(format!("{} will open next", quoted_name(input))),
            _ => Some(format!("{added} more files will open next, one at a time")),
        };
        opened
    }

    /// Starts on the next waiting file once nothing else needs the user.
    pub fn open_next(&mut self) -> Option<Cmd> {
        if !self.idle() || self.is_asking() || self.review.is_some() {
            return None;
        }
        let input = self.waiting.pop_front()?;
        Some(self.inspect(input))
    }

    /// Whether `input` is being inspected, reviewed or installed.
    fn is_open(&self, input: &str) -> bool {
        let handling = self.review.is_some()
            || matches!(
                self.busy,
                Busy::Working {
                    op: Op::Inspect | Op::Install,
                    ..
                }
            );
        handling && self.last_inspect.as_ref().is_some_and(|(i, _)| i == input)
    }

    pub fn dialog_opened(&mut self) {
        self.dialogs += 1;
    }

    /// Whether a dialog waits for an answer.
    pub fn is_asking(&self) -> bool {
        self.dialogs > 0
    }

    pub fn dialog_answered(&mut self) {
        self.dialogs -= 1;
    }

    /// Ends the open review, if any, and returns the command that deletes what
    /// was downloaded for it.
    pub fn end_review(&mut self) -> Option<Cmd> {
        self.review.take().map(Cmd::Discard)
    }

    /// Inspects the last input again with the same options.
    pub fn inspect_again(&mut self) -> Option<Cmd> {
        let (input, opts) = self.last_inspect.clone()?;
        self.idle().then(|| self.inspect_with(input, opts))
    }

    /// Inspects the last input again, leaving out the command.
    pub fn inspect_without_command(&mut self) -> Option<Cmd> {
        let (input, opts) = self.last_inspect.clone()?;
        let opts = AddOpts {
            no_bin: true,
            ..opts
        };
        self.idle().then(|| self.inspect_with(input, opts))
    }

    /// Inspects the last input again, extracting into the user directory
    /// instead of installing system-wide.
    pub fn inspect_for_me_only(&mut self) -> Option<Cmd> {
        let (input, opts) = self.last_inspect.clone()?;
        let opts = AddOpts {
            extract: true,
            ..opts
        };
        self.idle().then(|| self.inspect_with(input, opts))
    }

    /// A background reload of the installed apps, for when the window regains
    /// focus. It never makes the model busy, and is skipped while busy.
    pub fn refresh_list(&self) -> Option<Cmd> {
        self.idle().then_some(Cmd::List)
    }

    pub fn has_update(&self, id: &str) -> bool {
        self.updates.iter().any(|u| u.id == id)
    }

    /// The update check that `e` calls for. Another version is in use after an
    /// update or a rollback, so what was known about updates is out of date;
    /// removing an app or finding it up to date tells nothing new.
    pub fn check_after(&self, e: &Event) -> Option<Cmd> {
        let switched = matches!(
            e,
            Event::Updated { label: Some(_), .. } | Event::RolledBack { .. }
        );
        (switched && !self.close_requested).then_some(Cmd::CheckUpdates)
    }

    /// Keeps the known updates in step with `e`.
    fn track_updates(&mut self, e: &Event) {
        match e {
            Event::Updates { available, .. } => self.updates = available.clone(),
            Event::Updated { id, .. } | Event::RolledBack { id, .. } | Event::Removed { id } => {
                self.updates.retain(|u| u.id != *id);
            }
            _ => {}
        }
    }

    fn idle(&self) -> bool {
        self.busy == Busy::Idle
    }

    fn inspect_with(&mut self, input: String, opts: AddOpts) -> Cmd {
        self.last_inspect = Some((input.clone(), opts.clone()));
        let cancel = self.start(Op::Inspect);
        Cmd::Inspect {
            input,
            opts,
            cancel,
        }
    }

    /// Applies one worker event to the state and says what the view must do.
    pub fn on_event(&mut self, e: &Event) -> Effect {
        self.track_updates(e);
        self.track_search(e);
        if let Event::Inspected(plan) = e {
            self.review = Some(plan.clone());
        }
        if let Event::Progress(progress) = e {
            if let Busy::Working {
                op,
                label,
                fraction: share,
                waiting,
                system,
                ..
            } = &mut self.busy
            {
                *waiting = matches!(progress, Progress::WaitingForLock);
                *share = None;
                *system |= matches!(progress, Progress::SystemChange { .. });
                *label = match progress {
                    Progress::WaitingForLock => {
                        "Waiting for another unpakt operation to finish…".into()
                    }
                    Progress::Fetching => "Looking up the release…".into(),
                    Progress::Downloading { file, done, total } => {
                        *share = fraction(*done, *total);
                        format!("Downloading {file}…")
                    }
                    Progress::Inspecting => "Inspecting…".into(),
                    Progress::Installing => "Installing…".into(),
                    Progress::WaitingForAuthorization => "Waiting for authorization…".into(),
                    Progress::SystemChange { percent } => {
                        *share = percent.map(|p| f64::from(p.min(100)) / 100.0);
                        if *op == Op::Remove {
                            "Removing with the system package manager…".into()
                        } else {
                            "Installing with the system package manager…".into()
                        }
                    }
                };
            }
            return Effect::None;
        }

        // The worker is waiting for the answer; the operation stays running.
        if let Event::ConfirmNative { message, reply, .. } = e {
            // Closing already: nobody is left to ask.
            if self.close_requested {
                let _ = reply.send(false);
                return Effect::None;
            }
            self.native_reply = Some(reply.clone());
            return Effect::AskNativeUpdate {
                message: message.clone(),
            };
        }

        // A successful change is followed by `Event::Apps` with the fresh list.
        // Stay busy until that arrives so no new operation can start in between,
        // unless the window is closing, which needs no further events.
        if matches!(self.busy, Busy::Working { .. })
            && matches!(
                e,
                Event::Installed(_)
                    | Event::Updated { .. }
                    | Event::RolledBack { .. }
                    | Event::Removed { .. }
            )
        {
            if self.close_requested {
                self.busy = Busy::Idle;
                self.cancel = None;
                return Effect::Close;
            }
            self.list_pending = true;
            return match e {
                Event::Installed(app) => {
                    Effect::Toast(format!("Installed {} {}", app.name, app.current))
                }
                _ => Effect::None,
            };
        }

        // Startup and background reads never go through `start`, so their
        // results must not end an operation the user is running. Only the list
        // that follows a successful change does.
        if let Busy::Working { op: running, .. } = &self.busy {
            match e {
                Event::Updates { .. } => return Effect::None,
                Event::Apps(_) if !self.list_pending => return Effect::None,
                Event::Failed { op, error }
                    if matches!(op, Op::List | Op::Check)
                        && op != running
                        && !(self.list_pending && *op == Op::List) =>
                {
                    return Effect::ShowError {
                        title: failure_title(*op).into(),
                        body: failure_body(error),
                        inspect_again: false,
                    };
                }
                _ => {}
            }
        }

        let was_working = matches!(self.busy, Busy::Working { .. });
        // A background reload that fails while nothing runs is not worth a dialog.
        if !was_working && matches!(e, Event::Failed { op: Op::List, .. }) {
            return Effect::Toast("Could not refresh the app list".into());
        }
        self.busy = Busy::Idle;
        self.cancel = None;
        self.list_pending = false;

        let declined = std::mem::take(&mut self.native_declined);
        let effect = match e {
            Event::Failed {
                error: Error::Interrupted,
                ..
            } => Effect::Toast("Cancelled".into()),
            // The person said no; that is a choice, not a failure.
            Event::Failed {
                op: Op::Update,
                error: Error::Refused(_),
            } if declined => Effect::Toast("Update cancelled".into()),
            Event::Failed {
                op: Op::Install,
                error: Error::Shadowed { command, by },
            } => Effect::OfferWithoutCommand {
                title: "Command already exists".into(),
                body: shadowed_body(command, by),
            },
            Event::Failed {
                op: Op::Install,
                error: Error::SensitiveCommand { command },
            } => Effect::OfferWithoutCommand {
                title: "Command not allowed".into(),
                body: without_command_body(
                    &format!(
                        "This package wants to be the command `{command}`, which is used with \
                         passwords or keys."
                    ),
                    command,
                ),
            },
            Event::Failed {
                op: Op::Install,
                error: Error::CommandTaken { command, app },
            } => Effect::OfferWithoutCommand {
                title: "Command already exists".into(),
                body: without_command_body(
                    &format!("`{command}` is already the command of the app {app}."),
                    command,
                ),
            },
            Event::Failed {
                op: Op::Update,
                error: Error::NeedsAcceptance(message),
            } => Effect::OfferUpdateAnyway {
                body: message.clone(),
            },
            Event::Failed { op, error } => Effect::ShowError {
                title: failure_title(*op).into(),
                body: failure_body(error),
                inspect_again: *op == Op::Install && matches!(error, Error::Conflict(_)),
            },
            Event::Inspected(_) => Effect::ShowReview,
            _ => Effect::None,
        };

        if was_working && self.close_requested {
            Effect::Close
        } else {
            effect
        }
    }

    /// Answers the pending native update question. Only the first answer
    /// counts; later calls send nothing.
    pub fn answer_native(&mut self, yes: bool) {
        if let Some(reply) = self.native_reply.take() {
            let _ = reply.send(yes);
            self.native_declined = !yes;
        }
    }

    /// Cancels the running operation, if any. The worker then reports the
    /// outcome as usual.
    pub fn cancel_op(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    /// Returns `true` when the window may close now. While an operation runs,
    /// it is cancelled instead and the close waits for its final event.
    pub fn request_close(&mut self) -> bool {
        self.waiting.clear();
        if let Busy::Working { .. } = self.busy {
            self.close_requested = true;
            // The worker may be waiting for an answer that will never come.
            self.answer_native(false);
            self.cancel_op();
            false
        } else {
            true
        }
    }
}

fn starting_label(op: Op) -> &'static str {
    match op {
        Op::Search => "Searching…",
        Op::Inspect => "Inspecting…",
        Op::Install => "Installing…",
        Op::Check => "Checking for updates…",
        Op::Update => "Updating…",
        Op::Rollback => "Rolling back…",
        Op::Remove => "Removing…",
        Op::List => "Loading…",
    }
}

/// The file name in `input`, a path or a link, for a message.
fn quoted_name(input: &str) -> String {
    let name = Path::new(input).file_name();
    let name = name.map_or(input.into(), |name| name.to_string_lossy());
    format!("“{name}”")
}

/// The message for the dialog. The engine's wording for an app that is
/// already installed names the CLI; the window points at its own list.
fn failure_body(error: &Error) -> String {
    match error {
        Error::Conflict(msg) => match msg.split_once("; use `unpakt update") {
            Some((head, _)) => {
                format!("{head}. To get a newer version, use Update in the installed list.")
            }
            None => error.to_string(),
        },
        _ => error.to_string(),
    }
}

fn shadowed_body(command: &str, by: &Path) -> String {
    let dir = by.parent().unwrap_or(by).display();
    without_command_body(
        &format!("`{command}` is already provided by {dir}."),
        command,
    )
}

fn without_command_body(reason: &str, command: &str) -> String {
    format!(
        "{reason} Install without adding the `{command}` command? The app still gets its \
         launcher entry."
    )
}

fn failure_title(op: Op) -> &'static str {
    match op {
        Op::Search => "Could not search",
        Op::Inspect => "Could not read this input",
        Op::Install => "Could not install",
        Op::Check => "Could not check for updates",
        Op::Update => "Could not update",
        Op::Rollback => "Could not roll back",
        Op::Remove => "Could not remove",
        Op::List => "Could not load apps",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use unpakt_core::Layout;
    use unpakt_core::engine::{Engine, Route};
    use unpakt_core::host::Host;
    use unpakt_core::manifest::AppRecord;
    use unpakt_core::model::{FormatKind, SourceCfg, SourceKind};
    use unpakt_core::packagekit::{PackageKit, PkEvent, PkPackage};

    #[test]
    fn normalize_input_cases() {
        assert_eq!(
            normalize_input("  https://github.com/o/r \n"),
            Some("https://github.com/o/r".into())
        );
        assert_eq!(normalize_input("\n\t "), None);
        assert_eq!(
            normalize_input("file:///home/u/My%20Apps/x.AppImage"),
            Some("/home/u/My Apps/x.AppImage".into())
        );
        assert_eq!(
            normalize_input("/tmp/x.tar.gz"),
            Some("/tmp/x.tar.gz".into())
        );
    }

    #[test]
    fn fraction_without_total_is_none() {
        assert_eq!(fraction(10, None), None);
        assert_eq!(fraction(10, Some(0)), None);
        assert_eq!(fraction(5, Some(10)), Some(0.5));
        assert_eq!(fraction(20, Some(10)), Some(1.0));
    }

    fn fixture_tarball(dir: &Path) -> PathBuf {
        let path = dir.join("unpakt-fixture-tool-1.0.tar.gz");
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
                "unpakt-fixture-tool/bin/unpakt-fixture-tool",
                &body[..],
            )
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn app(id: &str, name: &str, current: &str) -> AppRecord {
        AppRecord {
            id: id.into(),
            name: name.into(),
            format: FormatKind::Tarball,
            backend: "tarball".into(),
            source: SourceCfg {
                kind: SourceKind::LocalFile,
                location: "/x.tar.gz".into(),
                pattern: None,
            },
            current: current.into(),
            desktop: false,
            command: None,
        }
    }

    #[test]
    fn review_rows_follow_the_cli_summary() {
        let tmp = tempfile::tempdir().unwrap();
        let tarball = fixture_tarball(tmp.path());
        let engine = Engine::new(
            Layout::under(tmp.path()),
            Host {
                fuse2: true,
                ..Host::detect()
            },
        )
        .unwrap();
        let mut plan = engine
            .inspect(tarball.to_str().unwrap(), AddOpts::default())
            .unwrap();

        let names: Vec<&str> = review_rows(&plan).iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "Name",
                "Version",
                "App id",
                "Source",
                "File",
                "Format",
                "Command",
                "Launcher entry",
            ]
        );
        let rows = review_rows(&plan);
        assert_eq!(rows[0].1, plan.plan.name);
        assert_eq!(rows[1].1, plan.plan.label);
        assert_eq!(rows[2].1, plan.plan.id);
        assert_eq!(rows[3].1, plan.source.location);
        assert_eq!(rows[4].1, plan.plan.artifact.file_name);
        assert_eq!(rows[5].1, format!("tarball → {}", plan.backend));
        assert_eq!(rows[6].1, "unpakt-fixture-tool");
        assert_eq!(rows[7], ("Launcher entry", "no".to_string()));

        plan.command = Some("unpakt-fixture-tool --run".into());
        plan.want_desktop = true;
        plan.plan.payload.version = Some("1.0.3-rc".into());
        let rows = review_rows(&plan);
        assert_eq!(rows[1].1, format!("{} (1.0.3-rc)", plan.plan.label));
        assert_eq!(rows[6].1, "unpakt-fixture-tool --run");
        assert_eq!(rows[7], ("Launcher entry", "yes".to_string()));
        plan.command = None;
        assert_eq!(review_rows(&plan)[6].1, "none");
    }

    fn finding(detail: &str, note: bool) -> unpakt_core::compat::Finding {
        unpakt_core::compat::Finding {
            tag: "glibc",
            detail: detail.into(),
            note,
        }
    }

    fn tarball_plan(tmp: &Path) -> InstallPlan {
        let tarball = fixture_tarball(tmp);
        let engine = Engine::new(
            Layout::under(tmp),
            Host {
                fuse2: true,
                ..Host::detect()
            },
        )
        .unwrap();
        engine
            .inspect(tarball.to_str().unwrap(), AddOpts::default())
            .unwrap()
    }

    #[test]
    fn review_rows_include_compatibility_for_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = tarball_plan(tmp.path());
        assert!(
            review_rows(&plan)
                .iter()
                .all(|(n, _)| *n != "Compatibility")
        );
        plan.compat = Some(Verdict::Risky(vec![finding("needs glibc 2.99", false)]));
        let rows = review_rows(&plan);
        assert_eq!(
            rows.last().unwrap(),
            &("Compatibility", "risky".to_string())
        );
    }

    #[test]
    fn review_says_what_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = tarball_plan(tmp.path());
        assert!(review_rows(&plan).iter().all(|(n, _)| *n != "Replaces"));
        plan.replaces = Some(replaces("0.9"));
        assert_eq!(
            review_rows(&plan)[2],
            ("Replaces", "0.9, which is kept for a rollback".into())
        );
    }

    fn replaces(current: &str) -> unpakt_core::engine::Replaces {
        unpakt_core::engine::Replaces {
            current: current.into(),
            with_older: false,
        }
    }

    #[test]
    fn a_system_wide_app_is_not_replaced_for_one_user() {
        let offered = |plan: &InstallPlan| match review_action(plan) {
            ReviewAction::InstallSystemWide { for_me_only, .. } => for_me_only,
            other => panic!("unexpected {other:?}"),
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = deb_plan(tmp.path(), true, AddOpts::default());
        assert!(offered(&plan));
        plan.replaces = Some(replaces("0.9"));
        assert!(!offered(&plan));
    }

    #[test]
    fn review_action_follows_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = tarball_plan(tmp.path());
        assert_eq!(review_action(&plan), ReviewAction::Install);
        plan.compat = Some(Verdict::Ok(vec![finding("a note", true)]));
        assert_eq!(review_action(&plan), ReviewAction::Install);
        plan.compat = Some(Verdict::Risky(vec![finding("odd", false)]));
        assert_eq!(review_action(&plan), ReviewAction::InstallAnyway);
        plan.compat = Some(Verdict::NeedsContainer(vec![finding("too new", false)]));
        match review_action(&plan) {
            ReviewAction::Blocked(m) => assert!(m.contains("nothing was installed")),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// A PackageKit that can install files; nothing is ever run through it.
    struct Ready;

    impl PackageKit for Ready {
        fn can_install_files(&self) -> bool {
            true
        }
        fn resolve_installed(&self, _: &str) -> unpakt_core::Result<Option<PkPackage>> {
            Ok(None)
        }
        fn install_file(
            &self,
            _: &Path,
            _: &Cancel,
            _: &mut dyn FnMut(PkEvent),
        ) -> unpakt_core::Result<()> {
            Ok(())
        }
        fn remove(
            &self,
            _: &str,
            _: &Cancel,
            _: &mut dyn FnMut(PkEvent),
        ) -> unpakt_core::Result<()> {
            Ok(())
        }
    }

    fn fixture_deb(dir: &Path) -> PathBuf {
        fn tar_gz(name: &str, body: &[u8], mode: u32) -> Vec<u8> {
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(mode);
            header.set_size(body.len() as u64);
            builder.append_data(&mut header, name, body).unwrap();
            let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
            gz.write_all(&builder.into_inner().unwrap()).unwrap();
            gz.finish().unwrap()
        }
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            _ => "all",
        };
        let control = format!(
            "Package: foo\nVersion: 1.2.3\nArchitecture: {arch}\nMaintainer: t <t@example.org>\n"
        );
        let members = [
            ("debian-binary", b"2.0\n".to_vec()),
            (
                "control.tar.gz",
                tar_gz("./control", control.as_bytes(), 0o644),
            ),
            (
                "data.tar.gz",
                tar_gz("./usr/bin/foo", b"#!/bin/sh\necho hi\n", 0o755),
            ),
        ];
        let path = dir.join("foo_1.2.3_pkg.deb");
        let mut out = File::create(&path).unwrap();
        out.write_all(b"!<arch>\n").unwrap();
        for (name, data) in members {
            writeln!(
                out,
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`",
                name,
                0,
                0,
                0,
                "100644",
                data.len()
            )
            .unwrap();
            out.write_all(&data).unwrap();
            if data.len() % 2 == 1 {
                out.write_all(b"\n").unwrap();
            }
        }
        path
    }

    fn debian() -> Host {
        Host {
            os_id: Some("debian".into()),
            os_like: vec![],
            immutable_root: false,
            fuse2: true,
            ..Host::detect()
        }
    }

    fn deb_plan(tmp: &Path, native: bool, opts: AddOpts) -> InstallPlan {
        let deb = fixture_deb(tmp);
        let engine = Engine::new(Layout::under(tmp), debian()).unwrap();
        let engine = if native {
            engine.with_packagekit(Box::new(Ready))
        } else {
            engine
        };
        engine.inspect(deb.to_str().unwrap(), opts).unwrap()
    }

    #[test]
    fn review_action_native_offers_consent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = deb_plan(tmp.path(), true, AddOpts::default());
        assert_eq!(plan.route(), Some(Route::Native));
        match review_action(&plan) {
            ReviewAction::InstallSystemWide {
                consent,
                for_me_only,
            } => {
                assert!(consent.contains("will run as root"), "{consent}");
                assert!(for_me_only);
            }
            other => panic!("unexpected {other:?}"),
        }
        plan.compat = Some(Verdict::NeedsContainer(vec![finding("too new", false)]));
        match review_action(&plan) {
            ReviewAction::InstallSystemWide { for_me_only, .. } => assert!(!for_me_only),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn review_rows_show_route() {
        let tmp = tempfile::tempdir().unwrap();
        let plan = deb_plan(tmp.path(), true, AddOpts::default());
        assert!(review_rows(&plan).contains(&("Install", "system-wide with PackageKit".into())));

        let tmp = tempfile::tempdir().unwrap();
        let plan = deb_plan(tmp.path(), false, AddOpts::default());
        assert!(review_rows(&plan).contains(&(
            "Install",
            "for you only (PackageKit is not available)".into()
        )));

        let tmp = tempfile::tempdir().unwrap();
        let opts = AddOpts {
            extract: true,
            ..AddOpts::default()
        };
        let plan = deb_plan(tmp.path(), true, opts);
        assert!(review_rows(&plan).contains(&("Install", "for you only".into())));

        let tmp = tempfile::tempdir().unwrap();
        let tarball = tarball_plan(tmp.path());
        assert!(review_rows(&tarball).iter().all(|(n, _)| *n != "Install"));
    }

    #[test]
    fn inspect_for_me_only_sets_extract() {
        let mut m = Model::default();
        assert!(m.inspect_for_me_only().is_none());
        m.inspect("x.deb".into());
        assert!(m.inspect_for_me_only().is_none());
        m.on_event(&Event::Failed {
            op: Op::Inspect,
            error: Error::Conflict("c".into()),
        });
        let Some(Cmd::Inspect { input, opts, .. }) = m.inspect_for_me_only() else {
            panic!("expected an inspect command");
        };
        assert_eq!(input, "x.deb");
        assert!(opts.extract);
    }

    #[test]
    fn system_change_cannot_be_cancelled() {
        let mut m = Model::default();
        m.start(Op::Install);
        m.on_event(&Event::Progress(Progress::WaitingForAuthorization));
        assert!(matches!(
            &m.busy,
            Busy::Working { label, .. } if label == "Waiting for authorization…"
        ));
        assert!(m.busy.cancellable());
        m.on_event(&Event::Progress(Progress::SystemChange {
            percent: Some(30),
        }));
        assert!(!m.busy.cancellable());
        assert!(matches!(
            &m.busy,
            Busy::Working { fraction: Some(f), .. } if (*f - 0.3).abs() < 1e-9
        ));
    }

    #[test]
    fn system_change_label_names_removal() {
        let mut m = Model::default();
        m.start(Op::Remove);
        m.on_event(&Event::Progress(Progress::SystemChange { percent: None }));
        assert!(matches!(
            &m.busy,
            Busy::Working { label, .. } if label == "Removing with the system package manager…"
        ));
        m.start(Op::Install);
        m.on_event(&Event::Progress(Progress::SystemChange { percent: None }));
        assert!(matches!(
            &m.busy,
            Busy::Working { label, .. } if label == "Installing with the system package manager…"
        ));
    }

    #[test]
    fn compat_findings_mark_notes_non_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = tarball_plan(tmp.path());
        assert!(compat_findings(&plan).is_empty());
        plan.compat = Some(Verdict::Risky(vec![
            finding("bad", false),
            finding("fyi", true),
        ]));
        assert_eq!(
            compat_findings(&plan),
            vec![(true, "bad".to_string()), (false, "fyi".to_string())]
        );
    }

    #[test]
    fn app_rows_mark_updates_and_sort() {
        let apps = [app("b", "b", "1.0"), app("a", "A", "0.9")];
        let updates = [UpdateInfo {
            id: "b".into(),
            current: "1.0".into(),
            latest: "2.0".into(),
        }];
        let rows = app_rows(&apps, &updates);
        assert_eq!(
            rows,
            [
                AppRow {
                    id: "a".into(),
                    name: "A".into(),
                    version: "0.9".into(),
                    format: "tarball".into(),
                    update: None,
                },
                AppRow {
                    id: "b".into(),
                    name: "b".into(),
                    version: "1.0".into(),
                    format: "tarball".into(),
                    update: Some("2.0".into()),
                },
            ]
        );
    }

    fn version(label: &str) -> VersionRecord {
        VersionRecord {
            label: label.into(),
            version: None,
            marker: None,
            entry: "x".into(),
            exec_kind: unpakt_core::model::ExecKind::Script,
            installed_at: 0,
        }
    }

    /// `record` when `labels`, the newest first, are on disk.
    fn listed(record: AppRecord, labels: &[&str]) -> ListedApp {
        let versions: Vec<_> = labels.iter().map(|label| version(label)).collect();
        ListedApp {
            older: older_version(&record, &versions),
            record,
        }
    }

    fn native_app() -> AppRecord {
        AppRecord {
            backend: NATIVE_BACKEND.into(),
            ..app("a", "A", "2.0")
        }
    }

    fn row<'a>(rows: &'a [(&'static str, String)], title: &str) -> Option<&'a str> {
        let (_, value) = rows.iter().find(|(t, _)| *t == title)?;
        Some(value)
    }

    #[test]
    fn a_rollback_goes_to_the_version_before_the_one_in_use() {
        let older = |current, labels: &[&str]| listed(app("a", "A", current), labels).older;
        assert_eq!(older("3.0", &["3.0", "2.0", "1.0"]).as_deref(), Some("2.0"));
        assert_eq!(older("2.0", &["3.0", "2.0", "1.0"]).as_deref(), Some("1.0"));
        assert_eq!(older("1.0", &["3.0", "2.0", "1.0"]), None, "the oldest");
        assert_eq!(older("1.0", &["1.0"]), None, "the only one");
        assert_eq!(listed(native_app(), &["2.0", "1.0"]).older, None, "native");
    }

    #[test]
    fn the_detail_page_says_where_a_rollback_goes() {
        let rollback = |app: ListedApp| row(&detail_rows(&app), "Rollback").map(str::to_string);
        assert_eq!(
            rollback(listed(app("a", "A", "2.0"), &["2.0", "1.0"])).as_deref(),
            Some("Goes back to 1.0")
        );
        assert_eq!(
            rollback(listed(app("a", "A", "1.0"), &["2.0", "1.0"])).as_deref(),
            Some("There is no older version to go back to")
        );
        assert_eq!(
            rollback(listed(native_app(), &["2.0"])).as_deref(),
            Some("Not possible for an app that is installed system-wide")
        );
    }

    #[test]
    fn an_app_from_a_file_is_updated_by_opening_the_newer_file() {
        let file = app("a", "A", "1.0");
        assert!(!has_update_source(&file));
        assert_eq!(
            row(&detail_rows(&listed(file.clone(), &["1.0"])), "Updates"),
            Some("Installed from a local file. To update it, open the newer file.")
        );

        for kind in [SourceKind::Github, SourceKind::DirectUrl] {
            let mut linked = file.clone();
            linked.source.kind = kind;
            assert!(has_update_source(&linked));
            assert_eq!(
                row(&detail_rows(&listed(linked, &["1.0"])), "Updates"),
                None
            );
        }
    }

    #[test]
    fn every_detail_row_has_its_place() {
        for app in [
            listed(native_app(), &["2.0"]),
            listed(app("a", "A", "1"), &["1"]),
        ] {
            let rows = detail_rows(&app);
            let places = rows
                .iter()
                .map(|(title, _)| DETAIL_TITLES.iter().position(|t| t == title).unwrap());
            assert!(places.is_sorted(), "{rows:?}");
        }
        let native = detail_rows(&listed(native_app(), &["2.0"]));
        assert_eq!(
            row(&native, "Installation"),
            Some("Installed system-wide with PackageKit")
        );
    }

    #[test]
    fn the_focus_follows_the_app_when_the_list_changes() {
        let rows = |ids: &[&str]| {
            let apps: Vec<_> = ids.iter().map(|id| app(id, id, "1.0")).collect();
            app_rows(&apps, &[])
        };
        let old = rows(&["b", "c", "d"]);
        assert_eq!(row_to_focus(&old, &rows(&["a", "b", "c", "d"]), 1), Some(2));
        assert_eq!(row_to_focus(&old, &rows(&["c", "d"]), 1), Some(0));
        assert_eq!(row_to_focus(&old, &rows(&["b", "d"]), 1), Some(1), "gone");
        assert_eq!(row_to_focus(&old, &rows(&["b", "c"]), 2), Some(1), "last");
        assert_eq!(row_to_focus(&old, &[], 0), None);
    }

    #[test]
    fn a_name_is_searched_and_anything_else_is_inspected() {
        let mut m = Model::default();
        assert!(matches!(
            m.submit("obsidian".into()),
            Cmd::Search { query, .. } if query == "obsidian"
        ));
        assert!(matches!(m.busy, Busy::Working { op: Op::Search, .. }));
        assert!(m.busy.cancellable());
        let link = "https://github.com/o/r";
        assert!(matches!(
            Model::default().submit(link.into()),
            Cmd::Inspect { input, .. } if input == link
        ));
    }

    #[test]
    fn a_picked_app_is_inspected_as_that_app() {
        let hit = SearchHit {
            name: "Foo".into(),
            description: String::new(),
            repo: "o/r".into(),
            stars: None,
            listed: true,
            pattern: Some("(?i)foo".into()),
        };
        let mut m = Model::default();
        assert!(matches!(
            m.pick(&hit),
            Some(Cmd::Inspect { input, opts, .. })
                if input == "https://github.com/o/r" && opts.pattern == hit.pattern
        ));
        assert!(m.pick(&hit).is_none(), "one at a time");
    }

    fn opens(m: &mut Model, inputs: &[&str]) -> Opened {
        m.open(inputs.iter().map(|input| input.to_string()).collect())
    }

    /// The input `cmd` inspects.
    fn inspected(cmd: Option<Cmd>) -> Option<String> {
        cmd.map(|cmd| match cmd {
            Cmd::Inspect { input, .. } => input,
            other => panic!("{other:?}"),
        })
    }

    /// A model that shows the review of `input`.
    fn reviewing(tmp: &Path, input: &str) -> Model {
        let mut m = Model::default();
        m.inspect(input.into());
        let plan = Box::new(tarball_plan(tmp));
        assert_eq!(m.on_event(&Event::Inspected(plan)), Effect::ShowReview);
        m
    }

    #[test]
    fn a_file_opened_during_a_review_replaces_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = reviewing(tmp.path(), "/x/a.tar.gz");

        let opened = opens(&mut m, &["/x/b.tar.gz"]);

        assert!(
            matches!(
                &opened.cmds[..],
                [Cmd::Discard(old), Cmd::Inspect { input, .. }]
                    if old.plan.id == "unpakt-fixture-tool" && input == "/x/b.tar.gz"
            ),
            "{opened:?}"
        );
        assert_eq!(opened.notice, None);
        assert!(m.review.is_none());
    }

    #[test]
    fn a_file_opened_while_busy_waits_its_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = Model::default();
        m.inspect("/x/a.tar.gz".into());

        let opened = opens(&mut m, &["/x/b & c.deb"]);
        assert!(opened.cmds.is_empty(), "{opened:?}");
        assert_eq!(opened.notice.as_deref(), Some("“b & c.deb” will open next"));
        assert!(m.open_next().is_none(), "the inspect still runs");

        m.on_event(&Event::Inspected(Box::new(tarball_plan(tmp.path()))));
        assert!(m.open_next().is_none(), "the review is still open");

        m.end_review();
        assert_eq!(inspected(m.open_next()).as_deref(), Some("/x/b & c.deb"));
        assert!(m.open_next().is_none());
    }

    #[test]
    fn files_opened_together_are_reviewed_one_by_one() {
        let mut m = Model::default();
        let opened = opens(&mut m, &["/x/a.deb", "/x/b.deb", "https://h/c.deb"]);
        assert_eq!(opened.cmds.len(), 1);
        assert_eq!(
            opened.notice.as_deref(),
            Some("2 more files will open next, one at a time")
        );
        for next in ["/x/b.deb", "https://h/c.deb"] {
            m.on_event(&Event::Failed {
                op: Op::Inspect,
                error: Error::Interrupted,
            });
            assert_eq!(inspected(m.open_next()).as_deref(), Some(next));
        }
    }

    #[test]
    fn an_opened_file_waits_for_the_answer_to_a_dialog() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = reviewing(tmp.path(), "/x/a.deb");
        m.dialog_opened();

        let opened = opens(&mut m, &["/x/b.deb"]);
        assert!(opened.cmds.is_empty(), "{opened:?}");
        assert!(opened.notice.is_some());
        assert!(m.review.is_some(), "the question is about this review");

        m.end_review();
        assert!(m.open_next().is_none(), "the question is still open");
        m.dialog_answered();
        assert_eq!(inspected(m.open_next()).as_deref(), Some("/x/b.deb"));
    }

    #[test]
    fn opening_the_same_file_again_does_not_review_it_twice() {
        let mut m = Model::default();
        m.inspect("/x/a.deb".into());
        opens(&mut m, &["/x/b.deb"]);
        for again in ["/x/a.deb", "/x/b.deb"] {
            let opened = opens(&mut m, &[again]);
            assert!(opened.cmds.is_empty());
            let name = &again[3..];
            assert_eq!(
                opened.notice,
                Some(format!("“{name}” is already being opened"))
            );
        }
        m.on_event(&Event::Failed {
            op: Op::Inspect,
            error: Error::Interrupted,
        });
        assert!(m.open_next().is_some());
        m.busy = Busy::Idle;
        assert!(m.open_next().is_none());
    }

    #[test]
    fn a_waiting_file_opened_again_during_a_review_opens_now() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = reviewing(tmp.path(), "/x/a.deb");
        m.waiting = ["/x/b.deb".into(), "/x/c.deb".into()].into();
        assert_eq!(opens(&mut m, &["/x/c.deb"]).cmds.len(), 2);
        assert_eq!(m.waiting, ["/x/b.deb"]);
    }

    #[test]
    fn a_closing_window_opens_nothing() {
        let mut m = Model::default();
        m.start(Op::Remove);
        opens(&mut m, &["/x/a.deb"]);
        assert!(!m.request_close());
        let opened = opens(&mut m, &["/x/b.deb"]);
        assert_eq!(
            opened.notice.as_deref(),
            Some("unpakt is closing. Open “b.deb” again afterwards")
        );
        m.on_event(&Event::Removed { id: "x".into() });
        assert!(m.open_next().is_none());

        let tmp = tempfile::tempdir().unwrap();
        let mut m = reviewing(tmp.path(), "/x/a.deb");
        m.waiting = ["/x/b.deb".into()].into();
        assert!(m.request_close());
        m.end_review();
        assert!(m.open_next().is_none());
    }

    #[test]
    fn a_search_stays_until_an_app_is_installed() {
        let mut m = Model::default();
        m.submit("foo".into());
        assert_eq!(
            m.on_event(&Event::Found(SearchResults::default())),
            Effect::None
        );
        assert_eq!(m.busy, Busy::Idle);
        assert_eq!(m.found.as_ref().unwrap().query, "foo");

        // Failing to install one keeps the others to pick from.
        m.start(Op::Install);
        m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::Http("x".into()),
        });
        assert!(m.found.is_some());

        m.start(Op::Install);
        m.on_event(&Event::Installed(app("foo", "Foo", "1.0")));
        assert!(m.found.is_none());
    }

    #[test]
    fn a_failed_search_keeps_the_last_one() {
        let mut m = Model::default();
        m.submit("foo".into());
        m.on_event(&Event::Found(SearchResults::default()));
        m.submit("bar".into());
        let effect = m.on_event(&Event::Failed {
            op: Op::Search,
            error: Error::Http("offline".into()),
        });
        assert!(matches!(effect, Effect::ShowError { title, .. } if title == "Could not search"));
        assert_eq!(m.found.unwrap().query, "foo");
    }

    fn updated(id: &str, label: Option<&str>) -> Event {
        Event::Updated {
            id: id.into(),
            label: label.map(String::from),
        }
    }

    fn rolled_back(id: &str) -> Event {
        Event::RolledBack {
            id: id.into(),
            label: "1.0".into(),
        }
    }

    #[test]
    fn a_new_version_in_use_calls_for_a_check() {
        let m = Model::default();
        let checks = |e: Event| matches!(m.check_after(&e), Some(Cmd::CheckUpdates));
        assert!(checks(updated("a", Some("2.0"))));
        assert!(checks(rolled_back("a")));

        assert!(!checks(updated("a", None)));
        assert!(!checks(Event::Removed { id: "a".into() }));
        assert!(!checks(Event::Apps(vec![])));
        assert!(!checks(Event::Updates {
            available: vec![],
            failed: 1,
        }));
        assert!(!checks(Event::Failed {
            op: Op::Rollback,
            error: Error::NotFound("x".into()),
        }));
    }

    #[test]
    fn a_closing_window_checks_nothing() {
        let mut m = Model::default();
        m.start(Op::Rollback);
        assert!(!m.request_close());
        assert!(m.check_after(&rolled_back("a")).is_none());
    }

    #[test]
    fn a_change_drops_what_was_known_about_that_app_only() {
        let update = |id: &str| UpdateInfo {
            id: id.into(),
            current: "1.0".into(),
            latest: "2.0".into(),
        };
        for (op, change) in [
            (Op::Update, updated("a", Some("2.0"))),
            (Op::Update, updated("a", None)),
            (Op::Rollback, rolled_back("a")),
            (Op::Remove, Event::Removed { id: "a".into() }),
        ] {
            let mut m = Model::default();
            m.start(op);
            // The check from startup may still report while the change runs.
            m.on_event(&Event::Updates {
                available: vec![update("a"), update("b")],
                failed: 0,
            });
            assert!(m.has_update("a"));
            m.on_event(&change);
            assert_eq!(m.updates, [update("b")], "{change:?}");
        }
    }

    #[test]
    fn a_failed_change_keeps_the_known_updates() {
        let mut m = Model::default();
        m.on_event(&Event::Updates {
            available: vec![UpdateInfo {
                id: "a".into(),
                current: "1.0".into(),
                latest: "2.0".into(),
            }],
            failed: 0,
        });
        m.start(Op::Update);
        m.on_event(&Event::Failed {
            op: Op::Update,
            error: Error::Http("x".into()),
        });
        assert!(m.has_update("a"));
    }

    #[test]
    fn waiting_for_lock_sets_waiting_label() {
        let mut m = Model::default();
        m.start(Op::Remove);
        m.on_event(&Event::Progress(Progress::WaitingForLock));
        assert_eq!(
            m.busy,
            Busy::Working {
                op: Op::Remove,
                waiting: true,
                label: "Waiting for another unpakt operation to finish…".into(),
                fraction: None,
                system: false,
            }
        );
    }

    #[test]
    fn downloading_reports_file_and_fraction() {
        let mut m = Model::default();
        m.start(Op::Install);
        m.on_event(&Event::Progress(Progress::Downloading {
            file: "tool.tar.gz".into(),
            done: 25,
            total: Some(100),
        }));
        assert_eq!(
            m.busy,
            Busy::Working {
                op: Op::Install,
                waiting: false,
                label: "Downloading tool.tar.gz…".into(),
                fraction: Some(0.25),
                system: false,
            }
        );
    }

    #[test]
    fn conflict_on_install_offers_inspect_again() {
        let mut m = Model::default();
        m.start(Op::Install);
        let effect = m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::Conflict("x".into()),
        });
        assert!(matches!(
            effect,
            Effect::ShowError {
                inspect_again: true,
                ..
            }
        ));
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn close_while_busy_cancels_and_defers() {
        let mut m = Model::default();
        let c = m.start(Op::Install);
        assert!(!m.request_close());
        assert!(c.is_cancelled());
        assert_eq!(
            m.on_event(&Event::Failed {
                op: Op::Install,
                error: Error::Interrupted,
            }),
            Effect::Close
        );
    }

    #[test]
    fn close_after_commit_won_keeps_the_install() {
        let mut m = Model::default();
        let c = m.start(Op::Install);
        assert!(!m.request_close());
        assert!(c.is_cancelled());
        // The install had already committed, so the worker reports it and the
        // window closes without any rollback.
        assert_eq!(
            m.on_event(&Event::Installed(app("a", "A", "1.0"))),
            Effect::Close
        );
    }

    #[test]
    fn stays_busy_until_the_fresh_list_arrives() {
        let mut m = Model::default();
        m.start(Op::Install);
        assert_eq!(
            m.on_event(&Event::Installed(app("a", "A", "1.0"))),
            Effect::Toast("Installed A 1.0".into())
        );
        assert!(matches!(m.busy, Busy::Working { .. }));
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn background_list_keeps_a_running_op_busy() {
        let mut m = Model::default();
        let c = m.start(Op::Update);
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert!(matches!(m.busy, Busy::Working { op: Op::Update, .. }));
        m.cancel_op();
        assert!(c.is_cancelled());
        assert_eq!(
            m.on_event(&Event::Updates {
                available: vec![],
                failed: 0,
            }),
            Effect::None
        );
        assert!(matches!(m.busy, Busy::Working { .. }));
        // The mutation's own trailing list still ends it.
        m.on_event(&Event::Updated {
            id: "a".into(),
            label: None,
        });
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn list_from_before_the_change_does_not_end_it() {
        let mut m = Model::default();
        m.start(Op::Remove);
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert!(matches!(m.busy, Busy::Working { .. }));
        m.on_event(&Event::Removed { id: "a".into() });
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn background_list_does_not_end_an_inspect() {
        let mut m = Model::default();
        m.start(Op::Inspect);
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert!(matches!(m.busy, Busy::Working { .. }));
    }

    #[test]
    fn updates_while_idle_change_nothing() {
        let mut m = Model::default();
        let event = Event::Updates {
            available: vec![],
            failed: 1,
        };
        assert_eq!(m.on_event(&event), Effect::None);
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn background_failure_keeps_a_running_op_busy() {
        let mut m = Model::default();
        m.start(Op::Remove);
        let effect = m.on_event(&Event::Failed {
            op: Op::Check,
            error: Error::Unsupported("x".into()),
        });
        assert!(matches!(effect, Effect::ShowError { .. }));
        assert!(matches!(m.busy, Busy::Working { .. }));
    }

    #[test]
    fn update_with_new_risks_offers_to_update_anyway() {
        let mut m = Model::default();
        m.start(Op::Update);
        let effect = m.on_event(&Event::Failed {
            op: Op::Update,
            error: Error::NeedsAcceptance("foo 2.0 adds new compatibility problems".into()),
        });
        assert_eq!(
            effect,
            Effect::OfferUpdateAnyway {
                body: "foo 2.0 adds new compatibility problems".into()
            }
        );
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn cancel_op_cancels_without_closing() {
        let mut m = Model::default();
        let c = m.start(Op::Inspect);
        m.cancel_op();
        assert!(c.is_cancelled());
        assert!(!m.close_requested);
    }

    #[test]
    fn close_when_idle_is_immediate() {
        assert!(Model::default().request_close());
    }

    #[test]
    fn conflict_wording_points_at_the_installed_list() {
        let mut m = Model::default();
        m.start(Op::Install);
        let effect = m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::Conflict("tool is already installed; use `unpakt update tool`".into()),
        });
        let Effect::ShowError { body, .. } = effect else {
            panic!("expected an error dialog");
        };
        assert!(!body.contains("unpakt update"), "{body}");
        assert!(body.contains("tool is already installed"), "{body}");
        assert!(body.contains("Update"), "{body}");
    }

    #[test]
    fn failed_trailing_list_ends_the_change_as_a_list_failure() {
        let mut m = Model::default();
        m.start(Op::Install);
        assert!(matches!(
            m.on_event(&Event::Installed(app("a", "A", "1.0"))),
            Effect::Toast(_)
        ));
        let effect = m.on_event(&Event::Failed {
            op: Op::List,
            error: Error::Refused("db".into()),
        });
        assert!(
            matches!(&effect, Effect::ShowError { title, inspect_again: false, .. } if title == "Could not load apps"),
            "{effect:?}"
        );
        assert_eq!(m.busy, Busy::Idle);
        assert!(m.cancel.is_none());
    }

    #[test]
    fn rollback_and_remove_cannot_be_cancelled() {
        let mut m = Model::default();
        assert!(!m.busy.cancellable());
        for op in [Op::Rollback, Op::Remove] {
            m.start(op);
            assert!(!m.busy.cancellable(), "{op:?}");
        }
        for op in [Op::Inspect, Op::Install, Op::Update] {
            m.start(op);
            assert!(m.busy.cancellable(), "{op:?}");
        }
    }

    fn shadowed() -> Error {
        Error::Shadowed {
            command: "nvim".into(),
            by: PathBuf::from("/usr/bin/nvim"),
        }
    }

    #[test]
    fn shadowed_install_offers_install_without_command() {
        let mut m = Model::default();
        m.start(Op::Install);
        let effect = m.on_event(&Event::Failed {
            op: Op::Install,
            error: shadowed(),
        });
        let Effect::OfferWithoutCommand { title, body } = effect else {
            panic!("expected the shadowed-command dialog, got {effect:?}");
        };
        assert_eq!(title, "Command already exists");
        assert_eq!(
            body,
            "`nvim` is already provided by /usr/bin. Install without adding the `nvim` command? \
             The app still gets its launcher entry."
        );
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn command_of_another_app_offers_install_without_command() {
        let mut m = Model::default();
        m.start(Op::Install);
        let effect = m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::CommandTaken {
                command: "nvim".into(),
                app: "neovim".into(),
            },
        });
        let Effect::OfferWithoutCommand { body, .. } = effect else {
            panic!("expected the offer to leave the command out, got {effect:?}");
        };
        assert_eq!(
            body,
            "`nvim` is already the command of the app neovim. Install without adding the `nvim` \
             command? The app still gets its launcher entry."
        );
    }

    #[test]
    fn sensitive_command_offers_install_without_command() {
        let mut m = Model::default();
        m.start(Op::Install);
        let effect = m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::SensitiveCommand {
                command: "sudo".into(),
            },
        });
        let Effect::OfferWithoutCommand { title, body } = effect else {
            panic!("expected the offer to leave the command out, got {effect:?}");
        };
        assert_eq!(title, "Command not allowed");
        assert_eq!(
            body,
            "This package wants to be the command `sudo`, which is used with passwords or keys. \
             Install without adding the `sudo` command? The app still gets its launcher entry."
        );
    }

    #[test]
    fn shadowed_elsewhere_is_a_plain_error() {
        let mut m = Model::default();
        m.start(Op::Update);
        let effect = m.on_event(&Event::Failed {
            op: Op::Update,
            error: shadowed(),
        });
        assert!(matches!(
            effect,
            Effect::ShowError {
                inspect_again: false,
                ..
            }
        ));
    }

    #[test]
    fn inspect_without_command_reuses_the_input() {
        let mut m = Model::default();
        let Cmd::Inspect { input, opts, .. } = m.inspect("https://github.com/o/r".into()) else {
            panic!("expected an inspect command");
        };
        assert_eq!(input, "https://github.com/o/r");
        assert!(!opts.no_bin);
        m.on_event(&Event::Failed {
            op: Op::Install,
            error: shadowed(),
        });
        let Some(Cmd::Inspect { input, opts, .. }) = m.inspect_without_command() else {
            panic!("expected an inspect command");
        };
        assert_eq!(input, "https://github.com/o/r");
        assert!(opts.no_bin);
        assert!(matches!(
            m.busy,
            Busy::Working {
                op: Op::Inspect,
                ..
            }
        ));
    }

    #[test]
    fn inspect_without_command_needs_a_stored_input_and_idle() {
        let mut m = Model::default();
        assert!(m.inspect_without_command().is_none());
        m.inspect("x".into());
        assert!(m.inspect_without_command().is_none());
    }

    #[test]
    fn inspect_again_keeps_the_options() {
        let mut m = Model::default();
        m.inspect("x".into());
        m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::Conflict("c".into()),
        });
        m.inspect_without_command();
        m.on_event(&Event::Failed {
            op: Op::Install,
            error: Error::Conflict("c".into()),
        });
        let Some(Cmd::Inspect { opts, .. }) = m.inspect_again() else {
            panic!("expected an inspect command");
        };
        assert!(opts.no_bin);
    }

    #[test]
    fn refresh_list_runs_in_the_background_only_when_idle() {
        let mut m = Model::default();
        assert!(matches!(m.refresh_list(), Some(Cmd::List)));
        assert_eq!(m.busy, Busy::Idle);
        assert_eq!(m.on_event(&Event::Apps(vec![])), Effect::None);
        assert_eq!(m.busy, Busy::Idle);
        m.start(Op::Update);
        assert!(m.refresh_list().is_none());
    }

    #[test]
    fn background_list_failure_while_idle_is_a_toast() {
        let mut m = Model::default();
        let effect = m.on_event(&Event::Failed {
            op: Op::List,
            error: Error::Refused("db".into()),
        });
        assert_eq!(
            effect,
            Effect::Toast("Could not refresh the app list".into())
        );
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn trailing_list_failure_still_shows_a_dialog() {
        let mut m = Model::default();
        m.start(Op::Remove);
        m.on_event(&Event::Removed { id: "a".into() });
        let effect = m.on_event(&Event::Failed {
            op: Op::List,
            error: Error::Refused("db".into()),
        });
        assert!(matches!(effect, Effect::ShowError { .. }), "{effect:?}");
    }

    #[test]
    fn confirm_native_keeps_busy_and_answers_once() {
        let mut m = Model::default();
        m.start(Op::Update);
        let (reply, rx) = std::sync::mpsc::channel();
        let effect = m.on_event(&Event::ConfirmNative {
            id: "a".into(),
            message: "Installs system-wide.".into(),
            reply,
        });
        assert_eq!(
            effect,
            Effect::AskNativeUpdate {
                message: "Installs system-wide.".into()
            }
        );
        assert!(matches!(m.busy, Busy::Working { op: Op::Update, .. }));
        m.answer_native(true);
        m.answer_native(false);
        assert_eq!(rx.try_recv(), Ok(true));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn close_while_asking_declines() {
        let mut m = Model::default();
        m.start(Op::Update);
        let (reply, rx) = std::sync::mpsc::channel();
        m.on_event(&Event::ConfirmNative {
            id: "a".into(),
            message: "m".into(),
            reply,
        });
        assert!(!m.request_close());
        assert!(m.close_requested);
        assert_eq!(rx.try_recv(), Ok(false));
    }

    fn ask_native(m: &mut Model) -> std::sync::mpsc::Receiver<bool> {
        let (reply, rx) = std::sync::mpsc::channel();
        m.on_event(&Event::ConfirmNative {
            id: "a".into(),
            message: "m".into(),
            reply,
        });
        rx
    }

    #[test]
    fn declined_native_update_is_a_toast() {
        let mut m = Model::default();
        m.start(Op::Update);
        ask_native(&mut m);
        m.answer_native(false);
        let effect = m.on_event(&Event::Failed {
            op: Op::Update,
            error: Error::Refused("update of a declined; current version kept".into()),
        });
        assert_eq!(effect, Effect::Toast("Update cancelled".into()));
        assert_eq!(m.busy, Busy::Idle);
    }

    #[test]
    fn refused_update_without_a_decline_is_an_error() {
        let mut m = Model::default();
        m.start(Op::Update);
        let refused = || Event::Failed {
            op: Op::Update,
            error: Error::Refused("nope".into()),
        };
        assert!(matches!(m.on_event(&refused()), Effect::ShowError { .. }));
        // A decline does not carry over to a later, different refusal.
        m.start(Op::Update);
        ask_native(&mut m);
        m.answer_native(false);
        m.on_event(&refused());
        m.start(Op::Update);
        assert!(matches!(m.on_event(&refused()), Effect::ShowError { .. }));
    }

    #[test]
    fn confirm_native_while_closing_declines_without_asking() {
        let mut m = Model::default();
        m.start(Op::Update);
        assert!(!m.request_close());
        let (reply, rx) = std::sync::mpsc::channel();
        let effect = m.on_event(&Event::ConfirmNative {
            id: "a".into(),
            message: "m".into(),
            reply,
        });
        assert_eq!(effect, Effect::None);
        assert_eq!(rx.try_recv(), Ok(false));
    }
}
