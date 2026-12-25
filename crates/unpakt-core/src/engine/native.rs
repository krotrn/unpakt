//! Installing a package through the system's package manager.

use super::*;
use crate::packagekit::PkEvent;
use crate::packagekit::journal::{NativeIntent, NativeJournal, NativeOp, NativeRecord};

/// The progress event a PackageKit event stands for.
fn progress_of(event: PkEvent) -> Progress {
    match event {
        PkEvent::WaitingForAuth => Progress::WaitingForAuthorization,
        PkEvent::Changing { percent } => Progress::SystemChange { percent },
    }
}

/// Deletes a settled journal; failing to is only worth a warning, because
/// recovery drops a journal whose outcome it finds already recorded.
fn settle_journal(id: &str, journal: NativeJournal) {
    if let Err(e) = journal.finish() {
        tracing::warn!("{id}: could not remove the native journal: {e}");
    }
}

/// The path the package's program is run from once installed: the
/// `usr/bin`/`bin` link that leads to the entry, else the entry itself, else
/// `/usr/bin/<package name>`.
pub(super) fn native_entry(payload: &Payload, entry: Option<&EntryCandidate>) -> PathBuf {
    let root = Path::new("/");
    let meta = payload.package.as_ref();
    match (meta, entry) {
        (Some(meta), Some(entry)) => match bin_link(&meta.index, &entry.path) {
            Some(link) => root.join(link),
            None => root.join(&entry.path),
        },
        _ => root
            .join("usr/bin")
            .join(meta.map_or(&payload.name, |m| &m.name)),
    }
}

/// Whether the program of a system-wide app is still where it was installed.
pub(super) fn native_check(entry: &Path) -> (bool, String) {
    if entry.exists() {
        (true, "installed system-wide by the package manager".into())
    } else {
        (
            false,
            format!(
                "{} is missing; the package may have been removed outside unpakt",
                entry.display()
            ),
        )
    }
}

impl Engine {
    pub(super) fn install_native(&mut self, p: InstallPlan) -> Result<AppRecord> {
        let consent = p
            .consent()
            .ok_or_else(|| Error::Unsupported("this package has no native install".into()))?;
        if !p.native_consent {
            return Err(Error::NeedsConsent(consent.message()));
        }
        let _download = self.download_guard(&p.plan.artifact.path);
        let id = p.plan.id.clone();
        let _lock = self.begin()?;
        let mut op = NativeOp::Install;
        if let Some(app) = self.manifest.get(&id)? {
            // The package manager replaces only a package of the same name.
            let same_package =
                self.manifest.option(&id, "pk.name")?.as_ref() == Some(&consent.name);
            let Some(replaces) = p.replaces.as_ref().filter(|_| same_package) else {
                return Err(already_installed(&app, &p));
            };
            if replaces.current != app.current {
                return Err(changed_meanwhile(&id));
            }
            op = NativeOp::Update;
        } else if p.replaces.is_some() {
            return Err(changed_meanwhile(&id));
        }
        let artifact = std::fs::canonicalize(&p.plan.artifact.path).at(&p.plan.artifact.path)?;

        let mut options: Vec<(String, String)> = vec![("pk.name".into(), consent.name.clone())];
        options.extend(
            package_options(&p)
                .into_iter()
                .filter(|(key, _)| *key != "entry")
                .map(|(key, value)| (key.to_string(), value)),
        );
        let record = NativeRecord {
            name: p.plan.name.clone(),
            format: p.plan.payload.format.as_str().into(),
            source_kind: p.source.kind.as_str().into(),
            source_location: p.source.location.clone(),
            source_pattern: p.source.pattern.clone(),
            label: p.plan.label.clone(),
            version: p.plan.payload.version.clone(),
            marker: p.marker.clone(),
            entry: native_entry(&p.plan.payload, p.plan.entry.as_ref()),
            options,
        };
        self.apply_native(op, &id, &artifact, &consent, record)
    }

