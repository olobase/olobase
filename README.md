
# olobase

A self-hosted knowledge graph server inspired by Wikibase: structured,
multilingual, sourced data with full revision history, a REST API and SPARQL.
Built with Rust on PostgreSQL and QLever.

Olobase is headless, like a database: it serves data over HTTP and leaves the
user interface to clients. [Olobase Panel](https://github.com/olobase/olobase-panel)
is a wiki-like control panel built on the public API.

**[Live demo](https://demo.olobase.org)**: composers, their works and the places
where these were first performed. Browse and run SPARQL queries without an
account; to edit, sign in with GitHub, Google or ORCID. The sample data is put
back every night.
Its API is at <https://demo-api.olobase.org>.

## What you get

- **Wikibase-style data model:** items, properties and schemas; statements with
  qualifiers, references and ranks; "some value" and "no value"; labels,
  descriptions and aliases in any BCP 47 language.
- **Validation on every write:** values are checked against the property's
  datatype, links must point to existing entities, and every problem is
  reported at once with its path in the document. Schemas describe what items
  of a type are expected to have and produce warnings, never refusals.
- **Revisions, like a wiki:** every change is a revision with author and
  summary. Compare any two revisions, revert, and restore deleted entities.
  Concurrent edits are merged; 409 only if they change the same part.
- **SPARQL 1.1** through QLever, kept in sync from PostgreSQL by an outbox
  worker. The index can always be rebuilt from PostgreSQL.
- **RDF out of the box:** each entity as Turtle, N-Triples, RDF/XML or JSON-LD,
  with its own vocabulary and standard terms (`rdfs:label`, `skos:altLabel`,
  `schema:description`).
- **Search** in labels, aliases and values, multilingual (Turkish `I/ı`
  included), with filters, counts and "did you mean". It runs on PostgreSQL;
  for millions of entities, choose QLever (experimental) or OpenSearch.
- **Made for large data:** up to 10,000 entities per batch request, streamed
  exports and SPARQL results, and `olobase import`, which loaded 4 million
  entities in under 5 minutes on a laptop.
- **Help with SPARQL from a language model** (optional): Claude, ChatGPT,
  Gemini, or a model you run yourself.
- **Sign-in** through Google, ORCID, GitHub or any OpenID Connect provider;
  API keys for scripts; an OpenAPI description at `/openapi.json`.
- **Wikidata interoperability** through mapping: external IDs and
  `owl:sameAs`, with a data model that maps to Wikibase without loss.
- **Simple operations:** one binary plus PostgreSQL and QLever in Docker
  Compose, a setup wizard, and a built-in admin login with lockout protection.

## Quick start

Requirements: Docker with the Compose plugin.

```sh
git clone https://github.com/olobase/olobase.git
cd olobase
./setup.sh
```

The wizard asks for the port, the public address, languages, the control
panel, the search engine and an admin password, generates the secrets into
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
without `TEST_DATABASE_URL` they are skipped; the top of
`crates/olobase-server/tests/search.rs` names the variables for testing the
other search engines):

```sh
TEST_DATABASE_URL=postgres://olobase:olobase@127.0.0.1:55432/postgres cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Layout:

| Path | |
|---|---|
| `crates/olobase-core` | Data model, validation and RDF. Pure and synchronous: no I/O, no web or database crates. |
| `crates/olobase-server` | HTTP API (axum), PostgreSQL store (sqlx), search engines, bulk import, QLever client and sync worker. |
| `migrations/` | Database migrations, applied at start. |
| `deploy/` | Docker Compose file. |
| `evals/sparql/` | Questions with known answers: how well does a language model write SPARQL? |
| `setup.sh` | Setup wizard. |

## Documentation

The user guide and the API reference are at
[docs.olobase.org](https://docs.olobase.org/)
(source: [olobase-docs](https://github.com/olobase/olobase-docs)).

## Status

Olobase is in early development: the API and the RDF vocabulary may still
change. v0.1 (headless core), v0.2 (control panel), v0.3 (search at scale,
performance, help with SPARQL) and v0.4 (schemas, help on every page) are
released. v0.5 is about working together: shared queries and roles. The
[release notes](https://docs.olobase.org/guide/release-notes)
list what changed.

## License

Copyright 2026 Ersin Güvenç. Licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE).

## AI usage

Olobase is developed with the assistance of Claude (Anthropic). The project
maintainers make the architectural decisions and are responsible for the code.
