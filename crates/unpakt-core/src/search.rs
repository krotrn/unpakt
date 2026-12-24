//! Finds apps by name, so that nobody has to look up a repository first.
//!
//! Two sources are asked. The AppImage catalogue lists apps that have a Linux
//! build, but not every app; GitHub knows every repository, but not which one is
//! the app. The catalogue is downloaded and searched here, so only GitHub gets to
//! see the query. Every hit is a GitHub repository, installed like a pasted link.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::cancel::Cancel;
use crate::error::{Error, IoResultExt, Result};
use crate::http::Http;
use crate::naming::has_package_extension;

const MAX_HITS: usize = 10;
const CATALOGUE_FILE: &str = "catalogue.json";
const CATALOGUE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// One app that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub name: String,
    /// One line, or empty when there is nothing to say beyond the name.
    pub description: String,
    /// The GitHub repository as `<owner>/<name>`.
    pub repo: String,
    /// `None` when only the catalogue knows the app.
    pub stars: Option<u64>,
    /// Whether the catalogue lists it, which means it has a Linux build.
    pub listed: bool,
    /// Which release file is this app, when its repository has several apps:
    /// the `pattern` to inspect it with.
    pub pattern: Option<String>,
}

impl SearchHit {
    /// What to pass to `Engine::inspect`.
    pub fn url(&self) -> String {
        format!("https://github.com/{}", self.repo)
    }

    fn repo_name(&self) -> &str {
        self.repo.split_once('/').map_or("", |(_, name)| name)
    }