    /// Journals the change, has PackageKit install `artifact`, then records
    /// what landed. The journal stays unless nothing was changed, so a later
    /// run can settle an answer that was lost.
    fn apply_native(
        &mut self,
        op: NativeOp,
        id: &str,
        artifact: &Path,
        consent: &NativeConsent,
        record: NativeRecord,
    ) -> Result<AppRecord> {
        let journal = NativeJournal::create(
            &self.layout.data.join("native"),
            &NativeIntent {
                op,
                app: id.to_string(),
                pk_name: consent.name.clone(),
                version: consent.version.clone(),
                record: Some(record.clone()),
            },
        )?;

        self.emit(Progress::Installing);
        let result = self
            .packagekit
            .install_file(artifact, &self.cancel, &mut |event| {
                self.emit(progress_of(event))
            });
        match result {
            Ok(()) => {}
            // Nothing was changed; any other failure may have been applied
            // after we stopped listening, so the journal stays for recovery.
            Err(e @ (Error::Refused(_) | Error::Interrupted)) => {
                settle_journal(id, journal);
                return Err(e);
            }
            Err(e) => return Err(e),
        }

        let installed = self
            .packagekit
            .resolve_installed(&consent.name)?
            .ok_or_else(|| {
                Error::PackageKit(format!(
                    "{} was installed but PackageKit cannot find it",
                    consent.name
                ))
            })?;
        let app = record.app_record(id)?;
        let version = record.version_record();
        let mut stored: Vec<(&str, &str)> = record
            .options
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        stored.push(("pk.package_id", &installed.id));
        self.manifest
            .commit_native_version(&app, &version, &stored)?;
        settle_journal(id, journal);
        Ok(app)
    }

    /// Updates a system-wide app to the latest release, after the person
    /// agrees. The package manager is the only route; a system package that is
    /// already as new is recorded instead of reinstalled.
    pub(super) fn update_native(
        &mut self,
        app: &AppRecord,
        current: &VersionRecord,
        opts: UpdateOpts<'_>,
    ) -> Result<Option<String>> {
        let id = app.id.as_str();
        // A direct URL that could not be asked is settled by the download below.
        let (release, _) = to_download(&app.source, &self.http, &self.cancel)?;
        if app.source.kind == SourceKind::Github && newer_release(app, current, &release).is_none()
        {
            return Ok(None);
        }
        let pattern = self
            .manifest
            .option(id, "pattern")?
            .or_else(|| app.source.pattern.clone());
        let add = AddOpts {
            id: Some(id.to_string()),
            format: Some(app.format),
            pattern,
            extract: false,
            ..Default::default()
        };
        let mut p = self.inspect(&app.source.location, add)?;
        if p.backend != NATIVE_BACKEND {
            self.discard(p);
            return Err(Error::PackageKitUnavailable(format!(
                "{id} was installed with PackageKit, which is not available now; current version kept"
            )));
        }
        let _download = self.download_guard(&p.plan.artifact.path);
        p.marker = p.marker.or_else(|| p.served_marker.clone());
        if Self::still_serves_current(current, &p) {
            return Ok(None);
        }
        let label = self.fetched_label(app, current, &release, &p)?;
        if label == current.label {
            self.keep_marker(app, current, p.marker.as_deref())?;
            return Ok(None);
        }
        // The release that was just fetched may differ from the one checked
        // above, so the downgrade guard applies to what is about to be installed.
        if fetched_is_downgrade(app, current, p.marker.as_deref()) {
            return Ok(None);
        }
        let consent = p
            .consent()
            .ok_or_else(|| Error::Unsupported("this package has no native install".into()))?;
        let pk_name = self
            .manifest
            .option(id, "pk.name")?
            .unwrap_or_else(|| consent.name.clone());
        let installed = self.packagekit.resolve_installed(&pk_name)?;
        let Some(installed) = installed else {
            return Err(Error::NotFound(format!(
                "{id} is no longer installed on the system; run `unpakt remove {id}` to forget it"
            )));
        };
        if crate::version::compare_package(&consent.version, &installed.version)
            != std::cmp::Ordering::Greater
        {
            let system_label = version_label(&installed.version);
            if system_label == current.label {
                if app.source.kind == SourceKind::DirectUrl {
                    tracing::warn!(
                        "{id}: the file at its URL changed but is still version {}, which the system already has; not reinstalled",
                        consent.version
                    );
                }
                self.keep_marker(app, current, p.marker.as_deref())?;
                return Ok(None);
            }
            let _locked = self.lock_unchanged(app)?;
            let record = AppRecord {
                current: system_label.clone(),
                ..app.clone()
            };
            let version = VersionRecord {
                label: system_label,
                version: Some(installed.version.clone()),
                marker: p.marker.clone(),
                entry: current.entry.clone(),
                exec_kind: current.exec_kind,
                installed_at: now(),
            };
            self.manifest.commit_native_version(
                &record,
                &version,
                &[("pk.package_id", &installed.id)],
            )?;
            return Ok(None);
        }

        match opts.confirm_native {
            None => return Err(Error::NeedsConsent(consent.message())),
            Some(confirm) => {
                if !confirm(&consent) {
                    return Err(Error::Refused(format!(
                        "update of {id} declined; current version kept"
                    )));
                }
            }
        }

        let artifact = std::fs::canonicalize(&p.plan.artifact.path).at(&p.plan.artifact.path)?;
        let _locked = self.lock_unchanged(app)?;
        let record = NativeRecord {
            name: p.plan.name.clone(),
            format: app.format.as_str().into(),
            source_kind: app.source.kind.as_str().into(),
            source_location: app.source.location.clone(),
            source_pattern: app.source.pattern.clone(),
            label: label.clone(),
            version: p.plan.payload.version.clone(),
            marker: p.marker.clone(),
            entry: native_entry(&p.plan.payload, p.plan.entry.as_ref()),
            options: vec![("pk.name".into(), consent.name.clone())],
        };
        self.apply_native(NativeOp::Update, id, &artifact, &consent, record)?;
        Ok(Some(label))
    }

