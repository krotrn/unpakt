use std::cmp::Ordering;

/// Orders two release tags by the version they name: the first dotted number,
/// then what follows it. `None` when the tags do not tell, for example when
/// they name commits (`build-1a2b3c4`) or only words (`stable`).
pub fn compare(a: &str, b: &str) -> Option<Ordering> {
    let ((a, build_a), (b, build_b)) = (split_build(a), split_build(b));
    let ordering = if a == b {
        Ordering::Equal
    } else {
        let ((core_a, rest_a), (core_b, rest_b)) = (split_core(a)?, split_core(b)?);
        match compare_dotted(core_a, core_b) {
            Ordering::Equal => compare_rest(rest_a, rest_b)?,
            decided => decided,
        }
    };
    match (ordering, build_a, build_b) {
        (Ordering::Equal, Some(a), Some(b)) => compare_rest(a, b),
        _ => Some(ordering),
    }
}

/// Whether the latest release, tagged `latest`, should replace `current`. When
/// the tags have no order the publisher's word counts: any other tag does.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match compare(latest, current) {
        Some(ordering) => ordering == Ordering::Greater,
        None => latest != current,
    }
}

/// Compares two deb, rpm or pacman versions, `[epoch:]upstream[-revision]`.
/// The epoch compares numerically (missing is 0), then the upstream part and
/// the revision (missing is empty) compare segment by segment: `~` sorts
/// before everything, even the end of the string, digit runs compare
/// numerically, a digit run is newer than a letter run, and other characters
/// only separate segments.
pub fn compare_package(a: &str, b: &str) -> Ordering {
    let (epoch_a, rest_a) = split_epoch(a);
    let (epoch_b, rest_b) = split_epoch(b);
    let (upstream_a, revision_a) = rest_a.rsplit_once('-').unwrap_or((rest_a, ""));
    let (upstream_b, revision_b) = rest_b.rsplit_once('-').unwrap_or((rest_b, ""));
    compare_numeric(epoch_a, epoch_b)
        .then_with(|| compare_segments(upstream_a, upstream_b))
        .then_with(|| compare_segments(revision_a, revision_b))
}

/// The digits before the first `:` and the rest; no epoch is `"0"`.
fn split_epoch(v: &str) -> (&str, &str) {
    match v.split_once(':') {
        Some((epoch, rest)) if is_digits(epoch) => (epoch, rest),
        _ => ("0", v),
    }
}

fn compare_segments(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        a = skip_separators(a);
        b = skip_separators(b);
        match (a.first() == Some(&b'~'), b.first() == Some(&b'~')) {
            (true, true) => {
                a = &a[1..];
                b = &b[1..];
                continue;
            }
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (false, false) => {}
        }
        let (Some(&x), Some(&y)) = (a.first(), b.first()) else {
            return a.len().cmp(&b.len());
        };
        let numeric = x.is_ascii_digit();
        if numeric != y.is_ascii_digit() {
            return if numeric {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let (run_a, tail_a) = take_run(a, numeric);
        let (run_b, tail_b) = take_run(b, numeric);
        let ord = if numeric {
            compare_numeric(run_a, run_b)
        } else {
            run_a.cmp(run_b)
        };
        if ord != Ordering::Equal {
            return ord;
        }
        a = tail_a;
        b = tail_b;
    }
}

fn skip_separators(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|b| b.is_ascii_alphanumeric() || *b == b'~')
        .unwrap_or(s.len());
    &s[start..]
}

/// The leading run of digits (or of letters) and what follows it.
fn take_run(s: &[u8], numeric: bool) -> (&str, &[u8]) {
    let end = s
        .iter()
        .position(|b| {
            if numeric {
                !b.is_ascii_digit()
            } else {
                !b.is_ascii_alphabetic()
            }
        })
        .unwrap_or(s.len());
    // Runs are ASCII, so the slice is valid UTF-8.
    (std::str::from_utf8(&s[..end]).unwrap_or(""), &s[end..])
}

