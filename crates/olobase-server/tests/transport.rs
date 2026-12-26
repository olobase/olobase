//! Compressed bodies and HTTP/2.

mod common;

use common::*;
use reqwest::{Method, RequestBuilder, StatusCode, Version};
use serde_json::{Value, json};

/// Labels in many languages: a document of several KB.
fn long_document() -> Value {
    let labels: serde_json::Map<String, Value> = (b'a'..=b'z')
        .map(|c| {
            (
                format!("a{}", c as char),
                json!("Ada Lovelace ".repeat(8).trim()),
            )
        })
        .collect();
    json!({ "kind": "item", "labels": labels })
}

fn request(app: &App, method: Method, path: &str) -> RequestBuilder {
    app.http
        .request(method, format!("{}{path}", app.url))
        .bearer_auth(TOKEN)
}

#[tokio::test]
async fn compressed_responses_and_requests() {
    let Some(app) = app().await else { return };
    let (s, plain) = app.post("/entities", long_document()).await;
    assert_eq!(s, StatusCode::CREATED);
    let plain_len = plain.to_string().len();

    for encoding in ["gzip", "zstd"] {
        let r = request(&app, Method::GET, "/entities/E1")
            .header("Accept-Encoding", encoding)
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["content-encoding"], encoding);
        let packed = r.bytes().await.unwrap();
        assert!(packed.len() * 5 < plain_len, "{encoding}: {}", packed.len());

        // The server reads what it wrote: the same document comes back.
        let r = request(&app, Method::PUT, "/entities/E1")
            .header("Content-Encoding", encoding)
            .body(packed.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.json::<Value>().await.unwrap(), plain, "unchanged");

        // The limit counts the unpacked size: about 3 MB from a small body.
        // (A gzip body may have only one part; the rest is refused.)
        let bomb = packed.repeat(3_000_000 / plain_len);
        assert!(bomb.len() < 1_000_000);
        let r = request(&app, Method::PUT, "/entities/E1")
            .header("Content-Encoding", encoding)
            .body(bomb)
            .send()
            .await
            .unwrap();
        let refused = match encoding {
            "zstd" => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::BAD_REQUEST,
        };
        assert_eq!(r.status(), refused, "{encoding}");
    }

    // Caches must keep the variants apart: by encoding, and still by format
    // and origin.
    let r = request(&app, Method::GET, "/entities/E1")
        .header("Accept", "text/turtle")
        .header("Accept-Encoding", "gzip")
        .header("Origin", "http://localhost:4200")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-encoding"], "gzip");
    let vary: Vec<&str> = r
        .headers()
        .get_all("vary")
        .iter()
        .flat_map(|v| v.to_str().unwrap().split(','))
        .map(str::trim)
        .collect();
    for name in ["accept-encoding", "accept", "origin"] {
        assert!(
            vary.iter().any(|v| v.eq_ignore_ascii_case(name)),
            "{name} not in {vary:?}"
        );
    }

    // Not asked for, or not worth it.
    let r = request(&app, Method::GET, "/entities/E1")
        .send()
        .await
        .unwrap();
    assert!(r.headers().get("content-encoding").is_none());
    let r = request(&app, Method::GET, "/entities/E99")
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert!(r.headers().get("content-encoding").is_none());
    // An encoding the server does not know.
    let r = request(&app, Method::PUT, "/entities/E1")
        .header("Content-Encoding", "br")
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn http2_without_tls() {
    let Some(app) = app().await else { return };
    app.seed().await;
    let h2 = reqwest::Client::builder()
        .http2_prior_knowledge()
        .build()
        .unwrap();
    let get = || h2.get(format!("{}/entities/E1", app.url)).send();
    let (a, b, c) = tokio::join!(get(), get(), get());
    for r in [a, b, c] {
        let r = r.unwrap();
        assert_eq!((r.version(), r.status()), (Version::HTTP_2, StatusCode::OK));
    }
    // The same port still speaks HTTP/1.1.
    let r = request(&app, Method::GET, "/entities/E1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.version(), Version::HTTP_11);
}
