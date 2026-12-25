use unpakt_core::compat::Verdict;
use unpakt_core::engine::{Check, InstallPlan, Route, UpdateInfo};
use unpakt_core::manifest::{AppRecord, FileRecord, VersionRecord};
use unpakt_core::search::SearchHit;

use crate::console::say;

const RUNNER_UPS: usize = 3;

/// The installed label, followed by the package's own version string in
/// parentheses when that differs.
fn version_text(label: &str, raw: Option<&str>) -> String {
    match raw {
        Some(raw) if raw != label && !label.starts_with(&format!("{raw}+")) => {
            format!("{label} ({raw})")
        }
        _ => label.to_string(),
    }
}

/// Replaces control characters in text that came from a package, so it cannot
/// move the cursor or inject terminal escape sequences.
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// Like [`clean`], but keeps the line breaks of a multi-line message.
pub fn clean_lines(text: &str) -> String {
    text.split('\n').map(clean).collect::<Vec<_>>().join("\n")
}

pub fn print_summary(p: &InstallPlan) {
    for line in summary_lines(p) {
        say!("{line}");
    }
}

pub fn summary_lines(p: &InstallPlan) -> Vec<String> {
    let plan = &p.plan;
    let mut out = vec![
        format!("name:    {}", plan.name),
        format!(
            "version: {}",
            version_text(&plan.label, plan.payload.version.as_deref())
        ),
        format!("id:      {}", plan.id),
        format!("source:  {}", clean(&p.source.location)),
        format!("asset:   {}", plan.artifact.file_name),
        format!("format:  {} -> {}", plan.payload.format.as_str(), p.backend),
    ];
    out.extend(p.replaces_text().map(|text| format!("replaces: {text}")));
    out.push(match &plan.entry {
        Some(entry) => format!("entry:   {}", entry.path.display()),
        None => "entry:   (the file itself)".to_string(),
    });
    let chosen = plan.entry.as_ref().map(|e| &e.path);
    out.extend(
        plan.payload
            .entries
            .iter()
            .filter(|e| Some(&e.path) != chosen)
            .take(RUNNER_UPS)
            .map(|other| format!("  other: {}", other.path.display())),
    );
    out.extend(integration_lines(
        p.route(),
        p.command.as_deref(),
        p.want_desktop,
    ));
    out.extend(route_line(p.route(), p.native_skipped.as_deref()));
    // The consent text already carries the compatibility verdict.
    let consent = p.consent();
    if let Some(consent) = &consent {
        out.extend(consent.message().lines().map(str::to_string));
    }
    out.extend(
        plan.payload
            .warnings
            .iter()
            .map(|w| format!("warning: {w}")),
    );
    if consent.is_none() {
        out.extend(compat_lines(p.compat.as_ref(), p.native_hint.as_deref()));
    }
    out.iter().map(|line| clean(line)).collect()
}

/// The command and desktop entry an extracted install creates; a native
/// install creates neither.
fn integration_lines(route: Option<Route>, command: Option<&str>, desktop: bool) -> Vec<String> {
    if route == Some(Route::Native) {
        return Vec::new();
    }
    vec![
        format!("command: {}", command.unwrap_or("(none)")),
        format!("desktop: {}", if desktop { "yes" } else { "no" }),
    ]
}

/// How the package will be installed, and why not system-wide when it could
/// have been.
fn route_line(route: Option<Route>, skipped: Option<&str>) -> Option<String> {
    Some(match route? {
        Route::Native => "route:   install system-wide via PackageKit".to_string(),
        Route::Extract => match skipped {
            Some(why) => format!("route:   extract to your user directory ({why})"),
            None => "route:   extract to your user directory".to_string(),
        },
        Route::Refused => "route:   refused".to_string(),
    })
}

fn compat_lines(compat: Option<&Verdict>, native_hint: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(verdict) = compat {
        out.push(format!("Compatibility: {}", verdict.label()));
        for finding in verdict.findings() {
            if finding.note {
                out.push(format!("  note: {}", finding.detail));
            } else {
                out.push(format!("  - {}", finding.detail));
            }
        }
    }
    if let Some(hint) = native_hint {
        out.push(format!(
            "You can also install it system-wide yourself: {hint}"
        ));
    }
    out
}

/// The command that installs `hit` and takes the options `search` has not.
pub fn add_command(hit: &SearchHit) -> String {
    match &hit.pattern {
        Some(pattern) => format!("unpakt add {} --pattern '{pattern}'", hit.url()),
        None => format!("unpakt add {}", hit.url()),
    }
}

/// `text`, cut to about one line of a terminal.
fn shortened(text: &str) -> String {
    const MAX_CHARS: usize = 95;
    match text.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_string(),
    }
}

/// The numbered hits of a search, best first.
pub fn search_lines(hits: &[SearchHit]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, hit) in hits.iter().enumerate() {
        out.push(format!("{:>2}. {}  ({})", i + 1, hit.name, hit.facts()));
        if !hit.description.is_empty() {
            out.push(format!("    {}", shortened(&hit.description)));
        }
    }
    out.iter().map(|line| clean(line)).collect()
}

pub fn print_list(apps: &[AppRecord]) {
    for app in apps {
        say!(
            "{}  {}  {}  {}  {}",
            clean(&app.id),
            clean(&app.current),
            app.format.as_str(),
            clean(&app.name),
            clean(&app.source.location)
        );
    }
}

