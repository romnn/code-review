#!/usr/bin/env bash
# Checks the Linux artifacts of a snapshot release that goreleaser left in its dist directory,
# as `task build:goreleaser` runs it:
#   - goreleaser built `cr` for each of the four Linux targets, static and for glibc;
#   - the Homebrew cask installs the glibc archives on Linux, by URL and checksum;
#   - the static musl binaries have no interpreter and need no shared library;
#   - the glibc binaries, and the pdfium library each embeds, need no glibc symbol newer than
#     2.28;
#   - the static and the glibc binary for this machine's architecture each extract the text of
#     a changed PDF, which loads its engine, hayro or pdfium, as `cr --version` never does. No
#     terminal there shows images, so the extraction smoke renders no page.
#
# Usage: scripts/release/check.sh [dist]
#
# The dist directory defaults to goreleaser-dist. The extraction smoke opens the demo's PDF,
# changed between its base and head, in each `cr`, with review state of its own, under a tmux
# server on a socket of its own, which the check always stops.
# Needs python3, readelf, git and tmux.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
dist=$(realpath "${1:-$root/goreleaser-dist}")
glibc=2.28
targets=(x86_64-unknown-linux-musl aarch64-unknown-linux-musl
    x86_64-unknown-linux-gnu.2.28 aarch64-unknown-linux-gnu.2.28)

work=$(mktemp -d -t code-review-release-check.XXXXXX)
tmux_socket=$work/tmux.sock
cleanup() {
    tmux -S "$tmux_socket" kill-server 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "release check: $*" >&2
    exit 1
}

# Each Linux binary goreleaser built, as `<target> <path>` lines.
linux_binaries() {
    python3 -I - "$dist/artifacts.json" <<'EOF'
import json
import sys

with open(sys.argv[1]) as artifacts:
    for artifact in json.load(artifacts):
        if artifact.get("type") == "Binary" and artifact.get("goos") == "linux":
            print(artifact["target"], artifact["path"])
EOF
}

# The cask installs, on Linux, the glibc archive for each architecture, with its checksum.
check_cask() {
    local cask="$dist/homebrew/Casks/code-review.rb"
    [[ -f $cask ]] || fail "no cask at $cask"
    python3 -I - "$cask" "$dist/checksums.txt" <<'EOF'
import re
import sys

cask = open(sys.argv[1]).read()
sums = {}
for line in open(sys.argv[2]):
    digest, name = line.split()
    sums[name] = digest
version = re.search(r'^  version "([^"]+)"', cask, re.M)
linux = re.search(r"^  on_linux do\n(.*?)^  end\n", cask, re.M | re.S)
if not version or not linux:
    sys.exit("the cask has no version or no on_linux block")
found = []
for arch in re.findall(r"^    on_\w+ do\n(.*?)^    end\n", linux.group(1), re.M | re.S):
    url = re.search(r'url "([^"]+)"', arch)
    digest = re.search(r'sha256 "([0-9a-f]+)"', arch)
    if not url or not digest:
        sys.exit(f"a Linux architecture of the cask lacks a url or a checksum: {arch}")
    name = url.group(1).rsplit("/", 1)[-1].replace("#{version}", version.group(1))
    if sums.get(name) != digest.group(1):
        sys.exit(f"the cask's checksum of {name} is {digest.group(1)}, not {sums.get(name)}")
    found.append(name)
    print(f"cask: {name} {digest.group(1)}")
expected = [r"_linux_amd64_gnu\.tar\.gz$", r"_linux_arm64_gnu\.tar\.gz$"]
if len(found) != 2 or not all(any(re.search(p, name) for name in found) for p in expected):
    sys.exit(f"the cask's Linux archives are {found}, not the two _gnu ones")
EOF
}

# The newest glibc symbol version the ELF file `$1` needs.
newest_glibc() {
    readelf --version-info --wide "$1" |
        grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' |
        sed 's/^GLIBC_//' |
        sort -uV |
        tail -n 1
}

# `$1`, a glibc version, is at most the one the release targets.
within_glibc() {
    [[ $(printf '%s\n%s\n' "$1" "$glibc" | sort -V | tail -n 1) == "$glibc" ]]
}

