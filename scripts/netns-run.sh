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

# Always a fresh namespace: the setup runs only inside one.
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
exec unshare --user --map-root-user --net -- "$here/netns-inside.sh" "$@"