pub fn print_info(app: &AppRecord, versions: &[VersionRecord], files: &[FileRecord]) {
    say!("id:      {}", app.id);
    say!("name:    {}", clean(&app.name));
    say!("format:  {}", app.format.as_str());
    say!("backend: {}", app.backend);
    say!("source:  {}", clean(&app.source.location));
    say!("current: {}", clean(&app.current));
    for v in versions {
        say!(
            "version: {}",
            clean(&version_text(&v.label, v.version.as_deref()))
        );
    }
    for f in files {
        say!("file:    {}", clean(&f.path.display().to_string()));
    }
}

pub fn print_checks(checks: &[Check]) {
    for c in checks {
        let mark = if c.ok { "[ok]" } else { "[!!]" };
        say!("{mark} {}: {}", c.name, clean(&c.detail));
    }
}

pub fn print_updates(updates: &[UpdateInfo]) {
    for u in updates {
        say!("{}  {}  ->  {}", u.id, clean(&u.current), clean(&u.latest));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unpakt_core::compat::Finding;

    #[test]
    fn search_hits_are_numbered_and_cannot_control_the_terminal() {
        let hit = |name: &str, description: &str| SearchHit {
            name: name.into(),
            description: description.into(),
            repo: "a/foo".into(),
            stars: None,
            listed: true,
            pattern: None,
        };
        assert_eq!(
            search_lines(&[hit("Foo", &"é".repeat(200))])[1],
            format!("    {}…", "é".repeat(95))
        );
        assert_eq!(
            search_lines(&[hit("Foo", "does \u{1b}[2J foo"), hit("Bar", "")]),
            [
                " 1. Foo  (a/foo · has a Linux build)",
                "    does \u{FFFD}[2J foo",
                " 2. Bar  (a/foo · has a Linux build)",
            ]
        );
    }

    #[test]
    fn a_hit_can_be_added_by_hand() {
        let mut hit = SearchHit {
            name: "Foo".into(),
            description: String::new(),
            repo: "a/foo".into(),
            stars: None,
            listed: true,
            pattern: None,
        };
        assert_eq!(add_command(&hit), "unpakt add https://github.com/a/foo");
        hit.pattern = Some("(?i)foo".into());
        assert_eq!(
            add_command(&hit),
            "unpakt add https://github.com/a/foo --pattern '(?i)foo'"
        );
    }

    fn finding(tag: &'static str, detail: &str, note: bool) -> Finding {
        Finding {
            tag,
            detail: detail.into(),
            note,
        }
    }

    #[test]
    fn summary_shows_risky_findings() {
        let v = Verdict::Risky(vec![finding(
            "missing-library",
            "missing libraries: libfoo.so.1",
            false,
        )]);
        let lines = compat_lines(Some(&v), None);
        assert!(lines.contains(&"Compatibility: risky".to_string()));
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  - ") && l.contains("libfoo.so.1"))
        );
    }

    #[test]
    fn summary_shows_setuid_note() {
        let v = Verdict::Ok(vec![finding("setuid", "contains a setuid file", true)]);
        let lines = compat_lines(Some(&v), None);
        assert_eq!(lines[0], "Compatibility: ok");
        assert!(lines.iter().any(|l| l.starts_with("  note: ")));
    }

    #[test]
    fn summary_shows_native_hint() {
        let lines = compat_lines(None, Some("sudo apt install ./a.deb"));
        assert_eq!(
            lines,
            ["You can also install it system-wide yourself: sudo apt install ./a.deb"]
        );
    }

    #[test]
    fn summary_without_package_has_no_compat_line() {
        assert!(compat_lines(None, None).is_empty());
    }

    #[test]
    fn raw_version_follows_a_different_label() {
        assert_eq!(version_text("0.12.6", Some("v0.12.6")), "0.12.6 (v0.12.6)");
    }

    #[test]
    fn matching_or_missing_raw_version_shows_the_label_only() {
        assert_eq!(version_text("0.12.6", Some("0.12.6")), "0.12.6");
        assert_eq!(version_text("ab12cd34ef56", None), "ab12cd34ef56");
        assert_eq!(
            version_text("1.0+ab12cd34ef56", Some("1.0")),
            "1.0+ab12cd34ef56"
        );
    }

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(
            clean("a\x1b[31mb\r\n\x07c"),
            "a\u{FFFD}[31mb\u{FFFD}\u{FFFD}\u{FFFD}c"
        );
        assert_eq!(clean("plain ünï"), "plain ünï");
    }

    #[test]
    fn message_cleaning_keeps_line_breaks() {
        assert_eq!(
            clean_lines("refused\n  - bad\x1b[2Jdetail"),
            "refused\n  - bad\u{FFFD}[2Jdetail"
        );
    }

    #[test]
    fn native_install_has_no_command_or_desktop_lines() {
        assert!(integration_lines(Some(Route::Native), Some("hello"), true).is_empty());
        assert_eq!(
            integration_lines(Some(Route::Extract), Some("hello"), false),
            ["command: hello", "desktop: no"]
        );
        assert_eq!(
            integration_lines(Some(Route::Refused), None, true),
            ["command: (none)", "desktop: yes"]
        );
    }

    #[test]
    fn route_line_cases() {
        assert_eq!(
            route_line(Some(Route::Native), None).as_deref(),
            Some("route:   install system-wide via PackageKit")
        );
        assert_eq!(
            route_line(Some(Route::Extract), None).as_deref(),
            Some("route:   extract to your user directory")
        );
        assert_eq!(
            route_line(Some(Route::Extract), Some("PackageKit is not available")).as_deref(),
            Some("route:   extract to your user directory (PackageKit is not available)")
        );
        assert_eq!(
            route_line(Some(Route::Refused), None).as_deref(),
            Some("route:   refused")
        );
        assert_eq!(route_line(None, None), None);
    }
}
