//! Search conformance: the behaviour every search engine must share.
//!
//! The tests go through `GET /search`, so the same suite runs against each
//! engine: `postgres::…` needs `TEST_DATABASE_URL` (see `common`),
//! `opensearch::…` also `TEST_OPENSEARCH_URL` (and `TEST_OPENSEARCH_KEY`,
//! `user:password`), `qlever::…` also `TEST_QLEVER_SEARCH_URL` and
//! `TEST_QLEVER_SEARCH_KEY`; tests without their variables are skipped.
//!
//! Shared: word and word-prefix matches, the ranking groups, language-aware
//! case, exact ID / key matches first, filters, pages, following edits and
//! deletions. Not shared: matches inside a word (`0%` in `100%`: PostgreSQL
//! and OpenSearch), typos (OpenSearch), accents ignored
//! (PostgreSQL and QLever).

mod common;

use std::time::{Duration, Instant};

use common::*;
use olobase_server::config::SearchConfig;
use reqwest::StatusCode;
use serde_json::{Value, json};

/// The suite once per engine: `postgres::name`, `opensearch::name`,
/// `qlever::name`.
macro_rules! conformance {
    ($($name:ident),* $(,)?) => {
        mod postgres {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    if let Some(app) = super::app().await {
                        super::$name(app).await;
                    }
                }
            )*
        }
        mod opensearch {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    if let Some(app) = super::app_opensearch().await {
                        super::$name(app).await;
                    }
                }
            )*
        }
        mod qlever {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    if let Some(app) = super::app_qlever_search().await {
                        super::$name(app).await;
                    }
                }
            )*
        }
    };
}

conformance!(
    ranking_and_language_aware_case,
    ids_and_keys_come_first_and_once,
    type_filter,
    edits_and_deletes_are_followed,
    totals_and_facets,
    statement_values,
    bad_requests,
);

