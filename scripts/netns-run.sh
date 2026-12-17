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
#
# With OBSERVERIP_NETNS_NETEM set to netem parameters, such as
# "delay 20ms 10ms loss 5% duplicate 5% reorder 25%", UDP between the
# namespaces is impaired both ways. Ports 25120-25127 are spared, so a lost
# Search or Upgrade request cannot end a run before TFTP starts. That needs
# the sch_prio, sch_netem and cls_u32 modules loaded on the host.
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

# impair DEVICE [PREFIX...]: impair UDP leaving DEVICE, running tc under PREFIX.
impair() {
    local device=$1
    shift
    "$@" tc qdisc add dev "$device" root handle 1: prio
    # shellcheck disable=SC2086 # netem takes its parameters as separate words.
    "$@" tc qdisc add dev "$device" parent 1:3 handle 30: netem $OBSERVERIP_NETNS_NETEM
    "$@" tc filter add dev "$device" parent 1: protocol ip prio 1 u32 \
        match ip sport 25120 0xfff8 flowid 1:1
    "$@" tc filter add dev "$device" parent 1: protocol ip prio 1 u32 \
        match ip dport 25120 0xfff8 flowid 1:1
    "$@" tc filter add dev "$device" parent 1: protocol ip prio 2 u32 \
        match ip protocol 17 0xff flowid 1:3
}

if [[ -n "${OBSERVERIP_NETNS_NETEM:-}" ]]; then
    impair peer0
    impair cli0 in_cli_namespace
fi

export OBSERVERIP_NETNS_PEER=198.18.1.1
export OBSERVERIP_NETNS_HOST_IP=198.18.1.2
export OBSERVERIP_NETNS_BROADCAST=198.18.1.255
export OBSERVERIP_NETNS_WRAPPER="nsenter --target $cli_namespace --net --"
status=0
"$@" || status=$?
if [[ -n "${OBSERVERIP_NETNS_NETEM:-}" ]]; then
    echo "netem toward the CLI:" >&2
    tc -statistics qdisc show dev peer0 >&2
    echo "netem toward the test peer:" >&2
    in_cli_namespace tc -statistics qdisc show dev cli0 >&2
fi
exit "$status"
