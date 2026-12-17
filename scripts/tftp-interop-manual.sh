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
# loaded. Set UBOOT_BIOS or UBOOT_QEMU to use another build: a path, which
# may be relative to the repository root, or for QEMU a name on PATH.
set -euo pipefail

cd "$(dirname "$0")/.."
client=${1:-uboot}

case "$client" in
    uboot)
        # The driver runs in the test's scratch directory, not here, so both
        # become absolute paths: QEMU as found on PATH or relative to here.
        qemu=$(command -v "${UBOOT_QEMU:-qemu-system-aarch64}") || {
            echo "$0: install qemu-system-arm or set UBOOT_QEMU" >&2
            exit 1
        }
        if [[ "$qemu" == */* ]]; then
            qemu=$(realpath -- "$qemu")
        fi
        bios=${UBOOT_BIOS:-/usr/lib/u-boot/qemu_arm64/u-boot.bin}
        [[ -r "$bios" ]] || {
            echo "$0: install u-boot-qemu or set UBOOT_BIOS" >&2
            exit 1
        }
        UBOOT_QEMU=$qemu
        UBOOT_BIOS=$(realpath -- "$bios")
        export UBOOT_QEMU UBOOT_BIOS
        command -v python3 >/dev/null || {
            echo "$0: install python3, which drives U-Boot's console" >&2
            exit 1
        }
        # The test runs the command in a directory of its own with the CLI's
        # address, its port (69, which U-Boot always uses) and the file to
        # write as $1, $2 and $3.
        export UBOOT_DRIVER="$PWD/scripts/uboot-tftp-client.py"
        # shellcheck disable=SC2016 # sh -c expands these, not this script.
        export OBSERVERIP_INTEROP_COMMAND='python3 -I "$UBOOT_DRIVER" "$1" "$3"'
        ;;
    *)
        echo "usage: $0 [uboot]" >&2
        exit 2
        ;;
esac

cargo fetch --locked
cargo test -p ambient-weather-observerip-firmware-updater --test cli --no-run
scripts/netns-run.sh cargo test --offline -p ambient-weather-observerip-firmware-updater \
    --test cli tftp_clients -- --include-ignored --nocapture
