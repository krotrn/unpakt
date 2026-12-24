//! Finding apps by name, against an in-process API and catalogue.

mod common;

use std::path::Path;
use std::time::{Duration, SystemTime};

use common::MockForge;
use serde_json::{Value, json};
use unpakt_core::Error;
use unpakt_core::engine::Engine;
use unpakt_core::host::Host;
use unpakt_core::http::Http;
use unpakt_core::paths::Layout;
use unpakt_core::search::SearchResults;

fn engine(root: &Path, forge: &MockForge) -> Engine {
    let http = Http::new(&forge.api_url(), None)
        .unwrap()
        .with_catalogue(&format!("{}/catalogue", forge.api_url()));
    Engine::new(Layout::under(root), Host::detect())
        .unwrap()
        .with_http(http)
}

fn listed(name: &str, repo: &str) -> Value {
    json!({"name": name, "description": null, "links": [
        {"type": "GitHub", "url": repo},
        {"type": "Download", "url": format!("https://github.com/{repo}/releases")},
    ]})
}

fn repository(full_name: &str, stars: u64) -> Value {
    let (_, name) = full_name.split_once('/').unwrap();
    json!({"full_name": full_name, "name": name, "stargazers_count": stars,
        "description": format!("about {name}")})
}

fn repos(found: &SearchResults) -> Vec<&str> {
    found.hits.iter().map(|h| h.repo.as_str()).collect()
}

#[test]
fn the_app_itself_comes_before_popular_repositories_about_it() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([
        listed("WebObsidian", "x/webobsidian"),
        listed("Unrelated", "x/unrelated"),
        listed("Obsidian", "obsidianmd/obsidian-releases"),
    ])));
    forge.set_repositories(Some(json!([
        repository("obsidianmd/obsidian-skills", 59_000),
        repository("obsidianmd/Obsidian-Releases", 24_000),
        repository("d/Obsidian", 300),
    ])));
    let found = engine(tmp.path(), &forge).search("obsidian").unwrap();
    assert_eq!(
        repos(&found),
        [
            "obsidianmd/obsidian-releases",
            "d/Obsidian",
            "obsidianmd/obsidian-skills",
            "x/webobsidian",
        ]
    );
    let first = &found.hits[0];
    assert_eq!(first.name, "Obsidian");
    assert_eq!(first.stars, Some(24_000));
    assert_eq!(first.description, "about Obsidian-Releases");
    assert!(first.listed && !found.hits[1].listed);
    assert_eq!(
        first.url(),
        "https://github.com/obsidianmd/obsidian-releases"
    );
    assert!(found.problems.is_empty());
}

#[test]
fn a_name_may_be_spelled_with_or_without_separators() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([
        listed("OpenRGB", "a/openrgb"),
        listed("Mongo-DB_Compass Community", "b/compass"),
    ])));
    forge.set_repositories(Some(json!([])));
    let engine = engine(tmp.path(), &forge);
    assert_eq!(repos(&engine.search("open rgb").unwrap()), ["a/openrgb"]);
    assert_eq!(
        repos(&engine.search("Compass mongodb").unwrap()),
        ["b/compass"]
    );
}

#[test]
fn a_query_cannot_add_github_search_qualifiers() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([])));
    forge.set_repositories(Some(json!([])));
    let engine = engine(tmp.path(), &forge);
    engine.search("foo user:evil \"x\" & NOT y").unwrap();
    let request = forge.requests("/search/").remove(0);
    let query = request.split("q=").nth(1).unwrap().split('&').next();
    assert_eq!(
        query,
        Some("foo+user+evil+x+not+y+in%3Aname+archived%3Afalse")
    );
    for empty in ["", "  ", "\":&"] {
        assert!(
            matches!(engine.search(empty), Err(Error::Refused(_))),
            "{empty}"
        );
    }
    assert_eq!(forge.requests("/search/").len(), 1);
}

#[test]
fn one_source_failing_still_gives_the_other_ones_results() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    let engine = engine(tmp.path(), &forge);
    forge.set_repositories(Some(json!([repository("a/foo", 1)])));
    let found = engine.search("foo").unwrap();
    assert_eq!(repos(&found), ["a/foo"]);
    assert_eq!(found.problems.len(), 1, "{:?}", found.problems);

    forge.set_repositories(None);
    assert!(matches!(engine.search("foo"), Err(Error::Http(_))));

    forge.set_catalogue(Some(json!([listed("Foo", "b/foo")])));
    forge.set_rate_limited(true);
    let found = engine.search("foo").unwrap();
    assert_eq!(repos(&found), ["b/foo"]);
    assert!(
        found.problems[0].contains("request limit"),
        "{:?}",
        found.problems
    );
}

#[test]
fn the_catalogue_is_kept_for_a_day_and_used_longer_when_offline() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    let engine = engine(tmp.path(), &forge);
    forge.set_repositories(Some(json!([])));
    forge.set_catalogue(Some(json!([listed("Foo", "a/foo")])));
    for _ in 0..2 {
        assert_eq!(repos(&engine.search("foo").unwrap()), ["a/foo"]);
    }
    assert_eq!(forge.request_count("/catalogue"), 1);

    let cached = engine.layout().cache.join("catalogue.json");
    let old = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
    let age = || {
        let file = std::fs::File::options().write(true).open(&cached).unwrap();
        file.set_modified(old).unwrap();
    };
    age();
    forge.set_catalogue(None);
    let found = engine.search("foo").unwrap();
    assert_eq!(repos(&found), ["a/foo"]);
    assert!(found.problems.is_empty());

    forge.set_catalogue(Some(json!([listed("Foo", "b/foo")])));
    assert_eq!(repos(&engine.search("foo").unwrap()), ["b/foo"]);

    std::fs::write(&cached, "{ damaged").unwrap();
    assert_eq!(repos(&engine.search("foo").unwrap()), ["b/foo"]);
}

