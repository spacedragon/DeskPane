//! A manual check against public releases, including DeskPane's prerelease builds.
use semver::Version;
use serde::Deserialize;
use std::time::Duration;

const API: &str = "https://api.github.com/repos/spacedragon/DeskPane/releases?per_page=100";
pub(super) const RELEASES: &str = "https://github.com/spacedragon/DeskPane/releases";

#[derive(Debug, Default, PartialEq)]
pub(super) enum Update {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Version),
    Failed,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
}

fn version(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

fn compare(current: &str, body: &[u8]) -> Update {
    let (Some(current), Ok(releases)) = (
        version(current),
        serde_json::from_slice::<Vec<Release>>(body),
    ) else {
        return Update::Failed;
    };
    // The project also marks plain vX.Y.Z tags as prereleases on GitHub.
    match releases
        .iter()
        .filter(|r| !r.draft)
        .filter_map(|r| version(&r.tag_name))
        .max_by(Version::cmp_precedence)
    {
        Some(latest) if latest.cmp_precedence(&current).is_gt() => Update::Available(latest),
        Some(_) => Update::Current,
        None => Update::Failed,
    }
}

pub(super) async fn check() -> Update {
    check_url(API).await
}

async fn check_url(url: &str) -> Update {
    // Match the transport's ring provider without changing the process default.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let Ok(builder) = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
    else {
        return Update::Failed;
    };
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = builder.with_root_certificates(roots).with_no_client_auth();
    let Ok(client) = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("DeskPane/{}", deskpane_host::VERSION))
        .timeout(Duration::from_secs(15))
        .build()
    else {
        return Update::Failed;
    };
    let Ok(response) = client.get(url).send().await else {
        return Update::Failed;
    };
    if !response.status().is_success() {
        return Update::Failed;
    }
    match response.bytes().await {
        Ok(body) => compare(deskpane_host::VERSION, &body),
        Err(_) => Update::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_tags_include_previews_and_ignore_order_and_drafts() {
        let body = br#"[
            {"tag_name":"v1.0.0","draft":false},
            {"tag_name":"v2.0.0","draft":true},
            {"tag_name":"v1.10.0-beta.10","draft":false,"prerelease":true},
            {"tag_name":"1.10.0-beta.2","draft":false},
            {"tag_name":"nightly","draft":false}
        ]"#;
        for current in ["1.9.0", "v1.10.0-beta.2"] {
            assert_eq!(
                compare(current, body),
                Update::Available(Version::parse("1.10.0-beta.10").unwrap())
            );
        }
        for current in ["1.10.0-beta.10", "1.10.0", "1.11.0"] {
            assert_eq!(compare(current, body), Update::Current);
        }
        let release = br#"[{"tag_name":"v1.0.0+build.5","draft":false,"prerelease":true}]"#;
        assert_eq!(compare("1.0.0+build.1", release), Update::Current);
        assert!(matches!(
            compare("1.0.0-rc.1", release),
            Update::Available(_)
        ));
    }

    #[tokio::test]
    async fn http_errors_and_closed_connections_allow_a_fresh_check() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for status in ["403 Forbidden", "200 OK"] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 2048];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let body = r#"[{"tag_name":"v999.0.0","draft":false}]"#;
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(check_url(&url).await, Update::Failed);
        assert!(matches!(check_url(&url).await, Update::Available(_)));
        server.await.unwrap();
        assert_eq!(check_url(&url).await, Update::Failed);
    }

    #[test]
    fn missing_or_invalid_version_data_never_claims_success() {
        for response in [
            "[]",
            "bad json",
            r#"{"message":"rate limited"}"#,
            r#"[{"tag_name":"v2.0.0","draft":true}]"#,
            r#"[{"tag_name":"oops","draft":false}]"#,
        ] {
            assert_eq!(compare("1.0.0", response.as_bytes()), Update::Failed);
        }
        assert_eq!(
            compare("unknown", br#"[{"tag_name":"v1.0.0","draft":false}]"#),
            Update::Failed
        );
    }
}
