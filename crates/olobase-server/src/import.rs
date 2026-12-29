//! `olobase import`: loads a file of entities with PostgreSQL `COPY`, for
//! first loads that are too large for the API.
//!
//! The file has one entity document per line, as `GET /entities/export`
//! writes them and `POST /entities/batch` takes them. All entities are new:
//! a line without `id` or with a local one (`_:ada`) gets a new ID, a line
//! with a real ID keeps it (to restore an export).
//!
//! The rules are those of every other write, and so is most of the code: the
//! same validation, revisions, derived rows and outbox. The file is read
//! three times, because a line may refer to later ones:
//!
//! 1. [`read_names`]: IDs, property keys, and what the file refers to.
//! 2. [`check`]: every document. Nothing is written if there is a problem.
//! 3. [`load`]: everything in one transaction.
//!
//! Documents are parsed and turned into rows on every processor core; they
//! are not kept in memory, only their IDs are.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, Write as _};
use std::sync::Arc;

use futures_util::TryStreamExt;
use olobase_core::lang::fold_accents;
use olobase_core::{
    Datatype, EntityDoc, EntityId, EntityKind, ItemId, PropertyId, Resolved, SchemaId,
    ValidationConfig, ValidationError, referenced_ids, search_values, validate,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{ConnectOptions, Connection, PgConnection, PgPool};

use crate::api;
use crate::batch::{LOCAL, replace_local_ids, suggest_keys, visit_entity_ids};
use crate::catalog::Catalog;
use crate::config::Config;
use crate::error::ApiError;
use crate::keys::{self, NewProperty, OnUnknown, Wanted, WrittenKeys};
use crate::store::{self, NewProperties};

/// Problems shown; the others are only counted.
const MAX_PROBLEMS: usize = 100;
/// Bytes of the file a core works on at a time.
const CHUNK: usize = 1024 * 1024;
/// IDs per query.
const IDS_PER_QUERY: usize = 10_000;
/// Larger IDs are refused: the server numbers new entities after them.
const MAX_ID: u64 = 1_000_000_000_000_000;
/// Until the load, new entities have numbers that no real one has.
const PLACEHOLDER: u64 = i64::MAX as u64 - 2_000_000_000_000;
/// Author of the revisions.
const ACTOR: (&str, &str) = ("command:import", "olobase import");
/// Tables that are loaded without their indexes when that is faster.
const TABLES: [&str; 6] = [
    "entity",
    "revision",
    "term",
    "entity_link",
    "external_id",
    "search_value",
];

#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Only check the file.
    pub dry_run: bool,
    /// Keep the indexes, so that a running server is never locked out.
    pub online: bool,
    /// Change comment of every entity that has none of its own.
    pub comment: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub items: usize,
    pub properties: usize,
    pub schemas: usize,
    /// Keys of the properties created because the file uses them.
    pub created_properties: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("cannot read the file: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error("{0}")]
    Invalid(Problems),
    #[error("{0}")]
    Failed(String),
}

/// What is wrong with the file.
#[derive(Debug, Default)]
pub struct Problems {
    /// The first [`MAX_PROBLEMS`].
    pub list: Vec<Problem>,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub line: usize,
    pub path: String,
    pub code: &'static str,
    pub message: String,
}

impl Problems {
    fn push(&mut self, p: Problem) {
        self.total += 1;
        if self.list.len() < MAX_PROBLEMS {
            self.list.push(p);
        }
    }

    fn append(&mut self, other: Problems) {
        let shown = other.list.len();
        other.list.into_iter().for_each(|p| self.push(p));
        self.total += other.total - shown;
    }

    fn check(&mut self) -> Result<(), ImportError> {
        if self.total == 0 {
            return Ok(());
        }
        self.list.sort_by_key(|p| p.line);
        Err(ImportError::Invalid(std::mem::take(self)))
    }
}

impl fmt::Display for Problems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for p in &self.list {
            write!(f, "line {}: ", p.line)?;
            if !p.path.is_empty() {
                write!(f, "{}: ", p.path)?;
            }
            writeln!(f, "{} ({})", p.message, p.code)?;
        }
        if self.total > self.list.len() {
            writeln!(f, "… and {} more", self.total - self.list.len())?;
        }
        let noun = if self.total == 1 {
            "problem"
        } else {
            "problems"
        };
        write!(f, "{} {noun}; nothing was imported", self.total)
    }
}

/// An open file for `path`. What can be read only once (`-` is standard
/// input) is copied to a temporary file first, which disappears when closed.
pub fn open(path: &str) -> io::Result<File> {
    let mut input: Box<dyn io::Read> = if path == "-" {
        Box::new(io::stdin().lock())
    } else {
        let file = File::open(path)?;
        if file.metadata()?.is_file() {
            return Ok(file);
        }
        Box::new(file)
    };
    let name = format!("olobase-import-{}", uuid::Uuid::new_v4());
    let path = std::env::temp_dir().join(name);
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut copy = options.open(&path)?;
    std::fs::remove_file(&path)?;
    io::copy(&mut input, &mut copy)?;
    copy.flush()?;
    Ok(copy)
}

