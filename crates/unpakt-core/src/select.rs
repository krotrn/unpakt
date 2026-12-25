use std::cmp::Reverse;

use regex::Regex;

use crate::error::{Error, Result};
use crate::host::Host;
use crate::model::{Arch, Asset, FormatKind, NEUTRAL_ARCHES};

const TARBALL_SUFFIXES: [&str; 8] = [
    ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tar.bz2", ".tbz2", ".tar",
];

/// Checksum and signature companions, plus extensions of other platforms' installers.
const REJECTED_SUFFIXES: [&str; 11] = [
    ".sha256",
    ".sha256sum",
    ".sha512",
    ".sig",
    ".asc",
    ".minisig",
    ".zsync",
    ".exe",
    ".msi",
    ".dmg",
    ".apk",
];

const REJECTED_NAME_PARTS: [&str; 2] = ["sha256sums", "checksums"];

/// Names of other systems. A tarball with one is for that system, unless it says
/// Linux as well; every other format exists on Linux only.
const OTHER_OS_TOKENS: [&str; 9] = [
    "windows", "win32", "win64", "darwin", "macos", "osx", "apple", "android", "freebsd",
];

/// Short names of other systems. They can also be part of an app's name, so they
/// only rank an asset last.
const MAYBE_OTHER_OS_TOKENS: [&str; 3] = ["mac", "macosx", "win"];

/// Source code and debug symbols, published next to the app itself.
const NOT_THE_APP_TOKENS: [&str; 8] = [
    "src",
    "source",
    "sources",
    "debug",
    "debuginfo",
    "debugsource",
    "dbg",
    "dbgsym",
];

/// Where the ELF header field for the processor ends, and its values.
pub(crate) const ELF_MACHINE_END: usize = 20;
const ELF_I386: u16 = 3;
const ELF_X86_64: u16 = 62;
const ELF_AARCH64: u16 = 183;

/// Puts an asset behind every one that is not doubtful.
const DOUBTFUL_PENALTY: i32 = 100;

/// Puts an asset that names no processor behind every build for this one, where
/// it is most likely for another: more than an AppImage is ahead of a package.
const UNNAMED_ARCH_PENALTY: i32 = 35;

const OTHER_ARCH_TOKENS: &[&str] = &[
    "i386",
    "i586",
    "i686",
    "x86",
    "arm",
    "armel",
    "armhf",
    "armv6",
    "armv6l",
    "armv7",
    "armv7l",
    "ppc",
    "ppc64",
    "ppc64le",
    "ppc64el",
    "armv7hl",
    "powerpc",
    "s390x",
    "riscv64",
    "loongarch64",
    "mips",
    "mipsel",
    "mips64",
    "mips64el",
    "sparc",
    "sparc64",
];

/// The format an asset name denotes, or `None` for anything unrecognized
/// (including source rpms).
pub fn asset_format(name: &str) -> Option<FormatKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".appimage") {
        Some(FormatKind::AppImage)
    } else if lower.ends_with(".pkg.tar.zst") || lower.ends_with(".pkg.tar.xz") {
        Some(FormatKind::Pacman)
    } else if lower.ends_with(".src.rpm") {
        None
    } else if lower.ends_with(".rpm") {
        Some(FormatKind::Rpm)
    } else if lower.ends_with(".deb") {
        Some(FormatKind::Deb)
    } else if TARBALL_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        Some(FormatKind::Tarball)
    } else {
        None
    }
}

/// Scores an asset name for `host`, or returns `None` when the name must be rejected.
/// Rejected names are checksums, other OSes or architectures, unrecognized formats,
/// formats other than `format`, and names that do not match `pattern`. Names that
/// look like another system's build, source code or debug symbols score below
/// all others, but are not rejected: the words may belong to the app's name.
pub fn score_asset(
    name: &str,
    host: &Host,
    pattern: Option<&Regex>,
    format: Option<FormatKind>,
) -> Option<i32> {
    score_among(name, host, pattern, format, &[])
}

