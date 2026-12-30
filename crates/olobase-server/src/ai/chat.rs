//! `POST /ai/chat`: explains the control panel and the open page. It gets the
//! page only from the request, so it knows no more than the user sees, and it
//! has no way to change anything: the answer is text. For what the short
//! guide does not say, the model can ask for sections of the documentation.

use super::*;
use crate::documentation;

/// How the panel and the terms work; the same for everyone.
const GUIDE: &str = include_str!("guide.md");

/// Messages of one conversation, the new question included.
const MESSAGES: usize = 20;
const ANSWER_MAX: usize = 20_000;
/// Characters of the open document; the rest is cut off.
const DOCUMENT_MAX: usize = 40_000;
/// Names explained to the model for one page.
const NAMES: usize = 300;
const NOTES: usize = 50;
const SCHEMAS: usize = 50;
/// Subtypes looked at in all, and named for one type.
const SUBTYPES: usize = 500;
const SUBTYPES_NAMED: usize = 30;
/// How often the model may ask for sections of the documentation, how many
/// at a time, and the characters it gets of each.
const READ_ROUNDS: usize = 2;
const READS: usize = 4;
const READ_MAX: usize = 8_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ChatRequest {
    /// The conversation so far, oldest first; the last one is the question.
    messages: Vec<Message>,
    /// What the user looks at. Absent: they do not want to share it.
    page: Option<Page>,
    /// Language of the labels.
    lang: Option<String>,
    provider: Option<Uuid>,
    model: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: Role,
    text: String,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Assistant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    name: String,
    /// The open entity, with changes that are not saved yet.
    document: Option<Value>,
    /// Errors and warnings shown on the page.
    #[serde(default)]
    notes: Vec<String>,
}

fn check(messages: &[Message]) -> Result<(), String> {
    if messages.is_empty() || messages.len() > MESSAGES {
        return Err(format!("`messages` takes 1 to {MESSAGES} messages"));
    }
    for (i, m) in messages.iter().enumerate() {
        // In turns, and the user has the last word.
        let from_user = (messages.len() - i) % 2 == 1;
        if (m.role == Role::User) != from_user {
            return Err("`messages` must take turns and end with one of the role `user`".into());
        }
        let max = if from_user { QUESTION_MAX } else { ANSWER_MAX };
        if m.text.trim().is_empty() || m.text.chars().count() > max {
            return Err(format!(
                "`messages[{i}].text` must have 1 to {max} characters"
            ));
        }
    }
    if messages[0].role != Role::User {
        return Err("`messages` must start with one of the role `user`".into());
    }
    Ok(())
}

pub async fn chat(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers)?;
    let input: ChatRequest = parse_json(&body)?;
    check(&input.messages).map_err(ApiError::BadRequest)?;
    let chain = lang_chain(&state, &input.lang)?;
    let provider = provider_with_model(&state, input.provider, input.model.as_deref()).await?;
    let key = key_for(&state, &actor, &provider).await?;
    state
        .ai_limit
        .take(&actor.id, Instant::now())
        .map_err(ApiError::TooManyRequests)?;

    let system = format!(
        "{GUIDE}{}\n{}",
        documentation::outline(),
        schemas_text(&state, &chain).await?
    );
    let mut turns: Vec<Turn> = input
        .messages
        .into_iter()
        .map(|m| Turn {
            role: match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            },
            text: m.text,
        })
        .collect();
    let question = turns.last_mut().expect("checked: not empty");
    // Only with the new question: the page may have changed since the others.
    question.text = match input.page {
        Some(p) => format!(
            "{}\n# Question\n{}",
            page_text(&state, p, &chain).await?,
            question.text
        ),
        None => format!(
            "(The user chose not to send the open page along.)\n\n# Question\n{}",
            question.text
        ),
    };
    let asked = answer(&state, &provider, key.as_deref(), &system, turns).await;
    let (text, usage, sources) = asked.map_err(|e| {
        tracing::warn!(provider = %provider.name, model = %provider.model, error = %e, "language model failed");
        e.public(key.is_some())
    })?;
    tracing::info!(
        actor = %actor.id, provider = %provider.name, model = %provider.model,
        input_tokens = usage.input_tokens, output_tokens = usage.output_tokens,
        sections = sources.len(), "chat"
    );
    Ok(Json(json!({
        "text": text,
        "sources": sources.iter().map(|s| json!({
            "path": s.path, "page": s.page, "title": s.title,
        })).collect::<Vec<_>>(),
        "provider": { "id": provider.id, "name": provider.name },
        "model": provider.model,
        "usage": usage,
    }))
    .into_response())
}