/// Imports the file; `progress` gets a line of text now and then.
pub async fn run(
    pool: &PgPool,
    config: &Config,
    file: &File,
    options: &Options,
    progress: &mut dyn FnMut(String),
) -> Result<Summary, ImportError> {
    store::check_comment(&options.comment)?;
    let validation = ValidationConfig {
        languages: config.languages.clone(),
    };
    let catalog = Catalog::new(&config.type_property, &config.subtype_property);
    catalog.reload(pool).await?;

    let names = read_names(pool, config, &catalog, file).await?;
    let total = names.lines.len();
    progress(format!("{} entities; checking them", names.entities()));
    let lang = api::key_label_lang(&validation, &config.fallback);
    let mut world = World {
        base: [PLACEHOLDER; 3],
        keys: HashMap::new(),
        existing: existing(pool, &names).await?,
        datatypes: HashMap::new(),
        stored_datatypes: catalog
            .snapshot()
            .iter()
            .map(|(p, i)| (*p, i.datatype))
            .collect(),
        type_key: config.type_property.clone(),
        type_property: catalog.type_property(),
        comment: options.comment.clone(),
        validation,
        names,
    };
    world.number(world.base);
    let world = Arc::new(world);
    check(
        pool,
        &world,
        &lang,
        file,
        &mut counter(progress, "checked", total),
    )
    .await?;

    let summary = world.names.summary();
    if options.dry_run || total == 0 {
        return Ok(summary);
    }
    let mut world = Arc::into_inner(world).expect("every chunk is done");
    let base = reserve_ids(pool, &world.names).await?;
    world.number(base);
    load(pool, Arc::new(world), &lang, file, options, progress).await?;
    Ok(summary)
}

/// A progress callback for lines: a message every 10%, if there are many.
fn counter<'a>(
    progress: &'a mut dyn FnMut(String),
    what: &'a str,
    total: usize,
) -> impl FnMut(usize) + 'a {
    let step = (total / 10).max(100_000);
    let mut next = step;
    move |done| {
        if done >= next {
            progress(format!("  {what} {done} of {total}"));
            next = done - done % step + step;
        }
    }
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// Some lines of the file.
struct Chunk {
    /// Index of the first line, from 0.
    first: usize,
    text: Vec<u8>,
}

impl Chunk {
    /// The lines that are not blank, with their index.
    fn lines(&self) -> impl Iterator<Item = (usize, &[u8])> {
        self.text
            .split(|b| *b == b'\n')
            .enumerate()
            .map(|(i, line)| (self.first + i, line.trim_ascii()))
            .filter(|(_, line)| !line.is_empty())
    }
}

/// Runs `work` on every part of the file, on all cores, and gives the results
/// to `sink` in the order of the file, each with the lines done so far.
async fn each_chunk<T: Send + 'static>(
    file: &File,
    work: impl Fn(&Chunk) -> T + Send + Sync + 'static,
    mut sink: impl AsyncFnMut(T, usize) -> Result<(), ImportError>,
) -> Result<(), ImportError> {
    let work = Arc::new(work);
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut file = file;
    file.rewind()?;
    let mut reader = BufReader::with_capacity(CHUNK, file);
    let mut running = VecDeque::new();
    let mut first = 0;
    let mut more = true;
    loop {
        while more && running.len() < cores {
            let (mut text, mut lines) = (Vec::with_capacity(CHUNK + CHUNK / 4), 0);
            while text.len() < CHUNK {
                if reader.read_until(b'\n', &mut text)? == 0 {
                    more = false;
                    break;
                }
                lines += 1;
            }
            if lines == 0 {
                break;
            }
            let chunk = Chunk { first, text };
            first += lines;
            let work = work.clone();
            let task = tokio::task::spawn_blocking(move || work(&chunk));
            running.push_back((task, first));
        }
        let Some((task, done)) = running.pop_front() else {
            return Ok(());
        };
        let result = task
            .await
            .map_err(|e| ImportError::Failed(format!("internal error: {e}")))?;
        sink(result, done).await?;
    }
}

fn problem(line: usize, path: &str, code: &'static str, message: String) -> Problem {
    Problem {
        line: line + 1,
        path: path.to_owned(),
        code,
        message,
    }
}

fn at_line(line: usize, e: ValidationError, written: &WrittenKeys) -> Problem {
    problem(line, &written.rewrite_path(&e.path), e.code, e.message)
}

/// The problems behind an error of the code shared with the API.
fn from_api(line: usize, e: ApiError) -> Vec<Problem> {
    match e {
        ApiError::Validation(v) => v
            .into_iter()
            .map(|e| at_line(line, e, &WrittenKeys::default()))
            .collect(),
        other => vec![problem(line, "", "invalid_document", other.to_string())],
    }
}

// ---------------------------------------------------------------------------
// 1. Names
// ---------------------------------------------------------------------------

/// Whose ID a line has.
#[derive(Clone, Copy)]
enum Line {
    Blank,
    /// The file gives it.
    Given(EntityKind, u64),
    /// The n-th new entity of its kind.
    New(EntityKind, u64),
}

/// What the first reading of the file found.
struct Names {
    lines: Vec<Line>,
    /// Entities per kind that need an ID, planned properties included.
    new: [u64; 3],
    /// Highest given ID per kind.
    highest: [u64; 3],
    given: HashSet<EntityId>,
    /// Local ID → line.
    locals: HashMap<String, usize>,
    /// Real IDs the file refers to and does not contain.
    refs: Vec<EntityId>,
    /// Keys made for properties and schemas without one, by line.
    suggested: HashMap<usize, String>,
    /// The properties of the file.
    properties: Vec<Declared>,
    /// Keys of properties in the database.
    stored_keys: HashMap<String, PropertyId>,
    /// Properties to create for keys nobody has.
    planned: Vec<NewProperty>,
    counts: Summary,
}

struct Declared {
    line: usize,
    key: Option<String>,
    datatype: Option<Datatype>,
}

