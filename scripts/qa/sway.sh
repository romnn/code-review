#!/usr/bin/env bash

start_qa_sway() {
    local runtime=$1 ttl=$2 config=$3
    cd "$runtime" || return
    # Unix socket paths have a fixed length limit, even in a deeply nested checkout.
    XDG_RUNTIME_DIR=/proc/self/cwd WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
        exec setsid timeout "$ttl" sway -c "$config"
}

qa_wayland_socket() {
    local runtime=$1 sway_pid=$2 path _
    for _ in $(seq 100); do
        for path in "$runtime"/wayland-*; do
            if [[ -S $path ]]; then
                # The timeout process keeps the same working directory as sway at launch.
                printf '/proc/%s/cwd/%s\n' "$sway_pid" "${path##*/}"
                return
            fi
        done
        kill -0 "$sway_pid" 2>/dev/null || break
        sleep 0.1
    done
    return 1
}
