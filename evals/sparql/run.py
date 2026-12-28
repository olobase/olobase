#!/usr/bin/env python3
"""How well does a language model write SPARQL for Olobase?

Starts an Olobase of its own (PostgreSQL and QLever in Docker, the server from
this checkout), loads the example graph, asks `POST /ai/sparql` every question
and compares what the queries find with the right answers. Everything is
removed again at the end; other installations are not touched.

    python3 evals/sparql/run.py check    # no model: tests the questions themselves
    python3 evals/sparql/run.py ask --base-url https://… --model NAME

`ask` sends the questions to a provider, which may cost money. It reads the
API key from OLOBASE_EVAL_KEY or asks for it. See README.md.
"""

import argparse
import getpass
import hashlib
import http.server
import itertools
import json
import os
import pwd
import re
import secrets
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime
from decimal import Decimal, InvalidOperation
from pathlib import Path

import graph

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
PROJECT = "olobase-eval"
PG_PORT, QLEVER_PORT, PORT = 55995, 7095, 8095
URL = f"http://127.0.0.1:{PORT}"


# --- The server ------------------------------------------------------------


class Server:
    """A fresh installation for one run, with random passwords."""

    def __enter__(self):
        self.token = secrets.token_hex(16)
        self.password = secrets.token_hex(16)
        self.qlever_token = secrets.token_hex(16)
        self.process = None
        self.ids = {}
        subprocess.run(["cargo", "build", "--quiet", "--bin", "olobase"], cwd=ROOT, check=True)
        try:
            self.start()
        except BaseException:
            self.__exit__()
            raise
        return self

    def compose(self, *args):
        env = os.environ | {
            "POSTGRES_HOST_PORT": str(PG_PORT),
            "QLEVER_HOST_PORT": str(QLEVER_PORT),
            "POSTGRES_PASSWORD": "olobase",
            "OLOBASE_QLEVER_TOKEN": self.qlever_token,
            "COMPOSE_PROFILES": "",
        }
        # Not the settings of a real installation in deploy/.env.
        command = ["docker", "compose", "-p", PROJECT, "--env-file", os.devnull, "-f", str(ROOT / "deploy/docker-compose.yml")]
        done = subprocess.run([*command, *args], env=env, capture_output=True, text=True)
        if done.returncode:
            raise SystemExit(f"docker compose {args[0]} failed:\n{done.stderr}")

    def start(self):
        # What an interrupted run may have left.
        self.compose("down", "--volumes")
        self.compose("up", "--detach", "--wait", "postgres", "qlever")
        binary = ROOT / "target/debug/olobase"
        hashed = subprocess.run([binary, "admin-password"], input=self.password + "\n", capture_output=True, text=True, check=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith("OLOBASE_")} | {
            "DATABASE_URL": f"postgres://olobase:olobase@127.0.0.1:{PG_PORT}/olobase",
            "OLOBASE_LISTEN": f"127.0.0.1:{PORT}",
            "OLOBASE_BASE_IRI": URL,
            "OLOBASE_QLEVER_URL": f"http://127.0.0.1:{QLEVER_PORT}",
            "OLOBASE_QLEVER_TOKEN": self.qlever_token,
            "OLOBASE_TOKENS": f"eval=sha256:{hashlib.sha256(self.token.encode()).hexdigest()}",
            "OLOBASE_ADMIN_PASSWORD_HASH": hashed.stdout.strip(),
            "OLOBASE_SESSION_SECRET": secrets.token_hex(32),
            "OLOBASE_SECRET_KEY": secrets.token_hex(32),
            "OLOBASE_AI_HOURLY": "10000",
            "RUST_LOG": "warn",
        }
        self.process = subprocess.Popen([binary], env=env)
        self.wait(lambda h: h["database"])
        status, r = self.call("POST", "/entities/batch", {"entities": graph.ENTITIES})
        if status != 200:
            raise SystemExit(f"the graph was refused: {json.dumps(r, indent=1)}")
        # `solen` -> E33, and `author` -> P16 for properties.
        for e in r["entities"]:
            self.ids[e["local_id"].removeprefix("_:").removeprefix("p_")] = e["id"]
        self.wait(lambda h: h["qlever"] and h["sync_lag"] == 0)

    def wait(self, ready):
        for _ in range(120):
            if self.process.poll() is not None:
                raise SystemExit("the server stopped")
            try:
                if ready(self.call("GET", "/health")[1]):
                    return
            except (OSError, KeyError):
                pass
            time.sleep(0.25)
        raise SystemExit("the server does not get ready")

    def __exit__(self, *_):
        if self.process:
            self.process.terminate()
            self.process.wait()
        self.compose("down", "--volumes")

    def call(self, method, path, body=None, token=None):
        data = None if body is None else json.dumps(body).encode()
        headers = {"Authorization": f"Bearer {token or self.token}", "Content-Type": "application/json"}
        return send(urllib.request.Request(URL + path, data, headers, method=method))

    def use_model(self, api, base_url, model, key):
        _, session = self.call("POST", "/auth/login", {"username": "admin", "password": self.password})
        body = {"name": model[:100], "api": api, "base_url": base_url, "model": model, "needs_key": bool(key), "is_default": True}
        status, r = self.call("POST", "/admin/ai-providers", body, session["token"])
        if status != 201:
            raise SystemExit(f"the model was refused: {json.dumps(r)}")
        if key:
            # The questions are asked with this user's own key.
            status, r = self.call("PUT", "/ai/keys", {"base_url": r["base_url"], "api_key": key})
            if status != 204:
                raise SystemExit(f"the API key was refused: {json.dumps(r)}")

    def with_ids(self, query):
        """`obe:@solen` -> `obe:E33`."""
        return re.sub(r"\b(ob\w*:)@(\w+)", lambda m: m[1] + self.ids[m[2]], query)

    def find(self, query):
        """The rows a query finds, or the answer to ASK; raises ValueError if it fails."""
        data = urllib.parse.urlencode({"query": query}).encode()
        status, r = send(urllib.request.Request(URL + "/sparql", data, {"Accept": "application/sparql-results+json"}))
        if status != 200:
            # The query engine has its own form of errors.
            raise ValueError(str(r.get("exception") or r.get("error") if isinstance(r, dict) else r)[:600])
        if "boolean" in r:
            return r["boolean"]
        if "results" not in r:
            raise ValueError("not a SELECT or ASK query")
        names = r["head"]["vars"]
        return [tuple(plain(b.get(n)) for n in names) for b in r["results"]["bindings"]]

    def expected(self, q):
        if not isinstance(q["expect"], list):
            return q["expect"]
        value = lambda v: None if v is None else self.ids[v[1:]] if isinstance(v, str) and v.startswith("@") else plain({"type": "literal", "value": str(v)})
        return [tuple(map(value, row)) for row in q["expect"]]


