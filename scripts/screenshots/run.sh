#!/usr/bin/env bash
# Regenerates the documentation's screenshots of review-gui and review-tui from the built-in
# demo (`task screenshots`), or a gallery of every theme in every diff style
# (`task screenshots:gallery`).
#
# Usage: scripts/screenshots/run.sh [--gallery] [--front-end gui|tui]
#
# The QA harness drives both apps for each theme in THEMES below.
# review-gui renders in headless sway, where grim captures its window.
# Ghost Shot renders review-tui's ANSI captures with its embedded fonts and captures the image
# and PDF comparisons from a live terminal that speaks Kitty graphics.
#
# Every scene lands under target/screenshots/all/ with -light added for the light theme.
# README.md selects which images are compressed and copied into docs/screenshots/.
# The gallery stays under target/screenshots/gallery/.
#
# Needs sway and grim for review-gui, Ghost Shot for review-tui, and pngquant and oxipng for both.
# mise.toml lists all but sway and grim.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"
work="$root/target/screenshots"
mkdir -p "$work"

gallery=false
front_ends=(gui tui)
while (($#)); do
    case $1 in
        --gallery) gallery=true ;;
        --front-end)
            front_ends=("${2:?--front-end takes gui or tui}")
            shift
            ;;
        *)
            echo "screenshots: unknown argument $1" >&2
            exit 2
            ;;
    esac
    shift
done

# The committed images' themes, as `<theme>:<suffix>`: the default dark theme names the plain
# images, and GitHub Light, chosen for the clearest contrast and the most familiar diff colors,
# the `-light` ones.
THEMES=(carbonfox: github-light:-light)
# The diff styles the gallery shows each theme in.
STYLES=(plain bold soft)
# review-tui's screen in cells: wide enough for the files and a diff's longest lines, and tall
# enough for the demo's tree.
TUI_SIZE=150x44
# review-gui's window in logical pixels, shot at twice its pixels for sharp text.
GUI_SIZE=1200x750
GUI_SCALE=2

need() {
    local tool
    for tool in "$@"; do
        if ! command -v "$tool" >/dev/null; then
            echo "screenshots: $tool not found; run mise install, or install it" >&2
            exit 1
        fi
    done
}

for front_end in "${front_ends[@]}"; do
    case $front_end in
        gui) need sway grim pngquant oxipng ;;
        tui) need ghost-shot pngquant oxipng ;;
        *)
            echo "screenshots: --front-end is gui or tui, not $front_end" >&2
            exit 2
            ;;
    esac
done

# The first cell's fill is the theme's panel color, which also fills the terminal frame.
terminal_background() {
    local red green blue
    IFS=';' read -r _ _ red green blue < <(head -n 1 "$1" |
        grep -oE '48;2;[0-9]+;[0-9]+;[0-9]+' | head -n 1)
    printf '#%02x%02x%02x' "$red" "$green" "$blue"
}

tui_render=(
    ghost-shot --font jetbrains-mono --window --border.radius 8
    --shadow.blur 8 --shadow.y 3 --shadow.color '#00000055'
)

# The live app sends the same Kitty uploads and placements as it does to a reviewer's terminal.
shoot_graphics() {
    local shots=$1 scene=$2 size=$3 background
    background=$(terminal_background "$shots/hero.ansi")
    env -u NO_COLOR -u TMUX -u TMUX_PANE \
        CODE_REVIEW_DEMO_DIR="$shots/live-demo" XDG_STATE_HOME="$shots/live-state" \
        CODE_REVIEW_CONFIG="$work/config/folded.toml" \
        "${tui_render[@]}" --execute './target/debug/review-tui --demo' \
        --scenario "scripts/screenshots/$scene.scenario" --size "$size" \
        --env TERM=xterm-ghostty --background "$background" --output "$shots/$scene.png"
}

# Writes the PNG `$1` to `$2` with its colors reduced to a palette, which halves the size of these
# flat-colored screens with no difference visible even zoomed in, and then compresses it
# losslessly. Both steps give the same bytes for the same input. An image pngquant cannot
# reduce at that quality is copied whole.
compress() {
    local status=0
    pngquant --quality 90-100 --speed 1 --strip --force --output "$2" "$1" || status=$?
    case $status in
        0) ;;
        99) cp "$1" "$2" ;;
        *) exit "$status" ;;
    esac
    oxipng --quiet --opt 4 --strip safe "$2"
}

# Writes the configuration `$1` with the theme `$2`, the diff style `$3`, and the approved hunks
# and layout `$4` and `$5`, in the hunks view, whose headers the scenes show, and the normal
# density, which sets each gap of unchanged lines apart with one blank row on both sides.
write_config() {
    mkdir -p "$(dirname "$1")"
    cat >"$1" <<EOF
# Written by scripts/screenshots/run.sh for one run; the app may remember settings in it.
[theme]
name = "$2"

[diff]
style = "$3"
density = "normal"
approved = "$4"
layout = "$5"
view = "hunks"
EOF
}