fn slot(kind: EntityKind) -> usize {
    match kind {
        EntityKind::Item => 0,
        EntityKind::Property => 1,
        EntityKind::Schema => 2,
    }
}

fn entity_id(kind: EntityKind, number: u64) -> EntityId {
    const POSITIVE: &str = "entity numbers are positive";
    match kind {
        EntityKind::Item => ItemId::new(number).expect(POSITIVE).into(),
        EntityKind::Property => PropertyId::new(number).expect(POSITIVE).into(),
        EntityKind::Schema => EntityId::Schema(SchemaId::new(number).expect(POSITIVE)),
    }
}

fn number(id: EntityId) -> u64 {
    match id {
        EntityId::Item(i) => i.number(),
        EntityId::Property(p) => p.number(),
        EntityId::Schema(s) => s.number(),
    }
}

impl Names {
    fn entities(&self) -> usize {
        self.counts.items + self.counts.properties + self.counts.schemas
    }

    fn summary(&self) -> Summary {
        Summary {
            created_properties: self.planned.iter().map(|p| p.key.clone()).collect(),
            ..self.counts
        }
    }
}

/// The names in a part of the file.
#[derive(Default)]
struct ChunkNames {
    /// Line, `id` as written, kind.
    entries: Vec<(usize, Option<String>, EntityKind)>,
    /// Properties and schemas, for their keys.
    vocabulary: Vec<(usize, EntityKind, Map<String, Value>)>,
    refs: HashSet<EntityId>,
    wanted: Wanted,
    problems: Problems,
}

fn chunk_names(chunk: &Chunk) -> ChunkNames {
    let mut out = ChunkNames::default();
    for (line, text) in chunk.lines() {
        let mut doc: Map<String, Value> = match serde_json::from_slice(text) {
            Ok(doc) => doc,
            Err(e) => {
                let message = format!("not a JSON object: {e}");
                out.problems
                    .push(problem(line, "", "invalid_json", message));
                continue;
            }
        };
        let envelope = match api::take_envelope(&mut doc) {
            Ok(e) => e,
            Err(e) => {
                from_api(line, e)
                    .into_iter()
                    .for_each(|p| out.problems.push(p));
                continue;
            }
        };
        let kind = doc.get("kind").cloned().unwrap_or(Value::Null);
        let Ok(kind) = serde_json::from_value::<EntityKind>(kind) else {
            let message = "`kind` must be item, property or schema".into();
            out.problems
                .push(problem(line, "kind", "invalid_document", message));
            continue;
        };
        out.wanted.collect(line, &mut doc);
        visit_entity_ids(&mut doc, &mut |id, _, _| {
            // Others are local, or reported when the document is parsed.
            if let Ok(id) = id.parse() {
                out.refs.insert(id);
            }
        });
        out.entries.push((line, envelope.id, kind));
        if kind != EntityKind::Item {
            out.vocabulary.push((line, kind, doc));
        }
    }
    out
}

/// Reads the file once, gives every line its place among the new entities,
/// and finds or plans the properties that the file names by key.
async fn read_names(
    pool: &PgPool,
    config: &Config,
    catalog: &Catalog,
    file: &File,
) -> Result<Names, ImportError> {
    let mut problems = Problems::default();
    let mut names = Names {
        lines: Vec::new(),
        new: [0; 3],
        highest: [0; 3],
        given: HashSet::new(),
        locals: HashMap::new(),
        refs: Vec::new(),
        suggested: HashMap::new(),
        properties: Vec::new(),
        stored_keys: HashMap::new(),
        planned: Vec::new(),
        counts: Summary::default(),
    };
    let mut refs = HashSet::new();
    let mut wanted = Wanted::default();
    let mut vocabulary = Vec::new();
    each_chunk(file, chunk_names, async |chunk, lines| {
        names.lines.resize(lines, Line::Blank);
        for (line, id, kind) in chunk.entries {
            let mut fail = |code, message| problems.push(problem(line, "id", code, message));
            match id {
                Some(id) if !id.starts_with(LOCAL) => match id.parse::<EntityId>() {
                    Ok(e) if e.kind() != kind => {
                        let found = store::kind_str(kind);
                        fail("invalid_id", format!("{id} cannot be the ID of a {found}"));
                    }
                    Ok(e) if number(e) > MAX_ID => {
                        fail("invalid_id", format!("{id}: the number is too large"));
                    }
                    Ok(e) => {
                        if !names.given.insert(e) {
                            fail("duplicate_id", format!("an earlier line has the ID {id}"));
                        }
                        let highest = &mut names.highest[slot(kind)];
                        *highest = number(e).max(*highest);
                        names.lines[line] = Line::Given(kind, number(e));
                    }
                    Err(_) => {
                        let message =
                            format!("`{id}` is neither an entity ID nor a local id (`_:name`)");
                        fail("invalid_id", message);
                    }
                },
                id => {
                    let next = &mut names.new[slot(kind)];
                    names.lines[line] = Line::New(kind, *next);
                    *next += 1;
                    match id {
                        Some(id) if id == LOCAL => {
                            fail("invalid_id", "a local id needs a name after `_:`".into());
                        }
                        Some(id) => {
                            if let Some(first) = names.locals.insert(id, line) {
                                let first = first + 1;
                                fail("duplicate_id", format!("line {first} has the same id"));
                            }
                        }
                        None => {}
                    }
                }
            }
            match kind {
                EntityKind::Item => names.counts.items += 1,
                EntityKind::Property => names.counts.properties += 1,
                EntityKind::Schema => names.counts.schemas += 1,
            }
        }
        refs.extend(chunk.refs);
        wanted.merge(chunk.wanted);
        vocabulary.extend(chunk.vocabulary);
        problems.append(chunk.problems);
        Ok(())
    })
    .await?;
    problems.check()?;
    refs.retain(|id| !names.given.contains(id));
    names.refs = refs.into_iter().collect();
    // In one order everywhere, so that locking them cannot deadlock.
    names.refs.sort_unstable_by_key(|id| id.to_string());

    // Keys for the properties and schemas without one.
    let mut without_key = HashSet::new();
    for kind in [EntityKind::Property, EntityKind::Schema] {
        let of_kind = vocabulary.iter_mut().filter(|(_, k, _)| *k == kind);
        let docs = of_kind
            .map(|(line, _, doc)| {
                if doc.get("key").is_none_or(Value::is_null) {
                    without_key.insert(*line);
                }
                (doc, true)
            })
            .collect();
        suggest_keys(pool, kind, docs).await?;
    }
    for (line, kind, doc) in &vocabulary {
        let key = doc.get("key").and_then(Value::as_str).map(str::to_owned);
        if let Some(key) = key.as_ref().filter(|_| without_key.contains(line)) {
            names.suggested.insert(*line, key.clone());
        }
        if *kind == EntityKind::Property {
            let datatype = doc.get("datatype").cloned().unwrap_or(Value::Null);
            names.properties.push(Declared {
                line: *line,
                key,
                datatype: serde_json::from_value(datatype).ok(),
            });
        }
    }

    // The properties behind the other keys. Those of the file have no final
    // ID yet: any ID says here that they are known.
    let any = PropertyId::new(PLACEHOLDER).expect("positive");
    let keys = names.properties.iter().filter_map(|p| p.key.clone());
    let declared: HashMap<String, PropertyId> = keys.map(|k| (k, any)).collect();
    let on_unknown = if config.create_properties {
        OnUnknown::Preview
    } else {
        OnUnknown::Reject
    };
    let plan = keys::plan(pool, catalog, wanted, &declared, on_unknown).await?;
    for (line, e) in plan.errors {
        problems.push(at_line(line, e, &WrittenKeys::default()));
    }
    problems.check()?;
    names.stored_keys = plan.resolved;
    names
        .stored_keys
        .retain(|key, _| !declared.contains_key(key));
    for p in &plan.new {
        names.stored_keys.remove(&p.key);
    }
    names.planned = plan.new;
    names.new[slot(EntityKind::Property)] += names.planned.len() as u64;
    Ok(names)
}

