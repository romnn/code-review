#!/usr/bin/env bash
# Checks the Linux artifacts of a snapshot release that goreleaser left in its dist directory,
# as `task build:goreleaser` runs it:
#   - the Homebrew cask installs the glibc archives on Linux, by URL and checksum;
#   - the static musl binaries have no interpreter and need no shared library;
#   - the glibc binaries, and the pdfium library they embed, need no glibc symbol newer than 2.28;
#   - the static and the glibc binary for this machine's architecture each preview a changed PDF,
#     which loads its engine, hayro or pdfium, as `cr --version` never does.
#
# Usage: scripts/release/check.sh [dist]
#
# The dist directory defaults to goreleaser-dist. The preview runs each `cr` on a repository of
# its own with two versions of a PDF, in a tmux server of its own that the check always stops,
# named CHECK_TMUX_SERVER when that is set.
# Needs python3, readelf, git and tmux.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
dist=$(realpath "${1:-$root/goreleaser-dist}")
glibc=2.28

work=$(mktemp -d -t code-review-release-check.XXXXXX)
server=${CHECK_TMUX_SERVER:-cr-release-check-$$}
cleanup() {
    tmux -L "$server" kill-server 2>/dev/null || true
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

check_glibc() {
    local target=$1 binary=$2 newest library
    newest=$(newest_glibc "$binary")
    within_glibc "$newest" || fail "$binary needs glibc $newest, newer than $glibc"
    echo "glibc: $binary needs glibc $newest at most"
    # pdfium-embed writes the library it embeds to its build script's output directory; the
    # newest is the one this build embedded.
    library=$(find "$root/target/${target%%.*}/release/build" -type f \
        -path '*/pdfium-embed*/out/pdfium' -printf '%T@ %p\n' | sort -n | tail -n 1 | cut -d' ' -f2-)
    [[ -n $library ]] || fail "no pdfium library built for $target"
    newest=$(newest_glibc "$library")
    within_glibc "$newest" || fail "the pdfium $binary embeds needs glibc $newest, newer than $glibc"
    echo "glibc: the pdfium it embeds needs glibc $newest at most"
}

# Writes a PDF of one page for each argument after the path, each page's text one line in
# Helvetica, to the path `$1`.
write_pdf() {
    python3 -I - "$@" <<'EOF'
import sys

path, pages = sys.argv[1], sys.argv[2:]
objects = [
    b"<< /Type /Catalog /Pages 2 0 R >>",
    b"",
    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
]
kids = []
for text in pages:
    page = len(objects) + 1
    kids.append(f"{page} 0 R")
    content = f"BT /F1 12 Tf 20 260 Td ({text}) Tj ET".encode()
    objects.append(
        f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 280] "
        f"/Resources << /Font << /F1 3 0 R >> >> /Contents {page + 1} 0 R >>".encode()
    )
    objects.append(b"<< /Length %d >>\nstream\n%s\nendstream" % (len(content), content))
objects[1] = f"<< /Type /Pages /Kids [{' '.join(kids)}] /Count {len(pages)} >>".encode()
pdf = bytearray(b"%PDF-1.4\n")
offsets = []
for index, body in enumerate(objects):
    offsets.append(len(pdf))
    pdf += b"%d 0 obj\n%s\nendobj\n" % (index + 1, body)
xref = len(pdf)
pdf += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1)
for offset in offsets:
    pdf += b"%010d 00000 n \n" % offset
pdf += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objects) + 1, xref)
open(path, "wb").write(pdf)
EOF
}

# A repository under `$1` whose `feature` branch changes the second page of a PDF on `main`.
make_repo() {
    local repo=$1
    local -a git=(git -C "$repo" -c user.name=check -c user.email=check@example.com
        -c commit.gpgsign=false -c init.defaultBranch=main)
    mkdir -p "$repo"
    "${git[@]}" init --quiet
    write_pdf "$repo/doc.pdf" "Cover page" "Terms one"
    "${git[@]}" add doc.pdf
    "${git[@]}" commit --quiet -m base
    "${git[@]}" checkout --quiet -b feature
    write_pdf "$repo/doc.pdf" "Cover page" "Terms two"
    "${git[@]}" commit --quiet -am head
}

# `cr` at `$2`, named `$1`, opens the repository's change and shows the PDF's changed page.
check_preview() {
    local name=$1 binary=$2 home="$work/$1" screen=""
    make_repo "$home/repo"
    tmux -L "$server" new-session -d -s "$name" -x 160 -y 50 \
        "env TERM=xterm-256color XDG_STATE_HOME='$home/state' '$binary' --repo '$home/repo' \
            --xdg-data-home '$home/data' --xdg-config-home '$home/config' --home '$home' \
            main..feature; sleep 600"
    for _ in $(seq 120); do
        screen=$(tmux -L "$server" capture-pane -p -t "$name")
        if grep -q 'Base 2/2 → Head 2/2 · text changed' <<<"$screen"; then
            echo "preview: $name shows the changed page of the PDF"
            tmux -L "$server" kill-session -t "$name"
            return
        fi
        sleep 0.5
    done
    printf '%s\n' "$screen" >&2
    fail "$name did not preview the PDF"
}

check_cask
case $(uname -m) in
    x86_64) host=x86_64 ;;
    aarch64 | arm64) host=aarch64 ;;
    *) host="" ;;
esac
previewed=0
while read -r target path; do
    # goreleaser names each artifact's path from the repository's root.
    binary=$path
    [[ $binary == /* ]] || binary=$root/$binary
    case $target in
        *-musl) check_static "$binary" ;;
        *-gnu.*) check_glibc "$target" "$binary" ;;
        *) fail "a Linux build for $target, neither static nor for glibc $glibc" ;;
    esac
    if [[ $target == "$host"-* ]]; then
        check_preview "${target%%.*}" "$binary"
        previewed=$((previewed + 1))
    fi
done < <(linux_binaries)
((previewed == 2)) || fail "previewed $previewed binaries for $host, not the static and the glibc one"
echo "release check: ok"