    /// What tells this hit from others with the same name.
    pub fn facts(&self) -> String {
        let mut facts = vec![self.repo.clone()];
        facts.extend(self.stars.map(|n| match n {
            1 => "1 star".into(),
            0..1000 => format!("{n} stars"),
            _ => format!("{}k stars", n / 1000),
        }));
        if self.listed {
            facts.push("has a Linux build".into());
        }
        facts.join(" · ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchResults {
    /// Best match first.
    pub hits: Vec<SearchHit>,
    /// Why one of the sources could not be asked; the hits are incomplete then.
    pub problems: Vec<String>,
}

/// Whether `input` is a name to search for rather than something to install: it
/// is neither a link, a path, an existing file nor the name of a package file.
pub fn is_search(input: &str) -> bool {
    !words(input).is_empty()
        && !input.contains('/')
        && !input.starts_with(['~', '.'])
        && !has_package_extension(input)
        && !Path::new(input).is_file()
}

/// Searches without waiting for a server that does not answer once `cancel` is
/// set; the requests then end on their own.
pub(crate) fn search(
    query: &str,
    http: &Http,
    cache: &Path,
    cancel: &Cancel,
) -> Result<SearchResults> {
    const POLL: Duration = Duration::from_millis(50);
    if words(query).is_empty() {
        return Err(Error::Refused("type the name of an app to search".into()));
    }
    let (query, http, cache) = (query.to_string(), http.clone(), cache.to_path_buf());
    let asking = std::thread::spawn(move || ask_both(&words(&query), &http, &cache));
    while !asking.is_finished() {
        cancel.check()?;
        std::thread::sleep(POLL);
    }
    cancel.check()?;
    asking
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Asks both sources at once. Fails when neither could be asked.
fn ask_both(words: &[&str], http: &Http, cache: &Path) -> Result<SearchResults> {
    let (listed, found) = std::thread::scope(|scope| {
        let listed = scope.spawn(|| catalogue(http, cache));
        let found = repositories(words, http);
        (listed.join(), found)
    });
    let listed = listed.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let mut problems = Vec::new();
    let (listed, found) = match (listed, found) {
        (Err(_), Err(e)) => return Err(e),
        (listed, found) => (
            listed.unwrap_or_else(|e| {
                problems.push(format!("the app catalogue is not available: {e}"));
                Vec::new()
            }),
            found.unwrap_or_else(|e| {
                problems.push(format!("GitHub could not be searched: {e}"));
                Vec::new()
            }),
        ),
    };
    let mut hits: Vec<(u8, SearchHit)> = merge(listed, found)
        .into_iter()
        .filter_map(|hit| {
            let by_name = relevance(words, &hit.name);
            let by_repo = relevance(words, hit.repo_name());
            // GitHub found the rest by its own rules, which are looser.
            let by_github = hit.stars.map(|_| u8::MAX);
            let rank = [by_name, by_repo, by_github].into_iter().flatten().min()?;
            Some((rank, hit))
        })
        .collect();
    hits.sort_by_key(|(rank, hit)| (*rank, !hit.listed, Reverse(hit.stars)));
    hits.truncate(MAX_HITS);
    let hits = hits.into_iter().map(|(_, hit)| hit).collect();
    Ok(SearchResults { hits, problems })
}

/// The words of a query. Everything but letters, digits and `-_.` separates
/// them, so a query cannot carry GitHub's search qualifiers.
fn words(query: &str) -> Vec<&str> {
    query
        .split(|c: char| !(c.is_alphanumeric() || "-_.".contains(c)))
        .filter(|word| word.contains(char::is_alphanumeric))
        .collect()
}

/// Letters and digits only, in lower case: spellings differ in the rest.
fn squash(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// How well `name` matches, best first; `None` when it does not.
fn relevance(words: &[&str], name: &str) -> Option<u8> {
    let (query, name) = (squash(&words.concat()), squash(name));
    if name == query {
        Some(0)
    } else if name.starts_with(&query) {
        Some(1)
    } else if name.contains(&query) {
        Some(2)
    } else if words.iter().all(|word| name.contains(&squash(word))) {
        Some(3)
    } else {
        None
    }
}

/// Every app once. The catalogue has the better name, GitHub the stars.
fn merge(listed: Vec<SearchHit>, found: Vec<SearchHit>) -> Vec<SearchHit> {
    let mut by_repo: HashMap<String, Vec<SearchHit>> = HashMap::new();
    for hit in listed {
        let apps = by_repo.entry(hit.repo.to_lowercase()).or_default();
        if !apps.iter().any(|a| squash(&a.name) == squash(&hit.name)) {
            apps.push(hit);
        }
    }
    for apps in by_repo.values_mut().filter(|apps| apps.len() > 1) {
        for app in apps {
            app.pattern = Some(file_pattern(&app.name));
        }
    }
    for hit in found {
        let apps = by_repo.entry(hit.repo.to_lowercase()).or_default();
        for app in apps.iter_mut() {
            app.stars = hit.stars;
            if app.description.is_empty() {
                app.description.clone_from(&hit.description);
            }
        }
        if apps.is_empty() {
            apps.push(hit);
        }
    }
    let mut hits: Vec<SearchHit> = by_repo.into_values().flatten().collect();
    // Equal matches must not change places from one search to the next.
    hits.sort_by(|a, b| (&a.repo, &a.name).cmp(&(&b.repo, &b.name)));
    hits
}

/// Matches the release files called `name`, spelled with any separators.
fn file_pattern(name: &str) -> String {
    let words: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(regex::escape)
        .collect();
    format!("(?i){}", words.join("[^a-z0-9]*"))
}

/// The text of the first paragraph of the HTML that many catalogue entries have.
fn first_paragraph(html: &str) -> String {
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"</?[A-Za-z][^>]*>").expect("static regex"));
    let first = html.split("</p>").next().unwrap_or(html);
    let mut text = TAG.replace_all(first, " ").into_owned();
    for (entity, c) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&nbsp;", " "),
        // Last, so that `&amp;lt;` stays the text `&lt;`.
        ("&amp;", "&"),
    ] {
        text = text.replace(entity, c);
    }
    text
}

/// Whether `repo` has the form `<owner>/<name>` that GitHub allows.
fn is_repo(repo: &str) -> bool {
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    repo.split_once('/')
        .is_some_and(|(owner, name)| valid(owner) && valid(name))
}

fn hit(name: String, description: Option<String>, repo: String) -> Option<SearchHit> {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = one_line(&name);
    let description = description.map(|d| one_line(&d)).unwrap_or_default();
    is_repo(&repo).then(|| SearchHit {
        description: if squash(&description) == squash(&name) {
            String::new()
        } else {
            description
        },
        name,
        repo,
        stars: None,
        listed: false,
        pattern: None,
    })
}

/// Both sources answer with an object that has `items`.
#[derive(Deserialize)]
struct Answer {
    items: Vec<Value>,
}

impl Answer {
    /// The items as `T`, without those of another form.
    fn read<T: serde::de::DeserializeOwned>(self) -> impl Iterator<Item = T> {
        self.items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
    }
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    name: String,
    description: Option<String>,
    stargazers_count: u64,
}

fn repositories(words: &[&str], http: &Http) -> Result<Vec<SearchHit>> {
    let endpoint = format!("{}/search/repositories", http.github_api());
    let mut url = Url::parse(&endpoint).map_err(|e| Error::Parse(format!("{endpoint}: {e}")))?;
    // In lower case, because `NOT`, `OR` and `AND` are operators.
    url.query_pairs_mut()
        .append_pair(
            "q",
            &format!("{} in:name archived:false", words.join(" ").to_lowercase()),
        )
        .append_pair("sort", "stars")
        .append_pair("per_page", "30");
    let answer: Answer = http.get_json_soon(url.as_str())?;
    Ok(answer
        .read::<Repository>()
        .filter_map(|r| {
            Some(SearchHit {
                stars: Some(r.stargazers_count),
                ..hit(r.name, r.description, r.full_name)?
            })
        })
        .collect())
}

#[derive(Deserialize)]
struct CatalogueApp {
    name: String,
    description: Option<String>,
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Link {
    #[serde(rename = "type")]
    kind: String,
    url: String,
}

fn parse_catalogue(json: &[u8]) -> Result<Vec<SearchHit>> {
    let answer: Answer = serde_json::from_slice(json)
        .map_err(|e| Error::Parse(format!("the app catalogue: {e}")))?;
    Ok(answer
        .read::<CatalogueApp>()
        .filter_map(|app| {
            let repo = app.links.into_iter().find(|l| l.kind == "GitHub")?.url;
            let description = app.description.map(|html| first_paragraph(&html));
            Some(SearchHit {
                listed: true,
                ..hit(app.name, description, repo)?
            })
        })
        .collect())
}

/// The catalogue from the cache, downloaded again when it is a day old. An older
/// copy is better than none when the download fails.
fn catalogue(http: &Http, cache: &Path) -> Result<Vec<SearchHit>> {
    let path = cache.join(CATALOGUE_FILE);
    let cached = || parse_catalogue(&std::fs::read(&path).at(&path)?);
    if is_fresh(&path)
        && let Ok(apps) = cached()
    {
        return Ok(apps);
    }
    let fetched = http
        .catalogue()
        .and_then(|json| Ok((parse_catalogue(&json)?, json)));
    match fetched {
        Ok((apps, json)) => {
            if let Err(e) = store(&path, &json) {
                tracing::warn!("could not keep the app catalogue: {e}");
            }
            Ok(apps)
        }
        Err(e) => cached().map_err(|_| e),
    }
}

fn is_fresh(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < CATALOGUE_MAX_AGE))
}