// ---------------------------------------------------------------------------
// 2. Checks
// ---------------------------------------------------------------------------

/// All a document is checked and written with.
struct World {
    names: Names,
    /// Number of the first new entity, per kind.
    base: [u64; 3],
    /// Every property key the file uses.
    keys: HashMap<String, PropertyId>,
    /// The [`Names::refs`] that are in the database.
    existing: HashSet<EntityId>,
    /// Of all properties, once the file is imported.
    datatypes: HashMap<PropertyId, Datatype>,
    stored_datatypes: HashMap<PropertyId, Datatype>,
    type_key: String,
    type_property: Option<PropertyId>,
    comment: Option<String>,
    validation: ValidationConfig,
}

/// A line, ready to be checked or written.
struct Entry {
    id: EntityId,
    doc: EntityDoc,
    comment: Option<String>,
    written: WrittenKeys,
}

impl World {
    /// Numbers the new entities from `base` on.
    fn number(&mut self, base: [u64; 3]) {
        self.base = base;
        let new = self.names.new[slot(EntityKind::Property)];
        let first = new - self.names.planned.len() as u64;
        for (n, p) in self.names.planned.iter_mut().enumerate() {
            let number = base[slot(EntityKind::Property)] + first + n as u64;
            p.id = PropertyId::new(number).expect("positive");
        }
        self.keys = self.names.stored_keys.clone();
        self.datatypes = self.stored_datatypes.clone();
        for p in &self.names.properties {
            let Some(EntityId::Property(id)) = self.id(p.line) else {
                continue;
            };
            if let Some(key) = &p.key {
                self.keys.insert(key.clone(), id);
            }
            if let Some(datatype) = p.datatype {
                self.datatypes.insert(id, datatype);
            }
        }
        for p in &self.names.planned {
            self.keys.insert(p.key.clone(), p.id);
            self.datatypes.insert(p.id, p.datatype);
        }
    }

    fn id(&self, line: usize) -> Option<EntityId> {
        match self.names.lines[line] {
            Line::Blank => None,
            Line::Given(kind, number) => Some(entity_id(kind, number)),
            Line::New(kind, n) => Some(entity_id(kind, self.base[slot(kind)] + n)),
        }
    }

    fn exists(&self, id: EntityId) -> bool {
        let first = self.base[slot(id.kind())];
        let new = first..first + self.names.new[slot(id.kind())];
        new.contains(&number(id)) || self.names.given.contains(&id) || self.existing.contains(&id)
    }

    /// Parses a line and puts the real IDs in.
    fn entry(&self, line: usize, text: &[u8]) -> Result<Entry, Vec<Problem>> {
        let one = |code, message| vec![problem(line, "", code, message)];
        let mut doc: Map<String, Value> =
            serde_json::from_slice(text).map_err(|e| one("invalid_json", e.to_string()))?;
        let envelope = api::take_envelope(&mut doc).map_err(|e| from_api(line, e))?;
        let id = self.id(line).expect("not a blank line");
        let mut problems = Vec::new();
        let find = |name: &str| self.id(*self.names.locals.get(name)?);
        replace_local_ids(&mut doc, "file", find, &mut |path, message| {
            problems.push(problem(line, &path, "unknown_local_id", message));
        });
        if let Some(key) = self.names.suggested.get(&line) {
            doc.insert("key".into(), key.clone().into());
        }
        let (written, errors) = keys::rewrite(&mut doc, &self.keys);
        problems.extend(errors.into_iter().map(|e| at_line(line, e, &written)));
        if !problems.is_empty() {
            return Err(problems);
        }
        let doc = serde_json::from_value(Value::Object(doc))
            .map_err(|e| one("invalid_document", e.to_string()))?;
        Ok(Entry {
            id,
            doc,
            comment: envelope.comment,
            written,
        })
    }