/// Asks, and hands over the sections of the documentation that the model
/// wants to read. Returns the answer, its cost and those sections.
async fn answer(
    state: &AppState,
    provider: &AiProvider,
    key: Option<&str>,
    system: &str,
    mut turns: Vec<Turn>,
) -> Result<(String, Usage, Vec<&'static documentation::Section>), ModelError> {
    let mut total = Usage::default();
    let mut sources: Vec<&documentation::Section> = Vec::new();
    for round in 0.. {
        let (text, usage) = state
            .ai
            .ask(provider, key, system, &turns, &Log::new())
            .await?;
        total.input_tokens += usage.input_tokens;
        total.output_tokens += usage.output_tokens;
        let (wanted, rest) = wants_to_read(&text);
        if wanted.is_empty() || round == READ_ROUNDS {
            if rest.is_empty() {
                return Err(ModelError::Empty);
            }
            return Ok((rest, total, sources));
        }
        let mut found = String::from("# From the documentation\n");
        for path in wanted {
            match documentation::read(&path, READ_MAX) {
                Some((s, text)) => {
                    if !sources.iter().any(|x| x.path == s.path) {
                        sources.push(s);
                    }
                    found += &format!("\n({path})\n{text}");
                }
                None => found += &format!("\nThere is no section {}.\n", quoted(&path)),
            }
        }
        found += if round + 1 == READ_ROUNDS {
            "\n(Now answer the question. You cannot read more; if something is still missing, say so.)"
        } else {
            "\n(Now answer the question, in its language.)"
        };
        turns.push(Turn {
            role: "assistant",
            text,
        });
        turns.push(Turn {
            role: "user",
            text: found,
        });
    }
    unreachable!("the loop returns")
}

/// The sections named in lines like `READ: guide/concepts/schemas#subtypes`,
/// and the text without these lines.
fn wants_to_read(text: &str) -> (Vec<String>, String) {
    let mut wanted: Vec<String> = Vec::new();
    let mut rest = String::new();
    for line in text.lines() {
        let start = line.trim_start_matches(['-', '*', '`', ' ']);
        if let Some(path) = start.strip_prefix("READ:") {
            let path: String = path
                .trim_matches([' ', '"', '`', '*', '/'])
                .chars()
                .take(200)
                .collect();
            if !path.is_empty() && !wanted.contains(&path) && wanted.len() < READS {
                wanted.push(path);
            }
        } else {
            rest += line;
            rest.push('\n');
        }
    }
    (wanted, rest.trim().to_owned())
}