/// Like [`score_asset`], ignoring doubtful words in `shared`: those are in the
/// name of every asset of the release, so they belong to the app's name.
fn score_among(
    name: &str,
    host: &Host,
    pattern: Option<&Regex>,
    format: Option<FormatKind>,
    shared: &[&str],
) -> Option<i32> {
    if pattern.is_some_and(|re| !re.is_match(name)) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if REJECTED_SUFFIXES.iter().any(|s| lower.ends_with(s))
        || REJECTED_NAME_PARTS.iter().any(|p| lower.contains(p))
    {
        return None;
    }
    let tokens = tokens(&lower);
    let kind = asset_format(name)?;
    if has_foreign_arch(&tokens, &host.arch)
        || names_other_system(&tokens, kind)
        || format.is_some_and(|f| f != kind)
    {
        return None;
    }
    let mut score = match kind {
        FormatKind::AppImage => 30,
        FormatKind::Tarball => 20,
        _ if kind.family() == host.family() => 15,
        _ => 10,
    };
    // Packages carry their architecture in metadata and foreign ones are already
    // rejected above, so an arch token must not lift a package over an AppImage
    // or tarball.
    let is_package = kind.family().is_some();
    if !is_package && names_any(&tokens, host.arch.aliases()) {
        score += 40;
    }
    if !tokens_fit_processor(&tokens, &host.arch) {
        score -= UNNAMED_ARCH_PENALTY;
    }
    let linux = tokens.iter().any(|t| t == "linux");
    let doubtful = |list: &[&str]| {
        tokens
            .iter()
            .any(|t| list.contains(&t.as_str()) && !shared.contains(&t.as_str()))
    };
    // An AppImage never says more by naming the only system it runs on.
    if !is_package && (linux || kind == FormatKind::AppImage) {
        score += 10;
    }
    // Every other format exists on Linux only.
    let other_os = kind == FormatKind::Tarball && !linux && doubtful(&MAYBE_OTHER_OS_TOKENS);
    if other_os || doubtful(&OTHER_OS_TOKENS) || doubtful(&NOT_THE_APP_TOKENS) {
        score -= DOUBTFUL_PENALTY;
    }
    Some(score)
}

/// The best-scoring asset for `host`. Of equal ones, a build for the host's
/// distribution wins, then the one with the fewest words in its name: the
/// others are variants, add-ons or side tools (`-cli`, `-rocm`). What is still
/// equal keeps the earliest asset.
pub fn choose<'a>(
    assets: &'a [Asset],
    host: &Host,
    pattern: Option<&Regex>,
    format: Option<FormatKind>,
) -> Result<&'a Asset> {
    let names: Vec<Vec<String>> = assets
        .iter()
        .filter(|a| asset_format(&a.name).is_some())
        .map(|a| tokens(&a.name.to_ascii_lowercase()))
        .collect();
    let shared: Vec<&str> = MAYBE_OTHER_OS_TOKENS
        .into_iter()
        .chain(OTHER_OS_TOKENS)
        .chain(NOT_THE_APP_TOKENS)
        .filter(|word| names.iter().all(|n| n.iter().any(|t| t == word)))
        .collect();
    let rank = |asset: &Asset| {
        let score = score_among(&asset.name, host, pattern, format, &shared)?;
        let words = tokens(&asset.name.to_ascii_lowercase());
        let word_count = words
            .iter()
            .filter(|word| word.contains(|c: char| c.is_ascii_alphabetic()))
            .count();
        // Smallest is best; `min_by_key` keeps the earliest of equal ones.
        Some((
            Reverse(score),
            distribution_distance(&words, host),
            word_count,
        ))
    };
    let best = assets
        .iter()
        .filter_map(|asset| Some((rank(asset)?, asset)))
        .min_by_key(|(rank, _)| *rank);
    best.map(|(_, asset)| asset).ok_or_else(|| {
        let names = assets
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        match format {
            Some(f) => Error::NotFound(format!("no {} asset in this release: {names}", f.as_str())),
            None => Error::NotFound(format!("no release asset matches this host: {names}")),
        }
    })
}