/// Puts `json` in place in one step, so that a search running at the same time
/// never reads half of it.
fn store(path: &Path, json: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).at(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir).at(dir)?;
    file.write_all(json).at(path)?;
    file.persist(path).map_err(|e| e.error).at(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_say_who_publishes_the_app_and_how_known_it_is() {
        let hit = |stars, listed| SearchHit {
            name: "Foo".into(),
            description: String::new(),
            repo: "a/foo".into(),
            stars,
            listed,
            pattern: None,
        };
        assert_eq!(hit(None, true).facts(), "a/foo · has a Linux build");
        assert_eq!(hit(Some(1), false).facts(), "a/foo · 1 star");
        assert_eq!(hit(Some(999), false).facts(), "a/foo · 999 stars");
        assert_eq!(hit(Some(24_312), false).facts(), "a/foo · 24k stars");
    }

    #[test]
    fn names_are_told_from_links_and_files() {
        // `src` is a folder here; people have folders named like their apps.
        for name in ["obsidian", "visual studio code", "微信", "draw.io", "src"] {
            assert!(is_search(name), "{name}");
        }
        for other in [
            "",
            "https://github.com/a/b",
            "github.com/a/b",
            "/tmp/x",
            "./x",
            "~",
            "..",
            "Cargo.toml",
            "gone.AppImage",
            "gone_1.0_amd64.deb",
            "gone.tar.gz",
            "gone.rpm",
        ] {
            assert!(!is_search(other), "{other}");
        }
    }
}
