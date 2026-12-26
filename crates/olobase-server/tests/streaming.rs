//! Answers sent while they are produced: `/sparql` and the export.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// A stand-in for QLever: answers each query with a first piece, then with
/// the rest once `go_on` says so (`false`: cuts the connection instead).
fn slow_engine() -> (String, mpsc::Sender<bool>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (go_on, signal) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.to_lowercase();
                if let Some(n) = line.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nTransfer-Encoding: chunked\r\n\
                      Connection: close\r\n\r\n6\r\nfirst\n\r\n",
                )
                .unwrap();
            match signal.recv() {
                Ok(true) => stream.write_all(b"5\r\nlast\n\r\n0\r\n\r\n").unwrap(),
                Ok(false) => {}
                Err(_) => return,
            }
        }
    });
    (url, go_on)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sparql_results_arrive_as_they_are_produced() {
    let (engine, go_on) = slow_engine();
    let Some(app) = app_qlever(engine).await else {
        return;
    };
    let query = || async {
        let r = app
            .http
            .get(format!("{}/sparql", app.url))
            .query(&[("query", "SELECT * { ?s ?p ?o }")])
            .header("Accept", "text/csv")
            .send();
        // Without streaming, nothing would arrive before `go_on`.
        let mut r = tokio::time::timeout(Duration::from_secs(10), r)
            .await
            .expect("the answer starts before the result is complete")
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["content-type"], "text/csv");
        let first = tokio::time::timeout(Duration::from_secs(10), r.chunk())
            .await
            .expect("the first piece arrives by itself")
            .unwrap();
        assert_eq!(first.as_deref(), Some(&b"first\n"[..]));
        r
    };

    let r = query().await;
    go_on.send(true).unwrap();
    assert_eq!(r.text().await.unwrap(), "last\n");

    // The engine fails midway: the client sees an error, not a short result.
    let r = query().await;
    go_on.send(false).unwrap();
    assert!(r.text().await.is_err());
}

#[tokio::test]
async fn export_sends_every_entity() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let lines = |path: &'static str| {
        let app = &app;
        async move {
            let r = app
                .http
                .get(format!("{}{path}", app.url))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(r.headers()["content-type"], "application/x-ndjson");
            let text = r.text().await.unwrap();
            assert!(text.is_empty() || text.ends_with('\n'));
            text.lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect::<Vec<Value>>()
        }
    };
    let ids = |v: &[Value]| -> Vec<String> {
        v.iter()
            .map(|e| e["id"].as_str().unwrap().to_owned())
            .collect()
    };

    // Exactly two pages of items: the end is found on the third.
    let entities: Vec<Value> = (2..=1000)
        .map(|i| {
            let mut e = json!({ "kind": "item", "labels": { "en": format!("Thing {i}") } });
            if i <= 3 {
                e["statements"] =
                    json!({ "instance_of": [{ "value": { "type": "item", "value": "E1" } }] });
            }
            e
        })
        .collect();
    let (s, r) = app
        .post("/entities/batch", json!({ "entities": entities }))
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    app.http
        .delete(format!("{}/entities/E500?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    app.post("/entities", json!({ "kind": "item" })).await;

    let all = lines("/entities/export").await;
    let mut expected: Vec<String> = (1..=1001)
        .filter(|i| *i != 500)
        .map(|i| format!("E{i}"))
        .collect();
    expected.push("P1".into());
    assert_eq!(ids(&all), expected);
    // The same documents as single reads.
    for (i, path) in [(1, "/entities/E2"), (1000, "/entities/P1")] {
        assert_eq!(all[i], app.get(path).await.1);
    }

    assert_eq!(ids(&lines("/entities/export?kind=item").await).len(), 1000);
    assert_eq!(ids(&lines("/entities/export?type=E1").await), ["E2", "E3"]);
    assert_eq!(
        ids(&lines("/entities/export?after=E1000").await),
        ["E1001", "P1"]
    );
    let by_id = lines("/entities/export?type=E1&keys=false").await;
    assert!(by_id[0]["statements"]["P1"].is_array());
    assert!(lines("/entities/export?kind=schema").await.is_empty());
    let (s, r) = app.get("/entities/export?kind=nope").await;
    assert_eq!(
        (s, &r["error"]["code"]),
        (StatusCode::BAD_REQUEST, &json!("bad_request"))
    );
}
