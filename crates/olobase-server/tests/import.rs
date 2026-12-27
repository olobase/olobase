//! `olobase import`.

mod common;

use std::fs::File;
use std::io::Write;

use common::*;
use olobase_server::import::{self, ImportError, Options, Problem, Summary};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

/// A file with one line per value, open for reading.
fn file(lines: &[Value]) -> File {
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    raw(&text.join("\n"))
}

fn raw(text: &str) -> File {
    let path = std::env::temp_dir().join(format!("olobase-test-{}", uuid::Uuid::new_v4()));
    let mut options = File::options();
    let mut f = options
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
    f
}

async fn import(app: &App, file: &File, options: &Options) -> Result<Summary, ImportError> {
    let pool = PgPool::connect(&app.db_url).await.unwrap();
    let result = import::run(&pool, &app.config, file, options, &mut |_| {}).await;
    pool.close().await;
    result
}

/// `(line, path, code)` of each problem.
async fn problems(app: &App, file: &File) -> Vec<(usize, String, &'static str)> {
    match import(app, file, &Options::default()).await {
        Err(ImportError::Invalid(p)) => {
            assert_eq!(p.total, p.list.len());
            let place = |p: Problem| (p.line, p.path, p.code);
            p.list.into_iter().map(place).collect()
        }
        other => panic!("not refused: {other:?}"),
    }
}

/// Every row of the tables an import fills, without what differs between any
/// two writes (times, authors, statement IDs).
async fn rows(app: &App) -> Vec<(String, Vec<String>)> {
    let pool = PgPool::connect(&app.db_url).await.unwrap();
    let mut all = Vec::new();
    for (table, columns) in [
        ("entity", "id, kind, datatype, rev, doc, deleted"),
        ("revision", "entity_id, rev, doc, comment, deleted"),
        (
            "term",
            "entity_id, entity_kind, lang, kind, value, norm, fold",
        ),
        ("entity_link", "from_id, to_id"),
        ("external_id", "entity_id, property, value"),
        (
            "search_value",
            "entity_id, property, lang, value, norm, fold",
        ),
        ("property_key", "key, property_id"),
        ("schema_key", "key, schema_id"),
        ("change_log", "entity_id, rev"),
    ] {
        let rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT regexp_replace(ROW({columns})::text, '[0-9a-f]{{8}}-[0-9a-f-]{{27}}', 'uuid', 'g')
             FROM {table} ORDER BY 1"
        ))
        .fetch_all(&pool)
        .await
        .unwrap();
        all.push((table.to_owned(), rows));
    }
    pool.close().await;
    all
}

