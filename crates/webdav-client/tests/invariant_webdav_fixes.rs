//! Regression tests for `INV-C7-CE` fixes in `webdav-client`.

use std::sync::Arc;

use axum::{
    Router,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::any,
};
use tokio::net::TcpListener;
use webdav_client::{Client, Config, Error, ErrorKind};

async fn serve_xml(xml: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let xml = Arc::new(xml.replace("{ORIGIN}", &origin));
    let app = Router::new().fallback(any(move || {
        let xml = Arc::clone(&xml);
        async move {
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                (*xml).clone(),
            )
                .into_response()
        }
    }));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (origin, handle)
}

/// Inverts `INV-C7a`: `href_target()` stops authority parsing at `/`, `?`, `#`,
/// or `\` so query-smuggled and backslash-prefixed hrefs are rejected.
#[tokio::test]
async fn inv_c7a_webdav_rejects_query_fragment_and_backslash_smuggled_hrefs() {
    for (label, bad_href) in [
        ("query", "{ORIGIN}?q=/dav/from-query.mp3"),
        ("fragment", "{ORIGIN}#/dav/from-frag.mp3"),
        ("backslash", r"{ORIGIN}\other/dav/from-backslash.mp3"),
        ("scheme-relative", "//127.0.0.1/dav/from-rel.mp3"),
    ] {
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>{{ORIGIN}}/dav/</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>{bad_href}</d:href>
    <d:propstat><d:prop><d:resourcetype/><d:getcontentlength>12</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#
        );
        let (origin, handle) = serve_xml(xml).await;
        let config = Config::new(
            url::Url::parse(&format!("{origin}/dav")).unwrap(),
            "user",
            "pass",
        );
        let client = Client::new(config).unwrap();
        let err = client
            .list("/")
            .await
            .expect_err(&format!("{label} href must be rejected"));
        assert_eq!(err.kind(), ErrorKind::Upstream, "{label}: {err}");
        if label == "backslash" {
            assert!(
                matches!(err, Error::InvalidPath { .. }),
                "expected InvalidPath, got {err:?}"
            );
        }
        handle.abort();
    }
}

/// Inverts `INV-C7b`: root-level `{origin}\..\secret` is rejected with
/// `Error::InvalidPath` instead of being mapped to `/` (self).
#[tokio::test]
async fn inv_c7b_webdav_rejects_root_level_backslash_dotdot_href() {
    for bad_href in [r"{ORIGIN}\..\secret", r"{ORIGIN}\"] {
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>{bad_href}</d:href>
    <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:response>
    <d:href>{{ORIGIN}}/ok.mp3</d:href>
    <d:propstat><d:prop><d:resourcetype/><d:getcontentlength>5</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#
        );
        let (origin, handle) = serve_xml(xml).await;
        let config = Config::new(url::Url::parse(&origin).unwrap(), "user", "pass");
        let client = Client::new(config).unwrap();
        let err = client
            .list("/")
            .await
            .expect_err(&format!("{bad_href} must be rejected"));
        assert!(
            matches!(err, Error::InvalidPath { .. }),
            "expected InvalidPath for {bad_href}, got {err:?}"
        );
        handle.abort();
    }
}

/// Tests `INV-C7-CE` XML nesting limit: excessive nesting fails cleanly with a
/// protocol error while normal WebDAV nesting still succeeds.
#[tokio::test]
async fn inv_c7_webdav_xml_enforces_max_nesting_depth() {
    // 1. Deeply nested XML (80 levels > 64 cap) fails cleanly with Error::Protocol.
    let mut deep =
        String::from(r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:">"#);
    for _ in 0..80 {
        deep.push_str("<x>");
    }
    for _ in 0..80 {
        deep.push_str("</x>");
    }
    deep.push_str("</d:multistatus>");
    let (origin, handle) = serve_xml(deep).await;
    let client = Client::new(Config::new(url::Url::parse(&origin).unwrap(), "u", "p")).unwrap();
    let err = client.list("/").await.expect_err("deep XML must fail");
    assert_eq!(err.kind(), ErrorKind::Upstream);
    assert!(
        matches!(err, Error::Protocol { ref message, .. } if message.contains("too deep")),
        "unexpected error: {err:?}"
    );
    handle.abort();

    // 2. Nested vendor extensions within depth limit (e.g. 20 levels) still parse.
    let mut ok = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype>"#,
    );
    for _ in 0..15 {
        ok.push_str("<ext>");
    }
    for _ in 0..15 {
        ok.push_str("</ext>");
    }
    ok.push_str(
        "</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
    );
    let (origin2, handle2) = serve_xml(ok).await;
    let client2 = Client::new(Config::new(url::Url::parse(&origin2).unwrap(), "u", "p")).unwrap();
    assert!(client2.list("/").await.unwrap().is_empty());
    handle2.abort();
}
