# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

"""Group the slow read ops of a window by how they were served.

Usage: python3 slow.py <window> <actions.jsonl>... [--min-ms 5000] [--profile]
       (window: 12h, 7d, 3w, or an ISO date, as for roots.py)

--profile adds all-read baselines (including fast calls) by command,
build, route and reason. Phase values are per-invocation sums of recorded
steps. Missing phases stay unknown. Percentiles use nearest ranks.

Each slow line is attributed from its `serve` steps (pixel >= #241): the
route that answered, the in-process reason, and the phase that took the
most time. Lines are grouped on (command, route, reason, phase) with their
count, total and worst duration, and the invocation ids of the three worst,
so every number in the report can be re-opened. A line without `serve`
predates the field and lands in the `unattributed` group: its cause is
unknown, and a warm replay will not reproduce a cold start.

`recall` counts only for its read subcommands (`search`, `ask`,
`context`, `show`, `sessions`, `status`): `index`, `embed`, `setup`,
`export` and `daemon` write, and a slow ingest is not a slow answer.

Runs of pixel's own test suite are counted apart, never mixed into the
groups: a cwd under a `crates/` directory, or in the system temp dir
(`/var/folders/` on macOS, `/tmp/` on Linux) except the `/tmp/pxwt/`
worktrees the skill reads on purpose.

A line is counted once, by its `invocation_id`, however many logs hold it:
a worktree bootstrap that copies the main checkout's `.pixel/` copies its
`actions.jsonl` too (four copies of one `find-symbol` on 2026-10-16 read as
`n=4 repos=4`). `repos` counts the distinct `cwd` the calls ran in, not the
files they were read from.
"""
import collections, datetime, json, re, sys

UTC = datetime.timezone.utc
READ_OPS = re.compile(r"(search-|find-).*|what-changed|impact|who-calls|call-path|scope-task|pack-context|recall|status|repo-state")
RECALL_READS = {"search", "ask", "context", "show", "sessions", "status"}
PHASES = ("probe_ms", "start_ms", "request_ms", "open_ms", "handle_ms")
TEST_CWD = re.compile(r"/crates/|^/(private/)?var/folders/|^/(private/)?tmp/(?!pxwt/)")


def is_read_op(event):
    """A read op by command, and for `recall` by the subcommand in `args`
    (`args` may open on global flags: `--metrics off recall show …`)."""
    command = event.get("command", "")
    if not READ_OPS.fullmatch(command):
        return False
    if command != "recall":
        return True
    words = event.get("args", "").split()
    after = words[words.index("recall") + 1:] if "recall" in words else []
    return bool(after) and after[0] in RECALL_READS


def parse_window(arg, now):
    m = re.fullmatch(r"(\d+)([hdw])", arg)
    if m:
        hours = {"h": 1, "d": 24, "w": 168}[m.group(2)] * int(m.group(1))
        return now - datetime.timedelta(hours=hours)
    start = datetime.datetime.fromisoformat(arg)
    return start if start.tzinfo else start.replace(tzinfo=UTC)


def attribute(event):
    """(route, reason, dominant phase) of one event; the step with the
    longest phase decides, since the first request usually pays a cold start."""
    best = None
    for step in event.get("serve") or []:
        for phase in PHASES:
            ms = step.get(phase)
            if isinstance(ms, int) and (best is None or ms > best[0]):
                best = (ms, step.get("route", "?"), step.get("reason", "-"), phase)
    if best is None:
        return ("unattributed", "-", "-")
    return best[1:]


def identity(event):
    """What makes two log lines one invocation: its id, or for a line
    without one its pid, time and arguments."""
    return event.get("invocation_id") or (event.get("pid"), event.get("ts_ms"), event.get("args"))


def collect(paths, since_ms, min_ms, profiles=None):
    """(groups, test-suite lines skipped, copies dropped) over `paths`."""
    groups = collections.defaultdict(list)
    skipped = copies = 0
    seen = set()
    for path in paths:
        with open(path) as log:
            for line in log:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if (event.get("ts_ms", 0) < since_ms
                        or (profiles is None and event.get("duration_ms", 0) < min_ms)
                        or not is_read_op(event)):
                    continue
                if identity(event) in seen:
                    copies += 1
                    continue
                seen.add(identity(event))
                if TEST_CWD.search(event.get("cwd", "")):
                    skipped += 1
                    continue
                key = (event["command"],) + attribute(event)
                if profiles is not None:
                    build = (event.get("provenance") or {}).get("build_commit") or "unknown"
                    command, route, reason, _ = key
                    if command == "what-changed" and "--tests" in (event.get("args") or "").split():
                        command += " --tests"
                    profile = profiles.setdefault((command, route, reason, build), collections.defaultdict(list))
                    profile["duration_ms"].append(event.get("duration_ms", 0))
                    for phase in PHASES:
                        times = [step[phase] for step in event.get("serve") or []
                                 if type(step.get(phase)) is int]
                        if times:
                            profile[phase].append(sum(times))
                    if event.get("duration_ms", 0) < min_ms:
                        continue
                groups[key].append((event["duration_ms"], event.get("invocation_id", "?"), event.get("cwd", path)))
    return groups, skipped, copies


def distribution(values):
    ordered = sorted(values)
    def rank(percent):
        return ordered[(len(ordered) * percent - 1) // 100]
    return f"n={len(values)} p50={rank(50)} p95={rank(95)} max={ordered[-1]}"


def main(argv):
    profiles = None
    if "--profile" in argv:
        profiles = {}
        argv.remove("--profile")
    min_ms = 5000
    if "--min-ms" in argv:
        i = argv.index("--min-ms")
        min_ms = int(argv[i + 1])
        del argv[i:i + 2]
    if len(argv) < 2:
        sys.exit(__doc__)
    since_ms = parse_window(argv[0], datetime.datetime.now(UTC)).timestamp() * 1000
    groups, skipped, copies = collect(argv[1:], since_ms, min_ms, profiles)
    print(f"slow read ops >= {min_ms} ms since {argv[0]}: {sum(map(len, groups.values()))} line(s)"
          f", {skipped} from the test suite left out, {copies} copied line(s) counted once")
    for (command, route, reason, build), phases in sorted((profiles or {}).items()):
        print(f"all reads {command} {route} {reason} build={build}")
        for phase, values in phases.items():
            print(f"  {phase} {distribution(values)}")
    for key, rows in sorted(groups.items(), key=lambda kv: -sum(r[0] for r in kv[1])):
        rows.sort(reverse=True)
        command, route, reason, phase = key
        repos = len({r[2] for r in rows})
        worst = ", ".join(r[1] for r in rows[:3])
        print(f"{command:<15} {route:<14} {reason:<19} {phase:<10} n={len(rows):<3} repos={repos} "
              f"total={sum(r[0] for r in rows)} max={rows[0][0]}  worst: {worst}")


if __name__ == "__main__":
    main(sys.argv[1:])
