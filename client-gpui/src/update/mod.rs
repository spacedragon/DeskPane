//! Finds, downloads and checks a newer DeskPane release. `install` puts it in
//! place. Nothing here starts on its own except the check.
//!
//! `SHA256SUMS.txt` comes from the same release as the package. It proves that
//! the download is complete and unchanged since publishing, not who built it.

pub mod archive;
pub mod install;
pub mod remote;

use semver::Version;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

const REPOSITORY: &str = "spacedragon/DeskPane";
pub const RELEASES: &str = "https://github.com/spacedragon/DeskPane/releases";
const SUMS: &str = "SHA256SUMS.txt";
const MAX_PACKAGE: u64 = 512 << 20;
/// A stalled connection, not a slow one.
const STALL: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Network,
    /// Unix time after which GitHub answers again, if it said so.
    RateLimited(Option<i64>),
    /// The answer was not a usable list of releases.
    Release,
    /// This release has no package for this system.
    NoPackage,
    Checksum,
    /// The package is not the expected program or version.
    Package(String),
    /// Not started from a release package, so there is nothing to replace.
    NotInstalled,
    /// macOS runs a downloaded app from a random read-only place until moved.
    Translocated,
    ReadOnly(PathBuf),
    DiskFull,
    /// The new version did not start. The previous one is back.
    RolledBack,
    Other(String),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::DiskFull,
            io::ErrorKind::InvalidData => Self::Package(error.to_string()),
            _ => Self::Other(error.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Unix time, as GitHub reports it.
    pub published: Option<i64>,
    tag: String,
}

impl Release {
    /// Built from the tag, so that no answer can name another package.
    fn package(&self) -> Option<String> {
        let system = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "macos-arm64.zip"
        } else if cfg!(all(windows, target_arch = "x86_64")) {
            "windows-x86_64.zip"
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            "linux-x86_64.tar.gz"
        } else {
            return None;
        };
        Some(format!("DeskPane-{}-{system}", self.tag))
    }

    pub fn page(&self) -> String {
        format!("{RELEASES}/tag/{}", self.tag)
    }
}

/// Where releases come from.
#[derive(Clone)]
pub struct Source {
    list: String,
    files: String,
    https: bool,
}

impl Default for Source {
    fn default() -> Self {
        // A local server for tests of the real application. Never in a release.
        #[cfg(debug_assertions)]
        if let Ok(base) = std::env::var("DESKPANE_UPDATE_SERVER") {
            return Self::local(&base);
        }
        Self::official()
    }
}

impl Source {
    fn official() -> Self {
        Self {
            list: format!("https://api.github.com/repos/{REPOSITORY}/releases?per_page=100"),
            files: format!("https://github.com/{REPOSITORY}/releases/download"),
            https: true,
        }
    }

    pub fn is_public(&self) -> bool {
        self.https
    }

    #[cfg(any(test, debug_assertions))]
    pub fn local(base: &str) -> Self {
        Self {
            list: format!("{base}/releases"),
            files: format!("{base}/download"),
            https: false,
        }
    }