    fn check(&self, chunk: &Chunk) -> Checked {
        let mut out = Checked::default();
        let mut resolved = Resolved {
            properties: self.datatypes.clone(),
            type_property: self
                .type_property
                .or_else(|| self.keys.get(&self.type_key).copied()),
            ..Default::default()
        };
        for (line, text) in chunk.lines() {
            let entry = match self.entry(line, text) {
                Ok(entry) => entry,
                Err(problems) => {
                    problems.into_iter().for_each(|p| out.problems.push(p));
                    continue;
                }
            };
            let Entry { doc, written, .. } = &entry;
            if let Err(e) = store::check_comment(&entry.comment) {
                from_api(line, e)
                    .into_iter()
                    .for_each(|p| out.problems.push(p));
            }
            let refs = referenced_ids(doc).all();
            resolved.entities = refs.into_iter().filter(|id| self.exists(*id)).collect();
            // An export has statement IDs, which stay with the entity's ID.
            resolved.stored_statements = match self.names.lines[line] {
                Line::Given(..) => store::statement_index(doc),
                _ => HashMap::new(),
            };
            let ids = resolved.stored_statements.keys();
            out.statements
                .extend(ids.map(|id| (*id.0.as_bytes(), line)));
            for e in validate(doc, &self.validation, &resolved)
                .err()
                .unwrap_or_default()
            {
                out.problems.push(at_line(line, e, written));
            }
            for (lang, label, description) in store::label_description_pairs(doc) {
                out.pairs
                    .push((pair_hash(lang.as_str(), &label, &description), line));
            }
            if doc.kind != EntityKind::Item {
                out.vocabulary.push((line, entry.doc));
            }
        }
        out
    }
}

/// What checking a part of the file leaves for the comparison of all lines.
#[derive(Default)]
struct Checked {
    problems: Problems,
    pairs: Vec<Hashed>,
    statements: Vec<Hashed>,
    vocabulary: Vec<(usize, EntityDoc)>,
}

/// A hash (or a UUID) and the line it comes from.
type Hashed = ([u8; 16], usize);

fn pair_hash(lang: &str, label: &str, description: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    for part in [lang, label, description] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    h.finalize()[..16].try_into().expect("16 of 32 bytes")
}

/// Lines whose value an earlier line has too: `(line, the first one)`.
/// Sorts the list.
fn repeated(list: &mut [Hashed]) -> impl Iterator<Item = (usize, usize)> {
    list.sort_unstable();
    list.chunk_by(|a, b| a.0 == b.0)
        .flat_map(|same| same[1..].iter().map(|(_, line)| (*line, same[0].1)))
}

/// Those of `ids` that belong to an entity for which `condition` holds
/// (deleted ones count too, unless it says otherwise).
async fn find_ids(
    db: &mut PgConnection,
    ids: &[EntityId],
    condition: &str,
) -> Result<HashSet<EntityId>, sqlx::Error> {
    let mut found = HashSet::new();
    for ids in ids.chunks(IDS_PER_QUERY) {
        let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
        let rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT id FROM entity WHERE id = ANY($1) {condition}"
        ))
        .bind(&ids)
        .fetch_all(&mut *db)
        .await?;
        found.extend(rows.iter().filter_map(|id| id.parse::<EntityId>().ok()));
    }
    Ok(found)
}

/// The entities the file refers to that are in the database. Reports the
/// lines whose ID is taken.
async fn existing(pool: &PgPool, names: &Names) -> Result<HashSet<EntityId>, ImportError> {
    let mut db = pool.acquire().await?;
    let given: Vec<EntityId> = names.given.iter().copied().collect();
    let taken = find_ids(&mut db, &given, "").await?;
    if !taken.is_empty() {
        let mut problems = Problems::default();
        for (n, line) in names.lines.iter().enumerate() {
            if let Line::Given(kind, number) = line
                && taken.contains(&entity_id(*kind, *number))
            {
                let id = entity_id(*kind, *number);
                let message = format!("{id} is in the database already (perhaps deleted)");
                problems.push(problem(n, "id", "id_exists", message));
            }
        }
        problems.check()?;
    }
    Ok(find_ids(&mut db, &names.refs, "AND NOT deleted").await?)
}