    pub(super) fn remove_native(&mut self, app: &AppRecord) -> Result<()> {
        let id = &app.id;
        if !self.packagekit_ready() {
            return Err(Error::PackageKitUnavailable(format!(
                "{id} was installed with PackageKit, which is not available now; run `unpakt remove --forget {id}` to drop the record and leave the package installed"
            )));
        }
        let Some(pk_name) = self.manifest.option(id, "pk.name")? else {
            return Err(Error::PackageKit(format!(
                "{id} has no recorded package name; run `unpakt remove --forget {id}`"
            )));
        };
        let journal = NativeJournal::create(
            &self.layout.data.join("native"),
            &NativeIntent {
                op: NativeOp::Remove,
                app: id.clone(),
                pk_name: pk_name.clone(),
                version: String::new(),
                record: None,
            },
        )?;

        // A refused or failed removal leaves a stale record, which is safe;
        // dropping the journal avoids a later run untracking a package that
        // is still installed.
        match self.packagekit.resolve_installed(&pk_name) {
            Err(e) => {
                settle_journal(id, journal);
                return Err(e);
            }
            Ok(Some(package)) => {
                self.emit(Progress::Installing);
                let result = self
                    .packagekit
                    .remove(&package.id, &self.cancel, &mut |event| {
                        self.emit(progress_of(event))
                    });
                if let Err(e) = result {
                    settle_journal(id, journal);
                    return Err(e);
                }
            }
            Ok(None) => {}
        }
        self.manifest.remove(id)?;
        settle_journal(id, journal);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_check_cases() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            native_check(file.path()),
            (true, "installed system-wide by the package manager".into())
        );
        let (ok, detail) = native_check(Path::new("/nonexistent/unpakt/bin"));
        assert!(!ok);
        assert!(detail.contains("removed outside unpakt"));
    }
}
