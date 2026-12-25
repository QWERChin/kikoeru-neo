//! Regression tests for Domain C and `INV-B5d` fixes in `neo-scanner`.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::Query,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use futures_util::stream;
use neo_scanner::metadata::{
    AsmrOneConfig, AsmrOneProvider, DlsiteConfig, DlsiteProvider, HvdbConfig, HvdbProvider,
    MAX_FOLDER_IMAGE_BYTES, MetadataError, MetadataProvider,
};
use serde_json::json;
use tokio::net::TcpListener;

/// Inverts `INV-C1`: `DlsiteProvider`'s HTTP redirect policy enforces full
/// scheme + host + port origin isolation matching `serves()`.
#[tokio::test]
async fn inv_c1_dlsite_redirect_policy_enforces_origin_isolation() {
    // Unauthorized service B on a different port of 127.0.0.1.
    let hits_b = Arc::new(AtomicUsize::new(0));
    let hits_b_clone = Arc::clone(&hits_b);
    let app_b = Router::new().fallback(get(move || {
        let hits = Arc::clone(&hits_b_clone);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, b"secret-service-b-bytes".as_slice()).into_response()
        }
    }));
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let handle_b = tokio::spawn(async move {
        let _ = axum::serve(listener_b, app_b).await;
    });

    // Service A redirects both API and cover paths to port_b on the same host,
    // and also offers a scheme-crossing redirect to https on port_a.
    let target_b = format!("http://127.0.0.1:{port_b}/internal-service-b");
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_a = listener_a.local_addr().unwrap().port();
    let target_https = format!("https://127.0.0.1:{port_a}/img/downgrade.jpg");
    let app_a = Router::new()
        .route(
            "/img/cross-scheme.jpg",
            get({
                let loc = target_https.clone();
                move || {
                    let loc = loc.clone();
                    async move { (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response() }
                }
            }),
        )
        .fallback(get(move || {
            let loc = target_b.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response() }
        }));
    let handle_a = tokio::spawn(async move {
        let _ = axum::serve(listener_a, app_a).await;
    });

    let config = DlsiteConfig {
        base: format!("http://127.0.0.1:{port_a}/").parse().unwrap(),
        hosts: vec![],
        spacing: Duration::ZERO,
        retries: 0,
        backoff: Duration::from_millis(1),
        ..DlsiteConfig::default()
    };
    let provider = DlsiteProvider::new(config).unwrap();

    // Cross-port redirect on cover must be refused without contacting port_b.
    let cover_err = provider
        .cover(
            &format!("http://127.0.0.1:{port_a}/img/RJ01000001.jpg")
                .parse()
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(cover_err, MetadataError::NotFound);

    // Cross-scheme redirect on same host and port must also be refused.
    let scheme_err = provider
        .cover(
            &format!("http://127.0.0.1:{port_a}/img/cross-scheme.jpg")
                .parse()
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(scheme_err, MetadataError::NotFound);

    // Cross-port redirect on API must fail as redirected off DLsite.
    let api_err = provider.fetch("RJ01000001").await.unwrap_err();
    assert!(
        matches!(api_err, MetadataError::Unavailable(ref m) if m.contains("redirected off DLsite")),
        "unexpected api error: {api_err:?}"
    );
    assert_eq!(
        hits_b.load(Ordering::SeqCst),
        0,
        "unauthorized service on port_b must never be contacted"
    );

    // Verify `serves()` enforces scheme + host + port parity on default config too.
    let default_provider = DlsiteProvider::new(DlsiteConfig::default()).unwrap();
    assert!(default_provider.serves(&"https://www.dlsite.com/maniax/x".parse().unwrap()));
    assert!(default_provider.serves(&"https://img.dlsite.jp/modpub/x.jpg".parse().unwrap()));
    assert!(!default_provider.serves(&"http://www.dlsite.com/maniax/x".parse().unwrap()));
    assert!(!default_provider.serves(&"http://img.dlsite.jp/modpub/x.jpg".parse().unwrap()));
    assert!(!default_provider.serves(&"https://www.dlsite.com:8443/maniax/x".parse().unwrap()));
    assert!(!default_provider.serves(&"https://img.dlsite.jp:8443/modpub/x.jpg".parse().unwrap()));

    let custom_port_https = DlsiteProvider::new(DlsiteConfig {
        base: "https://127.0.0.1:8443/".parse().unwrap(),
        ..DlsiteConfig::default()
    })
    .unwrap();
    assert!(custom_port_https.serves(&"https://127.0.0.1:8443/a".parse().unwrap()));
    assert!(!custom_port_https.serves(&"http://127.0.0.1:8443/a".parse().unwrap()));

    handle_a.abort();
    handle_b.abort();
}

/// Inverts `INV-B5d`: DLsite and asmr.one scrapers ignore out-of-range
/// `rate_count` values (negative or > `u32::MAX`) and invalid IDs so API reads
/// can never fail with HTTP 500.
#[tokio::test]
async fn inv_b5d_scrapers_reject_out_of_range_rate_count_and_ids() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}/");
    let app = Router::new()
        .route(
            "/maniax/api/=/product.json",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let code = q.get("workno").cloned().unwrap_or_default();
                Json(json!([{
                    "workno": code,
                    "product_name": "Synthetic Work",
                    "maker_id": "RG12345",
                    "maker_name": "Circle",
                    "age_category": 1,
                    "regist_date": "2024-05-01 16:00:00",
                    "genres": [
                        {"id": 0, "name": "ZeroId"},
                        {"id": -5, "name": "NegId"},
                        {"id": 497, "name": "ASMR"}
                    ],
                    "creaters": {}
                }]))
            }),
        )
        .route(
            "/maniax/product/info/ajax",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let code = q.get("product_id").cloned().unwrap_or_default();
                let rc = match code.as_str() {
                    "RJ01000001" => json!(-1),
                    "RJ01000002" => json!(i64::from(u32::MAX) + 1),
                    "RJ01000003" => json!("-42"),
                    _ => json!(u32::MAX),
                };
                Json(json!({
                    code: {
                        "rate_average_2dp": 4.5,
                        "rate_count": rc,
                        "dl_count": "10",
                        "price": 500
                    }
                }))
            }),
        )
        .route("/api/workInfo/1", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/api/workInfo/1000001",
            get(|| async {
                Json(json!({
                    "source_id": "RJ01000001",
                    "title": "Asmr Neg",
                    "rate_count": -7,
                    "circle_id": 0
                }))
            }),
        )
        .route(
            "/api/workInfo/1000002",
            get(|| async {
                Json(json!({
                    "source_id": "RJ01000002",
                    "title": "Asmr Huge",
                    "rate_count": i64::from(u32::MAX) + 10,
                    "circle_id": (1i64 << 53)
                }))
            }),
        )
        .route(
            "/api/workInfo/1000003",
            get(|| async {
                Json(json!({
                    "source_id": "RJ01000003",
                    "title": "Asmr Ok",
                    "rate_count": 42,
                    "circle_id": 123
                }))
            }),
        );
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dlsite = DlsiteProvider::new(DlsiteConfig {
        base: base.parse().unwrap(),
        hosts: vec![],
        spacing: Duration::ZERO,
        backoff: Duration::from_millis(1),
        ..DlsiteConfig::default()
    })
    .unwrap();

    for bad_code in ["RJ01000001", "RJ01000002", "RJ01000003"] {
        let meta = dlsite.fetch(bad_code).await.unwrap();
        assert_eq!(
            meta.rate_count, None,
            "{bad_code} must drop invalid rate_count"
        );
        assert_eq!(meta.tags[0].dlsite_id, None, "genre id 0 must be dropped");
        assert_eq!(
            meta.tags[1].dlsite_id, None,
            "negative genre id must be dropped"
        );
        assert_eq!(meta.tags[2].dlsite_id, Some(497));
    }
    let ok = dlsite.fetch("RJ01000004").await.unwrap();
    assert_eq!(ok.rate_count, Some(i64::from(u32::MAX)));

    let asmr = AsmrOneProvider::new(AsmrOneConfig {
        mirrors: vec![base.parse().unwrap()],
        spacing: Duration::ZERO,
        backoff: Duration::from_millis(1),
        ..AsmrOneConfig::default()
    })
    .unwrap();
    let neg = asmr.fetch("RJ01000001").await.unwrap();
    assert_eq!(neg.rate_count, None);
    assert!(neg.circle.is_none());
    let huge = asmr.fetch("RJ01000002").await.unwrap();
    assert_eq!(huge.rate_count, None);
    assert!(huge.circle.is_none());
    let valid = asmr.fetch("RJ01000003").await.unwrap();
    assert_eq!(valid.rate_count, Some(42));
    assert_eq!(valid.circle.unwrap().id, 123);

    handle.abort();
}

