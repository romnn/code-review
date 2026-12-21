"""Builds five blind folders for judges from `task sweep`'s captures, with the canaries mixed in.

Usage: python3 scripts/qa/judge/folders.py <out>

<out> must not exist yet. Each folder <out>/j<n>/ holds items/<id>/r<revision>/<file path>.png,
review-tui's full-height hunks view of each changed file, and manifests/<id>.md, the scenario's
intent, edits and want. The scenarios are dealt among the five judges, each a share, and each judge
also gets the canaries whose scenario it does not judge, under ids of their own, so that no judge
sees one scenario twice. Every capture is cropped of its two-row status bar, which differs between
the tool's versions, and rendered with ghost-shot, so a canary looks like any other item.
<out>/key.json maps every folder's ids back to scenarios and is never shown to a judge. A judge's
brief is brief.md beside this script with `{FOLDER}` set to its folder.
"""

import json
import random
import re
import subprocess
import sys
import tempfile
from pathlib import Path

JUDGES = 5
CAPTURE = "hunks-folded-full.ansi"
# The status bar's rows at the bottom of every capture.
STATUS_ROWS = 2

here = Path(__file__).resolve().parent
repo = here.parents[2]
sweep = repo / "target/sweep"
scenarios = repo / "tests/scenarios"
# The #264 examples as review-tui showed them before their fix, captured as the sweep captures:
# a judge that scores one above 4 is discarded.
canaries = here / "canaries"
out = Path(sys.argv[1])


def manifest(name):
    return json.loads((scenarios / name / "manifest.json").read_text())


def manifest_md(name):
    found = manifest(name)
    edits = "\n".join(f"- {edit}" for edit in found["edits"])
    return (
        f"Revisions: {len(found['revisions'])}\n\n## Intent\n\n{found['intent']}\n\n"
        f"## Edits\n\n{edits}\n\n## Want\n\n{found['want']}\n"
    )


def captures(root, name):
    """Each revision's captures of scenario `name` under `root`, as (revision, file path, capture);
    exits when a revision the manifest lists has none."""
    found = []
    for revision in range(1, len(manifest(name)["revisions"]) + 1):
        shots = sorted((root / name / str(revision)).rglob(CAPTURE))
        if not shots:
            sys.exit(f"folders: {root / name / str(revision)} holds no {CAPTURE}")
        base = root / name / str(revision)
        found += [(revision, shot.parent.relative_to(base), shot) for shot in shots]
    return found


def render(capture, png):
    text = capture.read_text(encoding="utf-8")
    rows = text.splitlines()[:-STATUS_ROWS]
    background = re.search(r"48;2;(\d+);(\d+);(\d+)", rows[0])
    color = "#{:02x}{:02x}{:02x}".format(*map(int, background.groups())) if background else "#000000"
    png.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", suffix=".ansi", encoding="utf-8") as cropped:
        cropped.write("\n".join(rows) + "\n")
        cropped.flush()
        subprocess.run(
            ["ghost-shot", "--font", "jetbrains-mono", cropped.name,
             "--background", color, "--output", str(png)],
            check=True,
            capture_output=True,
        )


names = sorted(path.name for path in scenarios.iterdir() if path.is_dir())
copied = sorted(path.name for path in canaries.iterdir() if path.is_dir())
random.seed(262)
random.shuffle(names)
# The scenarios the canaries copy go first, to different judges, so each judge gets a canary.
names = copied + [name for name in names if name not in copied]
groups = [names[index::JUDGES] for index in range(JUDGES)]
out.mkdir(parents=True)
key = {}
for number, group in enumerate(groups, start=1):
    folder = out / f"j{number}"
    entries = [(name, captures(sweep, name), False) for name in group]
    entries += [(name, captures(canaries, name), True) for name in copied if name not in group]
    random.shuffle(entries)
    key[folder.name] = {}
    for index, (name, shots, canary) in enumerate(entries, start=1):
        item = f"{index:02d}"
        key[folder.name][item] = {"scenario": name, "canary": canary}
        for revision, path, shot in shots:
            render(shot, folder / "items" / item / f"r{revision}" / f"{path}.png")
        (folder / "manifests").mkdir(parents=True, exist_ok=True)
        (folder / "manifests" / f"{item}.md").write_text(manifest_md(name))
    brief = (here / "brief.md").read_text().replace("{FOLDER}", str(folder.resolve()))
    (out / f"brief-{folder.name}.md").write_text(brief)
(out / "key.json").write_text(json.dumps(key, indent=2))
for folder, items in key.items():
    marked = [item for item, entry in items.items() if entry["canary"]]
    print(f"{folder}: {len(items)} items, canaries {marked}")