/// The tag without its build number (`+7`), and that.
fn split_build(tag: &str) -> (&str, Option<&str>) {
    tag.split_once('+')
        .map_or((tag, None), |(head, build)| (head, Some(build)))
}

/// The first dotted number of `tag` and what follows it. `None` when there is
/// no number, or when it is only part of a commit id.
fn split_core(tag: &str) -> Option<(&str, &str)> {
    let start = tag.find(|c: char| c.is_ascii_digit())?;
    let word_start = tag[..start]
        .trim_end_matches(|c: char| c.is_ascii_alphanumeric())
        .len();
    if words(&tag[word_start..]).next().is_some_and(is_commit_id) {
        return None;
    }
    let tag = &tag[start..];
    let end = tag
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tag.len());
    let core = tag[..end].trim_end_matches('.');
    Some((core, &tag[core.len()..]))
}

/// Compares dotted numbers; missing parts count as 0.
fn compare_dotted(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.split('.'), b.split('.'));
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() {
            return Ordering::Equal;
        }
        match compare_numeric(x.unwrap_or("0"), y.unwrap_or("0")) {
            Ordering::Equal => {}
            decided => return decided,
        }
    }
}

/// How a word after the version number places the release.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// `-rc1` or `b1`, before the release itself.
    Prerelease,
    /// The end of the tag: the release itself.
    End,
    /// `-1` or `b`, after it.
    Revision,
}

/// `None` for a word that does not tell, such as `-linux`.
fn rank(word: Option<&str>) -> Option<Rank> {
    const PRERELEASE: [&str; 9] = [
        "alpha", "beta", "canary", "dev", "nightly", "pre", "preview", "rc", "snapshot",
    ];
    let Some(word) = word else {
        return Some(Rank::End);
    };
    let letters = word
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .to_ascii_lowercase();
    // `b1` is a beta, but a lone letter as in `1.1.1b` counts releases.
    let short = matches!(letters.as_str(), "a" | "b" | "m") && letters.len() < word.len();
    if short || PRERELEASE.contains(&letters.as_str()) {
        Some(Rank::Prerelease)
    } else if letters.len() <= 1 {
        Some(Rank::Revision)
    } else {
        None
    }
}

