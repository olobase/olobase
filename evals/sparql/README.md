# How well does a model write SPARQL?

30 questions with known answers for `POST /ai/sparql`, the help behind
**Ask AI** in the panel. Use them to compare language models, or to see whether
a change to the instructions in `crates/olobase-server/src/ai.rs` helps.

| File | |
|---|---|
| `graph.py` | The example data: cities, museums, people, books, paintings, events. All made up, so a model cannot answer from memory. |
| `questions.json` | The questions (24 in English, 3 in Turkish, 3 in German), each with a correct query and the right answer. |
| `run.py` | Asks and judges. Python 3.11 or newer, no packages. |

Requirements: Docker with the Compose plugin, Rust and Python. Every run starts
an Olobase of its own on the local ports 8095, 7095 and 55995 and removes it at
the end. Your own installation and its data are not touched.

## Without a model

```sh
python3 evals/sparql/run.py check
```

Free, about 20 seconds. Tests that the correct queries give the right answers,
and the whole way through the server with a stand-in for the provider. Run it
after changing the data or the questions.

## With a model

```sh
python3 evals/sparql/run.py ask --model gemini-3.8-flash --pause 10 \
  --base-url https://generativelanguage.googleapis.com/v1beta/openai

python3 evals/sparql/run.py ask --api anthropic --model claude-opus-5-6
```

It asks for the API key without showing it, or takes it from the environment
variable `OLOBASE_EVAL_KEY`. The questions and the example data go to the
provider, and **the provider may charge for them**: expect one to three
requests per question. `--only born-in-city,alias` asks only some of them;
`--pause` helps with limits per minute.

At the end you see how many answers were right and how many tokens they took.
The queries and explanations are in `results/`, which is not part of the
repository.

| Verdict | |
|---|---|
| `right` | The query finds the right rows. How it is written, the names of its columns and further columns do not matter; the order only when the question asks for one. |
| `wrong` | It runs, but finds something else. |
| `fails` | The query engine refuses it. |
| `no query` | The model says that it cannot answer, but it could. |
| `no answer` | The provider did not answer. Not counted. |

Models do not answer the same way every time: a difference of one or two
questions between two runs means little.
