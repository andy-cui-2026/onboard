#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

set -euo pipefail
root=$(cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"

exec unshare -Urmn -- bash -euo pipefail -s -- "$@" <<'BOARD_NETWORK'
unshare --net -- sleep infinity &
browser=$!
trap 'kill "$browser" 2>/dev/null || true; wait "$browser" 2>/dev/null || true' EXIT
board_network=$(readlink /proc/self/ns/net)
for ((attempt=0; attempt<100; attempt++)); do
    browser_network=$(readlink "/proc/$browser/ns/net")
    if [[ "$browser_network" != "$board_network" ]]; then
        break
    fi
    sleep 0.02
done
[[ "$browser_network" != "$board_network" ]]

ip link set lo up
ip link add board type veth peer name browser
ip link set browser netns "$browser"
ip addr add 192.0.2.1/30 dev board
ip link set board up
nsenter -t "$browser" -n -- ip link set lo up
nsenter -t "$browser" -n -- ip addr add 192.0.2.2/30 dev browser
nsenter -t "$browser" -n -- ip link set browser up
[[ -z $(ip route show default) ]]
[[ -z $(nsenter -t "$browser" -n -- ip route show default) ]]

python3 -B -m tests.board_runtime.replay "$@" --browser-network-pid "$browser"
BOARD_NETWORK
