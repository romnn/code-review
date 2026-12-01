#!/usr/bin/env bash
# Closes the terminal under a running review-tui and checks that the app ends as a quit does:
# it exits with status 0, neither aborting nor killed by a signal, and the hunks it approved
# just before are saved.
#
# Usage: scripts/qa/hangup-tui.sh [binary]
#
# The app runs the demo in a tmux server of its own, which the check kills, as when a tmux
# server or an ssh connection goes away; the demo, configuration and log are kept under
# target/qa/tui/hangup/.
# Needs tmux.
# The binary defaults to target/debug/review-tui, built first.

set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
binary=${1:-}
out=$root/target/qa/tui/hangup
server=qa-hangup-$$
rm -rf "$out"
mkdir -p "$out"

if [[ -z $binary ]]; then
    cargo build --quiet -p review-tui --manifest-path "$root/Cargo.toml"
    binary=$root/target/debug/review-tui
fi

# An app that outlives the check is killed with its terminal's server.
cleanup() {
    tmux -L "$server" kill-server 2>/dev/null || true
    if [[ -s $out/shell.pid ]]; then
        pkill -KILL -P "$(cat "$out/shell.pid")" 2>/dev/null || true
    fi
}
trap cleanup EXIT

env=(CODE_REVIEW_CONFIG="$out/config.toml" CODE_REVIEW_DEMO_DIR="$out/demo" XDG_STATE_HOME="$out/state")

# The pane's shell leads the terminal's session, as a login shell does: it dies with the
# terminal, and the kernel then sends the app the hang-up.
# The shell between them outlives it to record the app's exit status.
# No `timeout` wraps the app, since it would send the app the hang-up a second time.
cat >"$out/app.sh" <<EOF
trap : HUP
ulimit -c 0
echo \$\$ >"$out/shell.pid"
env ${env[*]@Q} "$binary" --demo
echo \$? >"$out/status"
EOF
tmux -L "$server" new-session -d -x 160 -y 50 "bash '$out/app.sh'; true"

# Waits up to a minute for the pane to show the extended regex `$1`.
wait_for_screen() {
    local attempt
    for attempt in $(seq 600); do
        if tmux -L "$server" capture-pane -p | grep -Eq "$1"; then
            return
        fi
        sleep 0.1
    done
    echo "qa: the screen never showed /$1/ after $attempt tries:" >&2
    tmux -L "$server" capture-pane -p >&2
    exit 1
}

# The demo opens on .github/workflows/ci.yaml, whose four hunks Space approves; the terminal
# goes away as soon as the screen counts them, while their marks may still be saving.
wait_for_screen 'hunks .* 15/297'
tmux -L "$server" send-keys Space
wait_for_screen 'hunks .* 19/297'
tmux -L "$server" kill-server

for _ in $(seq 600); do
    [[ -s $out/status ]] && break
    sleep 0.1
done
status=$(cat "$out/status" 2>/dev/null || echo "none")
if [[ $status != 0 ]]; then
    echo "qa: the app ended with status $status, not 0; see $out/state/code-review/review-tui.log" >&2
    exit 1
fi

# The review opens again with the four hunks approved.
answers=$(printf 'state\nquit\n' | env "${env[@]}" timeout 120 "$binary" --qa --demo-revision 1 2>"$out/qa.log")
state=${answers%%$'\n'*}
if ! grep -Eq '"progress":\{"files":\[7,59\],"hunks":\[19,297\]' <<<"$state"; then
    echo "qa: the approvals made before the hang-up are not all saved: $state" >&2
    exit 1
fi
echo "qa: review-tui exited with status 0 when its terminal went away, its marks saved"