/// Checks every document, and what must be unique among them and in the
/// database.
async fn check(
    pool: &PgPool,
    world: &Arc<World>,
    lang: &olobase_core::LangTag,
    file: &File,
    progress: &mut impl FnMut(usize),
) -> Result<(), ImportError> {
    let mut all = Checked::default();
    let w = world.clone();
    each_chunk(
        file,
        move |chunk| w.check(chunk),
        async |chunk, lines| {
            all.problems.append(chunk.problems);
            all.pairs.extend(chunk.pairs);
            all.statements.extend(chunk.statements);
            all.vocabulary.extend(chunk.vocabulary);
            progress(lines);
            Ok(())
        },
    )
    .await?;
    let Checked {
        mut problems,
        mut pairs,
        mut statements,
        vocabulary,
    } = all;

    for (line, first) in repeated(&mut statements) {
        // Within a document, validation has reported it.
        if line != first {
            let message = format!("line {} has a statement with the same id", first + 1);
            problems.push(problem(
                line,
                "statements",
                "duplicate_statement_id",
                message,
            ));
        }
    }
    const NOT_UNIQUE: &str = "label_description_not_unique";
    for (line, first) in repeated(&mut pairs) {
        let message = format!("line {} has the same label and description", first + 1);
        problems.push(problem(line, "labels", NOT_UNIQUE, message));
    }
    let mut tx = pool.begin().await?;
    if !pairs.is_empty() {
        let mut rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT l.entity_id, l.lang, l.norm, d.norm
             FROM term l JOIN term d ON d.entity_id = l.entity_id AND d.lang = l.lang AND d.kind = 'description'
             WHERE l.kind = 'label' AND l.entity_kind = 'item'",
        )
        .fetch(&mut *tx);
        while let Some((id, lang, label, description)) = rows.try_next().await? {
            let hash = pair_hash(&lang, &label, &description);
            let at = pairs.partition_point(|(h, _)| *h < hash);
            if let Some((_, line)) = pairs.get(at).filter(|(h, _)| *h == hash) {
                let message = format!("item {id} already has this label and description");
                let path = format!("labels.{lang}");
                problems.push(problem(*line, &path, NOT_UNIQUE, message));
            }
        }
    }

    // Properties and schemas: labels and keys. The planned ones come last.
    let planned = new_properties(world, lang);
    let docs: Vec<(Option<EntityId>, &EntityDoc)> = vocabulary
        .iter()
        .map(|(_, d)| d)
        .chain(planned.iter().map(|(_, d)| d))
        .map(|d| (None, d))
        .collect();
    let place = |n: usize| match vocabulary.get(n) {
        Some((line, _)) => format!("line {}", line + 1),
        None => {
            let key = &world.names.planned[n - vocabulary.len()].key;
            format!("the new property `{key}`")
        }
    };
    for (n, e) in store::all_term_uniqueness(&mut tx, &docs, place).await? {
        problems.push(match vocabulary.get(n) {
            Some((line, _)) => at_line(*line, e, &WrittenKeys::default()),
            None => {
                let p = &world.names.planned[n - vocabulary.len()];
                let message = format!("cannot create property `{}`: {}", p.key, e.message);
                problem(p.used_by, &p.path, e.code, message)
            }
        });
    }
    tx.rollback().await?;
    problems.check()
}

/// The documents of the planned properties.
fn new_properties(world: &World, lang: &olobase_core::LangTag) -> Vec<(EntityId, EntityDoc)> {
    let list = &world.names.planned;
    let new = NewProperties { list, lang };
    list.iter().map(|p| (p.id.into(), new.doc(p))).collect()
}

// ---------------------------------------------------------------------------
// 3. Load
// ---------------------------------------------------------------------------

/// Takes IDs for the new entities from the sequences, and moves these past
/// the IDs that the file gives. Returns the first number per kind.
async fn reserve_ids(pool: &PgPool, names: &Names) -> Result<[u64; 3], ImportError> {
    let mut base = [1; 3];
    for kind in [EntityKind::Item, EntityKind::Property, EntityKind::Schema] {
        let (new, highest) = (names.new[slot(kind)], names.highest[slot(kind)]);
        if new == 0 && highest == 0 {
            continue;
        }
        let (seq, _) = store::id_sequence(kind);
        let mut tx = pool.begin().await?;
        // Changes nothing, but nobody else takes a number until the commit.
        sqlx::query(&format!("ALTER SEQUENCE {seq} INCREMENT BY 1"))
            .execute(&mut *tx)
            .await?;
        let next: i64 = sqlx::query_scalar(&format!(
            "SELECT CASE WHEN is_called THEN last_value + 1 ELSE last_value END FROM {seq}"
        ))
        .fetch_one(&mut *tx)
        .await?;
        let first = (next as u64).max(highest + 1);
        let last = first + new - 1;
        if last >= next as u64 {
            sqlx::query("SELECT setval($1::regclass, $2)")
                .bind(seq)
                .bind(last as i64)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        base[slot(kind)] = first;
    }
    Ok(base)
}

/// `COPY` rows of a part of the file, in PostgreSQL's text format.
#[derive(Default)]
struct Rows {
    entity: Vec<u8>,
    revision: Vec<u8>,
    term: Vec<u8>,
    entity_link: Vec<u8>,
    external_id: Vec<u8>,
    search_value: Vec<u8>,
    property_key: Vec<u8>,
    schema_key: Vec<u8>,
}

/// Adds a row; `None` is `NULL`.
fn row(to: &mut Vec<u8>, columns: &[Option<&str>]) {
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            to.push(b'\t');
        }
        let Some(text) = column else {
            to.extend_from_slice(b"\\N");
            continue;
        };
        for b in text.bytes() {
            match b {
                b'\\' => to.extend_from_slice(b"\\\\"),
                b'\n' => to.extend_from_slice(b"\\n"),
                b'\r' => to.extend_from_slice(b"\\r"),
                b'\t' => to.extend_from_slice(b"\\t"),
                b => to.push(b),
            }
        }
    }
    to.push(b'\n');
}

