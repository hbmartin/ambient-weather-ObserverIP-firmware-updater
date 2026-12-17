#!/usr/bin/env bash
# Runs the CLI's interop test against TFTP clients that need more than a
# package: U-Boot in QEMU. Linux only, not run in CI. It uses the network
# namespaces from scripts/netns-run.sh, whose requirements apply here too.
#
# Prerequisites on Debian or Ubuntu:
#
#   sudo apt-get install qemu-system-arm u-boot-qemu
#   sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
#   sudo modprobe veth
#
# Usage: scripts/tftp-interop-manual.sh [uboot]
#
# uboot (the default) boots U-Boot for QEMU's arm64 virt machine and runs
# `tftpboot` against the CLI through QEMU's user-mode network.
# scripts/uboot-tftp-client.py drives the console and writes the file it
# loaded. Set UBOOT_BIOS or UBOOT_QEMU to use another build.
set -euo pipefail

cd "$(dirname "$0")/.."
client=${1:-uboot}

case "$client" in
    uboot)
        command -v "${UBOOT_QEMU:-qemu-system-aarch64}" >/dev/null || {
            echo "$0: install qemu-system-arm" >&2
            exit 1
        }
        [[ -r "${UBOOT_BIOS:-/usr/lib/u-boot/qemu_arm64/u-boot.bin}" ]] || {
            echo "$0: install u-boot-qemu or set UBOOT_BIOS" >&2
            exit 1
        }
        export OBSERVERIP_INTEROP_COMMAND="python3 -I scripts/uboot-tftp-client.py {server} '{output}'"
        ;;
    *)
        echo "usage: $0 [uboot]" >&2
        exit 2
        ;;
esac

cargo test -p ambient-weather-observerip-firmware-updater --test cli --no-run
scripts/netns-run.sh cargo test --offline -p ambient-weather-observerip-firmware-updater \
    --test cli tftp_clients -- --include-ignored --nocapture