/// What each schema expects, in words. The same text for the same schemas and
/// language, so that providers can cache it.
async fn schemas_text(state: &AppState, chain: &[LangTag]) -> Result<String, ApiError> {
    let schemas = state.catalog.schemas();
    let mut out = String::new();
    if schemas.is_empty() {
        return Ok(out);
    }
    let mut ids = BTreeSet::new();
    for s in schemas.iter().take(SCHEMAS) {
        ids.insert(s.id.to_string());
        let nested = s.doc.fields.iter().flat_map(|f| f.qualifiers.iter());
        for f in s.doc.fields.iter().chain(nested) {
            ids.insert(f.property.to_string());
            ids.extend(f.target.iter().flat_map(items_of));
        }
        ids.extend(s.doc.applies_to.iter().flat_map(items_of));
    }
    let types: Vec<String> = ids.iter().filter(|i| i.starts_with('E')).cloned().collect();
    let subtypes = subtypes_of(state, &types).await?;
    ids.extend(subtypes.values().flatten().take(NAMES).cloned());
    let ids: Vec<String> = ids.into_iter().collect();
    let labels = labels_in(state, &ids, chain).await?;
    let named = |id: &str| format!("{id}{}", label_of(&labels, id));
    let list = |ids: Vec<String>| -> String {
        let l: Vec<String> = ids.iter().map(|i| named(i)).collect();
        l.join(" or ")
    };
    out += "\n# The schemas of this installation\n";
    for s in schemas.iter().take(SCHEMAS) {
        out += &format!("{}: for items of type ", named(&s.id.to_string()));
        out += &list(s.doc.applies_to.iter().flat_map(items_of).collect());
        if s.doc.include_subtypes {
            out += ", subtypes included";
        }
        if !s.doc.languages.is_empty() {
            let l: Vec<String> = s.doc.languages.iter().map(ToString::to_string).collect();
            out += &format!("; labels expected in {}", l.join(", "));
        }
        out += ". Fields:";
        for f in &s.doc.fields {
            out += &format!("\n- {}", named(&f.property.to_string()));
            if f.required {
                out += ", required";
            }
            if !f.multiple {
                out += ", one value";
            }
            if f.reference {
                out += ", source expected";
            }
            if let Some(t) = &f.target {
                out += &format!(", linked items should be {}", list(items_of(t).collect()));
            }
            for q in &f.qualifiers {
                out += &format!(", qualifier {}", named(&q.property.to_string()));
                if q.required {
                    out += " (required)";
                }
            }
        }
        out.push('\n');
    }
    if schemas.len() > SCHEMAS {
        out += &format!("… and {} more.\n", schemas.len() - SCHEMAS);
    }
    if !types.is_empty() {
        out += "\n# The types in these schemas and their subtypes, direct or not\n";
    }
    for t in &types {
        let below = subtypes.get(t).map(Vec::as_slice).unwrap_or_default();
        let mut l: Vec<String> = below
            .iter()
            .take(SUBTYPES_NAMED)
            .map(|i| named(i))
            .collect();
        if below.len() > SUBTYPES_NAMED {
            l.push(format!("and {} more", below.len() - SUBTYPES_NAMED));
        }
        let l = if l.is_empty() {
            "none".to_owned()
        } else {
            l.join(", ")
        };
        out += &format!("- {}: {l}\n", named(t));
    }
    Ok(out)
}

/// The subtypes of each of `types`; those without any are left out.
async fn subtypes_of(
    state: &AppState,
    types: &[String],
) -> Result<BTreeMap<String, Vec<String>>, ApiError> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Some(property) = state.catalog.subtype_property() else {
        return Ok(out);
    };
    let below = store::with_subtypes(&state.pool, property, types).await?;
    let below: BTreeSet<_> = below.iter().filter_map(|t| t.parse().ok()).collect();
    let below = below.into_iter().take(SUBTYPES).collect();
    for (t, above) in store::supertypes_of(&state.pool, property, below).await? {
        for up in above.iter().map(ToString::to_string) {
            if types.contains(&up) {
                out.entry(up).or_default().push(t.to_string());
            }
        }
    }
    Ok(out)
}

fn items_of(t: &olobase_core::TypeFilter) -> impl Iterator<Item = String> + '_ {
    t.values().flatten().map(ToString::to_string)
}

