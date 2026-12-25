//! Blocking HTTP client: JSON from the release API and streamed downloads.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

use percent_encoding::percent_decode_str;
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_ENCODING, ETAG, HeaderValue,
    LAST_MODIFIED,
};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cancel::Cancel;
use crate::error::{Error, IoResultExt, Result};
use crate::naming::has_package_extension;

/// Common filesystems take 255 bytes; an extension may still be added.
const MAX_FILE_NAME: usize = 240;
const GITHUB_API: &str = "https://api.github.com";
const CATALOGUE: &str = "https://appimage.github.io/feed.json";
/// The catalogue has about 4 MB; this only keeps a broken server from filling the memory.
const MAX_CATALOGUE_BYTES: u64 = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the server may stay silent, before it answers or in the middle of
/// a body. The blocking client applies its own timeout to each wait; one set on
/// a single request limits all of it.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for a request that somebody is waiting for.
const SOON_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Http {
    client: Client,
    github_api: String,
    catalogue: String,
    token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Download {
    pub path: PathBuf,
    pub sha256: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

fn http_err(url: &str, e: impl std::fmt::Display) -> Error {
    Error::Http(format!("{url}: {e}"))
}

fn header(resp: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// The last part of `name`, if it is safe to use as a file name.
fn safe_file_name(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next()?.trim();
    let safe = !matches!(last, "" | "." | "..")
        && last.len() <= MAX_FILE_NAME
        && !last.contains(char::is_control);
    safe.then(|| last.to_string())
}

/// The file name in a `Content-Disposition` header (RFC 6266). The extended
/// `filename*` goes before the plain one.
fn attachment_name(header: &str) -> Option<String> {
    let mut quoted = false;
    let mut escaped = false;
    let parameters = header.split(|c| {
        let end = c == ';' && !quoted;
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = c == '\\' && quoted && !escaped;
        end
    });
    let mut plain = None;
    for parameter in parameters {
        let Some((key, value)) = parameter.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let encoded = value.splitn(3, '\'').nth(2);
                let decoded = encoded.map(|v| percent_decode_str(v).decode_utf8_lossy());
                if let Some(name) = decoded.and_then(|v| safe_file_name(&v)) {
                    return Some(name);
                }
            }
            "filename" => plain = safe_file_name(value.trim_matches('"')),
            _ => {}
        }
    }
    plain
}

/// The decoded last path segment of `url`, if it is safe to use as a file name.
fn file_name_of(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?;
    safe_file_name(&percent_decode_str(segment).decode_utf8().ok()?)
}

/// What to call the file behind `url`: a link need not end in its name. A name
/// in the link that says what the file is goes before what the server says.
fn download_name(url: &Url, served: Option<String>) -> String {
    let linked = file_name_of(url);
    let clear = linked.clone().filter(|name| has_package_extension(name));
    let name = clear.or(served).or(linked);
    name.unwrap_or_else(|| "download".into())
}

/// The `Authorization` value for `token`.
fn bearer(token: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::Http("the token is not a valid header value".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// Whether GitHub refused because of too many requests, not for want of access.
fn limit_used_up(resp: &Response) -> bool {
    matches!(
        resp.status(),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) && resp
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|left| left == "0")
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
}

/// What a download consists of, in order: one `Start`, then the body.
enum Piece {
    Start {
        /// The file name the server gave, or the one at the end of redirects when
        /// it says what the file is and is not just a storage key.
        name: Option<String>,
        etag: Option<String>,
        last_modified: Option<String>,
        length: Option<u64>,
    },
    Body(Vec<u8>),
}

/// Requests `url` and sends the answer to `to`, until it ends or nobody listens.
fn send_pieces(
    client: &Client,
    parsed: Url,
    url: &str,
    to: &SyncSender<Result<Piece>>,
) -> Result<()> {
    let mut resp = client.get(parsed).send().map_err(|e| http_err(url, e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(http_err(url, format!("status {status}")));
    }
    let attachment = resp.headers().get(CONTENT_DISPOSITION);
    let attachment = attachment.map(|v| String::from_utf8_lossy(v.as_bytes()));
    let start = Piece::Start {
        name: attachment
            .and_then(|v| attachment_name(&v))
            .or_else(|| file_name_of(resp.url()).filter(|n| has_package_extension(n))),
        etag: header(&resp, ETAG),
        last_modified: header(&resp, LAST_MODIFIED),
        length: resp.content_length(),
    };
    let mut listening = to.send(Ok(start)).is_ok();
    let mut buf = [0u8; 64 * 1024];
    while listening {
        let n = resp.read(&mut buf).map_err(|e| http_err(url, e))?;
        if n == 0 {
            break;
        }
        listening = to.send(Ok(Piece::Body(buf[..n].to_vec()))).is_ok();
    }
    Ok(())
}

impl Http {
    /// Builds a client; no request is made. The token, if any, is sent only
    /// to the host and port of `github_api`. Cross-host redirects are
    /// followed by reqwest, which drops the `Authorization` header when the
    /// host changes.
    pub fn new(github_api: &str, token: Option<String>) -> Result<Http> {
        let client = Client::builder()
            .user_agent(concat!("unpakt/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(SILENCE_TIMEOUT)
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        Ok(Http {
            client,
            github_api: github_api.trim_end_matches('/').to_string(),
            catalogue: CATALOGUE.to_string(),
            token,
        })
    }

    /// Reads the app catalogue from `url` instead.
    pub fn with_catalogue(mut self, url: &str) -> Http {
        self.catalogue = url.to_string();
        self
    }

    /// The default API, with the token taken from `GITHUB_TOKEN`, else `GH_TOKEN`.
    pub fn from_env() -> Result<Http> {
        let token = ["GITHUB_TOKEN", "GH_TOKEN"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .find(|v| !v.is_empty());
        Http::new(GITHUB_API, token)
    }

    pub fn github_api(&self) -> &str {
        &self.github_api
    }

    /// The JSON at `url`. A 404 answer is `Error::NotFound`.
    pub fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        self.get_json_within(url, None)
    }

    /// Like `get_json`, but gives up early, for when somebody waits for the answer.
    pub fn get_json_soon<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T> {
        self.get_json_within(url, Some(SOON_TIMEOUT))
    }

    fn get_json_within<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        limit: Option<Duration>,
    ) -> Result<T> {
        let parsed = Url::parse(url).map_err(|e| http_err(url, e))?;
        let mut req = self
            .client
            .get(parsed.clone())
            .header("Accept", "application/vnd.github+json");
        if let Some(limit) = limit {
            req = req.timeout(limit);
        }
        if let (Some(token), Ok(api)) = (&self.token, Url::parse(&self.github_api))
            && same_origin(&parsed, &api)
        {
            req = req.header(AUTHORIZATION, bearer(token)?);
        }
        let mut resp = req.send().map_err(|e| http_err(url, e))?;
        let status = resp.status();
        if limit_used_up(&resp) {
            return Err(Error::Http(
                "GitHub's request limit is used up; try again later or set GITHUB_TOKEN".into(),
            ));
        }
        if status == StatusCode::NOT_FOUND {
            return Err(Error::NotFound(url.to_string()));
        }
        if !status.is_success() {
            return Err(http_err(url, format!("status {status}")));
        }
        // Read bit by bit, because `Response::json` allows one wait for all of it.
        let mut body = Vec::new();
        resp.read_to_end(&mut body).map_err(|e| http_err(url, e))?;
        serde_json::from_slice(&body).map_err(|e| http_err(url, e))
    }

    /// The app catalogue as JSON. It is asked for compressed here only: the
    /// client must not decompress downloads, whose exact bytes matter.
    pub fn catalogue(&self) -> Result<Vec<u8>> {
        let url = &self.catalogue;
        let resp = self
            .client
            .get(url)
            .timeout(SOON_TIMEOUT)
            .header(ACCEPT_ENCODING, "gzip")
            .send()
            .map_err(|e| http_err(url, e))?;
        if !resp.status().is_success() {
            return Err(http_err(url, format!("status {}", resp.status())));
        }
        let compressed = header(&resp, CONTENT_ENCODING).is_some_and(|e| e == "gzip");
        let body: Box<dyn Read> = if compressed {
            Box::new(flate2::read::MultiGzDecoder::new(resp))
        } else {
            Box::new(resp)
        };
        let mut json = Vec::new();
        body.take(MAX_CATALOGUE_BYTES)
            .read_to_end(&mut json)
            .map_err(|e| http_err(url, e))?;
        Ok(json)
    }

    /// The ETag of `url`, else its Last-Modified, from a HEAD request. `None`
    /// when the server sends neither or does not answer HEAD requests; any
    /// other failure is an error, since nothing is known about the file then.
    pub fn head_marker(&self, url: &str) -> Result<Option<String>> {
        let resp = self.client.head(url).send().map_err(|e| http_err(url, e))?;
        let status = resp.status();
        if matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(http_err(url, format!("status {status}")));
        }
        Ok(header(&resp, ETAG).or_else(|| header(&resp, LAST_MODIFIED)))
    }

    /// Streams `url` into `dest_dir/<last path segment>`, replacing any file
    /// already there. The token is never sent.
    pub fn download(&self, url: &str, dest_dir: &Path) -> Result<Download> {
        self.download_cancellable(url, dest_dir, &Cancel::new())
    }

    /// Like [`Http::download`], stopping with `Interrupted` once `cancel` is set.
    pub fn download_cancellable(
        &self,
        url: &str,
        dest_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Download> {
        self.download_with(url, dest_dir, cancel, &mut |_, _| {})
    }

    /// Like [`Http::download_cancellable`], calling `on_bytes(done, content_length)`
    /// after every chunk read.
    pub fn download_with(
        &self,
        url: &str,
        dest_dir: &Path,
        cancel: &Cancel,
        on_bytes: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Download> {
        cancel.check()?;
        let parsed = Url::parse(url).map_err(|e| http_err(url, e))?;
        let link = parsed.clone();
        // A silent server blocks a read, so another thread does the reading.
        let (pieces, incoming) = sync_channel(4);
        let (client, address) = (self.client.clone(), url.to_string());
        std::thread::spawn(move || {
            if let Err(e) = send_pieces(&client, parsed, &address, &pieces) {
                let _ = pieces.send(Err(e));
            }
        });
        let next = || cancel.recv(&incoming)?.transpose();
        let Some(Piece::Start {
            name,
            etag,
            last_modified,
            length: expected,
        }) = next()?
        else {
            return Err(http_err(url, "no answer"));
        };

        std::fs::create_dir_all(dest_dir).at(dest_dir)?;
        // Removed on drop unless persisted, so every error path cleans up.
        let mut part = tempfile::Builder::new()
            .prefix(".part-")
            .tempfile_in(dest_dir)
            .at(dest_dir)?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        while let Some(Piece::Body(chunk)) = next()? {
            hasher.update(&chunk);
            part.write_all(&chunk).at(part.path())?;
            total += chunk.len() as u64;
            on_bytes(total, expected);
        }
        if let Some(expected) = expected
            && expected != total
        {
            return Err(http_err(
                url,
                format!("incomplete download: got {total} of {expected} bytes"),
            ));
        }
        part.flush().at(part.path())?;

        let path = dest_dir.join(download_name(&link, name));
        part.persist(&path).map_err(|e| Error::Io {
            path: path.clone(),
            source: e.error,
        })?;
        Ok(Download {
            path,
            sha256: hex::encode(hasher.finalize()),
            etag,
            last_modified,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_header_is_sensitive() {
        let value = bearer("tok").unwrap();
        assert!(value.is_sensitive());
        assert_eq!(value.as_bytes(), b"Bearer tok");
        assert!(bearer("bad\nvalue").is_err());
    }

    #[test]
    fn download_with_reports_bytes() {
        use std::io::{Read, Write};

        let body = vec![7u8; 300_000];
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = body.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = stream.read(&mut req);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                served.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&served).unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let http = Http::new("http://127.0.0.1:1", None).unwrap();
        let mut seen = Vec::new();
        let download = http
            .download_with(
                &format!("http://127.0.0.1:{port}/blob.bin"),
                dir.path(),
                &Cancel::new(),
                &mut |done, total| seen.push((done, total)),
            )
            .unwrap();
        server.join().unwrap();

        let len = body.len() as u64;
        assert_eq!(std::fs::read(download.path).unwrap(), body);
        assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0));
        assert_eq!(seen.last(), Some(&(len, Some(len))));
    }

    #[test]
    fn same_origin_compares_host_and_port() {
        let a = Url::parse("http://127.0.0.1:1/x").unwrap();
        assert!(same_origin(
            &a,
            &Url::parse("http://127.0.0.1:1/y").unwrap()
        ));
        assert!(!same_origin(
            &a,
            &Url::parse("http://127.0.0.1:2/y").unwrap()
        ));
        assert!(!same_origin(
            &a,
            &Url::parse("http://localhost:1/y").unwrap()
        ));
    }

    #[test]
    fn reads_the_name_of_an_attachment() {
        let name = |header: &str| attachment_name(header);
        let some = |name: &str| Some(name.to_string());
        assert_eq!(name("attachment; filename=app.deb"), some("app.deb"));
        assert_eq!(
            name("attachment; FileName=\"my; app.deb\"; size=3"),
            some("my; app.deb")
        );
        assert_eq!(
            name("attachment; filename=\"a.deb\"; filename*=UTF-8''%C3%A4.deb"),
            some("ä.deb")
        );
        // Only ever a name, never a path.
        assert_eq!(name("attachment; filename=\"../../x.deb\""), some("x.deb"));
        assert_eq!(
            name("attachment; filename*=UTF-8''..%2Fx.deb"),
            some("x.deb")
        );
        for bad in [
            "attachment",
            "attachment; filename=\"..\"",
            "filename=\"a\u{1b}b\"",
        ] {
            assert_eq!(name(bad), None, "{bad}");
        }
    }

    #[test]
    fn names_a_download() {
        let name = |url: &str, served: Option<&str>| {
            download_name(&Url::parse(url).unwrap(), served.map(String::from))
        };
        assert_eq!(
            name("https://h/app-1.0.deb?x", Some("b.deb")),
            "app-1.0.deb"
        );
        assert_eq!(name("https://h/latest", Some("b.deb")), "b.deb");
        assert_eq!(name("https://h/latest", None), "latest");
        assert_eq!(name("https://h/", None), "download");
    }
}
