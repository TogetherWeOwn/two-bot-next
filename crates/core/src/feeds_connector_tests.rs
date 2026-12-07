//! In-module unit tests for the pinned dial path. `PinnedResolver`'s fields
//! are private and its only production constructor takes a validated
//! `PublicRequest`; `for_test` is `#[cfg(test)]`-only so loopback fixture
//! addresses can never appear in a production build.

use super::*;

use std::str::FromStr;

use http::Uri;

fn name(host: &str) -> Name {
    Name::from_str(host).expect("valid dns name")
}

#[tokio::test]
async fn pinned_resolver_refuses_any_other_name() {
    let mut resolver =
        PinnedResolver::for_test("example.org", &["93.184.216.34:443".parse().unwrap()]);
    for other in ["other.example.org", "example.org.evil.test", "localhost"] {
        assert!(
            <PinnedResolver as Service<Name>>::call(&mut resolver, name(other))
                .await
                .is_err(),
            "{other} must never resolve"
        );
    }
}

/// The real hyper dial path, end to end but without TLS: `feed.invalid` does
/// not resolve publicly, yet the connection must land on the pinned loopback
/// listener — and nowhere else. (`HttpConnector` rewrites a resolver port to
/// the Uri's explicit port, so the Uri carries the pinned port here exactly
/// as `PublicRequest` pre-computes it in production.)
#[tokio::test]
async fn http_connector_dials_the_pinned_socket_not_dns() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pinned = listener.local_addr().unwrap();
    let mut connector =
        HttpConnector::new_with_resolver(PinnedResolver::for_test("feed.invalid", &[pinned]));
    connector.enforce_http(false);

    let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
    let uri: Uri = format!("http://feed.invalid:{}/feed.xml", pinned.port())
        .parse()
        .unwrap();
    let stream = connector
        .call(uri)
        .await
        .expect("pinned dial must reach the listener");
    let (accepted, _peer) = accept.await.unwrap();
    assert_eq!(
        stream.into_inner().peer_addr().unwrap(),
        accepted.local_addr().unwrap(),
        "the dialled peer is exactly the pinned socket"
    );
}

/// The production conversion path (`from_hyper`) maps header bytes with
/// `from_utf8_lossy`: non-ASCII bytes surface as U+FFFD rather than vanishing
/// to empty, so the policy-header check refuses them instead of skipping the
/// gate. This test drives the real gate with the exact lossy strings the
/// conversion produces for obs-text bytes.
#[test]
fn malformed_policy_headers_fail_closed_through_the_production_gate() {
    use http::HeaderValue;
    // What `from_hyper` stores for `Content-Encoding: gzi\xffp` and
    // `Content-Type: text/\xffhtml` on the wire.
    let lossy_encoding =
        String::from_utf8_lossy(HeaderValue::from_bytes(b"gzi\xffp").unwrap().as_bytes())
            .into_owned();
    let lossy_type = String::from_utf8_lossy(
        HeaderValue::from_bytes(b"text/\xffhtml")
            .unwrap()
            .as_bytes(),
    )
    .into_owned();
    assert!(
        !lossy_encoding.is_ascii() && !lossy_type.is_ascii(),
        "lossy conversion must keep the damage visible"
    );
    let response = FeedResponse {
        status: StatusCode::OK,
        headers: vec![
            ("content-type".into(), lossy_type),
            ("content-encoding".into(), lossy_encoding),
            ("x-opaque".into(), "untouched".into()),
        ],
        body: Box::pin(futures_util::stream::empty()),
    };
    assert!(
        response
            .policy_header("content-type", FetchError::UnsupportedContentType)
            .is_err(),
        "malformed content-type must not read as permitted-empty"
    );
    assert!(
        content_codings(&response).is_err(),
        "malformed content-encoding must not read as identity"
    );
    // Opaque headers are untouched by the policy gate.
    assert_eq!(response.header("x-opaque"), Some("untouched"));
}

/// The absolute deadline governs the synchronous decode path, not just
/// pending DNS/body awaits. With an already-expired budget, decode must
/// return `Deadline` — never a success past the budget. The explicit deadline
/// checks must enforce this regardless of whether the blocking task or the
/// timeout timer is ready first.
#[tokio::test]
async fn expired_deadline_refuses_decode_instead_of_succeeding() {
    use flate2::write::GzEncoder;
    use flate2::Compression;

    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    use std::io::Write as _;
    enc.write_all(b"<rss/>").unwrap();
    let wire = enc.finish().unwrap();

    let expired = FetchDeadline::new(Duration::ZERO);
    assert!(
        matches!(expired.check(), Err(FeedConnectError::Deadline(0))),
        "an expired budget must fail the pre-success check"
    );
    let err = decode_later(WireCoding::Gzip, wire, &expired)
        .await
        .unwrap_err();
    assert!(
        matches!(err, FeedConnectError::Deadline(0)),
        "decode past the budget must be a deadline, got {err:?}"
    );

    // A live budget still decodes.
    let live = FetchDeadline::new(Duration::from_secs(30));
    live.check().expect("fresh budget is live");
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(b"<rss/>").unwrap();
    assert_eq!(
        decode_later(WireCoding::Gzip, enc.finish().unwrap(), &live)
            .await
            .unwrap(),
        b"<rss/>",
    );
}