/// Waits until the engine has seen every write: external engines index
/// asynchronously, PostgreSQL search is up to date at once.
async fn settle(app: &App) {
    if app.search == SearchConfig::Postgres {
        return;
    }
    let start = Instant::now();
    loop {
        let (_, h) = app.get("/health").await;
        if h["search"]["lag"] == 0 {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "search index lags: {h}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn ids(b: &Value) -> Vec<String> {
    b["results"]
        .as_array()
        .unwrap_or_else(|| panic!("no results: {b}"))
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn create(app: &App, doc: Value) -> String {
    let (s, b) = app.post("/entities", doc).await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    b["id"].as_str().unwrap().to_owned()
}

async fn search(app: &App, query: &str) -> Value {
    let (s, b) = app.get(&format!("/search?{query}")).await;
    assert_eq!(s, StatusCode::OK, "{query}: {b}");
    b
}

async fn ranking_and_language_aware_case(app: App) {
    app.seed().await; // P1 instance_of ("instance of" / "örneği"), E1 human / insan
    for doc in [
        json!({"kind":"item","labels":{"tr":"İstanbul"},"descriptions":{"tr":"şehir"}}), // E2
        json!({"kind":"item","labels":{"en":"Istanbul University"}}),                    // E3
        json!({"kind":"item","labels":{"en":"Constantinople"},"aliases":{"en":["Old Istanbul"]}}), // E4
        json!({"kind":"item","labels":{"en":"100% juice"}}), // E5
    ] {
        create(&app, doc).await;
    }
    settle(&app).await;

    // Turkish casing: "istanbul" finds "İstanbul"; exact before prefix
    // before alias-contains.
    let b = search(&app, "q=istanbul&lang=tr").await;
    assert_eq!(ids(&b), ["E2", "E3", "E4"]);
    assert_eq!(
        b["results"][0]["match"],
        json!({ "type": "label", "lang": "tr", "text": "İstanbul" })
    );
    assert_eq!(
        b["results"][0]["description"],
        json!({ "lang": "tr", "value": "şehir" })
    );
    assert_eq!(b["results"][2]["match"]["type"], "alias");
    assert_eq!(b["results"][2]["label"]["value"], "Constantinople");
    let b = search(&app, "q=İSTANBUL&lang=tr").await;
    assert_eq!(ids(&b)[0], "E2");

    // Kind filter; special characters are literal.
    assert_eq!(ids(&search(&app, "q=örn&kind=property").await), ["P1"]);
    assert!(ids(&search(&app, "q=hum&kind=property").await).is_empty());
    // `_` is not a wildcard: no label or alias contains it (keys match exactly).
    let b = search(&app, "q=_&facets=kind").await;
    assert!(ids(&b).is_empty());
    assert_eq!(b["total"]["value"], 0, "{b}");
    assert_eq!(b["facets"]["kind"], json!([]));

    // Pages.
    let b = search(&app, "q=istanbul&limit=2").await;
    assert_eq!(b["next_offset"], 2);
    let b = search(&app, "q=istanbul&limit=2&offset=2").await;
    assert_eq!(ids(&b), ["E4"]);
    assert_eq!(b["next_offset"], Value::Null);
}

/// String, external-id and text values are found after labels and aliases,
/// with the property; deprecated values are not.
async fn statement_values(app: App) {
    app.seed().await; // P1, E1
    for doc in [
        json!({"kind":"property","datatype":"external_id","labels":{"en":"Wikidata ID"}}), // P2
        json!({"kind":"property","datatype":"string","labels":{"en":"inventory code"}}),   // P3
        json!({"kind":"property","datatype":"text","labels":{"en":"motto"}}),              // P4
    ] {
        create(&app, doc).await;
    }
    let museum = create(&app, json!({"kind":"item","labels":{"en":"Q1234 museum"}})).await;
    let ada = create(
        &app,
        json!({"kind":"item","labels":{"en":"Ada"},"statements":{
            "P2":[{"value":{"type":"external_id","value":"Q1234"}}],
            "P3":[{"value":{"type":"string","value":"ABC-123"}},
                  {"value":{"type":"string","value":"ZZOLD-9"},"rank":"deprecated"}],
            "P4":[{"value":{"type":"text","text":"IRMAK Suyu","lang":"tr"}}]
        }}),
    )
    .await;
    settle(&app).await;

    // A label that starts with the text comes before an equal value.
    let b = search(&app, "q=Q1234").await;
    assert_eq!(ids(&b), [museum.as_str(), ada.as_str()], "{b}");
    assert_eq!(
        b["results"][1]["match"],
        json!({"type":"value","text":"Q1234","property":"P2",
               "property_label":{"lang":"en","value":"Wikidata ID"}})
    );
    assert_eq!(b["results"][1]["label"]["value"], "Ada");
    assert_eq!(b["total"]["value"], 2, "{b}");

    // Word prefix of a value; texts folded for their language.
    let b = search(&app, "q=abc").await;
    assert_eq!(ids(&b), [ada.as_str()], "{b}");
    assert_eq!(b["results"][0]["match"]["property"], "P3");
    let b = search(&app, "q=ırmak&lang=tr").await;
    assert_eq!(ids(&b), [ada.as_str()], "{b}");
    assert_eq!(b["results"][0]["match"]["lang"], "tr");

    // Deprecated values are not searched.
    assert!(ids(&search(&app, "q=zzold").await).is_empty());

    // A removed value is no longer found.
    let (s, b) = app
        .put(
            &format!("/entities/{ada}"),
            json!({"base_rev":1,"kind":"item","labels":{"en":"Ada"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    settle(&app).await;
    assert!(ids(&search(&app, "q=abc").await).is_empty());
    assert_eq!(ids(&search(&app, "q=Q1234").await), [museum.as_str()]);
}

async fn ids_and_keys_come_first_and_once(app: App) {
    app.seed().await; // P1 instance_of, E1 human
    // A property whose key and label are both "city", an item with the same
    // label, and one that starts with it.
    let p = create(
        &app,
        json!({"kind":"property","datatype":"string","key":"city","labels":{"en":"city"}}),
    )
    .await;
    let city = create(&app, json!({"kind":"item","labels":{"en":"city"}})).await;
    let hall = create(&app, json!({"kind":"item","labels":{"en":"city hall"}})).await;
    settle(&app).await;

    let b = search(&app, "q=city").await;
    assert_eq!(ids(&b), [p.as_str(), city.as_str(), hall.as_str()]);
    assert_eq!(b["results"][0]["match"]["type"], "key");
    // Pages across the boundary between exact and text matches.
    let b = search(&app, "q=city&limit=1").await;
    assert_eq!(
        (ids(&b), b["next_offset"].clone()),
        (vec![p.clone()], json!(1))
    );
    let b = search(&app, "q=city&limit=1&offset=1").await;
    assert_eq!(ids(&b), [city.as_str()]);
    let b = search(&app, "q=city&limit=2&offset=1").await;
    assert_eq!(ids(&b), [city.as_str(), hall.as_str()]);
    let b = search(&app, "q=city&limit=5&offset=2").await;
    assert_eq!(ids(&b), [hall.as_str()]);
    assert_eq!(b["next_offset"], Value::Null);
    // Filters apply to exact matches too.
    assert_eq!(
        ids(&search(&app, "q=city&kind=item").await),
        [city.as_str(), hall.as_str()]
    );

    // An entity ID; "instance_of" as a key.
    let b = search(&app, &format!("q={hall}")).await;
    assert_eq!(ids(&b), [hall.as_str()]);
    assert_eq!(
        b["results"][0]["match"],
        json!({ "type": "id", "text": hall })
    );
    let b = search(&app, "q=instance_of").await;
    assert_eq!(ids(&b), ["P1"]);
    assert_eq!(b["results"][0]["match"]["type"], "key");
}

async fn type_filter(app: App) {
    app.seed().await; // P1 instance_of, E1 human
    let city = create(&app, json!({"kind":"item","labels":{"en":"city"}})).await;
    for (label, ty, rank) in [
        ("Ada Lovelace", "E1", "normal"),
        ("Adana", city.as_str(), "normal"),
        ("Adapazarı", city.as_str(), "deprecated"),
    ] {
        create(
            &app,
            json!({"kind":"item","labels":{"en":label},
                "statements":{"instance_of":[{"value":{"type":"item","value":ty},"rank":rank}]}}),
        )
        .await;
    }
    settle(&app).await;
    let labels = |b: &Value| -> Vec<String> {
        b["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["label"]["value"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(labels(&search(&app, "q=ada").await).len(), 3);
    // A deprecated type does not count.
    assert_eq!(
        labels(&search(&app, &format!("q=ada&type={city}")).await),
        ["Adana"]
    );
    let b = search(&app, &format!("q=ada&type=E1,{city}")).await;
    assert_eq!(labels(&b), ["Adana", "Ada Lovelace"]);
    let (s, _) = app.get("/search?q=ada&type=P1").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

async fn edits_and_deletes_are_followed(app: App) {
    let e = create(&app, json!({"kind":"item","labels":{"en":"Smyrna"}})).await;
    let other = create(&app, json!({"kind":"item","labels":{"en":"Smyrna Bay"}})).await;
    settle(&app).await;
    assert_eq!(
        ids(&search(&app, "q=smyrna").await),
        [e.as_str(), other.as_str()]
    );

    // Renamed: found by the new label and the new alias, not the old label.
    let (s, b) = app
        .put(
            &format!("/entities/{e}"),
            json!({"base_rev":1,"kind":"item","labels":{"en":"Izmir"},"aliases":{"en":["Smyrna (old name)"]}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    settle(&app).await;
    assert_eq!(ids(&search(&app, "q=izmir").await), [e.as_str()]);
    let b = search(&app, "q=smyrna").await;
    assert_eq!(ids(&b), [other.as_str(), e.as_str()]);
    assert_eq!(b["results"][1]["match"]["type"], "alias");

    // Deleted: gone, also by ID; restored: back.
    let r = app
        .http
        .delete(format!("{}/entities/{other}?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    settle(&app).await;
    assert_eq!(ids(&search(&app, "q=smyrna").await), [e.as_str()]);
    assert!(ids(&search(&app, &format!("q={other}")).await).is_empty());
    let r = app
        .http
        .post(format!("{}/entities/{other}/restore?base_rev=2", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    settle(&app).await;
    assert_eq!(
        ids(&search(&app, "q=smyrna").await),
        [other.as_str(), e.as_str()]
    );
}

async fn totals_and_facets(app: App) {
    app.seed().await; // P1 instance_of, E1 human
    let city = create(&app, json!({"kind":"item","labels":{"en":"city"}})).await;
    // Found by its key (the exact path) and counted with the text matches.
    let p = create(
        &app,
        json!({"kind":"property","datatype":"string","key":"ada","labels":{"en":"ADA number"}}),
    )
    .await;
    for (label, ty, rank) in [
        ("Ada Lovelace", "E1", "normal"),
        ("Adana", city.as_str(), "normal"),
        ("Adapazarı", city.as_str(), "deprecated"),
    ] {
        create(
            &app,
            json!({"kind":"item","labels":{"en":label},
                "statements":{"instance_of":[{"value":{"type":"item","value":ty},"rank":rank}]}}),
        )
        .await;
    }
    settle(&app).await;

    let b = search(&app, "q=ada&facets=kind,type").await;
    assert_eq!(ids(&b)[0], p);
    assert_eq!(b["total"]["value"], 4, "{b}");
    assert!(b["total"]["exact"].is_boolean());
    assert_eq!(
        b["facets"]["kind"],
        json!([{ "value": "item", "count": 3 }, { "value": "property", "count": 1 }])
    );
    // The deprecated type does not count; most frequent, then by ID.
    assert_eq!(
        b["facets"]["type"],
        json!([
            { "id": "E1", "count": 1, "label": { "lang": "en", "value": "human" } },
            { "id": city, "count": 1, "label": { "lang": "en", "value": "city" } },
        ])
    );

    // Counts follow the filters, and the page size does not change them.
    let b = search(&app, "q=ada&kind=item&facets=kind&limit=1").await;
    assert_eq!(b["total"]["value"], 3);
    assert_eq!(
        b["facets"]["kind"],
        json!([{ "value": "item", "count": 3 }])
    );
    assert!(b["facets"].get("type").is_none());
    let b = search(&app, &format!("q=ada&type={city}&facets=type")).await;
    assert_eq!(b["total"]["value"], 1);
    assert_eq!(b["facets"]["type"][0]["id"], city);
    // A page that only holds the exact match still counts everything.
    let b = search(&app, "q=ada&limit=1").await;
    assert_eq!(
        (ids(&b), b["total"]["value"].clone()),
        (vec![p.clone()], json!(4))
    );
    // No facets unless asked.
    assert!(b.get("facets").is_none());
    let (s, _) = app.get("/search?q=ada&facets=color").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

async fn bad_requests(app: App) {
    for bad in ["", "q=", "q=x&limit=101", "q=x&offset=-1", "q=x&kind=thing"] {
        let (s, _) = app.get(&format!("/search?{bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
    }
    let long = "x".repeat(251);
    let (s, _) = app.get(&format!("/search?q={long}")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

/// PostgreSQL and OpenSearch also match inside words, with `%`, `_`, `*`
/// and `?` taken literally.
async fn matches_inside_words(app: App) {
    let e = create(&app, json!({"kind":"item","labels":{"en":"100% juice"}})).await;
    let s = create(&app, json!({"kind":"item","labels":{"en":"snake_case?"}})).await;
    create(&app, json!({"kind":"item","labels":{"en":"plain"}})).await;
    settle(&app).await;
    assert_eq!(ids(&search(&app, "q=0%25").await), [e.as_str()]); // "0%"
    assert_eq!(ids(&search(&app, "q=uic").await), [e.as_str()]);
    assert_eq!(ids(&search(&app, "q=e_c").await), [s.as_str()]);
    assert_eq!(ids(&search(&app, "q=e%3F").await), [s.as_str()]); // "e?"
    assert!(ids(&search(&app, "q=%2A").await).is_empty()); // "*"
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_matches_inside_words() {
    if let Some(app) = app().await {
        matches_inside_words(app).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opensearch_matches_inside_words() {
    if let Some(app) = app_opensearch().await {
        matches_inside_words(app).await;
    }
}

/// Typos are found after every real match.
async fn tolerates_typos(app: App) {
    let c = create(
        &app,
        json!({"kind":"item","labels":{"en":"Istanbul"},"aliases":{"en":["Constantinople"]}}),
    )
    .await;
    let p = create(
        &app,
        json!({"kind":"item","labels":{"en":"Constantinopel Street"}}),
    )
    .await;
    settle(&app).await;
    let b = search(&app, "q=constantinopel").await;
    assert_eq!(ids(&b), [p.as_str(), c.as_str()]);
    // The alias that matched, not the first label.
    assert_eq!(
        b["results"][1]["match"],
        json!({ "type": "alias", "lang": "en", "text": "Constantinople" })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opensearch_tolerates_typos() {
    if let Some(app) = app_opensearch().await {
        tolerates_typos(app).await;
    }
}

/// `olobase search status|create|reindex|drop`: the same for every engine.
/// The test's server and its search worker keep running meanwhile, so only
/// the end state is checked.
async fn index_commands(app: App) {
    use olobase_server::search_sync;
    app.seed().await; // two entities
    for label in ["Smyrna", "Izmir", "Ankara"] {
        create(&app, json!({"kind":"item","labels":{"en":label}})).await;
    }
    settle(&app).await;
    let pool = sqlx::PgPool::connect(&app.db_url).await.unwrap();
    let (_, indexer) =
        olobase_server::search_engine_for(&pool, &app.search, Duration::from_secs(30));
    let indexer = indexer.expect("an external engine");
    let indexer = indexer.as_ref();

    let s = search_sync::status(&pool, indexer).await.unwrap();
    assert_eq!((s.documents, s.entities, s.lag), (Some(5), 5, Some(0)));

    search_sync::drop(&pool, indexer).await.unwrap();
    search_sync::create(&pool, indexer).await.unwrap();
    let mut applied = 0;
    search_sync::reindex(&pool, indexer, "instance_of", |n| applied += n)
        .await
        .unwrap();
    let s = search_sync::status(&pool, indexer).await.unwrap();
    assert_eq!(
        (s.documents, s.lag),
        (Some(5), Some(0)),
        "applied {applied}"
    );
    assert_eq!(ids(&search(&app, "q=izmir").await).len(), 1);

    // Single entities, whatever the worker's position: indexed again,
    // deleted ones removed, unknown IDs reported.
    indexer.reset().await.unwrap(); // empty; the worker's position stays
    let r = app
        .http
        .delete(format!("{}/entities/E4?base_rev=1", app.url)) // Ankara
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    settle(&app).await;
    let id = |s: &str| s.parse::<olobase_core::EntityId>().unwrap();
    let r = search_sync::index_entities(
        &pool,
        indexer,
        "instance_of",
        &[id("E3"), id("E4"), id("E99")],
    )
    .await
    .unwrap();
    assert_eq!(
        (r.upserted, r.removed, r.unknown),
        (vec![id("E3")], vec![id("E4")], vec![id("E99")])
    );
    let s = search_sync::status(&pool, indexer).await.unwrap();
    assert_eq!(s.documents, Some(1));
    assert_eq!(ids(&search(&app, "q=izmir").await), ["E3"]);

    // The dump for the engine's own loader, if it has one: loaded into an
    // empty instance it is a complete index at the position it names.
    let mut dump = Vec::new();
    let seq = search_sync::dump(&pool, indexer, "instance_of", &mut dump)
        .await
        .unwrap();
    let SearchConfig::Qlever { url, key, .. } = &app.search else {
        assert_eq!((seq, dump.len()), (None, 0));
        return;
    };
    assert_eq!(seq, Some(6)); // five created, one deleted
    let dump = String::from_utf8(dump).unwrap();
    indexer.drop_index().await.unwrap();
    olobase_server::qlever::Qlever::new(url, Some(key.clone()), Duration::from_secs(30))
        .update(&format!("INSERT DATA {{ {dump} }}"))
        .await
        .unwrap();
    search_sync::set_position(&pool, indexer, 6).await.unwrap();
    indexer.prepare().await.unwrap(); // the version is right: nothing is reset
    let s = search_sync::status(&pool, indexer).await.unwrap();
    assert_eq!((s.documents, s.lag), (Some(4), Some(0)));
    assert_eq!(ids(&search(&app, "q=smyrna").await), ["E2"]);
    pool.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opensearch_index_commands() {
    if let Some(app) = app_opensearch().await {
        index_commands(app).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qlever_index_commands() {
    if let Some(app) = app_qlever_search().await {
        index_commands(app).await;
    }
}

/// Accents may be left out or added; within a group the exact spelling
/// comes first.
async fn ignores_accents(app: &App) {
    app.seed().await; // P1, E1
    create(
        app,
        json!({"kind":"property","datatype":"string","labels":{"en":"motto"}}),
    )
    .await; // P2
    let plain = create(app, json!({"kind":"item","labels":{"en":"Guvenc"}})).await;
    let accents = create(app, json!({"kind":"item","labels":{"tr":"Güvenç"}})).await;
    let longer = create(app, json!({"kind":"item","labels":{"tr":"Güvenç Ailesi"}})).await;
    let street = create(app, json!({"kind":"item","labels":{"de":"Große Straße"}})).await;
    let hindi = create(app, json!({"kind":"item","labels":{"hi":"हिन्दी भाषा"}})).await;
    let quote = create(
        app,
        json!({"kind":"item","labels":{"en":"a \"b\\c\" d> . }"}}),
    )
    .await;
    let value = create(
        app,
        json!({"kind":"item","labels":{"en":"Ada"},
        "statements":{"P2":[{"value":{"type":"string","value":"Çok yaşa"}}]}}),
    )
    .await;
    settle(app).await;
    let q = async |q: &str| ids(&search(app, q).await);
    assert_eq!(q("q=guvenc").await, [&*plain, &*accents, &*longer]);
    assert_eq!(q("q=güvenç&lang=tr").await, [&*accents, &*plain, &*longer]);
    assert_eq!(q("q=strasse").await, [&*street]);
    assert_eq!(q("q=हिन्दी").await, [&*hindi]);
    assert_eq!(q("q=%22b%5Cc%22").await, [&*quote]);
    assert_eq!(q("q=cok yasa").await, [&*value]);
    let b = search(app, "q=guvenc&facets=kind").await;
    assert_eq!(b["total"]["value"], 3);
    assert_eq!(b["facets"]["kind"][0]["count"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qlever_ignores_accents() {
    if let Some(app) = app_qlever_search().await {
        ignores_accents(&app).await;
        // Words in any order.
        assert_eq!(ids(&search(&app, "q=ailesi guv").await).len(), 1);
    }
}

/// Also for texts written before the column existed: as the migration
/// leaves them, then the start-up job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_ignores_accents() {
    let Some(app) = app().await else { return };
    ignores_accents(&app).await;
    let pool = sqlx::PgPool::connect(&app.db_url).await.unwrap();
    for sql in [
        // More than one batch of the job.
        "INSERT INTO term (entity_id, entity_kind, lang, kind, value, norm)
         SELECT 'E1', 'item', 'tr', 'alias', 'ş' || i, 'ş' || i FROM generate_series(1, 25000) i",
        "UPDATE term SET fold = norm",
        "UPDATE search_value SET fold = norm",
        "INSERT INTO pending_job (name) VALUES ('search_fold')",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    assert_eq!(ids(&search(&app, "q=guvenc").await).len(), 1);
    assert!(ids(&search(&app, "q=cok yasa").await).is_empty());
    olobase_server::store::run_pending_jobs(&pool)
        .await
        .unwrap();
    assert_eq!(ids(&search(&app, "q=guvenc").await).len(), 3);
    assert_eq!(ids(&search(&app, "q=cok yasa").await).len(), 1);
    let (left,): (i64,) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pending_job)
              + (SELECT count(*) FROM term WHERE norm LIKE 'ş%' AND fold = norm)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    pool.close().await;
}

/// "Did you mean": only when nothing is found, and only a text that finds
/// something with the same filters.
async fn did_you_mean(app: &App) {
    app.seed().await; // P1 "instance of" / "örneği", E1 human / insan
    for doc in [
        json!({"kind":"item","labels":{"tr":"İstanbul Üniversitesi"}}),
        json!({"kind":"item","labels":{"tr":"Güvenç"},"aliases":{"en":["Constantinople"]}}),
        json!({"kind":"item","labels":{"en":"Smyrna"}}),
    ] {
        create(app, doc).await;
    }
    settle(app).await;
    let suggestion = async |q: &str| search(app, q).await["suggestion"].clone();
    // The words arrive a moment after the write, by a worker.
    let start = Instant::now();
    while suggestion("q=smyrma").await != "smyrna" {
        assert!(start.elapsed() < Duration::from_secs(10), "no words");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Missing, swapped and wrong letters; accents as in the data.
    assert_eq!(suggestion("q=istnbul&lang=tr").await, "istanbul");
    assert_eq!(suggestion("q=guvnec").await, "güvenç");
    assert_eq!(suggestion("q=constantinipel").await, "constantinople");
    // Only the wrong word changes; the last one may be unfinished.
    assert_eq!(suggestion("q=istnbul üniv&lang=tr").await, "istanbul üniv");
    // Nothing close, short words, codes; results: no suggestion.
    for q in ["q=zzzzzz", "q=xq", "q=Q1234", "q=smyrna", "q=%25"] {
        assert_eq!(suggestion(q).await, Value::Null, "{q}");
    }
    // The filters apply: no property is called that.
    assert_eq!(suggestion("q=smyrma&kind=property").await, Value::Null);

    // A deleted entity's word is not suggested.
    let r = app
        .http
        .delete(format!("{}/entities/E4?base_rev=1", app.url))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    settle(app).await;
    assert_eq!(suggestion("q=smyrma").await, Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_did_you_mean() {
    if let Some(app) = app().await {
        did_you_mean(&app).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qlever_did_you_mean() {
    if let Some(app) = app_qlever_search().await {
        did_you_mean(&app).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qlever_completes_words() {
    let Some(app) = app_qlever_search().await else {
        return;
    };
    app.seed().await; // P1 "instance of" / "örneği", E1 human / insan
    for doc in [
        json!({"kind":"item","labels":{"tr":"Güneş Sistemi"}}),
        json!({"kind":"item","labels":{"tr":"Güneş"},"aliases":{"tr":["Güneş yıldızı"]}}),
        json!({"kind":"item","labels":{"tr":"Güvenç"}}),
        json!({"kind":"item","labels":{"en":"Gunesh"}}),
        json!({"kind":"item","labels":{"tr":"İstanbul Üniversitesi"},
               "statements":{"P1":[{"value":{"type":"item","value":"E1"}}]}}),
        json!({"kind":"item","labels":{"tr":"İstanbul Güneşi"}}),
    ] {
        create(&app, doc).await;
    }
    settle(&app).await;
    let get = async |q: &str| {
        let (s, b) = app.get(&format!("/search/complete?{q}")).await;
        assert_eq!(s, StatusCode::OK, "{q}: {b}");
        b["completions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["text"].as_str().unwrap().to_owned(),
                    c["count"].as_u64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let list = |l: &[(&str, u64)]| {
        l.iter()
            .map(|(t, n)| ((*t).to_owned(), *n))
            .collect::<Vec<_>>()
    };
    // Spelled as typed first, then by the number of entities (not of labels).
    let all = list(&[("güneş", 2), ("güneşi", 1), ("güvenç", 1), ("gunesh", 1)]);
    assert_eq!(get("q=gü&lang=tr").await, all);
    // Without accents.
    let plain = list(&[("gunesh", 1), ("güneş", 2), ("güneşi", 1), ("güvenç", 1)]);
    assert_eq!(get("q=GU").await, plain);
    assert_eq!(get("q=gu&limit=1").await, plain[..1]);
    // The words before it count, and stay as typed.
    assert_eq!(
        get("q=İstanbul g&lang=tr").await,
        list(&[("İstanbul güneşi", 1)])
    );
    // The word itself, a finished word, signs, nothing.
    for q in [
        "q=güvenç",
        "q=istanbul%20",
        "q=%25",
        "q=zzz",
        "q=istanbul ist",
    ] {
        assert_eq!(get(q).await, [], "{q}");
    }
    // Filters.
    assert_eq!(
        get("q=i&kind=property&lang=en").await,
        list(&[("instance", 1)])
    );
    assert_eq!(get("q=i&type=E1&lang=tr").await, list(&[("istanbul", 1)]));
    for q in ["", "?q=a&limit=51", "?q=a&type=P1", "?q=a&kind=x"] {
        let (s, _) = app.get(&format!("/search/complete{q}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}");
    }
}

/// Engines without completion answer with an empty list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_has_no_completions() {
    if let Some(app) = app().await {
        app.seed().await;
        let (s, b) = app.get("/search/complete?q=hum").await;
        assert_eq!((s, b), (StatusCode::OK, json!({ "completions": [] })));
    }
}

/// PostgreSQL stops a search that takes too long, and the connection can be
/// used again. A lock on `term` stands in for a slow query.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_search_is_stopped_at_its_time_limit() {
    use axum::response::IntoResponse;
    use olobase_server::search::{PgSearch, SearchIndex, SearchQuery};

    let Some(app) = app().await else { return };
    app.post(
        "/entities",
        json!({ "kind": "item", "labels": { "en": "Smyrna" } }),
    )
    .await;
    // One connection: the second search gets the one the first was stopped on.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&app.db_url)
        .await
        .unwrap();
    let engine = PgSearch {
        pool: pool.clone(),
        timeout: Duration::from_millis(500),
    };
    let query = SearchQuery {
        text: "smyrna".into(),
        kind: None,
        langs: vec!["en".parse().unwrap()],
        limit: 10,
        offset: 0,
        types: None,
        exclude: Vec::new(),
        type_property: None,
        facets: Vec::new(),
    };

    let other = sqlx::PgPool::connect(&app.db_url).await.unwrap();
    let mut lock = other.begin().await.unwrap();
    sqlx::query("LOCK TABLE term IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let start = Instant::now();
    let Err(err) = engine.search(&query).await else {
        panic!("the search must be stopped");
    };
    assert!(start.elapsed() < Duration::from_secs(5));
    let res = err.into_response();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(res.into_body(), 10_000).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "search_timeout");
    lock.rollback().await.unwrap();

    let found = engine.search(&query).await.unwrap();
    assert_eq!(found.hits.len(), 1);
    // The limit was for the search only, not for the connection.
    let limit: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(limit, "0");
    other.close().await;
    pool.close().await;
}
