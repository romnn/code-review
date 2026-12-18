#!/usr/bin/env bash
# Captures every revision of every scenario under tests/scenarios/ in review-gui and review-tui
# for the visual sweep (`task sweep`), and writes target/sweep/index.md, which sets each
# scenario's intent, edits and want beside its captures.
#
# Usage: scripts/qa/sweep.sh
#
# An ignored test, `export_every_scenario` in crates/review-ui/src/model/scenarios.rs, builds each
# revision on a demo of its own under target/scenarios/<scenario>/<revision>/, which the apps
# open as the range main..feature. Each changed file is shown in every view of VIEWS below, and
# its captures land in target/sweep/<scenario>/<revision>/<file>/, under the file's own path:
# <view>.png from review-gui in a 1600x1000 window, with the system's fonts as in
# `task screenshots`, and from review-tui <view>-80x24.{txt,ansi} and <view>-full.{txt,ansi},
# the latter 160 columns wide and tall enough for every row of the diff, and at least 24 rows
# so that the files show.
#
# Needs what scripts/qa/run.sh needs for both front ends, and python3.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"
scenarios=$root/target/scenarios
sweep=$root/target/sweep

# The views, each as `<name>:<view>:<approved>:<layout>`, the configuration's `[diff]` keys.
VIEWS=(
    hunks-folded:hunks:folded:unified
    hunks-shown:hunks:shown:unified
    file:file:folded:unified
    side-by-side:hunks:folded:side-by-side
)
# review-tui's screen at full height, in columns, and the rows it starts with.
TUI_WIDTH=160
TUI_ROWS=50

rm -rf "$scenarios" "$sweep"
cargo nextest run -P default -p review-ui --run-ignored only --no-tests fail \
    -E 'test(=model::scenarios::export_every_scenario)'
cargo build --quiet -p review-gui -p review-tui

mkdir -p "$sweep/config"
for entry in "${VIEWS[@]}"; do
    IFS=: read -r name view approved layout <<<"$entry"
    cat >"$sweep/config/$name.toml" <<EOF
# Written by scripts/qa/sweep.sh for one run; the app may remember settings in it.
[diff]
view = "$view"
approved = "$approved"
layout = "$layout"
EOF
done

# Plays the QA script `$2` in front end `$1`, keeping its files and shots under `$3`, at the
# harness's own sizes, which the full-height measurement counts on.
play() {
    if ! env -u QA_SIZE -u QA_RESIZE QA_FRONT_END="$1" QA_OUT="$3" scripts/qa/run.sh "$2" \
        "$root/target/debug/review-$1" >"$3/$1.log" 2>&1; then
        tail -n 20 "$3/$1.log" >&2
        exit 1
    fi
}

# Prints the manifest `$1`'s intent, edits and want as Markdown.
manifest() {
    python3 -I - "$1" <<'EOF'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as file:
    manifest = json.load(file)
print(f"**Intent.** {manifest['intent']}\n")
print("**Edits.**\n")
for edit in manifest["edits"]:
    print(f"- {edit}")
print(f"\n**Want.** {manifest['want']}")
EOF
}

# Captures the revision built in `$1` into `$2` and lists its captures in index.md.
capture() {
    local built=$1 out=$2 path entry name answer rows viewport height launch at listed
    # The harness splits a launch line at spaces, and the apps run in the checkout, so the paths
    # it names are the checkout's own.
    local open="launch -C ${built#"$root"/}/repo --data-dir ${built#"$root"/}/data"
    local config=${sweep#"$root"/}/config
    # The files the review shows: the feature branch against its merge base with main.
    listed=$(git --git-dir "$built/repo" diff --name-only main...feature)
    local -a files=()
    mapfile -t files <<<"$listed"
    if [[ -z $listed ]]; then
        echo "sweep: $built changes no file" >&2
        exit 1
    fi
    mkdir -p "$out"

    # review-tui first says how many rows each view of each file has.
    : >"$out/measure.qa"
    for path in "${files[@]}"; do
        for entry in "${VIEWS[@]}"; do
            printf '%s\n' "$open --config $config/${entry%%:*}.toml main..feature" \
                "file $path" "state" >>"$out/measure.qa"
        done
    done
    play tui "$out/measure.qa" "$out"
    local -a heights=()
    while IFS= read -r answer; do
        rows=$(grep -oE '"row_count":[0-9]+' <<<"$answer" | head -n 1)
        viewport=$(grep -oE '"viewport":\[[0-9]+,[0-9]+,[0-9]+,[0-9]+\]' <<<"$answer" | head -n 1)
        viewport=${viewport%]}
        height=$((${rows#*:} + TUI_ROWS - ${viewport##*,}))
        heights+=($((height > 24 ? height : 24)))
    done < <(awk -F '\t' '$1 == "state" && shown { print } { shown = $1 ~ /^file / }' "$out/answers.log")

    : >"$out/gui.qa"
    : >"$out/tui.qa"
    local index=0
    for path in "${files[@]}"; do
        mkdir -p "$out/$path"
        printf '\n### Revision %s: %s\n\n' "${out##*/}" "\`$path\`" >>"$sweep/index.md"
        printf '| View | review-gui | review-tui 80×24 | review-tui full height |\n|---|---|---|---|\n' \
            >>"$sweep/index.md"
        for entry in "${VIEWS[@]}"; do
            name=${entry%%:*}
            launch="$open --config $config/$name.toml main..feature"
            printf '%s\n' "$launch" "file $path" "shot $path/$name" >>"$out/gui.qa"
            printf '%s\n' "$launch" "resize 80x24" "file $path" "shot $path/$name-80x24" \
                "$launch" "resize ${TUI_WIDTH}x${heights[index]}" "file $path" \
                "shot $path/$name-full" >>"$out/tui.qa"
            index=$((index + 1))
            # Angle brackets keep a destination with spaces one link.
            at=${out#"$sweep"/}/$path/$name
            printf '| %s | [png](<%s.png>) | [txt](<%s-80x24.txt>) · [ansi](<%s-80x24.ansi>) | [txt](<%s-full.txt>) · [ansi](<%s-full.ansi>) |\n' \
                "$name" "$at" "$at" "$at" "$at" "$at" >>"$sweep/index.md"
        done
    done
    play gui "$out/gui.qa" "$out"
    play tui "$out/tui.qa" "$out"
    rm -f "$out"/{measure.qa,gui.qa,tui.qa,gui.log,tui.log,app.log,answers.log,sway.conf,sway.log}
}

printf '# Scenario sweep\n\nWhat each scenario under tests/scenarios/ should show, beside what review-gui and review-tui show.\n' \
    >"$sweep/index.md"
for fixture in tests/scenarios/*/; do
    scenario=$(basename "$fixture")
    printf '\n## %s\n\n' "$scenario" >>"$sweep/index.md"
    manifest "$fixture/manifest.json" >>"$sweep/index.md"
    for built in "$scenarios/$scenario"/*/; do
        built=${built%/}
        echo "sweep: $scenario revision ${built##*/}"
        capture "$built" "$sweep/$scenario/${built##*/}"
    done
done
echo "sweep: wrote $sweep/index.md"