/// The open page: its document, the names behind the IDs in it, and what the
/// panel says about it.
async fn page_text(state: &AppState, page: Page, chain: &[LangTag]) -> Result<String, ApiError> {
    let mut out = format!("# The page the user looks at\n{}\n", quoted(&page.name));
    if let Some(mut document) = page.document {
        let mut ids = BTreeSet::new();
        let mut keys = BTreeMap::new();
        tidy(state, &mut document, &mut ids, &mut keys);
        let text = document.to_string();
        let cut: String = text.chars().take(DOCUMENT_MAX).collect();
        out +=
            &format!("Its content, with changes that may not be saved yet:\n```json\n{cut}\n```\n");
        if cut.len() < text.len() {
            out += "(It is longer; the rest is cut off here.)\n";
        }
        let ids: Vec<String> = ids.iter().map(ToString::to_string).take(NAMES).collect();
        let labels = labels_in(state, &ids, chain).await?;
        let descriptions = store::terms(&state.pool, &ids, "description").await?;
        if !ids.is_empty() {
            out += "The names in it:\n";
        }
        for id in &ids {
            out += &format!("{id}{}", label_of(&labels, id));
            if let Some(p) = id.parse().ok().and_then(|p| state.catalog.get(p)) {
                let datatype = json!(p.datatype);
                out += &format!(", datatype {}", datatype.as_str().unwrap_or_default());
            }
            if let Some(key) = keys.get(id) {
                out += &format!(", written as {key}");
            }
            if let Some((_, d)) = descriptions
                .get(id)
                .and_then(|m| olobase_core::lang::pick(m, chain))
            {
                out += &format!(", description {}", quoted(d));
            }
            out.push('\n');
        }
    }
    if !page.notes.is_empty() {
        out += "Messages shown on the page:\n";
        for n in page.notes.iter().take(NOTES) {
            let n: String = n.split_whitespace().collect::<Vec<_>>().join(" ");
            out += &format!("- {}\n", n.chars().take(500).collect::<String>());
        }
    }
    Ok(out)
}

/// Collects the entities a document mentions, by ID or property key, and
/// drops the statement IDs, which only cost tokens.
fn tidy(
    state: &AppState,
    v: &mut Value,
    ids: &mut BTreeSet<EntityId>,
    keys: &mut BTreeMap<String, String>,
) {
    match v {
        Value::Object(map) => {
            map.retain(|k, v| k != "id" || !v.as_str().is_some_and(|s| Uuid::parse_str(s).is_ok()));
            for (k, v) in map.iter_mut() {
                if let Ok(id) = k.parse() {
                    ids.insert(id);
                } else if v.is_array()
                    && let Some(p) = state.catalog.resolve_key(k)
                {
                    ids.insert(p.into());
                    keys.insert(p.to_string(), k.clone());
                }
                tidy(state, v, ids, keys);
            }
        }
        Value::Array(list) => {
            for v in list {
                tidy(state, v, ids, keys);
            }
        }
        Value::String(s) => {
            if let Ok(id) = s.parse() {
                ids.insert(id);
            } else if let Some(p) = state.catalog.resolve_key(s) {
                // A field of a schema: `"property": "start_date"`.
                ids.insert(p.into());
                keys.insert(p.to_string(), s.clone());
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(roles: &str) -> Vec<Message> {
        let one = |c| Message {
            role: if c == 'u' {
                Role::User
            } else {
                Role::Assistant
            },
            text: "x".into(),
        };
        roles.chars().map(one).collect()
    }

    #[test]
    fn finds_what_to_read() {
        let (wanted, rest) = wants_to_read(
            "Let me look.\n- READ: `guide/wikidata`\n**READ:** guide/index\nREAD: /api/search#a\nREAD: api/search#a\nREAD:",
        );
        assert_eq!(wanted, ["guide/wikidata", "guide/index", "api/search#a"]);
        assert_eq!(rest, "Let me look.");
        let text = "**Read** the page.\n\nThe READ: part.";
        assert_eq!(wants_to_read(text), (vec![], text.to_owned()));
        assert_eq!(wants_to_read(&"READ: a\n".repeat(9)).0.len(), 1);
        let many: String = (0..9).map(|i| format!("READ: p{i}\n")).collect();
        assert_eq!(wants_to_read(&many).0.len(), READS);
    }

    #[test]
    fn messages_take_turns() {
        for good in ["u", "uau", "uauau"] {
            assert!(check(&talk(good)).is_ok(), "{good}");
        }
        for bad in [
            "",
            "a",
            "ua",
            "uu",
            "au",
            &"ua".repeat(10),
            &format!("{}u", "ua".repeat(10)),
        ] {
            assert!(check(&talk(bad)).is_err(), "{bad}");
        }
        let mut long = talk("uau");
        long[1].text = "x".repeat(QUESTION_MAX + 1);
        assert!(check(&long).is_ok(), "answers may be longer");
        long[2].text = "x".repeat(QUESTION_MAX + 1);
        assert!(check(&long).is_err());
    }
}