/// How far from the host's own distribution the one in `words` is: 0 is the
/// host itself, then those it is like, nearest first.
fn distribution_distance(words: &[String], host: &Host) -> usize {
    let mut ids = host.os_id.iter().chain(&host.os_like);
    ids.position(|id| words.contains(id)).unwrap_or(usize::MAX)
}

/// Splits a lowercased name on non-alphanumeric characters, rejoining `x86` `64` into `x86_64`.
fn tokens(lower: &str) -> Vec<String> {
    let raw: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == "x86" && raw.get(i + 1) == Some(&"64") {
            out.push("x86_64".to_string());
            i += 2;
        } else {
            out.push(raw[i].to_string());
            i += 1;
        }
    }
    out
}

/// True when a token names an architecture other than the host's.
fn names_other_system(tokens: &[String], kind: FormatKind) -> bool {
    kind == FormatKind::Tarball
        // `aarch64-linux-android` is Android.
        && !tokens.iter().enumerate().any(|(i, t)| {
            let next = tokens.get(i + 1);
            t == "linux" && next.is_none_or(|t| !t.starts_with("android"))
        })
        && tokens.iter().any(|t| OTHER_OS_TOKENS.contains(&t.as_str()))
}

/// Refuses a single file whose name says it is for another processor. Nothing
/// else in its name matters: whoever gave it to unpakt has chosen it.
pub(crate) fn check_processor(name: &str, host: &Host) -> Result<()> {
    let tokens = tokens(&name.to_ascii_lowercase());
    let ours = |t: &String| host.arch.aliases().contains(&t.as_str());
    if has_foreign_arch(&tokens, &host.arch) && !tokens.iter().any(ours) {
        return Err(other_processor(name));
    }
    Ok(())
}

