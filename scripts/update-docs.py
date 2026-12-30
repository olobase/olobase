#!/usr/bin/env python3
"""Puts the documentation into the server, so that a language model can read
the sections it needs, and those of the running version.

    scripts/update-docs.py [folder of olobase-docs]     (default: ../olobase-docs)

Run it when the documentation has changed, at the latest before a release.
Writes crates/olobase-server/src/documentation.json: the sections in order,
each with its address below the documentation site.
"""
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
OUT = HERE / "crates/olobase-server/src/documentation.json"


def plain(text):
    """Markdown of a heading or a line, without links and tags."""
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    return re.sub(r"</?span[^>]*>", "", text)


def slug(title, used):
    """The anchor Docusaurus gives a heading."""
    s = re.sub(r"[^\w\- ]", "", title.lower()).replace(" ", "-")
    n = used.get(s, 0)
    used[s] = n + 1
    return f"{s}-{n}" if n else s


def sections(area, folder, file):
    head, body = re.match(r"---\n(.*?)\n---\n(.*)", file.read_text(), re.S).groups()
    fields = dict(re.findall(r"^(\w+): *(.+)$", head, re.M))
    page = "/".join([area, *file.relative_to(folder).with_suffix("").parts])
    page = re.sub(r"/index$", "", page)
    title = fields["title"].strip('"')
    out = [{"path": page, "page": title, "title": title, "level": 1,
            "text": fields.get("description", "").strip('"') + "\n"}]
    used, code = {}, False
    for line in body.splitlines():
        if line.lstrip().startswith("```"):
            code = not code
        elif not code:
            heading = re.match(r"(#{1,4}) (.*)", line)
            if heading:
                name = re.sub(r"[`*]", "", plain(heading.group(2))).strip()
                anchor = slug(name, used)
                if len(heading.group(1)) > 1:
                    out.append({"path": f"{page}#{anchor}", "page": title, "title": name,
                                "level": len(heading.group(1)), "text": ""})
                continue
            if re.match(r"\s*(!\[|</?Tab|import .* from '@)", line):
                continue
            line = plain(line)
        out[-1]["text"] += line + "\n"
    for s in out:
        s["text"] = re.sub(r"\n{3,}", "\n\n", s["text"]).strip()
    return out


def main():
    docs = Path(sys.argv[1]) if len(sys.argv) > 1 else HERE.parent / "olobase-docs"
    found = []
    for area in ("guide", "api"):
        folder = docs / f"docs-{area}"
        files = sorted(folder.rglob("*.md"), key=lambda f: (f.name != "index.md", str(f)))
        for f in files:
            found += sections(area, folder, f)
    if len(found) < 100:
        sys.exit(f"only {len(found)} sections found in {docs}")
    OUT.write_text(json.dumps(found, ensure_ascii=False, indent=1) + "\n")
    print(f"{len(found)} sections, {OUT.stat().st_size // 1024} KB: {OUT.relative_to(HERE)}")


main()