def send(request):
    try:
        with urllib.request.urlopen(request, timeout=1800) as r:
            text = r.read()
            return r.status, json.loads(text) if text else None
    except urllib.error.HTTPError as e:
        text = e.read().decode(errors="replace")
        try:
            return e.code, json.loads(text)
        except ValueError:
            return e.code, text


def plain(term):
    """A value to compare: the ID of an entity, a number, or the text."""
    if term is None:
        return None
    if term["type"] == "bnode":
        return "unknown value"
    value = term["value"].removeprefix(URL + "/entity/")
    try:
        return round(Decimal(value), 2).normalize()
    except InvalidOperation:
        return value


# --- Judging ---------------------------------------------------------------


def same(found, right, ordered=False):
    """Whether the rows are right. Names of columns, further columns and
    repeated rows do not matter, the order only if the question asks for one."""
    if not isinstance(right, list) or not isinstance(found, list):
        return type(found) is type(right) and found == right
    width = len(found[0]) if found else 0
    for columns in itertools.permutations(range(width), len(right[0])):
        rows = list(dict.fromkeys(tuple(row[c] for c in columns) for row in found))
        if rows == right if ordered else set(rows) == set(right):
            return True
    return False


def judge(server, q, answer):
    """(verdict, detail) for an answer of `/ai/sparql`."""
    query = answer["query"]
    if q["expect"] is None:
        return ("right", "") if query is None else ("wrong", "wrote a query although the data cannot answer this")
    if query is None:
        return "no query", answer["explanation"]
    try:
        found = server.find(query)
    except ValueError as e:
        return "fails", str(e)
    right = server.expected(q)
    if same(found, right, q.get("ordered", False)):
        return "right", ""
    text = lambda v: f"{v:f}" if isinstance(v, Decimal) else str(v)
    show = lambda rows: rows if isinstance(rows, bool) else f"{len(rows)} rows " + str([[text(v) for v in r] for r in rows[:5]])
    return "wrong", f"found {show(found)}, right is {show(right)}"


def ask(server, q):
    body = {"task": q.get("task", "write"), "lang": q.get("lang", "en")}
    if "question" in q:
        body["question"] = q["question"]
    if "given" in q:
        body["query"] = server.with_ids(q["given"])
        if body["task"] == "fix":
            try:
                server.find(body["query"])
            except ValueError as e:
                body["error"] = str(e)
    return server.call("POST", "/ai/sparql", body)


def run(server, questions, pause=0.0, waits=(20, 40, 60)):
    results, failures = [], 0
    for i, q in enumerate(questions):
        if i:
            time.sleep(pause)
        started = time.monotonic()
        status, answer = ask(server, q)
        for wait in waits:
            if status == 200 or "busy" not in str(answer):
                break
            print(f"        busy; asking again in {wait} s", flush=True)
            time.sleep(wait)
            started = time.monotonic()
            status, answer = ask(server, q)
        result = {"id": q["id"], "topic": q.get("topic"), "seconds": round(time.monotonic() - started, 1)}
        if status == 200:
            failures = 0
            verdict, detail = judge(server, q, answer)
            result |= {"query": answer["query"], "explanation": answer["explanation"], "usage": answer["usage"]}
        else:
            failures += 1
            verdict, detail = "no answer", answer["error"]["message"] if isinstance(answer, dict) else str(answer)
        results.append(result | {"verdict": verdict, "detail": detail})
        print(f"{verdict:>9}  {q['id']}  ({result['seconds']} s)" + (f"\n           {detail}" if detail else ""), flush=True)
        if failures == 3:
            print("Three questions in a row without an answer; stopping.")
            break
    return results