/// Refuses an executable, whose first bytes are `head`, for another processor.
pub(crate) fn check_machine(name: &str, head: &[u8], host: &Host) -> Result<()> {
    // Some builders leave the field empty; x86_64 can run 32-bit programs too.
    let runs: &[u16] = match host.arch {
        Arch::X86_64 => &[0, ELF_X86_64, ELF_I386],
        Arch::Aarch64 => &[0, ELF_AARCH64],
        Arch::Other(_) => return Ok(()),
    };
    match head {
        [.., low, high] if head.len() == ELF_MACHINE_END => {
            if !runs.contains(&u16::from_le_bytes([*low, *high])) {
                return Err(other_processor(name));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn other_processor(name: &str) -> Error {
    Error::Unsupported(format!("{name} is for another processor"))
}

fn names_any(tokens: &[String], words: &[&str]) -> bool {
    tokens.iter().any(|t| words.contains(&t.as_str()))
}

/// Whether an asset with these words, none of which is another processor, is
/// likely for this one. Releases leave out the usual one, x86_64.
fn tokens_fit_processor(tokens: &[String], host_arch: &Arch) -> bool {
    *host_arch == Arch::X86_64
        || names_any(tokens, host_arch.aliases())
        || names_any(tokens, &NEUTRAL_ARCHES)
}

/// Whether `asset`, one that [`choose`] picks, is likely for the host's processor.
pub(crate) fn likely_fits_processor(asset: &Asset, host: &Host) -> bool {
    tokens_fit_processor(&tokens(&asset.name.to_ascii_lowercase()), &host.arch)
}

fn has_foreign_arch(tokens: &[String], host_arch: &Arch) -> bool {
    let host_aliases = host_arch.aliases();
    let host_name = match host_arch {
        Arch::Other(name) => name.as_str(),
        _ => "",
    };
    tokens.iter().any(|t| {
        let t = t.as_str();
        if t == host_name || host_aliases.contains(&t) {
            return false;
        }
        [Arch::X86_64, Arch::Aarch64]
            .iter()
            .any(|arch| arch.aliases().contains(&t))
            || OTHER_ARCH_TOKENS.contains(&t)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::model::Arch;
    use regex::Regex;

    fn assets(names: &[&str]) -> Vec<Asset> {
        names
            .iter()
            .map(|name| Asset {
                name: name.to_string(),
                url: format!("https://example.invalid/{name}"),
                size: None,
            })
            .collect()
    }

    fn x86_host() -> Host {
        Host {
            arch: Arch::X86_64,
            os_id: None,
            os_like: vec![],
            immutable_root: false,
            fuse2: false,
        }
    }

    fn host_of(os_id: &str) -> Host {
        Host {
            os_id: Some(os_id.to_string()),
            ..x86_host()
        }
    }

    #[test]
    fn on_arm_an_asset_that_names_no_processor_comes_last() {
        let pick = |os_id: &str, names: &[&str]| {
            let arm = Host {
                arch: Arch::Aarch64,
                ..host_of(os_id)
            };
            choose(&assets(names), &arm, None, None)
                .unwrap()
                .name
                .clone()
        };
        for os_id in ["ubuntu", "fedora", "arch"] {
            for arm_build in [
                "app_1.0_arm64.deb",
                "app-1.0.aarch64.rpm",
                "app-1.0-linux-arm64.tar.gz",
                "App-1.0-arm64.AppImage",
            ] {
                for unnamed in ["App-1.0.AppImage", "app-linux64.tar.gz", "app.deb"] {
                    let names = [unnamed, arm_build, "app_1.0_amd64.deb"];
                    assert_eq!(pick(os_id, &names), arm_build, "{os_id}: {names:?}");
                }
            }
        }
        // A package for every processor is as good as one for this one.
        assert_eq!(
            pick("ubuntu", &["App-1.0.AppImage", "app_1.0_all.deb"]),
            "app_1.0_all.deb"
        );
        // It may still be the right one, and beats what isn't the app.
        assert_eq!(
            pick("ubuntu", &["app-1.0-arm64-debug.deb", "App-1.0.AppImage"]),
            "App-1.0.AppImage"
        );
        // Only one that is likely to run is worth offering as an alternative.
        let arm = Host {
            arch: Arch::Aarch64,
            ..host_of("ubuntu")
        };
        for (name, on_arm) in [
            ("App-1.0.AppImage", false),
            ("App-1.0-arm64.AppImage", true),
            ("app-1.0-noarch.tar.gz", true),
        ] {
            let asset = &assets(&[name])[0];
            assert_eq!(likely_fits_processor(asset, &arm), on_arm, "{name}");
            assert!(likely_fits_processor(asset, &host_of("ubuntu")), "{name}");
        }
        // Most releases that name no processor are for x86_64.
        let names = assets(&["app_1.0_amd64.deb", "App-1.0.AppImage"]);
        assert_eq!(
            choose(&names, &host_of("ubuntu"), None, None).unwrap().name,
            "App-1.0.AppImage"
        );
    }

    #[test]
    fn chooses_package_assets() {
        let pick = |host: &Host, names: &[&str]| {
            choose(&assets(names), host, None, None).map(|a| a.name.clone())
        };
        let arch = host_of("arch");
        let debrpm = ["app_1.0_amd64.deb", "app-1.0.x86_64.rpm"];
        assert_eq!(
            pick(&arch, &["app.AppImage", "app_1.0_amd64.deb"]).unwrap(),
            "app.AppImage"
        );
        assert_eq!(pick(&arch, &debrpm).unwrap(), "app_1.0_amd64.deb");
        assert_eq!(
            pick(&host_of("fedora"), &debrpm).unwrap(),
            "app-1.0.x86_64.rpm"
        );
        assert_eq!(
            pick(
                &host_of("ubuntu"),
                &["app-1.0.x86_64.rpm", "app_1.0_amd64.deb"]
            )
            .unwrap(),
            "app_1.0_amd64.deb"
        );
        assert!(matches!(
            pick(&arch, &["app-1.0.src.rpm"]),
            Err(Error::NotFound(_))
        ));
        assert_eq!(
            pick(&arch, &["app_1.0_arm64.deb", "app_1.0_amd64.deb"]).unwrap(),
            "app_1.0_amd64.deb"
        );
        assert_eq!(
            pick(&arch, &["app-1.0-1-x86_64.pkg.tar.zst", "app.tar.gz"]).unwrap(),
            "app.tar.gz"
        );
        assert_eq!(
            pick(&arch, &["app-1.0-1-any.pkg.tar.zst"]).unwrap(),
            "app-1.0-1-any.pkg.tar.zst"
        );
    }

    #[test]
    fn linux_token_does_not_lift_packages() {
        let host = host_of("ubuntu");
        let list = assets(&["app-linux.deb", "app.tar.gz"]);
        assert_eq!(choose(&list, &host, None, None).unwrap().name, "app.tar.gz");
    }

    #[test]
    fn foreign_arch_packages_are_rejected() {
        let host = host_of("ubuntu");
        for name in [
            "app_1.0_armhf.deb",
            "app_1.0_armel.deb",
            "app_1.0_i386.deb",
            "app_1.0_ppc64el.deb",
            "app-1.0.s390x.rpm",
            "app-1.0.armv7hl.rpm",
            "app-1.0.i686.rpm",
            "app-1.0.riscv64.rpm",
        ] {
            assert_eq!(score_asset(name, &host, None, None), None, "{name}");
        }
    }

    #[test]
    fn equal_packages_keep_the_earliest() {
        let list = assets(&["app-1.0.x86_64.rpm", "app_1.0_amd64.deb"]);
        assert_eq!(
            choose(&list, &host_of("arch"), None, None).unwrap().name,
            "app-1.0.x86_64.rpm"
        );
    }

    #[test]
    fn other_systems_in_the_name_of_a_linux_app() {
        let pick = |names: &[&str]| {
            choose(&assets(names), &x86_host(), None, None).map(|a| a.name.clone())
        };
        for name in [
            "android-file-transfer-x86_64.AppImage",
            "android-messages_1.0_amd64.deb",
            "android-studio-1.0-linux.tar.gz",
        ] {
            assert_eq!(pick(&[name]).unwrap(), name);
        }
        for name in [
            "tool-darwin-amd64.tar.gz",
            "tool-android.tar.gz",
            "tool-x86_64-linux-android.tar.gz",
        ] {
            assert!(pick(&[name]).is_err(), "{name}");
        }
        // The plain build still comes first.
        assert_eq!(
            pick(&["cc-to-windows-linux-amd64.tar.gz", "cc-amd64.tar.gz"]).unwrap(),
            "cc-amd64.tar.gz"
        );
    }

    #[test]
    fn the_header_of_an_executable_names_its_processor() {
        let runs = |machine: u16| {
            let mut head = [0; ELF_MACHINE_END];
            head[18..].copy_from_slice(&machine.to_le_bytes());
            check_machine("a", &head, &x86_host()).is_ok()
        };
        assert!(runs(0) && runs(ELF_X86_64) && runs(ELF_I386));
        assert!(!runs(ELF_AARCH64) && !runs(243));
    }

    #[test]
    fn format_filter_restricts() {
        let host = host_of("arch");
        let list = assets(&["app.AppImage", "app.tar.gz"]);
        assert_eq!(
            choose(&list, &host, None, Some(FormatKind::Tarball))
                .unwrap()
                .name,
            "app.tar.gz"
        );
        match choose(&list, &host, None, Some(FormatKind::Deb)) {
            Err(Error::NotFound(m)) => assert!(m.contains("deb"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn asset_format_names() {
        assert_eq!(asset_format("A.AppImage"), Some(FormatKind::AppImage));
        assert_eq!(asset_format("a.pkg.tar.zst"), Some(FormatKind::Pacman));
        assert_eq!(asset_format("a.pkg.tar.xz"), Some(FormatKind::Pacman));
        assert_eq!(asset_format("a.src.rpm"), None);
        assert_eq!(asset_format("a.rpm"), Some(FormatKind::Rpm));
        assert_eq!(asset_format("a.deb"), Some(FormatKind::Deb));
        assert_eq!(asset_format("a.tar.gz"), Some(FormatKind::Tarball));
        assert_eq!(asset_format("a.zip"), None);
    }

    #[test]
    fn chooses_assets() {
        // host x86_64
        let host = x86_host();
        let pick = |names: &[&str], pat: Option<&Regex>| {
            choose(&assets(names), &host, pat, None).map(|a| a.name.clone())
        };
        assert_eq!(
            pick(
                &[
                    "app-1.0-x86_64.AppImage",
                    "app-1.0-aarch64.AppImage",
                    "app-1.0-x86_64.tar.gz",
                    "SHA256SUMS"
                ],
                None
            )
            .unwrap(),
            "app-1.0-x86_64.AppImage"
        );
        assert_eq!(
            pick(
                &[
                    "tool-linux-amd64.tar.gz",
                    "tool-darwin-amd64.tar.gz",
                    "tool-windows-amd64.zip"
                ],
                None
            )
            .unwrap(),
            "tool-linux-amd64.tar.gz"
        );
        assert_eq!(
            pick(
                &[
                    "nvim-linux-x86_64.tar.gz",
                    "nvim-linux-x86_64.appimage",
                    "nvim-linux-arm64.tar.gz",
                    "nvim-linux-x86_64.appimage.zsync"
                ],
                None
            )
            .unwrap(),
            "nvim-linux-x86_64.appimage"
        );
        assert_eq!(
            pick(
                &["a-x86_64.AppImage", "a-x86_64.tar.gz"],
                Some(&Regex::new("tar").unwrap())
            )
            .unwrap(),
            "a-x86_64.tar.gz"
        );
        assert!(matches!(
            pick(&["a.exe", "a.dmg"], None),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn rejects_foreign_and_unrecognized_assets() {
        let host = x86_host();
        for name in [
            "app-aarch64.AppImage",
            "app-arm64.tar.gz",
            "app-i686.tar.gz",
            "app-x86_64.zsync",
            "app-x86_64.AppImage.sha256",
            "app-x86_64.src.rpm",
            "app-x86_64.zip",
            "checksums.txt",
        ] {
            assert_eq!(score_asset(name, &host, None, None), None, "{name}");
        }
    }

    #[test]
    fn foreign_arch_without_native_asset_is_not_found() {
        let host = x86_host();
        for name in [
            "tool-linux-ppc64le.AppImage",
            "tool-linux-s390x.tar.gz",
            "tool-linux-x86.tar.gz",
            "tool-riscv64.tar.gz",
            "tool-armv7l.tar.gz",
            "pkg-1.0-1-aarch64.pkg.tar.xz",
        ] {
            let list = assets(&[name]);
            let result = choose(&list, &host, None, None);
            assert!(matches!(result, Err(Error::NotFound(_))), "{name}");
        }
        assert_eq!(
            score_asset("tool-x86_64.tar.gz", &host, None, None),
            Some(60)
        );
    }

    #[test]
    fn arch_tokens_match_on_boundaries_only() {
        let host = x86_host();
        assert_eq!(score_asset("app-x64.tar.gz", &host, None, None), Some(60));
        assert_eq!(
            score_asset("APP-X86-64.TAR.GZ", &host, None, None),
            Some(60)
        );
        assert_eq!(score_asset("app-ax64b.tar.gz", &host, None, None), Some(20));
    }

    #[test]
    fn builds_for_other_systems_and_non_apps_come_last() {
        let host = host_of("ubuntu");
        for (names, wanted) in [
            (["App-1.0-mac-x64.tar.gz", "App-1.0.AppImage"], 1),
            (["app-win-x64.tar.gz", "app-linux.tar.gz"], 1),
            (["app-macosx-x64.tar.gz", "app_1.0_amd64.deb"], 1),
            (["app-1.0-src.tar.gz", "app_1.0_amd64.deb"], 1),
            (["app-1.0-source.tar.gz", "app-1.0-1.x86_64.rpm"], 1),
            (["App-1.0-x86_64-debug.tar.gz", "App-1.0.AppImage"], 1),
            (["app-dbgsym_1.0_amd64.deb", "app_1.0_amd64.deb"], 1),
            (["app-debuginfo-1.0.x86_64.rpm", "app-1.0.x86_64.rpm"], 1),
            // `mac` and `win` can be part of a name; `linux` settles it.
            (["mac-tool-linux-x64.tar.gz", "mac-tool.tar.gz"], 0),
            (["win-tool-x86_64.AppImage", "win-tool.tar.gz"], 0),
            // A word every asset has belongs to the app's name.
            (["win-tool-x86_64.tar.gz", "win-tool_1.0.x86_64.rpm"], 0),
            (["debug-tool-x86_64.tar.gz", "debug-tool-src.tar.gz"], 0),
        ] {
            let list = assets(&names);
            let picked = choose(&list, &host, None, None).unwrap();
            assert_eq!(picked.name, names[wanted], "{names:?}");
        }
    }

    /// Names as published by the projects; both orders must give the same pick.
    #[test]
    fn real_releases_give_the_plain_build() {
        for (os_id, names, wanted) in [
            (
                "ubuntu", // Ollama
                &[
                    "ollama-linux-amd64-mlx.tar.zst",
                    "ollama-linux-amd64-rocm.tar.zst",
                    "ollama-linux-amd64.tar.zst",
                    "ollama-linux-arm64.tar.zst",
                ][..],
                "ollama-linux-amd64.tar.zst",
            ),
            (
                "ubuntu", // VSCodium
                &[
                    "vscodium-cli-linux-x64-1.99.0.tar.gz",
                    "vscodium-reh-linux-x64-1.99.0.tar.gz",
                    "VSCodium-linux-x64-1.99.0.tar.gz",
                ],
                "VSCodium-linux-x64-1.99.0.tar.gz",
            ),
            (
                "fedora", // RustDesk
                &[
                    "rustdesk-1.5.5-0.x86_64-suse.rpm",
                    "rustdesk-1.5.5-0.x86_64.rpm",
                ],
                "rustdesk-1.5.5-0.x86_64.rpm",
            ),
            (
                "suse",
                &[
                    "rustdesk-1.5.5-0.x86_64-suse.rpm",
                    "rustdesk-1.5.5-0.x86_64.rpm",
                ],
                "rustdesk-1.5.5-0.x86_64-suse.rpm",
            ),
            (
                "ubuntu",
                &["foo-debian-amd64.deb", "foo-ubuntu-amd64.deb"],
                "foo-ubuntu-amd64.deb",
            ),
            (
                "ubuntu", // Helix
                &[
                    "helix-25.07.1-x86_64-linux.tar.xz",
                    "helix-25.07.1-x86_64.AppImage",
                    "helix-25.07.1-source.tar.xz",
                ],
                "helix-25.07.1-x86_64.AppImage",
            ),
        ] {
            let mut host = host_of(os_id);
            host.os_like = vec!["debian".into()];
            let mut list = assets(names);
            for _ in 0..2 {
                assert_eq!(choose(&list, &host, None, None).unwrap().name, wanted);
                list.reverse();
            }
        }
    }

    #[test]
    fn a_doubtful_name_is_still_chosen_when_it_is_the_only_one() {
        // A file or URL the user names goes through the same selection.
        for name in [
            "mac-tool-1.0.tar.gz",
            "win-tool.tar.gz",
            "debug-tool.tar.gz",
        ] {
            let list = assets(&[name]);
            assert_eq!(choose(&list, &x86_host(), None, None).unwrap().name, name);
        }
    }
}
