use axum::http::HeaderMap;

use super::*;
use crate::support::block_on;

#[test]
fn url_from_accepts_only_this_app() {
    let uri: Uri = "https://app.example.com:8443/login".parse().unwrap();
    assert_eq!(url_from(&uri, "/a").as_deref(), Some("/a"));
    assert_eq!(url_from(&uri, "https://APP.example.com:8443/b?c=1#d").as_deref(), Some("/b?c=1"));
    assert_eq!(url_from(&uri, "http://app.example.com:8443").as_deref(), Some("/"));
    for refused in [
        "",
        "//evil.example",
        "/\\evil.example",
        "https://app.example.com/other-port",
        "https://evil.example/",
        "javascript:alert(1)",
        "ftp://app.example.com:8443/",
        "relative/path",
        "/a\tb",
    ] {
        assert_eq!(url_from(&uri, refused), None, "{refused}");
    }
    let relative: Uri = "/login".parse().unwrap();
    assert_eq!(url_from(&relative, "https://app.example.com/"), None, "no host to compare with");
}

#[test]
fn parameters_are_filtered() {
    assert_eq!(filter_parameters(""), "");
    assert_eq!(filter_parameters("page=2&flag&API_KEY=k&q=a%20b"), "page=2&flag&API_KEY=[FILTERED]&q=a%20b");
    assert_eq!(filter_parameters("reset_token=abc&otp_code=1"), "reset_token=[FILTERED]&otp_code=[FILTERED]");
    assert_eq!(filter_parameters("%zz=1"), "%zz=1");
    let json = serde_json::json!([{"password": {"nested": 1}}, "email", 3]);
    assert_eq!(filter_json(&json), serde_json::json!([{"password": "[FILTERED]"}, "email", 3]));
}

#[test]
fn basic_auth_extracts_and_challenges() {
    let extract = |value: Option<&str>| {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        }
        let (mut parts, ()) = axum::http::Request::new(()).into_parts();
        parts.headers = headers;
        block_on(BasicAuth::from_request_parts(&mut parts, &())).map_err(Box::new)
    };
    // "admin:s3cret:with:colons"
    let auth = extract(Some("basic YWRtaW46czNjcmV0OndpdGg6Y29sb25z")).unwrap();
    assert_eq!((auth.username.as_str(), auth.password.as_str()), ("admin", "s3cret:with:colons"));
    assert!(auth.matches("admin", "s3cret:with:colons"));
    assert!(!auth.matches("root", "s3cret:with:colons"));
    for bad in
        [None, Some("Bearer abc"), Some("Basic !!!"), Some("Basic bm9jb2xvbg=="), Some("Basic"), Some("Basic /w==")]
    {
        let response = extract(bad).unwrap_err();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{bad:?}");
        assert!(response.headers()[header::WWW_AUTHENTICATE].to_str().unwrap().starts_with("Basic realm="));
    }
    let mut parts = axum::http::Request::new(()).into_parts().0;
    parts.headers.insert(header::AUTHORIZATION, HeaderValue::from_bytes(b"Basic \xff").unwrap());
    assert!(block_on(BasicAuth::from_request_parts(&mut parts, &())).is_err(), "not UTF-8");
}

#[test]
fn redirect_https_enforces_tls_outside_local_and_health() {
    use axum::{Router, body::Body, middleware::from_fn, routing::get};
    use tower_service::Service;

    let mut prod = Router::new()
        .route("/posts", get(|| async { "ok" }))
        .route("/up", get(|| async { "OK" }))
        .layer(from_fn(|req, next| redirect_https_in(req, next, true)));
    let req = |uri: &str, host: Option<&str>| {
        let mut b = axum::http::Request::builder().uri(uri);
        if let Some(host) = host {
            b = b.header(header::HOST, host);
        }
        b.body(Body::empty()).unwrap()
    };

    let res = block_on(prod.call(req("http://example.com/posts?p=2", None))).unwrap();
    assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(res.headers()[header::LOCATION], "https://example.com/posts?p=2");

    let res = block_on(prod.call(req("http://example.com/up", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = block_on(prod.call(req("https://example.com/posts", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = block_on(prod.call(req("http://localhost:8787/posts", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = block_on(prod.call(req("http://127.0.0.1:8787/posts", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = block_on(prod.call(req("http://[::1]:8787/posts", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = block_on(prod.call(req("http://example.com:8080/posts", None))).unwrap();
    assert_eq!(res.headers()[header::LOCATION], "https://example.com:8080/posts");

    // IPv6 host without port keeps the bracketed address; relative URI passes through.
    assert_eq!(
        https_redirect_target(&"http://[2001:db8::1]/posts".parse().unwrap()).as_deref(),
        Some("https://[2001:db8::1]/posts")
    );
    assert_eq!(https_redirect_target(&"/posts".parse().unwrap()), None);

    // Public middleware wrapper runs in debug tests (no-op when debug_assertions).
    let mut dev = Router::new().route("/posts", get(|| async { "ok" })).layer(from_fn(redirect_https));
    let res = block_on(dev.call(req("http://example.com/posts", None))).unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[test]
fn ip_key_normalizes_ipv6_to_slash_64() {
    assert_eq!(ip_key("203.0.113.7".parse().unwrap()), "203.0.113.7");
    assert_eq!(ip_key("::ffff:203.0.113.7".parse().unwrap()), "203.0.113.7");
    assert_eq!(ip_key("2001:db8:abcd:12:1:2:3:4".parse().unwrap()), "2001:db8:abcd:12::/64");
}
