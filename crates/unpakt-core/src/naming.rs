use std::sync::OnceLock;

use regex::Regex;

use crate::error::{Error, Result};

const EXTENSIONS: &[&str] = &[
    ".appimage",
    ".tar.gz",
    ".tgz",
    ".tar.xz",
    ".txz",
    ".tar.zst",
    ".tar.bz2",
    ".tbz2",
    ".tar",
];
const PACKAGE_EXTENSIONS: &[&str] = &[
    ".deb",
    ".rpm",
    ".pkg.tar.zst",
    ".pkg.tar.xz",
    ".pkg.tar.gz",
    ".pkg.tar",
];
const NOISE: &[&str] = &[
    "x86_64", "amd64", "x64", "aarch64", "arm64", "linux", "gnu", "musl", "x86", "64", "static",
    "portable",
];

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^v?\d+(\.\d+)+[0-9A-Za-z.+-]*$").expect("static regex"))
}

fn strip_extension<'a>(name: &'a str, extensions: &[&str]) -> &'a str {
    let lower = name.to_ascii_lowercase();
    extensions
        .iter()
        .find(|ext| lower.ends_with(*ext))
        .map_or(name, |ext| &name[..name.len() - ext.len()])
}

/// Whether `name` ends like the file name of a package that unpakt reads.
pub(crate) fn has_package_extension(name: &str) -> bool {
    [EXTENSIONS, PACKAGE_EXTENSIONS]
        .iter()
        .any(|extensions| strip_extension(name, extensions) != name)
}

/// Splits a release file name into an app name and an optional version.
pub fn parse_file_name(name: &str) -> (String, Option<String>) {
    let stem = strip_extension(name, EXTENSIONS);

    let tokens: Vec<&str> = stem
        .split(['-', '_'])
        .filter(|t| !t.is_empty() && !NOISE.contains(&t.to_ascii_lowercase().as_str()))
        .collect();

    let version_at = tokens.iter().position(|t| version_re().is_match(t));
    let (name_tokens, version) = match version_at {
        Some(i) => (
            &tokens[..i],
            Some(tokens[i].trim_start_matches('v').to_string()),
        ),
        None => (&tokens[..], None),
    };

    let app = if name_tokens.is_empty() {
        stem.to_string()
    } else {
        name_tokens.join("-")
    };
    (app, version)
}

/// The version in the name of an app's file. A name that does not say what the
/// file is, like the end of many download links, can hold any number.
pub(crate) fn file_version(name: &str) -> Option<String> {
    let clear = has_package_extension(name);
    clear.then(|| parse_file_name(name).1).flatten()
}

/// Lowercase ASCII identifier: runs of other characters become `-`.
pub fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// The app id for a display name. A name without any ASCII letter or digit has
/// no slug, so the package name and then the name in the file name stand in.
pub fn derive_id(name: &str, package: Option<&str>, file_name: &str) -> Option<String> {
    let (from_file, _) = parse_file_name(strip_extension(file_name, PACKAGE_EXTENSIONS));
    [name, package.unwrap_or_default(), &from_file]
        .into_iter()
        .map(slug)
        .find(|id| !id.is_empty())
}

/// A command name must be a single plain path component, so that joining it
/// onto the bin dir can never leave that dir.
pub fn validate_command(command: &str) -> Result<()> {
    let mut comps = std::path::Path::new(command).components();
    let single_normal = matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(n)), None) if n == std::ffi::OsStr::new(command)
    );
    if command.is_empty() || command.contains(['/', '\0']) || !single_normal {
        return Err(Error::Refused(format!(
            "invalid command name `{}`: use a single file name without `/`",
            command.escape_debug()
        )));
    }
    Ok(())
}

/// Makes a raw version string safe to use as a single path component.
pub fn version_label(raw: &str) -> String {
    let stripped = match raw.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => raw,
    };
    let clean: String = stripped
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._+-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    // `current` is the active-version symlink and dot names are working dirs.
    if clean.is_empty() || clean.starts_with('.') || clean == "current" {
        format!("_{clean}")
    } else {
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_name_and_version() {
        assert_eq!(
            parse_file_name("Obsidian-1.6.7.AppImage"),
            ("Obsidian".into(), Some("1.6.7".into()))
        );
        assert_eq!(
            parse_file_name("nvim-linux-x86_64.tar.gz"),
            ("nvim".into(), None)
        );
        assert_eq!(
            parse_file_name("tool_v2.0.1_linux_amd64.tar.xz"),
            ("tool".into(), Some("2.0.1".into()))
        );
        assert_eq!(parse_file_name("App-x86_64.AppImage"), ("App".into(), None));
    }
    #[test]
    fn slugs() {
        assert_eq!(slug("Obsidian"), "obsidian");
        assert_eq!(slug("My App!"), "my-app");
        assert_eq!(slug("--Foo__Bar--"), "foo-bar");
    }
    #[test]
    fn ids() {
        assert_eq!(
            derive_id("My App!", Some("pkg"), "f.deb").as_deref(),
            Some("my-app")
        );
        assert_eq!(
            derive_id("微信 4", Some("pkg"), "f.deb").as_deref(),
            Some("4")
        );
        assert_eq!(
            derive_id("微信", Some("pkg"), "f.deb").as_deref(),
            Some("pkg")
        );
        for (file, expected) in [
            ("WeChat-4.0-x86_64.AppImage", Some("wechat")),
            ("wechat-4.0-1.x86_64.rpm", Some("wechat")),
            ("微信.deb", None),
            ("微信-4.0-1-x86_64.pkg.tar.zst", None),
            ("微信.pkg.tar.zst", None),
            ("微信.tar.gz", None),
        ] {
            assert_eq!(
                derive_id("微信", Some("微信"), file).as_deref(),
                expected,
                "{file}"
            );
        }
    }
    #[test]
    fn command_names() {
        for ok in ["nvim", "my-tool", "tool.sh", "a b", "..x", "x.."] {
            assert!(validate_command(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "a/b", "/abs", "../x", "x/", "a\0b"] {
            assert!(validate_command(bad).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn version_label_is_safe() {
        assert_eq!(version_label("v1.6.7"), "1.6.7");
        assert_eq!(version_label("../etc"), "_.._etc");
        assert_eq!(version_label(""), "_");
        // Names the install dir already uses for something else.
        assert_ne!(version_label("current"), "current");
        for raw in [".x", "..", "/a", "v", "a/b", "current", ".staging-1"] {
            let l = version_label(raw);
            assert!(
                !l.starts_with('.') && !l.contains('/') && !l.is_empty() && l != "current",
                "{raw} -> {l}"
            );
        }
    }
}