def summary(results):
    judged = [r for r in results if r["verdict"] != "no answer"]
    right = sum(r["verdict"] == "right" for r in judged)
    tokens = lambda k: sum(r["usage"][k] for r in judged)
    text = f"{right} of {len(judged)} right"
    if len(judged) < len(results):
        text += f"; {len(results) - len(judged)} without an answer, not counted"
    return f"{text}. Tokens: {tokens('input_tokens')} in, {tokens('output_tokens')} out."


# --- Without a model -------------------------------------------------------


class Stub(http.server.BaseHTTPRequestHandler):
    """A provider that knows the right queries, to test everything but the model."""

    answers = []
    asked = 0
    characters = 0

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        request = body["messages"][-1]["content"]
        Stub.asked += 1
        Stub.characters += sum(len(m["content"]) for m in body["messages"])
        text = next(text for mark, text in self.answers if mark in request)
        out = json.dumps({"choices": [{"message": {"content": text}}], "usage": {}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *_):
        pass


def check(server, questions):
    good = True
    for q in questions:
        if q["query"] is None:
            continue
        try:
            found = server.find(server.with_ids(q["query"]))
        except ValueError as e:
            found = f"error: {e}"
        if not same(found, server.expected(q), q.get("ordered", False)):
            good = False
            print(f"{q['id']}: the reference query finds {found}, expected {server.expected(q)}")
        if q.get("task") == "fix":
            try:
                broken = not same(server.find(server.with_ids(q["given"])), server.expected(q))
            except ValueError:
                broken = True
            if not broken:
                good = False
                print(f"{q['id']}: the query to correct is right already")
    # The whole way through the server, with a model that is always right.
    for q in questions:
        mark = server.with_ids(q["given"]) if "given" in q else q["question"]
        query = q["query"] and server.with_ids(q["query"])
        Stub.answers.append((mark, f"```sparql\n{query}\n```\nIt works." if query else "The data has no temperatures."))
    stub = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Stub)
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    server.use_model("openai", f"http://127.0.0.1:{stub.server_port}/v1", "stub", "")
    results = run(server, questions)
    good &= all(r["verdict"] == "right" for r in results)
    print(f"\n{len(questions)} questions, {Stub.asked} requests, {Stub.characters // Stub.asked} characters per request on average.")
    print("All is well." if good else "Something is wrong, see above.")
    return good


# --- Command line ----------------------------------------------------------


def main():
    parser = argparse.ArgumentParser(description="How well does a language model write SPARQL for Olobase?")
    parser.add_argument("command", choices=["check", "ask"])
    parser.add_argument("--model", help="the model's name at the provider")
    parser.add_argument("--api", choices=["openai", "anthropic"], default="openai")
    parser.add_argument("--base-url", default="", help="address of the API; default: OpenAI's or Anthropic's")
    parser.add_argument("--only", help="IDs of questions, separated by commas")
    parser.add_argument("--pause", type=float, default=0, help="seconds between questions, for providers with a limit per minute")
    args = parser.parse_args()
    questions = json.loads((HERE / "questions.json").read_text())
    if args.only:
        only = args.only.split(",")
        if unknown := set(only) - {q["id"] for q in questions}:
            parser.error(f"no such question: {', '.join(sorted(unknown))}")
        questions = [q for q in questions if q["id"] in only]
    # `kill` too must remove the containers.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))

    if args.command == "ask" and not args.model:
        parser.error("ask needs --model")
    for program in ("cargo", "docker"):
        if not shutil.which(program):
            hint = ""
            if os.geteuid() == 0 and (owner := (ROOT / "Cargo.toml").stat().st_uid):
                hint = f" You are root; run this as {pwd.getpwuid(owner).pw_name}, who owns these files."
            sys.exit(f"`{program}` is not installed for this user.{hint}")

    if args.command == "check":
        with Server() as server:
            sys.exit(0 if check(server, questions) else 1)
    key = os.environ.get("OLOBASE_EVAL_KEY")
    if key is None:
        key = getpass.getpass("API key (empty: none): ")
    with Server() as server:
        server.use_model(args.api, args.base_url, args.model, key.strip())
        results = run(server, questions, args.pause)
    print("\n" + summary(results))
    folder = HERE / "results"
    folder.mkdir(exist_ok=True)
    name = re.sub(r"[^\w.-]+", "-", args.model)
    file = folder / f"{datetime.now():%Y-%m-%d-%H%M}-{name}.json"
    file.write_text(json.dumps({"model": args.model, "summary": summary(results), "results": results}, indent=2, ensure_ascii=False) + "\n")
    print(f"Queries and explanations: {file}")


if __name__ == "__main__":
    main()