impl Rows {
    fn add(
        &mut self,
        id: EntityId,
        doc: &EntityDoc,
        comment: Option<&str>,
    ) -> Result<(), serde_json::Error> {
        let id = &*id.to_string();
        let kind = store::kind_str(doc.kind);
        let json = serde_json::to_string(doc)?;
        let datatype = doc.datatype.map(store::datatype_str);
        let columns = [
            Some(id),
            Some(kind),
            datatype.as_deref(),
            Some("1"),
            Some(&json),
        ];
        row(&mut self.entity, &columns);
        let (author, name) = ACTOR;
        let columns = [
            Some(id),
            Some("1"),
            Some(&json),
            Some(author),
            Some(name),
            comment,
        ];
        row(&mut self.revision, &columns);
        for t in store::term_rows(doc) {
            let columns = [id, kind, t.lang.as_str(), t.kind, t.value, &t.norm, &t.fold];
            row(&mut self.term, &columns.map(Some));
        }
        for target in referenced_ids(doc).all() {
            row(
                &mut self.entity_link,
                &[Some(id), Some(&target.to_string())],
            );
        }
        for (property, value) in store::external_ids(doc) {
            let property = property.to_string();
            row(&mut self.external_id, &[id, &property, value].map(Some));
        }
        for v in search_values(doc) {
            let (property, fold) = (v.property.to_string(), fold_accents(&v.norm));
            let lang = v.lang.as_ref().map(|l| l.as_str());
            let columns = [
                Some(id),
                Some(&*property),
                lang,
                Some(&*v.text),
                Some(&*v.norm),
                Some(&*fold),
            ];
            row(&mut self.search_value, &columns);
        }
        if let Some(key) = doc.key.as_deref() {
            match doc.kind {
                EntityKind::Property => row(&mut self.property_key, &[Some(key), Some(id)]),
                EntityKind::Schema => row(&mut self.schema_key, &[Some(key), Some(id)]),
                EntityKind::Item => {}
            }
        }
        Ok(())
    }

    /// Sends the rows. `later` tables can refer to entities that come later
    /// in the file.
    async fn copy(self, db: &mut PgConnection, later: Later) -> Result<(), sqlx::Error> {
        let (link, external) = match later {
            Later::Direct => ("entity_link", "external_id"),
            Later::Staged => ("import_link", "import_external_id"),
        };
        for (table, rows) in [
            ("entity (id, kind, datatype, rev, doc)", self.entity),
            (
                "revision (entity_id, rev, doc, author, author_name, comment)",
                self.revision,
            ),
            (
                "term (entity_id, entity_kind, lang, kind, value, norm, fold)",
                self.term,
            ),
            (&format!("{link} (from_id, to_id)"), self.entity_link),
            (
                &format!("{external} (entity_id, property, value)"),
                self.external_id,
            ),
            (
                "search_value (entity_id, property, lang, value, norm, fold)",
                self.search_value,
            ),
            ("property_key (key, property_id)", self.property_key),
            ("schema_key (key, schema_id)", self.schema_key),
        ] {
            copy(db, table, rows).await?;
        }
        Ok(())
    }
}

/// Where rows go that can refer to entities not loaded yet.
#[derive(Clone, Copy)]
enum Later {
    /// To their table: nothing checks the references until the end.
    Direct,
    /// To a temporary table first.
    Staged,
}

async fn copy(db: &mut PgConnection, table: &str, rows: Vec<u8>) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut to = db.copy_in_raw(&format!("COPY {table} FROM STDIN")).await?;
    to.send(rows).await?;
    to.finish().await?;
    Ok(())
}

/// Constraints and indexes taken off the tables, as the SQL that brings them
/// back.
async fn drop_indexes(db: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let tables: Vec<&str> = TABLES.to_vec();
    // Foreign keys first when dropping, last when adding.
    let constraints: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT conrelid::regclass::text, quote_ident(conname), pg_get_constraintdef(oid)
         FROM pg_constraint
         WHERE contype IN ('f', 'p', 'u')
           AND (conrelid = ANY($1::regclass[]) OR (contype = 'f' AND confrelid = ANY($1::regclass[])))
         ORDER BY contype <> 'f', conrelid::regclass::text, conname",
    )
    .bind(&tables)
    .fetch_all(&mut *db)
    .await?;
    for (table, name, _) in &constraints {
        sqlx::query(&format!("ALTER TABLE {table} DROP CONSTRAINT {name}"))
            .execute(&mut *db)
            .await?;
    }
    let indexes: Vec<(String, String)> = sqlx::query_as(
        "SELECT indexrelid::regclass::text, pg_get_indexdef(indexrelid)
         FROM pg_index WHERE indrelid = ANY($1::regclass[]) ORDER BY 1",
    )
    .bind(&tables)
    .fetch_all(&mut *db)
    .await?;
    for (name, _) in &indexes {
        sqlx::query(&format!("DROP INDEX {name}"))
            .execute(&mut *db)
            .await?;
    }
    let (keys, foreign): (Vec<_>, Vec<_>) = constraints
        .into_iter()
        .map(|(table, name, def)| {
            let foreign = def.starts_with("FOREIGN");
            (
                foreign,
                format!("ALTER TABLE {table} ADD CONSTRAINT {name} {def}"),
            )
        })
        .partition(|(foreign, _)| !foreign);
    let sql = |list: Vec<(bool, String)>| list.into_iter().map(|(_, sql)| sql);
    let indexes = indexes.into_iter().map(|(_, def)| def);
    Ok(sql(keys).chain(indexes).chain(sql(foreign)).collect())
}