check_static() {
    local binary=$1 headers dynamic
    headers=$(readelf --program-headers --wide "$binary")
    dynamic=$(readelf --dynamic --wide "$binary")
    if grep -q 'program interpreter' <<<"$headers"; then
        fail "$binary asks for an interpreter"
    fi
    if grep -q '(NEEDED)' <<<"$dynamic"; then
        fail "$binary needs shared libraries: $(grep '(NEEDED)' <<<"$dynamic")"
    fi
    echo "static: $binary has no interpreter and needs no library"
}

# The pdfium library pdfium-embed's build script wrote for `$1` whose bytes the binary `$2`
# holds, which is the library it embeds.
embedded_pdfium() {
    local target=$1 binary=$2
    find "$root/target/${target%%.*}/release/build" -type f -path '*/pdfium-embed*/out/pdfium' \
        -print0 | python3 -I -c '
import sys

binary = open(sys.argv[1], "rb").read()
for path in sys.stdin.buffer.read().split(b"\0"):
    if path and open(path, "rb").read() in binary:
        print(path.decode())
        break
' "$binary"
}

check_glibc() {
    local target=$1 binary=$2 newest library
    newest=$(newest_glibc "$binary")
    within_glibc "$newest" || fail "$binary needs glibc $newest, newer than $glibc"
    echo "glibc: $binary needs glibc $newest at most"
    library=$(embedded_pdfium "$target" "$binary")
    [[ -n $library ]] || fail "no pdfium library built for $target is the one $binary embeds"
    newest=$(newest_glibc "$library")
    within_glibc "$newest" || fail "the pdfium $binary embeds needs glibc $newest, newer than $glibc"
    echo "glibc: the pdfium it embeds needs glibc $newest at most"
}

# A repository under `$1` whose `feature` branch changes the demo's PDF on `main`.
make_repo() {
    local repo=$1 demo=$root/crates/review-core/demo/trees
    local -a git=(git -C "$repo" -c user.name=check -c user.email=check@example.com
        -c commit.gpgsign=false -c init.defaultBranch=main)
    mkdir -p "$repo"
    "${git[@]}" init --quiet
    cp "$demo/base-1/web/manual.pdf" "$repo/manual.pdf"
    "${git[@]}" add manual.pdf
    "${git[@]}" commit --quiet -m base
    "${git[@]}" checkout --quiet -b feature
    cp "$demo/head-1/web/manual.pdf" "$repo/manual.pdf"
    "${git[@]}" commit --quiet -am head
}

# `cr` at `$2`, named `$1`, opens the repository's change and shows the PDF's changed page's
# text.
check_extraction() {
    local name=$1 binary=$2 state="$work/$1" screen=""
    tmux -S "$tmux_socket" new-session -d -s "$name" -x 160 -y 50 \
        "env TERM=xterm-256color XDG_STATE_HOME='$state/state' timeout 120 '$binary' \
            --repo '$work/repo' --xdg-data-home '$state/data' --xdg-config-home '$state/config' \
            --home '$state' main..feature"
    for _ in $(seq 120); do
        screen=$(tmux -S "$tmux_socket" capture-pane -p -t "$name" 2>/dev/null || true)
        if grep -q 'Base 2/6 → Head 2/7 · text changed' <<<"$screen"; then
            echo "extraction: $name shows the changed page's text"
            tmux -S "$tmux_socket" kill-session -t "$name"
            return
        fi
        sleep 0.5
    done
    printf '%s\n' "$screen" >&2
    fail "$name did not show the PDF's changed page"
}

check_cask
make_repo "$work/repo"
case $(uname -m) in
    x86_64) host=x86_64 ;;
    aarch64 | arm64) host=aarch64 ;;
    *) host="" ;;
esac
declare -A built=()
while read -r target path; do
    # goreleaser names each artifact's path from the repository's root.
    binary=$path
    [[ $binary == /* ]] || binary=$root/$binary
    built[$target]=$binary
done < <(linux_binaries)
extracted=0
for target in "${targets[@]}"; do
    binary=${built[$target]:-}
    [[ -n $binary ]] || fail "goreleaser built no cr for $target"
    case $target in
        *-musl) check_static "$binary" ;;
        *) check_glibc "$target" "$binary" ;;
    esac
    if [[ $target == "$host"-* ]]; then
        check_extraction "${target%%.*}" "$binary"
        extracted=$((extracted + 1))
    fi
done
((${#built[@]} == ${#targets[@]})) || fail "goreleaser built cr for ${!built[*]}, not only ${targets[*]}"
((extracted == 2)) || fail "extracted with $extracted binaries for $host, not the static and the glibc one"
echo "release check: ok"
