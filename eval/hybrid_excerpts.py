#!/usr/bin/env python3
# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Pair a captured region pack with an equal-token hybrid excerpt on a public fixture."""

import collections
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import unicodedata

STOP = set(
    "the where how does with that this are from why what which and into can for find explain "
    "check inspect review trace code then une des les sur dans est que sont pour avec comment "
    "apres quand fait verifie explique analyse puis avant quel quelle cette fichier fonction".split()
)
PREFIX = r"^(?:(?:pub(?:\(.*?\))?|async|unsafe|export|inline)\s+)*"
DECL = re.compile(PREFIX + r"(?:fn|def|struct|enum|trait|class|const|mod)\s+")
METHOD = re.compile(PREFIX + r"(?:fn|def)\s+")
CLAUSE = r",?\s+(?:then|puis|and (?=write|prepare|review|propose|draft)|et (?=propose|prepare|prépare|rédige))\b"


def tokens(text):
    text = re.sub("([a-z])([A-Z])", r"\1 \2", text)
    text = unicodedata.normalize("NFKD", text.lower()).encode("ascii", "ignore").decode()
    return {re.sub("(ing|ed|es|s)$", "", w) if len(w) > 5 else w
            for w in re.findall("[a-z]{3,}", text) if w not in STOP}


def index(root):
    """Build once per frozen checkout. Request paths never select files to open."""
    docs = {}
    frequency = collections.Counter()
    root = root.resolve()
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=root, env=env)
    for path in tracked.decode().split("\0"):
        if not path.startswith(("crates/", "src/", "lib/")) or not path.endswith((".rs", ".rb", ".zig")):
            continue
        if re.search(r"/(tests?|fixtures?|vendor|examples?)/|_test[s]?\.", path):
            continue
        file = root / path
        if file.resolve() != file or not file.is_file() or file.stat().st_size > 1_000_000:
            continue
        lines = file.read_text(errors="replace").splitlines()
        head = tokens(path)
        seen = head.copy()
        chunks = []
        for i, line in enumerate(lines):
            if len(line) > 250 or not DECL.match(line.strip()):
                continue
            name = tokens(line.split("(")[0])
            context = tokens(" ".join(lines[max(0, i - 5):i + 10]))
            chunks.append((i, line.strip(), name, context))
            seen.update(name | context)
        if chunks:
            docs[path] = head, chunks, lines
            frequency.update(seen)
    return docs, {w: math.log((len(docs) + 1) / (n + .5)) for w, n in frequency.items()}


def winner(docs, idf, order, question, brief):
    # Score each intent independently. Suppress duplicate declarations only
    # after choosing the highest scoring method in each file.
    candidates = []
    for clause in re.split(CLAUSE, question, flags=re.I):
        terms = tokens(clause)

        def score(words):
            return sum(idf.get(w, 0) for w in sorted(terms & words))

        for rank, path in enumerate(order[:12]):
            if path not in docs:
                continue
            head, chunks, _ = docs[path]
            hits = [(score(body) + 2 * score(name) + score(head), -i, line)
                    for i, line, name, body in chunks if METHOD.match(line)
                    and (terms & name or len(terms & body) >= 2 or (terms & head and terms & body))]
            if hits:
                value, pos, line = max(hits)
                if line not in brief:
                    candidates.append((value, -rank, path, -pos, line))
    if not candidates:
        return None
    _, neg_rank, path, pos, line = max(candidates)
    lines = docs[path][2]
    if neg_rank < -3 or re.search(r"\bfn test_|#\[(?:\w+::)?test\]", "\n".join(lines[max(0, pos-3):pos+1])):
        return None
    parts = re.split(r",?\s+(?:then|puis)\b", question, flags=re.I)
    terms = tokens(max(parts, key=lambda x: len(tokens(x)))) - tokens(
        "determine explain find check review test version default process prepare update modify object name file function value")
    name = tokens(line.split("(")[0]) & terms
    if not name:
        return None
    if len(name | (terms & tokens(path))) < 2 and path not in brief:
        owners = sum(any(name & nm for _, _, nm, _ in docs[f][1]) for f in order[:12] if f in docs)
        if owners != 1:
            return None
    return path, pos, line


def excerpt(lines, pos):
    chunk = ""
    for line in lines[pos+1:pos+13]:
        if len((chunk + "\n" + line).encode()) > 512:
            break
        chunk += "\n" + line
        if line.strip() in ("end", "}") and len(line)-len(line.lstrip()) <= len(lines[pos])-len(lines[pos].lstrip()):
            break
    return chunk


def variant(snapshot, order, question, brief, encode, decode):
    """Keep the original on abstention or if fitting would truncate the lead."""
    if not brief.startswith("[PIXEL:BRIEF]\nregion pack — searched ") or brief.count("\n") < 4:
        return brief
    header = brief.split("\n", 2)[1]
    if " in the symbol graph and text index:" not in header:
        return brief
    pick = winner(*snapshot, order, question, brief)
    if not pick:
        return brief
    path, pos, line = pick
    short = (header.replace("region pack — searched ", "Graph+text: ")
             .replace(" in the symbol graph and text index:", ":")
             .replace(" definition(s)", " defs").replace(" usage block(s)", " uses")
             .replace(" code site(s) found", " sites").replace(" test(s) listed", " tests")
             .replace("Lines are exact source, numbered.", "Exact lines."))
    lead = f"{short}\nLead {path}:{pos+1} {line}"
    if len(lead.encode()) > len(header.encode()):
        return brief
    lead += excerpt(snapshot[0][path][2], pos)
    candidate = brief.replace(header, lead, 1)
    head, *footer = candidate.rsplit("\n", 2)
    tail = "\n".join(footer)
    budget = len(encode(brief))
    ids = encode(head)
    gap = budget - len(encode(candidate))
    if gap >= 0:
        ids += encode(" ·" * (gap + 3))
    for n in range(len(ids), max(0, len(ids)-450), -1):
        try:
            prefix = decode(ids[:n]).rstrip()
        except UnicodeDecodeError:
            continue
        if lead.rstrip() not in prefix:
            return brief
        result = prefix + " …\n" + tail
        count = len(encode(result))
        if count == budget:
            return result
        if count < budget:
            # Mirror the frozen arm, including which ellipsis gets the spacer.
            padded = result.replace(" …", " · …", 1)
            if len(encode(padded)) == budget:
                return padded
    return brief


def main():
    import tiktoken

    enc = tiktoken.get_encoding("o200k_base")
    snapshot = index(Path(sys.argv[1]).resolve())
    for line in sys.stdin:
        row = json.loads(line)
        result = variant(snapshot, row["order"], row["q"], row["base"],
                         lambda s: enc.encode(s, disallowed_special=()),
                         lambda ids: enc.decode(ids, errors="strict"))
        print(json.dumps({"base": row["base"], "excerpt": result, "tokens": len(enc.encode_ordinary(result))}))


if __name__ == "__main__":
    main()
