#!/usr/bin/env bash
# Runs a command as root in a private network namespace, joined by a veth link
# to a second namespace for the observerip CLI. Tests can then bind UDP 69 and
# send real broadcasts without root on the host and without touching its
# network. Linux only. It needs unprivileged user namespaces and the veth
# module; on Ubuntu 24.04:
#
#   sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
#   sudo modprobe veth
#
# Example:
#
#   scripts/netns-run.sh cargo test -p ambient-weather-observerip-firmware-updater \
#       --test cli -- --include-ignored
#
# The command's namespace has the test peer's end of the link, 198.18.1.1/24,
# and the simulator mirror's 198.18.0.1 and 198.18.0.100 on lo. The CLI's
# namespace has 198.18.1.2/24. The command gets:
#
#   OBSERVERIP_NETNS_PEER       198.18.1.1
#   OBSERVERIP_NETNS_HOST_IP    198.18.1.2
#   OBSERVERIP_NETNS_BROADCAST  198.18.1.255
#   OBSERVERIP_NETNS_WRAPPER    a command prefix that runs a program in the
#                               CLI's namespace
set -euo pipefail

if [[ $# -eq 0 ]]; then
    echo "usage: $0 COMMAND [ARG...]" >&2
    exit 2
fi

if [[ "${OBSERVERIP_NETNS_INSIDE:-}" != 1 ]]; then
    exec unshare --user --map-root-user --net -- \
        env OBSERVERIP_NETNS_INSIDE=1 "$0" "$@"
fi
unset OBSERVERIP_NETNS_INSIDE

ip link set lo up
ip address add 198.18.0.1/32 dev lo
ip address add 198.18.0.100/32 dev lo

unshare --net sleep infinity &
cli_namespace=$!
trap 'kill "$cli_namespace" 2>/dev/null || true' EXIT
own_namespace=$(readlink /proc/self/ns/net)
for _ in $(seq 100); do
    if [[ "$(readlink "/proc/$cli_namespace/ns/net")" != "$own_namespace" ]]; then
        break
    fi
    sleep 0.05
done
if [[ "$(readlink "/proc/$cli_namespace/ns/net")" == "$own_namespace" ]]; then
    echo "$0: the CLI's namespace did not start" >&2
    exit 1
fi

in_cli_namespace() {
    nsenter --target "$cli_namespace" --net -- "$@"
}

ip link add peer0 type veth peer name cli0 netns "$cli_namespace"
ip address add 198.18.1.1/24 dev peer0
ip link set peer0 up
in_cli_namespace ip link set lo up
in_cli_namespace ip address add 198.18.1.2/24 dev cli0
in_cli_namespace ip link set cli0 up

export OBSERVERIP_NETNS_PEER=198.18.1.1
export OBSERVERIP_NETNS_HOST_IP=198.18.1.2
export OBSERVERIP_NETNS_BROADCAST=198.18.1.255
export OBSERVERIP_NETNS_WRAPPER="nsenter --target $cli_namespace --net --"
"$@"