/// Constraints and indexes, by definition.
async fn definitions(app: &App) -> Vec<String> {
    let pool = PgPool::connect(&app.db_url).await.unwrap();
    let list = sqlx::query_scalar(
        "SELECT conrelid::regclass || ' ' || conname || ' ' || pg_get_constraintdef(oid)
           FROM pg_constraint WHERE connamespace = 'public'::regnamespace
         UNION ALL
         SELECT indexdef FROM pg_indexes WHERE schemaname = 'public' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    list
}

fn item(value: &str) -> Value {
    json!([{ "value": { "type": "item", "value": value } }])
}

/// Every kind of row, with links in both directions.
fn sample() -> Vec<Value> {
    vec![
        json!({ "id": "_:ada", "kind": "item", "labels": { "en": "Ada\\Ünal", "tr": "Işıl" },
                "descriptions": { "en": "a \\N \"mathematician\"" }, "aliases": { "en": ["Countess", "AAL"] },
                "comment": "its\town\ncomment",
                "statements": {
            "instance_of": item("_:human"),
            "wikidata_id": [
                { "value": { "type": "external_id", "value": "Q7259" } },
                { "value": { "type": "external_id", "value": "Q0" }, "rank": "deprecated" }],
            "motto": [{ "value": { "type": "string", "value": "tab\tnew\nline \\ back" } }],
            "died": [{ "value": { "type": "somevalue" } },
                     { "value": { "type": "time", "value": "1852", "precision": "year", "calendar": "gregorian" },
                       "qualifiers": { "place": [{ "type": "item", "value": "_:london" }] },
                       "references": [{ "source": [{ "type": "text", "text": "Kütük", "lang": "tr" }] }] }],
            "height": [{ "value": { "type": "quantity", "amount": "1.60", "unit": "_:metre" } }] } }),
        json!({ "id": "_:human", "kind": "item", "labels": { "en": "human" } }),
        json!({ "id": "_:london", "kind": "item", "labels": { "en": "London" } }),
        json!({ "id": "_:metre", "kind": "item" }),
        json!({ "kind": "property", "datatype": "time", "labels": { "en": "Died" } }),
        json!({ "kind": "property", "datatype": "external_id", "key": "wikidata_id", "labels": { "en": "Wikidata ID" },
                "equivalent_iri": "http://www.wikidata.org/entity/$1" }),
        json!({ "kind": "schema", "labels": { "en": "Person" }, "applies_to": { "instance_of": ["_:human"] },
                "fields": [{ "property": "email", "type": "string" }] }),
    ]
}

#[tokio::test]
async fn writes_the_same_rows_as_the_api() {
    let (Some(api), Some(fast), Some(online)) = tokio::join!(app(), app(), app()) else {
        return;
    };
    let before = definitions(&fast).await;
    let body = json!({ "comment": "first load", "entities": sample() });
    let (s, r) = api.post("/entities/batch", body).await;
    assert_eq!(s, StatusCode::OK, "{r}");

    let comment = Some("first load".to_owned());
    let mut options = Options {
        comment,
        ..Default::default()
    };
    let summary = import(&fast, &file(&sample()), &options).await.unwrap();
    assert_eq!(
        (summary.items, summary.properties, summary.schemas),
        (4, 2, 1)
    );
    assert_eq!(summary.created_properties.len(), 6, "{summary:?}");
    options.online = true;
    import(&online, &file(&sample()), &options).await.unwrap();

    let expected = rows(&api).await;
    for app in [&fast, &online] {
        for (expected, found) in expected.iter().zip(rows(app).await) {
            assert_eq!(*expected, found);
        }
        // Every constraint and index is back.
        assert_eq!(definitions(app).await, before);
        // The API goes on where the import stopped, and knows its properties.
        let next = json!({ "kind": "item", "labels": { "en": "next" }, "statements": { "instance_of": item("E2") } });
        let (s, r) = app.post("/entities", next).await;
        assert_eq!((s, &r["id"]), (StatusCode::CREATED, &json!("E5")), "{r}");
    }
    let (_, h) = fast.get("/entities/E1/history").await;
    assert!(h.to_string().contains("olobase import"), "{h}");
}

#[tokio::test]
async fn restores_an_export() {
    let (Some(from), Some(to)) = tokio::join!(app(), app()) else {
        return;
    };
    let (s, _) = from
        .post("/entities/batch", json!({ "entities": sample() }))
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, export) = from.get_text("/entities/export").await;
    import(&to, &raw(&export), &Options::default())
        .await
        .unwrap();
    // Statement IDs included. The running server hears of the new properties,
    // and so of their keys, a moment later.
    let mut again = String::new();
    for _ in 0..50 {
        again = to.get_text("/entities/export").await.1;
        if again == export {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(export, again);
    let (_, r) = to
        .post(
            "/entities",
            json!({ "kind": "item", "labels": { "en": "new" } }),
        )
        .await;
    assert_eq!(r["id"], "E5");

    // Once more: the IDs are taken.
    let found = problems(&to, &raw(&export)).await;
    assert_eq!(found[0], (1, "id".into(), "id_exists"));
    assert_eq!(found.len(), export.lines().count());
}

#[tokio::test]
async fn adds_to_what_is_there() {
    let Some(app) = app().await else { return };
    app.seed().await; // P1 instance_of, E1 human
    let twin =
        json!({ "kind": "item", "labels": { "en": "Ada" }, "descriptions": { "en": "Countess" } });
    let (s, _) = app.post("/entities", twin.clone()).await;
    assert_eq!(s, StatusCode::CREATED);
    let line = |id: &str, target: &str| {
        json!({ "id": id, "kind": "item", "labels": { "en": id.replace("_:", "") },
                "statements": { "instance_of": item(target) } })
    };

    // Existing entities can be linked to; blank lines do not count.
    let text = format!("{}\n\n{}\n", line("_:a", "E1"), line("E70", "_:a"));
    let f = raw(&text);
    let dry = Options {
        dry_run: true,
        ..Default::default()
    };
    import(&app, &f, &dry).await.unwrap();
    let (s, _) = app.get("/entities/E70").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let online = Options {
        online: true,
        ..Default::default()
    };
    import(&app, &f, &online).await.unwrap();
    let (_, e) = app.get("/entities/E70").await;
    assert_eq!(e["statements"]["instance_of"][0]["value"]["value"], "E71");

    // What the database has counts, too.
    let label = json!({ "kind": "property", "datatype": "item", "key": "is_a", "labels": { "en": "Instance of" } });
    let key = json!({ "kind": "property", "datatype": "item", "key": "instance_of", "labels": { "en": "x" } });
    let (s, _) = app
        .http
        .delete(format!("{}/entities/E70?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .map(|r| (r.status(), ()))
        .unwrap();
    assert_eq!(s, StatusCode::OK);
    let f = file(&[twin, label, key, line("_:a", "E70"), line("_:b", "E99")]);
    assert_eq!(
        problems(&app, &f).await,
        [
            (1, "labels.en".into(), "label_description_not_unique"),
            (2, "labels.en".into(), "property_label_not_unique"),
            (3, "key".into(), "key_not_unique"),
            (
                4,
                "statements.instance_of[0].value".into(),
                "entity_not_found"
            ),
            (
                5,
                "statements.instance_of[0].value".into(),
                "entity_not_found"
            ),
        ]
    );
}

#[tokio::test]
async fn reports_every_problem_and_writes_nothing() {
    let Some(app) = app().await else { return };
    let before = rows(&app).await;

    // Found while reading the names.
    let f = raw(concat!(
        "{\"kind\":\"item\"\n",
        "{\"kind\":\"thing\"}\n",
        "{\"id\":\"P1\",\"kind\":\"item\"}\n",
        "{\"id\":\"_:\",\"kind\":\"item\"}\n",
        "{\"id\":\"_:a\",\"kind\":\"item\"}\n",
        "{\"id\":\"_:a\",\"kind\":\"item\"}\n",
        "{\"id\":\"E4\",\"kind\":\"item\"}\n",
        "{\"id\":\"E4\",\"kind\":\"item\"}\n",
        "{\"id\":\"E9999999999999999\",\"kind\":\"item\"}\n",
    ));
    let codes: Vec<_> = problems(&app, &f)
        .await
        .into_iter()
        .map(|p| (p.0, p.2))
        .collect();
    assert_eq!(
        codes,
        [
            (1, "invalid_json"),
            (2, "invalid_document"),
            (3, "invalid_id"),
            (4, "invalid_id"),
            (6, "duplicate_id"),
            (8, "duplicate_id"),
            (9, "invalid_id"),
        ]
    );
    // A key without a datatype.
    let f = file(&[
        json!({ "kind": "item", "statements": { "born": [{ "value": { "type": "somevalue" } }] } }),
    ]);
    assert_eq!(
        problems(&app, &f).await,
        [(1, "statements.born".into(), "unknown_datatype")]
    );

    // Found in the documents.
    let id = "6f1c1a52-6b0a-4a3c-9a53-0a4a5a8f1a11";
    let with_id = |entity: Value| {
        let mut e = json!({ "kind": "item", "statements": { "note": [
            { "id": id, "value": { "type": "string", "value": "x" } }] } });
        if !entity.is_null() {
            e["id"] = entity;
        }
        e
    };
    let twin = json!({ "kind": "item", "labels": { "tr": "IŞIK" }, "descriptions": { "tr": "a" } });
    let twin2 =
        json!({ "kind": "item", "labels": { "tr": "ışık" }, "descriptions": { "tr": "A" } });
    let property = json!({ "kind": "property", "datatype": "string", "labels": { "en": "Same" } });
    let f = file(&[
        json!({ "kind": "item", "lables": {} }),
        json!({ "kind": "item", "statements": { "note": item("_:nobody") } }),
        json!({ "kind": "item", "statements": { "note": [{ "value": { "type": "string", "value": "a\u{0}b" } }] } }),
        twin,
        twin2,
        property.clone(),
        property,
        with_id(json!("E10")),
        with_id(json!("E11")),
        with_id(Value::Null),
        json!({ "kind": "property", "datatype": "string", "key": "note", "labels": { "en": " Note" } }),
    ]);
    assert_eq!(
        problems(&app, &f).await,
        [
            (1, "".into(), "invalid_document"),
            (2, "statements.note[0].value".into(), "unknown_local_id"),
            (3, "statements.note[0].value".into(), "control_character"),
            (5, "labels".into(), "label_description_not_unique"),
            (7, "labels.en".into(), "property_label_not_unique"),
            (9, "statements".into(), "duplicate_statement_id"),
            (10, "statements.note[0].id".into(), "unknown_statement_id"),
            (11, "labels.en".into(), "surrounding_whitespace"),
        ]
    );
    assert_eq!(rows(&app).await, before);
    // And no ID was used up.
    let (_, r) = app
        .post(
            "/entities",
            json!({ "kind": "item", "labels": { "en": "first" } }),
        )
        .await;
    assert_eq!(r["id"], "E1");
}