/// Compares what follows two equal version numbers, word by word.
fn compare_rest(a: &str, b: &str) -> Option<Ordering> {
    let (mut a, mut b) = (words(a), words(b));
    loop {
        let (x, y) = (a.next(), b.next());
        if x == y {
            if x.is_none() {
                return Some(Ordering::Equal);
            }
            continue;
        }
        if [x, y].into_iter().flatten().any(is_commit_id) {
            return None;
        }
        let ordering = rank(x)?
            .cmp(&rank(y)?)
            .then_with(|| compare_segments(x.unwrap_or_default(), y.unwrap_or_default()));
        if ordering != Ordering::Equal {
            return Some(ordering);
        }
    }
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// Whether `word` looks like a git commit id, also as `git describe` writes it.
fn is_commit_id(word: &str) -> bool {
    let id = word.strip_prefix('g').unwrap_or(word);
    id.len() >= 7
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && id.bytes().any(|b| b.is_ascii_digit())
        && id.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Non-empty and all ASCII digits.
fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn compare_numeric(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    (a.len(), a).cmp(&(b.len(), b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::Equal;

    #[test]
    fn versions() {
        assert!(is_newer("v1.10.0", "v1.9.9"));
        assert_eq!(compare("1.6", "1.6.0"), Some(Equal));
        assert!(is_newer("1.0.0", "1.0.0-rc1"));
        assert!(is_newer("2024.10.01", "2024.9.30"));
        assert!(!is_newer("nightly", "nightly"));
    }

    #[test]
    fn real_release_tags_are_ordered() {
        for (old, new) in [
            ("1.27b", "1.27.1b"), // Zen Browser
            ("1.27.1b", "1.28b"),
            ("v2.0.0-beta9", "v2.0.0-beta10"),
            ("v2.0.0-beta.9", "v2.0.0-beta.10"),
            ("v2.0.0-alpha3", "v2.0.0-beta1"),
            ("1.0rc1", "1.0"),
            ("v2.0.0-b1", "v2.0.0"),
            ("v2.0.0-b1", "v2.0.0-rc1"),
            ("1.0b2", "1.0"),
            ("jdk-21.0.4+7", "jdk-21.0.4+8"), // Temurin
            ("nightly+20240101", "nightly+20240102"),
            ("1.2.3", "1.2.3-1"), // a repackaged build
            ("1.2.3-9", "1.2.3-10"),
            ("1.1.1", "1.1.1b"),
            ("20260203-110809-5046fc22", "20260203-120000-0a1b2c3d"), // WezTerm
            ("2026-09-30", "2026-10-01"),
            ("b4321", "b10001"), // llama.cpp
            ("app@1.9.0", "app@1.10.0"),
            ("release-1.2", "v1.3"),
            ("x264-v0.9", "x264-v0.10"),
        ] {
            assert!(is_newer(new, old), "{old} -> {new}");
            assert!(!is_newer(old, new), "{new} -> {old}");
        }
    }

    #[test]
    fn a_tag_without_an_order_is_new_when_it_differs() {
        for (a, b) in [
            // RPCS3
            (
                "build-ffeb16fe0c2a5f7c1e6a5d9b0b7c3f2e1d4a6b8c",
                "build-127867be4d1c9f0a3b5e7d2c6f8a1b3d5e7f9a0c",
            ),
            ("1.0.0-g1a2b3c4", "1.0.0-g9f8e7d6"),
            ("stable", "nightly"),
            ("1.0.0", "1.0.0-linux"),
        ] {
            assert_eq!(compare(a, b), None, "{a} vs {b}");
            assert!(is_newer(a, b) && is_newer(b, a), "{a} vs {b}");
            assert!(!is_newer(a, a), "{a}");
        }
    }

    #[test]
    fn compare_is_antisymmetric_and_never_panics() {
        let inputs = [
            "",
            "v",
            "release-",
            "1..2",
            "99999999999999999999.0.0",
            "1.0.0",
            "1.0.0-rc1",
            "1.0.0+build",
            "nightly",
            "2024.10.01",
            "v1.10.0",
            "1.27b",
            "1.0.0-linux",
            "build-ffeb16fe",
            "1.",
            "é1-ü",
        ];
        for a in inputs {
            for b in inputs {
                assert_eq!(
                    compare(a, b),
                    compare(b, a).map(Ordering::reverse),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn package_versions_compare() {
        use std::cmp::Ordering::{Greater, Less};
        assert_eq!(compare_package("1.2.10-1", "1.2.9-1"), Greater);
        assert_eq!(compare_package("1.2.3-1", "1.2.3-1"), Equal);
        assert_eq!(compare_package("1.2.3-2", "1.2.3-1"), Greater);
        assert_eq!(compare_package("1:1.0-1", "2.0-1"), Greater);
        assert_eq!(compare_package("0:1.0-1", "1.0-1"), Equal);
        assert_eq!(compare_package("1.0~rc1-1", "1.0-1"), Less);
        assert_eq!(compare_package("1.0-1.fc40", "1.0-1.fc40"), Equal);
        assert_eq!(compare_package("1.0a", "1.0"), Greater);
        assert_eq!(compare_package("1.0.1", "1.0a"), Greater);
    }

    #[test]
    fn package_compare_is_antisymmetric_and_never_panics() {
        let inputs = [
            "",
            "v",
            "release-",
            "1..2",
            "99999999999999999999.0.0",
            "1.0.0",
            "1.0.0-rc1",
            "1.0.0+build",
            "nightly",
            "2024.10.01",
            "v1.10.0",
            "1:",
            ":1",
            "1.0~",
            "~",
            "2:1.0-3",
            "é-ü",
        ];
        for a in inputs {
            for b in inputs {
                assert_eq!(
                    compare_package(a, b),
                    compare_package(b, a).reverse(),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn build_metadata_does_not_order_versions() {
        assert_eq!(compare("1.0.0+build", "1.0.0"), Some(Equal));
    }
}