# Plays the QA script `$2` in front end `$1`, keeping its files under `$3`.
play() {
    local front_end=$1 script=$2 out=$3
    local -a env=(QA_FRONT_END="$front_end" QA_OUT="$out")
    if [[ $front_end == gui ]]; then
        env+=(QA_SIZE="$GUI_SIZE" QA_SCALE="$GUI_SCALE")
    else
        env+=(QA_RESIZE="$TUI_SIZE")
    fi
    rm -rf "$out"
    if ! env "${env[@]}" scripts/qa/run.sh "$script" >"$out.log" 2>&1; then
        tail -n 20 "$out.log" >&2
        exit 1
    fi
}

# Collects the shots under `$2` into `$3`, with the theme suffix `$4`.
collect() {
    local front_end=$1 shots=$2 into=$3 suffix=$4
    local shot name background
    mkdir -p "$into"
    if [[ $front_end == tui ]]; then
        for shot in "$shots"/*.ansi; do
            name=$(basename "$shot" .ansi)
            background=$(terminal_background "$shot")
            "${tui_render[@]}" "$shot" --background "$background" --output "$into/$name$suffix.png"
            echo "wrote ${into#"$root"/}/$name$suffix.png"
        done
    fi
    for shot in "$shots"/*.png; do
        [[ -f $shot ]] || continue
        name=$(basename "$shot" .png)
        cp "$shot" "$into/$name$suffix.png"
        echo "wrote ${into#"$root"/}/$name$suffix.png"
    done
}

# Every scene, in every theme of THEMES, then the ones README.md shows into docs/screenshots/.
screenshots() {
    local front_end=$1 entry theme suffix shots
    local into="$work/all/$front_end"
    rm -rf "$into"
    for entry in "${THEMES[@]}"; do
        theme=${entry%%:*}
        suffix=${entry#*:}
        # scenes.qa reads these paths.
        write_config "$work/config/folded.toml" "$theme" bold folded unified
        write_config "$work/config/shown.toml" "$theme" bold shown unified
        write_config "$work/config/side-by-side.toml" "$theme" bold folded side-by-side
        shots="$work/$front_end-$theme"
        play "$front_end" scripts/screenshots/scenes.qa "$shots"
        if [[ $front_end == tui ]]; then
            shoot_graphics "$shots" image-pixels 100x24
            shoot_graphics "$shots" pdf-pages 100x34
        fi
        collect "$front_end" "$shots" "$into" "$suffix"
    done
    publish "$front_end"
}

# Copies the images of front end `$1` that README.md shows from target/screenshots/all/ into
# docs/screenshots/, compressed, and deletes the others there.
publish() {
    local front_end=$1 path
    local into="$root/docs/screenshots/$front_end"
    local -a shown=()
    mapfile -t shown < <(grep -oE "docs/screenshots/$front_end/[A-Za-z0-9._-]+\.png" README.md | sort -u)
    for path in "${shown[@]}"; do
        if [[ ! -f $work/all/$front_end/${path##*/} ]]; then
            echo "screenshots: README.md shows $path, which no scene in scripts/screenshots/scenes.qa renders" >&2
            exit 1
        fi
    done
    mkdir -p "$into"
    for path in "$into"/*.png; do
        if [[ -f $path ]] && ! printf '%s\n' "${shown[@]}" | grep -qxF "${path#"$root"/}"; then
            rm "$path"
            echo "deleted ${path#"$root"/}"
        fi
    done
    for path in "${shown[@]}"; do
        compress "$work/all/$front_end/${path##*/}" "$root/$path"
        echo "wrote $path"
    done
}

# Scenes of a diff with its approved hunks shown: in every theme, the files with the cursor on
# them (`tree`), which no diff style changes; and in every theme and diff style, the open hunk
# that rewrites a function selected, its wholly new lines beside lines it edited, so the marks
# of changed words show (`diff`), and text selected across that hunk's lines (`select`).
gallery() {
    local front_end=$1 file theme style config
    local script="$work/gallery.qa" launch="--demo"
    : >"$script"
    for file in crates/review-ui/themes/*.toml; do
        theme=$(basename "$file" .toml)
        for style in "${STYLES[@]}"; do
            config="$work/gallery-config/$theme-$style.toml"
            write_config "$config" "$theme" "$style" shown unified
            # Only the first launch builds the demo; the others reopen it.
            printf '%s\n' "launch $launch --config $config" "file src/engine.rs" >>"$script"
            if [[ $style == "${STYLES[0]}" ]]; then
                printf '%s\n' "shot $theme-tree" >>"$script"
            fi
            printf '%s\n' "key 0" "shot $theme-$style-diff" "gui drag 560 222 520 370" \
                "tui drag 75 10 95 15" "shot $theme-$style-select" >>"$script"
            launch="--demo-revision 1"
        done
    done
    play "$front_end" "$script" "$work/gallery-$front_end"
    rm -rf "$work/gallery/$front_end"
    collect "$front_end" "$work/gallery-$front_end" "$work/gallery/$front_end" ""
}

for front_end in "${front_ends[@]}"; do
    if $gallery; then
        gallery "$front_end"
    else
        screenshots "$front_end"
    fi
done