#[test]
fn entries_that_are_malformed_or_not_on_github_are_left_out() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([
        listed("Foo one", "a/../evil"),
        listed("Foo two", "a/b?x=1"),
        listed("Foo three", ".."),
        {"name": "Foo four", "links": null},
        {"name": 5},
        listed("Foo five", "good/foo.app"),
        listed("Foo five", "Good/Foo.app"),
    ])));
    forge.set_repositories(Some(json!([{"full_name": 1}, repository("x/foo", 1)])));
    let found = engine(tmp.path(), &forge).search("foo").unwrap();
    assert_eq!(repos(&found), ["x/foo", "good/foo.app"]);
}

#[test]
fn an_app_is_known_to_have_a_build_when_only_its_repository_matches() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([
        listed("Advanced_Rest_Client", "x/arc-electron"),
        listed("Other", "x/other"),
    ])));
    forge.set_repositories(Some(json!([
        repository("y/arc-electron-fork", 9),
        repository("x/arc-electron", 5),
        repository("x/other", 1),
    ])));
    let engine = engine(tmp.path(), &forge);
    let found = engine.search("arc-electron").unwrap();
    assert_eq!(
        repos(&found),
        ["x/arc-electron", "y/arc-electron-fork", "x/other"]
    );
    assert!(found.hits[0].listed && found.hits[2].listed);
    assert_eq!(found.hits[0].name, "Advanced_Rest_Client");

    forge.set_repositories(None);
    assert_eq!(
        repos(&engine.search("arc-electron").unwrap()),
        ["x/arc-electron"]
    );
}

#[test]
fn apps_sharing_a_repository_are_told_apart() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([
        listed("USB_Flasher", "o/r"),
        listed("Unpacker", "o/r"),
        listed("USB alone", "x/alone"),
    ])));
    forge.set_repositories(Some(json!([repository("o/r", 7)])));
    let app = |name: &str| {
        let path = common::build_appimage(
            tmp.path(),
            name,
            &[common::E::File("AppRun", b"\x7fELF-fixture", 0o755)],
        );
        (name.to_string(), std::fs::read(path).unwrap())
    };
    forge.publish(
        "1.0",
        vec![
            app("Unpacker-1.0.AppImage"),
            app("usb-flasher-1.0.AppImage"),
        ],
    );
    let engine = engine(tmp.path(), &forge);
    let found = engine.search("usb").unwrap();
    let names: Vec<&str> = found.hits.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["USB_Flasher", "USB alone", "Unpacker"]);
    assert_eq!(found.hits[0].stars, Some(7));
    assert_eq!(found.hits[1].pattern, None);

    let picked = found.hits[0].clone();
    let opts = unpakt_core::engine::AddOpts {
        pattern: picked.pattern.clone(),
        ..Default::default()
    };
    let plan = engine.inspect(&picked.url(), opts).unwrap();
    assert_eq!(plan.plan.artifact.file_name, "usb-flasher-1.0.AppImage");
}

#[test]
fn a_search_can_be_cancelled_while_a_server_does_not_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    let http = Http::new(&url, None).unwrap().with_catalogue(&url);
    let cancel = unpakt_core::cancel::Cancel::new();
    let engine = Engine::new(Layout::under(tmp.path()), Host::detect())
        .unwrap()
        .with_http(http)
        .with_cancel(cancel.clone());
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();
    });
    assert!(matches!(engine.search("foo"), Err(Error::Interrupted)));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn only_the_ten_best_hits_are_given() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    forge.set_catalogue(Some(json!([])));
    let many: Vec<Value> = (0..30)
        .map(|i| repository(&format!("a/foo{i}"), i))
        .collect();
    forge.set_repositories(Some(json!(many)));
    let found = engine(tmp.path(), &forge).search("foo").unwrap();
    assert_eq!(found.hits.len(), 10);
    assert_eq!(found.hits[0].repo, "a/foo29");
}

#[test]
fn a_repository_without_a_release_is_explained() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    let e = engine(tmp.path(), &forge)
        .inspect("https://github.com/no/releases", Default::default())
        .unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    assert!(
        e.to_string()
            .contains("no/releases has no published release"),
        "{e}"
    );
}

#[test]
fn descriptions_are_one_line_and_say_more_than_the_name() {
    let (tmp, forge) = (tempfile::tempdir().unwrap(), MockForge::start());
    let with = |name: &str, repo: &str, text: &str| {
        let mut app = listed(name, repo);
        app["description"] = json!(text);
        app
    };
    forge.set_catalogue(Some(json!([
        with("Foo", "a/foo", " A  tool\n\nfor\tfoo "),
        with("Foo bar", "b/foo", "foo bar"),
        with(
            "Foo html",
            "c/foo",
            "<p>Does it&apos;s <b>best</b> &amp; more, 1 < 2.</p>\n<p>History</p>",
        ),
    ])));
    forge.set_repositories(Some(json!([])));
    let found = engine(tmp.path(), &forge).search("foo").unwrap();
    assert_eq!(found.hits[0].description, "A tool for foo");
    assert_eq!(found.hits[1].description, "");
    assert_eq!(found.hits[2].description, "Does it's best & more, 1 < 2.");
}