    fn client(&self) -> Result<reqwest::Client, Error> {
        // Match the transport's ring provider without changing the process default.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Other(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .user_agent(format!("DeskPane/{}", deskpane_host::VERSION))
            .https_only(self.https)
            .redirect(reqwest::redirect::Policy::custom({
                let official = self.https;
                move |attempt| {
                    let url = attempt.url();
                    if attempt.previous().len() >= 5 || (official && (
                        url.scheme() != "https" || url.port().is_some() ||
                        !matches!(url.host_str(), Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com"))
                    )) {
                        attempt.error("unexpected release redirect")
                    } else {
                        attempt.follow()
                    }
                }
            }))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(STALL)
            .build()
            .map_err(|e| Error::Other(e.to_string()))
    }
}

/// Finished and interrupted downloads, until an update has succeeded.
pub fn downloads() -> PathBuf {
    crate::platform::profile_dir().join("updates")
}

fn version(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

/// The newest release that is newer than `current`, if any.
///
/// GitHub's prerelease mark is ignored: the project still sets it on every
/// release. What counts is the version itself. One with a suffix, such as
/// 1.0.0-beta.1, is only offered to an installation that is on one already.
fn newest(current: &str, body: &[u8]) -> Result<Option<Release>, Error> {
    #[derive(Deserialize)]
    struct Listed {
        tag_name: String,
        draft: bool,
        published_at: Option<String>,
    }
    let current = version(current).ok_or(Error::Release)?;
    let listed: Vec<Listed> = serde_json::from_slice(body).map_err(|_| Error::Release)?;
    let releases: Vec<_> = listed
        .into_iter()
        .filter(|r| !r.draft)
        .filter_map(|r| {
            let published = r.published_at.as_deref();
            Some(Release {
                version: version(&r.tag_name)?,
                published: published
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                    .map(|at| at.timestamp()),
                tag: r.tag_name,
            })
        })
        .collect();
    if releases.is_empty() {
        return Err(Error::Release);
    }
    Ok(releases
        .into_iter()
        .filter(|r| r.version.pre.is_empty() || !current.pre.is_empty())
        .max_by(|a, b| a.version.cmp_precedence(&b.version))
        .filter(|r| r.version.cmp_precedence(&current).is_gt()))
}

/// Turns an HTTP status into what the user can do about it.
fn refused(response: &reqwest::Response) -> Option<Error> {
    let header = |name: &str| response.headers().get(name)?.to_str().ok()?.parse::<i64>().ok();
    match response.status().as_u16() {
        200..=299 => None,
        429 => Some(Error::RateLimited(header("x-ratelimit-reset"))),
        403 if header("x-ratelimit-remaining") == Some(0) => {
            Some(Error::RateLimited(header("x-ratelimit-reset")))
        }
        404 => Some(Error::NoPackage),
        _ => Some(Error::Network),
    }
}

async fn fetch(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>, Error> {
    let mut response = client.get(url).send().await.map_err(|_| Error::Network)?;
    if let Some(error) = refused(&response) {
        return Err(error);
    }
    let mut body = Vec::new();
    while let Some(part) = response.chunk().await.map_err(|_| Error::Network)? {
        if body.len() + part.len() > limit {
            return Err(Error::Release);
        }
        body.extend_from_slice(&part);
    }
    Ok(body)
}

pub async fn check(source: &Source) -> Result<Option<Release>, Error> {
    let work = async {
        let body = fetch(&source.client()?, &source.list, 8 << 20).await?;
        newest(deskpane_host::VERSION, &body)
    };
    let result = tokio::time::timeout(Duration::from_secs(30), work).await;
    match result.unwrap_or(Err(Error::Network)) {
        // The list itself is missing, not a package.
        Err(Error::NoPackage) => Err(Error::Network),
        other => other,
    }
}

/// The digest of exactly this file. Two different lines for it are an error.
fn expected(sums: &[u8], name: &str) -> Result<[u8; 32], Error> {
    let text = std::str::from_utf8(sums).map_err(|_| Error::Checksum)?;
    let mut found = None;
    for line in text.lines() {
        let Some((digest, file)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if file.trim_start().trim_start_matches('*').trim_end() != name {
            continue;
        }
        let bytes: Option<Vec<u8>> = (digest.len() == 64 && digest.is_ascii())
            .then(|| {
                (0..64)
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&digest[i..i + 2], 16).ok())
                    .collect()
            })
            .flatten();
        let digest = bytes.and_then(|b| b.try_into().ok()).ok_or(Error::Checksum)?;
        if found.replace(digest).is_some_and(|before: [u8; 32]| before != digest) {
            return Err(Error::Checksum);
        }
    }
    found.ok_or(Error::Checksum)
}

fn digest(path: &Path) -> io::Result<[u8; 32]> {
    let (mut file, mut hash) = (std::fs::File::open(path)?, Sha256::new());
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hash.finalize().into()),
            n => hash.update(&buffer[..n]),
        }
    }
}

