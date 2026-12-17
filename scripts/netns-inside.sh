#!/usr/bin/env bash
# The inside of scripts/netns-run.sh, which runs this as root in the fresh user
# and network namespaces it makes. Do not run it directly.
set -euo pipefail

# The init user namespace maps every ID to itself. Anywhere else, this runs
# as root over namespaces that scripts/netns-run.sh just made.
read -r inside outside count < /proc/self/uid_map
if [[ "$inside $outside $count" == "0 0 4294967295" ]]; then
    echo "$0: run scripts/netns-run.sh, which makes the namespaces this sets up" >&2
    exit 2
fi

ip link set lo up
ip address add 198.18.0.1/32 dev lo
ip address add 198.18.0.100/32 dev lo

unshare --net sleep infinity &
cli_namespace=$!
trap 'kill "$cli_namespace" 2>/dev/null || true' EXIT
own_namespace=$(readlink /proc/self/ns/net)
ready=
for _ in $(seq 100); do
    if ! kill -0 "$cli_namespace" 2>/dev/null; then
        echo "$0: the CLI's namespace exited as it started" >&2
        exit 1
    fi
    # Until unshare has made it, the child is still in this namespace.
    if namespace=$(readlink "/proc/$cli_namespace/ns/net") &&
        [[ "$namespace" != "$own_namespace" ]]; then
        ready=1
        break
    fi
    sleep 0.05
done
if [[ -z "$ready" ]]; then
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
# netem_packets: the packets netem sent, from `tc -statistics`
# output on stdin, or nothing.
netem_packets() {
    awk '/^qdisc netem/ { netem = 1; next } netem && /Sent/ { print $4; exit }'
}

status=0
"$@" || status=$?
if [[ -n "${OBSERVERIP_NETNS_NETEM:-}" ]]; then
    # The statistics are a report: a failure to read them is not the run's.
    toward_cli=$(tc -statistics qdisc show dev peer0 || true)
    toward_peer=$(in_cli_namespace tc -statistics qdisc show dev cli0 || true)
    printf 'netem toward the CLI:\n%s\nnetem toward the test peer:\n%s\n' \
        "$toward_cli" "$toward_peer" >&2
    # Impairment is checked only if netem carried traffic both ways.
    for direction in "$toward_cli" "$toward_peer"; do
        packets=$(netem_packets <<<"$direction")
        if [[ -z "$packets" || "$packets" -eq 0 ]]; then
            echo "$0: a netem queue carried no packets" >&2
            [[ "$status" -ne 0 ]] || status=1
        fi
    done
fi
exit "$status"