/// Tests `INV-C2-CE`: all three metadata providers enforce bounded streaming
/// body reads for both declared `Content-Length` and chunked streams without
/// retrying oversized payloads.
#[tokio::test]
async fn inv_c2_metadata_and_cover_responses_enforce_byte_limits() {
    const METADATA_LIMIT: usize = 4 * 1024 * 1024;
    let cover_limit = MAX_FOLDER_IMAGE_BYTES as usize;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_app = Arc::clone(&hits);

    let chunked_over = |limit: usize| {
        let chunks = (limit / 65536) + 2;
        let body = Body::from_stream(stream::iter(
            (0..chunks).map(|_| Ok::<_, std::io::Error>(vec![b'a'; 65536])),
        ));
        (StatusCode::OK, body).into_response()
    };

    let app = Router::new()
        .route(
            "/maniax/api/=/product.json",
            get({
                let hits = Arc::clone(&hits_for_app);
                move |Query(q): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if q.get("workno").map(String::as_str) == Some("RJ01000001") {
                            // Declared Content-Length past the 4 MiB metadata cap, with a
                            // pending body to prove rejection happens from headers alone.
                            (
                                StatusCode::OK,
                                [(header::CONTENT_LENGTH, (METADATA_LIMIT + 1).to_string())],
                                Body::from_stream(
                                    stream::pending::<Result<Vec<u8>, std::io::Error>>(),
                                ),
                            )
                                .into_response()
                        } else {
                            // Chunked stream exceeding 4 MiB with no Content-Length.
                            chunked_over(METADATA_LIMIT)
                        }
                    }
                }
            }),
        )
        .route(
            "/img/declared.jpg",
            get({
                let hits = Arc::clone(&hits_for_app);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_LENGTH, (cover_limit + 1).to_string())],
                            Body::from_stream(stream::pending::<Result<Vec<u8>, std::io::Error>>()),
                        )
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/img/streamed.jpg",
            get({
                let hits = Arc::clone(&hits_for_app);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        chunked_over(cover_limit)
                    }
                }
            }),
        )
        .route("/api/workInfo/1", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/api/workInfo/1000001",
            get({
                let hits = Arc::clone(&hits_for_app);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        chunked_over(METADATA_LIMIT)
                    }
                }
            }),
        )
        .route(
            "/api/cover/oversized.jpg",
            get({
                let hits = Arc::clone(&hits_for_app);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_LENGTH, (cover_limit + 1).to_string())],
                            Body::from_stream(stream::pending::<Result<Vec<u8>, std::io::Error>>()),
                        )
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/Dashboard/Details/1000001",
            get({
                let hits = Arc::clone(&hits_for_app);
                move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        chunked_over(METADATA_LIMIT)
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let dlsite = DlsiteProvider::new(DlsiteConfig {
        base: base.parse().unwrap(),
        hosts: vec![],
        spacing: Duration::ZERO,
        retries: 3,
        backoff: Duration::from_millis(1),
        ..DlsiteConfig::default()
    })
    .unwrap();

    // 1. DLsite API oversized via Content-Length and via chunked stream (no retries).
    hits.store(0, Ordering::SeqCst);
    let err = dlsite.fetch("RJ01000001").await.unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "must not retry oversized response"
    );

    hits.store(0, Ordering::SeqCst);
    let err = dlsite.fetch("RJ01000002").await.unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. DLsite cover oversized via Content-Length and via chunked stream.
    hits.store(0, Ordering::SeqCst);
    let err = dlsite
        .cover(&format!("{base}img/declared.jpg").parse().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    hits.store(0, Ordering::SeqCst);
    let err = dlsite
        .cover(&format!("{base}img/streamed.jpg").parse().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 3. asmr.one API and cover oversized responses.
    let asmr = AsmrOneProvider::new(AsmrOneConfig {
        mirrors: vec![base.parse().unwrap()],
        spacing: Duration::ZERO,
        retries: 3,
        backoff: Duration::from_millis(1),
        ..AsmrOneConfig::default()
    })
    .unwrap();
    hits.store(0, Ordering::SeqCst);
    let err = asmr.fetch("RJ01000001").await.unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    hits.store(0, Ordering::SeqCst);
    let err = asmr
        .cover(&format!("{base}api/cover/oversized.jpg").parse().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 4. hvdb HTML oversized response.
    let hvdb = HvdbProvider::new(HvdbConfig {
        base: base.parse().unwrap(),
        spacing: Duration::ZERO,
        retries: 3,
        backoff: Duration::from_millis(1),
        ..HvdbConfig::default()
    })
    .unwrap();
    hits.store(0, Ordering::SeqCst);
    let err = hvdb.voice_actors("RJ01000001").await.unwrap_err();
    assert!(
        matches!(err, MetadataError::Unavailable(ref m) if m.contains("exceeds")),
        "{err:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    handle.abort();
}
