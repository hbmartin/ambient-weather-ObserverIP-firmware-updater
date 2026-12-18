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
# The namespace has no route to the internet, so fetch and build first:
#
#   cargo fetch --locked
#   cargo test -p ambient-weather-observerip-firmware-updater --test cli --no-run
#   scripts/netns-run.sh cargo test --offline \
#       -p ambient-weather-observerip-firmware-updater --test cli \
#       -- --include-ignored --skip tftp_clients
#
# tftp_clients needs OBSERVERIP_INTEROP_CLIENTS; see the README.
#
# The command's namespace has the test peer's end of the link, 198.18.1.1/24,
# and the simulator mirror's 198.18.0.1 and 198.18.0.100 on lo. The CLI's
# namespace has 198.18.1.2/24. Both are owned by the user namespace this
# script makes. The tests check both namespaces before they run the CLI,
# resolving the link's namespace IDs and the namespaces' owner with util-linux
# lsns (2.38 or later), and enter the CLI's namespace with nsenter --net
# through a handle they hold to the namespace they checked. The command gets:
#
#   OBSERVERIP_NETNS_PEER       198.18.1.1
#   OBSERVERIP_NETNS_HOST_IP    198.18.1.2
#   OBSERVERIP_NETNS_BROADCAST  198.18.1.255
#   OBSERVERIP_NETNS_CLI_PID    the process that holds the CLI's namespace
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

# The setup runs only here, as root over the namespaces unshare has just made,
# never on its own: it is not a file that could be run elsewhere.
# shellcheck disable=SC2016 # The setup expands its variables, not this script.
setup='
set -euo pipefail
parent_net=$1
parent_user=$2
shift 2
# Each read in an assignment of its own, so that set -e stops on a failure,
# and nonempty, so that an empty ID cannot pass for a different one.
own_net=$(readlink /proc/self/ns/net)
own_user=$(readlink /proc/self/ns/user)
if [[ -z "$parent_net" || -z "$parent_user" || -z "$own_net" || -z "$own_user" ]]; then
    echo "netns-run.sh: cannot read the namespaces" >&2
    exit 2
fi
if [[ "$own_net" == "$parent_net" || "$own_user" == "$parent_user" ]]; then
    echo "netns-run.sh: unshare did not make fresh namespaces" >&2
    exit 2
fi

ip link set lo up
ip address add 198.18.0.1/32 dev lo
ip address add 198.18.0.100/32 dev lo

unshare --net sleep infinity &
cli_namespace=$!
# The PID is fixed now, so the trap expands it now.
# shellcheck disable=SC2064
trap "kill $cli_namespace 2>/dev/null || true" EXIT
ready=
for _ in $(seq 100); do
    if ! kill -0 "$cli_namespace" 2>/dev/null; then
        echo "netns-run.sh: the CLI namespace exited as it started" >&2
        exit 1
    fi
    # Until unshare has made it, the child is still in this namespace.
    if namespace=$(readlink "/proc/$cli_namespace/ns/net") &&
        [[ "$namespace" != "$own_net" ]]; then
        ready=1
        break
    fi
    sleep 0.05
done
if [[ -z "$ready" ]]; then
    echo "netns-run.sh: the CLI namespace did not start" >&2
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
    # netem takes its parameters as separate words.
    # shellcheck disable=SC2086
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
export OBSERVERIP_NETNS_CLI_PID=$cli_namespace
# netem_packets: the packets netem sent, from `tc -statistics` output on
# stdin, or nothing.
netem_packets() {
    awk "/^qdisc netem/ { netem = 1; next } netem && /Sent/ { print \$4; exit }"
}

status=0
"$@" || status=$?
if [[ -n "${OBSERVERIP_NETNS_NETEM:-}" ]]; then
    # The statistics are a report: a failure to read them is not the run'"'"'s.
    toward_cli=$(tc -statistics qdisc show dev peer0 || true)
    toward_peer=$(in_cli_namespace tc -statistics qdisc show dev cli0 || true)
    printf "netem toward the CLI:\n%s\nnetem toward the test peer:\n%s\n" \
        "$toward_cli" "$toward_peer" >&2
    # Impairment is checked only if netem carried traffic both ways.
    for direction in "$toward_cli" "$toward_peer"; do
        packets=$(netem_packets <<<"$direction")
        if [[ -z "$packets" || "$packets" -eq 0 ]]; then
            echo "netns-run.sh: a netem queue carried no packets" >&2
            [[ "$status" -ne 0 ]] || status=1
        fi
    done
fi
exit "$status"
'

parent_net=$(readlink /proc/self/ns/net)
parent_user=$(readlink /proc/self/ns/user)
if [[ -z "$parent_net" || -z "$parent_user" ]]; then
    echo "netns-run.sh: cannot read this process's namespaces" >&2
    exit 2
fi
exec unshare --user --map-root-user --net -- \
    bash -c "$setup" netns-run.sh "$parent_net" "$parent_user" "$@"