/// Downloads the package of this system into `dir` and checks it. An
/// interrupted download continues where it stopped, also after a restart.
pub async fn download(
    source: &Source,
    release: &Release,
    dir: &Path,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, Error> {
    let name = release.package().ok_or(Error::NoPackage)?;
    let client = source.client()?;
    let base = format!("{}/{}", source.files, release.tag);
    let wanted = expected(&fetch(&client, &format!("{base}/{SUMS}"), 1 << 16).await?, &name)?;
    std::fs::create_dir_all(dir)?;
    // Leftovers of other versions.
    for entry in std::fs::read_dir(dir)?.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let (done, partial) = (dir.join(&name), dir.join(format!("{name}.part")));
    if digest(&done).is_ok_and(|found| found == wanted) {
        return Ok(done);
    }
    let url = format!("{base}/{name}");
    let mut fresh = false;
    for attempt in 0.. {
        let result = transfer(&client, &url, &partial, &progress).await;
        match result {
            Ok(()) if digest(&partial)? == wanted => {
                std::fs::rename(&partial, &done)?;
                return Ok(done);
            }
            Ok(()) => {
                // Possibly a continued leftover of another file. Start over once.
                let _ = std::fs::remove_file(&partial);
                if std::mem::replace(&mut fresh, true) {
                    return Err(Error::Checksum);
                }
            }
            Err(Error::Network) if attempt < 4 => {
                tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
            }
            Err(error) => {
                if error == Error::DiskFull {
                    let _ = std::fs::remove_file(&partial);
                }
                return Err(error);
            }
        }
    }
    unreachable!()
}

async fn transfer(
    client: &reqwest::Client,
    url: &str,
    partial: &Path,
    progress: &impl Fn(u64, Option<u64>),
) -> Result<(), Error> {
    let mut have = std::fs::metadata(partial).map_or(0, |m| m.len());
    let mut request = client.get(url);
    if have > 0 {
        request = request.header("Range", format!("bytes={have}-"));
    }
    let mut response = request.send().await.map_err(|_| Error::Network)?;
    let mut file = match response.status().as_u16() {
        206 if have > 0 => std::fs::OpenOptions::new().append(true).open(partial)?,
        // Nothing is left to send. The checksum decides.
        416 if have > 0 => return Ok(()),
        _ => {
            if let Some(error) = refused(&response) {
                return Err(error);
            }
            have = 0;
            std::fs::File::create(partial)?
        }
    };
    let total = response.content_length().map(|rest| have + rest);
    if total.is_some_and(|total| total > MAX_PACKAGE) {
        return Err(Error::Release);
    }
    progress(have, total);
    while let Some(part) = response.chunk().await.map_err(|_| Error::Network)? {
        have += part.len() as u64;
        if have > MAX_PACKAGE {
            return Err(Error::Release);
        }
        file.write_all(&part)?;
        progress(have, total);
    }
    file.sync_all()?;
    // A connection that closed early can look like the end.
    if total.is_some_and(|total| have < total) {
        return Err(Error::Network);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn offered(current: &str, body: &[u8]) -> Option<String> {
        newest(current, body).unwrap().map(|r| r.version.to_string())
    }

    #[test]
    fn versions_decide_and_never_go_back() {
        let body = br#"[
            {"tag_name":"v1.0.0","draft":false,"prerelease":false},
            {"tag_name":"v2.0.0","draft":true},
            {"tag_name":"v1.10.0-beta.10","draft":false,"prerelease":true},
            {"tag_name":"1.10.0-beta.2","draft":false},
            {"tag_name":"v1.9.5","draft":false,"prerelease":true},
            {"tag_name":"nightly","draft":false}
        ]"#;
        // GitHub's mark does not hide 1.9.5. Only a beta is offered a beta.
        for (current, expected) in [
            ("1.9.0", Some("1.9.5")),
            ("1.9.5", None),
            ("1.9.5+build.7", None),
            ("1.11.0", None),
            ("v1.10.0-beta.2", Some("1.10.0-beta.10")),
            ("1.9.0-rc.1", Some("1.10.0-beta.10")),
            ("1.10.0-beta.10", None),
        ] {
            assert_eq!(offered(current, body).as_deref(), expected, "{current}");
        }
        let dated = br#"[{"tag_name":"v2.0.0","draft":false,"published_at":"2026-12-19T08:19:03Z"}]"#;
        assert_eq!(newest("1.0.0", dated).unwrap().unwrap().published, Some(1_797_668_343));
        let stable = br#"[{"tag_name":"v1.10.0","draft":false}]"#;
        assert_eq!(offered("1.10.0-beta.10", stable).as_deref(), Some("1.10.0"));
        assert_eq!(offered("1.10.0+a", br#"[{"tag_name":"v1.10.0+b","draft":false}]"#), None);
    }

    #[test]
    fn unusable_lists_never_claim_to_be_up_to_date() {
        for body in [
            "[]",
            "bad json",
            r#"{"message":"rate limited"}"#,
            r#"[{"tag_name":"v2.0.0","draft":true}]"#,
            r#"[{"tag_name":"oops","draft":false}]"#,
        ] {
            assert_eq!(newest("1.0.0", body.as_bytes()), Err(Error::Release));
        }
        assert!(newest("unknown", br#"[{"tag_name":"v1.0.0","draft":false}]"#).is_err());
    }

    #[test]
    fn checksums_must_name_the_file_once() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let find = |text: String| expected(text.as_bytes(), "x.zip").ok();
        assert_eq!(find(format!("{b}  y.zip\n{a}  x.zip\n")), Some([0xaa; 32]));
        assert_eq!(find(format!("{a} *x.zip\r\n{a}  x.zip")), Some([0xaa; 32]));
        assert_eq!(find(format!("{a}  x.zip\n{b}  x.zip")), None);
        assert_eq!(find(format!("{a}  dir/x.zip\n{a}  x.zip.sig")), None);
        assert_eq!(find("abc  x.zip".into()), None);
        assert_eq!(find(format!("{}  x.zip", "é".repeat(32))), None);
    }

    type Answer = (&'static str, Vec<u8>, Option<usize>);

    /// Answers each request in turn: head lines, body, and how much of the
    /// body is sent before the connection closes. Returns the request lines.
    pub(super) async fn server(answers: Vec<Answer>) -> (Source, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = Source::local(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (head, body, cut) in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = stream.read(&mut request).await.unwrap();
                log.lock().unwrap().push(String::from_utf8_lossy(&request[..n]).to_lowercase());
                let head = format!(
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&body[..cut.unwrap_or(body.len())]).await.unwrap();
                let _ = stream.shutdown().await;
            }
        });
        (source, seen)
    }

    #[tokio::test]
    async fn refusals_are_told_apart_and_a_later_check_works() {
        let list = br#"[{"tag_name":"v999.0.0","draft":false}]"#.to_vec();
        let (source, _) = server(vec![
            ("403 Forbidden\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1700000000", vec![], None),
            ("429 Too Many Requests", vec![], None),
            ("403 Forbidden", vec![], None),
            ("404 Not Found", vec![], None),
            ("200 OK", list, None),
        ])
        .await;
        assert_eq!(check(&source).await, Err(Error::RateLimited(Some(1_700_000_000))));
        assert_eq!(check(&source).await, Err(Error::RateLimited(None)));
        assert_eq!(check(&source).await, Err(Error::Network));
        assert_eq!(check(&source).await, Err(Error::Network));
        assert_eq!(check(&source).await.unwrap().unwrap().version, Version::new(999, 0, 0));
        assert_eq!(check(&source).await, Err(Error::Network));
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(any(windows, target_os = "linux"), target_arch = "x86_64")
    ))]
    #[tokio::test]
    async fn an_interrupted_download_continues_and_is_verified() {
        let release = Release { version: Version::new(9, 0, 0), published: None, tag: "v9.0.0".into() };
        let name = release.package().unwrap();
        let body: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let sum = |bytes: &[u8]| {
            let hex: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
            format!("{hex}  {name}\n").into_bytes()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DeskPane-v8.0.0-old.zip"), b"old").unwrap();
        let (source, seen) = server(vec![
            ("200 OK", sum(&body), None),
            ("200 OK", body.clone(), Some(50_000)),
            ("206 Partial Content", body[50_000..].to_vec(), None),
        ])
        .await;
        let last = Mutex::new((0, None));
        let file = download(&source, &release, dir.path(), |n, total| *last.lock().unwrap() = (n, total))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), body);
        assert_eq!(*last.lock().unwrap(), (200_000, Some(200_000)));
        assert!(seen.lock().unwrap()[2].contains("range: bytes=50000-"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // A finished file is used again. Another checksum is never accepted,
        // and nothing unverified stays under the final name.
        let wrong = b"something else".to_vec();
        let (source, _) = server(vec![("200 OK", sum(&body), None)]).await;
        download(&source, &release, dir.path(), |_, _| ()).await.unwrap();
        std::fs::remove_file(&file).unwrap();
        let (source, _) = server(vec![
            ("200 OK", sum(&body), None),
            ("200 OK", wrong.clone(), None),
            ("200 OK", wrong, None),
        ])
        .await;
        let result = download(&source, &release, dir.path(), |_, _| ()).await;
        assert_eq!(result, Err(Error::Checksum));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let (source, _) = server(vec![("404 Not Found", vec![], None)]).await;
        let result = download(&source, &release, dir.path(), |_, _| ()).await;
        assert_eq!(result, Err(Error::NoPackage));
    }
}