/// Writes everything in one transaction.
async fn load(
    pool: &PgPool,
    world: Arc<World>,
    lang: &olobase_core::LangTag,
    file: &File,
    options: &Options,
    progress: &mut dyn FnMut(String),
) -> Result<(), ImportError> {
    let names = &world.names;
    let total = names.lines.len();
    // Its own connection, which does not log every slow statement.
    let connect = (*pool.connect_options())
        .clone()
        .disable_statement_logging();
    let mut db = PgConnection::connect_with(&connect).await?;
    let mut tx = db.begin().await?;
    for setting in [
        // Waiting for a lock is fine, but not for ever.
        "lock_timeout = '60s'",
        "maintenance_work_mem = '512MB'",
        // Its memory comes from /dev/shm, which is small in containers.
        "enable_parallel_hash = off",
    ] {
        sqlx::query(&format!("SET LOCAL {setting}"))
            .execute(&mut *tx)
            .await?;
    }

    // Building the indexes at the end is much faster than keeping them up to
    // date row by row, unless most rows are there already. It locks the
    // tables.
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM (SELECT 1 FROM entity LIMIT $1) e")
        .bind(names.entities() as i64)
        .fetch_one(&mut *tx)
        .await?;
    let rebuild = !options.online && (stored as usize) < names.entities();
    let later = if rebuild {
        Later::Direct
    } else {
        Later::Staged
    };
    let mut restore = Vec::new();
    if rebuild {
        progress("loading; a running server waits until this is done".into());
        let tables = TABLES.join(", ");
        sqlx::query(&format!("LOCK TABLE {tables} IN ACCESS EXCLUSIVE MODE"))
            .execute(&mut *tx)
            .await?;
    } else {
        progress("loading".into());
        for sql in [
            "CREATE TEMP TABLE import_link (from_id text, to_id text) ON COMMIT DROP",
            "CREATE TEMP TABLE import_external_id (entity_id text, property text, value text) ON COMMIT DROP",
        ] {
            sqlx::query(sql).execute(&mut *tx).await?;
        }
    }
    // Still there? Locked, they stay until the commit.
    let condition = "AND NOT deleted ORDER BY id FOR KEY SHARE";
    let locked = find_ids(&mut tx, &names.refs, condition).await?;
    if world.existing.iter().any(|id| !locked.contains(id)) {
        return Err(ImportError::Failed(
            "an entity that the file refers to was deleted meanwhile; nothing was imported".into(),
        ));
    }
    if rebuild {
        restore = drop_indexes(&mut tx).await?;
    }

    let mut first = Rows::default();
    for (p, (id, doc)) in names.planned.iter().zip(new_properties(&world, lang)) {
        let user = world.id(p.used_by).expect("not a blank line");
        let comment = format!("created automatically for {user}");
        first
            .add(id, &doc, Some(&comment))
            .map_err(ApiError::from)?;
    }
    first.copy(&mut tx, later).await.map_err(conflict)?;
    let w = world.clone();
    let rows = move |chunk: &Chunk| -> Result<Rows, String> {
        let mut rows = Rows::default();
        for (line, text) in chunk.lines() {
            let changed = |_| format!("line {} changed during the import", line + 1);
            let mut e = w.entry(line, text).map_err(changed)?;
            store::assign_statement_ids(&mut e.doc);
            let comment = e.comment.as_deref().or(w.comment.as_deref());
            rows.add(e.id, &e.doc, comment).map_err(|e| e.to_string())?;
        }
        Ok(rows)
    };
    let mut done = counter(progress, "loaded", total);
    each_chunk(file, rows, async |rows, lines| {
        let rows = rows.map_err(ImportError::Failed)?;
        rows.copy(&mut tx, later).await.map_err(conflict)?;
        done(lines);
        Ok(())
    })
    .await?;
    drop(done);

    if rebuild {
        progress("building the indexes".into());
        for sql in &restore {
            sqlx::query(sql).execute(&mut *tx).await.map_err(conflict)?;
        }
    } else {
        for sql in [
            "INSERT INTO entity_link (from_id, to_id) SELECT from_id, to_id FROM import_link",
            "INSERT INTO external_id (entity_id, property, value)
             SELECT entity_id, property, value FROM import_external_id",
        ] {
            sqlx::query(sql).execute(&mut *tx).await.map_err(conflict)?;
        }
    }

    // The outbox comes last, as for every write.
    store::lock_outbox(&mut tx).await?;
    let ids = names.planned.iter().map(|p| EntityId::from(p.id));
    let ids = ids.chain((0..total).filter_map(|line| world.id(line)));
    let mut changes = Vec::new();
    for id in ids {
        writeln!(changes, "{id}\t1")?;
        if changes.len() >= CHUNK {
            copy(
                &mut tx,
                "change_log (entity_id, rev)",
                std::mem::take(&mut changes),
            )
            .await?;
        }
    }
    copy(&mut tx, "change_log (entity_id, rev)", changes).await?;
    let cached = names.counts.properties + names.counts.schemas + names.planned.len() > 0;
    store::announce(&mut tx, cached).await?;
    tx.commit().await?;

    // For good query plans from the start; the import is complete without it.
    let tables = TABLES.join(", ");
    let analyze = format!("ANALYZE {tables}, property_key, schema_key, change_log");
    if let Err(e) = sqlx::query(&analyze).execute(&mut db).await {
        tracing::warn!(error = %e, "ANALYZE failed");
    }
    Ok(())
}

/// Constraints can only fail if someone else wrote since the check.
fn conflict(e: sqlx::Error) -> ImportError {
    match &e {
        sqlx::Error::Database(db) if db.constraint().is_some() => ImportError::Failed(format!(
            "someone else wrote to the database meanwhile ({db}); nothing was imported, run the import again"
        )),
        _ => e.into(),
    }
}
