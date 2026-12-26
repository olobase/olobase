
# olobase

A self-hosted knowledge graph server inspired by Wikibase: structured,
multilingual, sourced data with full revision history, a REST API and SPARQL.
Built with Rust on PostgreSQL and QLever.

Olobase is headless, like a database: it serves data over HTTP and leaves the
user interface to clients. [Olobase Panel](https://github.com/olobase/olobase-panel)
is a small, wiki-like control panel built on the public API.

## What you get (v0.1)

- **Wikibase-style data model:** items, properties and schemas; statements with
  qualifiers, references and ranks; "some value" and "no value"; labels,
  descriptions and aliases in any BCP 47 language.
- **Validation on every write:** values are checked against the property's
  datatype, links must point to existing entities, and every problem is
  reported at once with its path in the document. Schemas describe what items
  of a type are expected to have and produce warnings, never refusals.
- **Revisions, like a wiki:** every change is a revision with author and
  summary; updates use optimistic locking (`base_rev`, 409 on conflict);
  deleted entities can be restored.
- **SPARQL 1.1** through QLever, kept in sync from PostgreSQL by an outbox
  worker. The index can always be rebuilt from PostgreSQL.
- **RDF out of the box:** each entity as Turtle, N-Triples, RDF/XML or JSON-LD,
  with its own vocabulary and standard terms (`rdfs:label`, `skos:altLabel`,
  `schema:description`).
- **Search, listing and recent changes** for clients, multilingual and
  Unicode-aware (Turkish `I/ı` included).
- **Wikidata interoperability** through mapping: external IDs and
  `owl:sameAs`, with a data model that maps to Wikibase without loss.
- **Simple operations:** one binary plus PostgreSQL and QLever in Docker
  Compose, a setup wizard, a built-in admin login with lockout protection, and
  static tokens for scripts.

## Quick start

Requirements: Docker with the Compose plugin.

```sh
git clone https://github.com/olobase/olobase.git
cd olobase
./setup.sh
```

The wizard asks for the port, the public address, languages, an admin
password and whether to install the control panel, generates the secrets into
`deploy/.env` and starts everything (API on port 8080, panel on 8081 by
default).
Afterwards:

```sh
curl http://localhost:8080/health
```

Create an entity (sign in first, or use a static token):

```sh
TOKEN=$(curl -s -X POST http://localhost:8080/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username": "admin", "password": "…"}' | jq -r .token)

curl -s -X POST http://localhost:8080/entities \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"kind": "item", "labels": {"en": "Ada Lovelace"}}'
```

A few seconds later it is in SPARQL:

```sh
curl -s http://localhost:8080/sparql \
  --data-urlencode 'query=SELECT ?s ?label WHERE { ?s <http://www.w3.org/2000/01/rdf-schema#label> ?label }'
```

## Development

Requirements: Rust (stable, edition 2024) and Docker for PostgreSQL and QLever.

```sh
docker compose -f deploy/docker-compose.yml up -d postgres qlever
DATABASE_URL=postgres://olobase:olobase@127.0.0.1:55432/olobase \
OLOBASE_QLEVER_URL=http://127.0.0.1:7019 \
OLOBASE_QLEVER_TOKEN=dev-qlever-token-change-me \
OLOBASE_TOKENS=alice=alice-token-0123456789 \
cargo run -p olobase-server
```

Tests (the API and sync tests need a PostgreSQL to create scratch databases in;
without `TEST_DATABASE_URL` they are skipped):

```sh
TEST_DATABASE_URL=postgres://olobase:olobase@127.0.0.1:55432/postgres cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Layout:

| Path | |
|---|---|
| `crates/olobase-core` | Data model, validation and RDF. Pure and synchronous: no I/O, no web or database crates. |
| `crates/olobase-server` | HTTP API (axum), PostgreSQL store (sqlx), QLever client and sync worker. |
| `migrations/` | Database migrations, applied at start. |
| `deploy/` | Docker Compose file. |
| `evals/sparql/` | Questions with known answers: how well does a language model write SPARQL? |
| `setup.sh` | Setup wizard. |

## Documentation

The user guide and API reference live in
[olobase-docs](https://github.com/olobase/olobase-docs).

## Status

v0.1 (headless core) is complete. Next: v0.2 (panel: diffs, revert, merge,
schema-driven forms, OpenID Connect, an advanced SPARQL editor), then v0.3
(search at scale with OpenSearch, performance).

## License

Copyright 2026 Ersin Güvenç. Licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE).
