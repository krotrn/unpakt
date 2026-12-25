//! Where packages come from: a local file, a direct URL or a GitHub repo.

mod github;
mod local;
mod url;

use crate::cancel::Cancel;
use crate::error::{Error, Result};
use crate::http::Http;
use crate::model::{Release, SourceCfg, SourceKind};

pub trait SourcePlugin: Sync {
    fn kind(&self) -> SourceKind;
    fn matches(&self, input: &str) -> bool;
    fn cfg(&self, input: &str) -> SourceCfg;

    /// The latest release. Fails when the source could not be asked.
    fn latest(&self, cfg: &SourceCfg, http: &Http) -> Result<Release>;

    /// What to download when `latest` fails, for a source whose download does
    /// not depend on that answer.
    fn without_latest(&self, _cfg: &SourceCfg) -> Option<Release> {
        None
    }

    /// The release to download, with the error of `latest` when it failed and
    /// the download can go ahead anyway.
    fn to_download(&self, cfg: &SourceCfg, http: &Http) -> Result<(Release, Option<Error>)> {
        match self.latest(cfg, http) {
            Ok(release) => Ok((release, None)),
            Err(e) => match self.without_latest(cfg) {
                Some(release) => Ok((release, Some(e))),
                None => Err(e),
            },
        }
    }
}

static GITHUB: github::GithubSource = github::GithubSource;
static DIRECT_URL: url::UrlSource = url::UrlSource;
static LOCAL_FILE: local::LocalSource = local::LocalSource;

/// Picks the source for `input`, trying GitHub, then direct URL, then local file.
pub fn resolve(input: &str) -> Result<(&'static dyn SourcePlugin, SourceCfg)> {
    github::check_supported(input)?;
    let plugins: [&'static dyn SourcePlugin; 3] = [&GITHUB, &DIRECT_URL, &LOCAL_FILE];
    plugins
        .into_iter()
        .find(|p| p.matches(input))
        .map(|p| (p, p.cfg(input)))
        .ok_or_else(|| {
            Error::NotFound(format!(
                "{input} is not an existing file, a GitHub repo or an http(s) URL"
            ))
        })
}

/// Like [`SourcePlugin::latest`], given up once `cancel` is set.
pub(crate) fn latest(cfg: &SourceCfg, http: &Http, cancel: &Cancel) -> Result<Release> {
    let (cfg, http) = (cfg.clone(), http.clone());
    cancel.run(move || for_kind(cfg.kind).latest(&cfg, &http))?
}

/// Like [`SourcePlugin::to_download`], given up once `cancel` is set.
pub(crate) fn to_download(
    cfg: &SourceCfg,
    http: &Http,
    cancel: &Cancel,
) -> Result<(Release, Option<Error>)> {
    let (cfg, http) = (cfg.clone(), http.clone());
    cancel.run(move || for_kind(cfg.kind).to_download(&cfg, &http))?
}

pub fn for_kind(kind: SourceKind) -> &'static dyn SourcePlugin {
    match kind {
        SourceKind::Github => &GITHUB,
        SourceKind::DirectUrl => &DIRECT_URL,
        SourceKind::LocalFile => &LOCAL_FILE,
    }
}
