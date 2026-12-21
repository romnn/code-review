"""Builds one blind folder per judge from `task sweep`'s captures, with the canaries mixed in.

Usage: python3 scripts/qa/judge/folders.py <out> <judges>

Each folder holds items/<id>/<revision>-<file>.txt, the full-height review-tui hunks view of each
changed file, and manifests/<id>.md, the scenario's intent, edits and want. The scenarios are
split among the judges; each also gets the canaries whose scenario it does not judge, under ids
of their own, so that no judge can tell a canary by comparing it with its scenario.
<out>/key.json maps every folder's ids back to scenarios and is never shown to a judge. A
judge's brief is brief.md beside this script with `{FOLDER}` set to its folder.
"""

import json
import random
import shutil
import sys
from pathlib import Path

here = Path(__file__).resolve().parent
repo = here.parents[2]
out, judges = Path(sys.argv[1]), int(sys.argv[2])
# The #264 examples as review-tui showed them before their fix: a judge that scores one above 4
# is discarded.
CANARIES = {
    name: here / "canaries" / f"{name}.txt"
    for name in ["rewritten-chain-under-new-binding", "function-rewritten-after-review"]
}
VIEW = "hunks-folded-full.txt"

random.seed(262)
sweep = repo / "target/sweep"


def manifest_md(name):
    manifest = json.loads((repo / "tests/scenarios" / name / "manifest.json").read_text())
    edits = "\n".join(f"- {edit}" for edit in manifest["edits"])
    revisions = len(manifest["revisions"])
    return (
        f"Revisions: {revisions}\n\n## Intent\n\n{manifest['intent']}\n\n"
        f"## Edits\n\n{edits}\n\n## Want\n\n{manifest['want']}\n"
    )


def captures(name):
    found = []
    for capture in sorted((sweep / name).rglob(VIEW)):
        relative = capture.parent.relative_to(sweep / name)
        revision, *path = relative.parts
        found.append((f"r{revision}-" + "__".join(path) + ".txt", capture))
    return found


def canary_capture(name, text_path):
    # The canary shows the file the real item shows last, at that item's last revision.
    real = captures(name)
    file_name = real[-1][0] if real else "r1-file.txt"
    return [(file_name, text_path)]


names = sorted(path.name for path in (repo / "tests/scenarios").iterdir() if path.is_dir())
random.shuffle(names)
groups = [names[index::judges] for index in range(judges)]
# Each judge sees at least one canary, so the two scenarios they copy go to different judges.
first, second = CANARIES
holder = next(group for group in groups if first in group)
if second in holder:
    other = next(group for group in groups if group is not holder)
    swap = other[0]
    holder[holder.index(second)], other[0] = swap, second
if out.exists():
    shutil.rmtree(out)
key = {}
for number, group in enumerate(groups, start=1):
    folder = out / f"j{number}"
    entries = [(name, captures(name), False) for name in group]
    entries += [
        (name, canary_capture(name, text), True)
        for name, text in CANARIES.items()
        if name not in group
    ]
    random.shuffle(entries)
    key[folder.name] = {}
    for index, (name, files, canary) in enumerate(entries, start=1):
        item = f"{index:02d}"
        key[folder.name][item] = {"scenario": name, "canary": canary}
        (folder / "items" / item).mkdir(parents=True)
        for file_name, source in files:
            shutil.copy(source, folder / "items" / item / file_name)
        (folder / "manifests").mkdir(exist_ok=True)
        (folder / "manifests" / f"{item}.md").write_text(manifest_md(name))
(out / "key.json").write_text(json.dumps(key, indent=2))
for folder, items in key.items():
    canaries = [item for item, entry in items.items() if entry["canary"]]
    print(folder, len(items), "items, canaries", canaries)
