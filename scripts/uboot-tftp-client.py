#!/usr/bin/env python3
"""Fetch a file over TFTP with U-Boot running in QEMU, and write it locally.

Usage: uboot-tftp-client.py SERVER OUTPUT

U-Boot gets an address from QEMU's user-mode network, runs
`tftpboot` against SERVER:69, then prints the file with `md.b`. This
script reads that dump back into OUTPUT. It exits 1 if U-Boot reports a
TFTP failure or the dump does not match the size U-Boot loaded.

Environment:
  UBOOT_BIOS   U-Boot for QEMU's arm64 virt machine
               (default: /usr/lib/u-boot/qemu_arm64/u-boot.bin, from
               Debian and Ubuntu's u-boot-qemu package)
  UBOOT_QEMU   QEMU (default: qemu-system-aarch64)
  UBOOT_FILE   the file name to request (default: peer-request.bin)
"""

import os
import re
import select
import subprocess
import sys
import time

PROMPT = b"=> "
# A prompt after a command's output starts a line, unlike "=> " in a dump.
NEXT_PROMPT = b"\n" + PROMPT
LOAD_ADDRESS = "0x40400000"
DUMP_LINE = re.compile(rb"^([0-9a-f]{8}): ((?:[0-9a-f]{2} )+)", re.MULTILINE)


class Console:
    """U-Boot's serial console on QEMU's standard input and output."""

    def __init__(self, process):
        assert process.stdin is not None and process.stdout is not None
        self.input = process.stdin
        self.output = process.stdout
        self.seen = b""

    def send(self, line):
        self.input.write(line.encode() + b"\n")
        self.input.flush()

    def read_until(self, marker, limit):
        deadline = time.monotonic() + limit
        while marker not in self.seen:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"no {marker!r} within {limit} s")
            ready, _, _ = select.select([self.output], [], [], remaining)
            if not ready:
                continue
            chunk = os.read(self.output.fileno(), 65536)
            if not chunk:
                raise EOFError("QEMU exited")
            sys.stderr.buffer.write(chunk)
            sys.stderr.flush()
            self.seen += chunk
        before, _, self.seen = self.seen.partition(marker)
        return before

    def run(self, command, limit=60):
        self.send(command)
        return self.read_until(NEXT_PROMPT, limit)


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    server, output = sys.argv[1], sys.argv[2]
    bios = os.environ.get("UBOOT_BIOS", "/usr/lib/u-boot/qemu_arm64/u-boot.bin")
    qemu = os.environ.get("UBOOT_QEMU", "qemu-system-aarch64")
    name = os.environ.get("UBOOT_FILE", "peer-request.bin")
    process = subprocess.Popen(
        [
            qemu,
            "-machine", "virt",
            "-cpu", "cortex-a57",
            "-m", "256M",
            "-nographic",
            "-bios", bios,
            "-netdev", "user,id=lan",
            "-device", "virtio-net-pci,netdev=lan",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    )
    console = Console(process)
    try:
        # Stop autoboot, which would try the network on its own.
        console.read_until(b"Hit any key to stop autoboot", 60)
        console.send("")
        console.read_until(PROMPT, 30)
        console.run("setenv autoload no")
        console.run("dhcp")
        console.run(f"setenv serverip {server}")
        transcript = console.run(f"tftpboot {LOAD_ADDRESS} {name}", limit=120)
        loaded = re.search(rb"Bytes transferred = (\d+)", transcript)
        if loaded is None:
            sys.exit("U-Boot did not load the file")
        size = int(loaded.group(1))
        dump = console.run(f"md.b {LOAD_ADDRESS} {size:x}", limit=120)
        data = bytearray()
        for match in DUMP_LINE.finditer(dump):
            data += bytes.fromhex(match.group(2).decode())
        if len(data) != size:
            sys.exit(f"read {len(data)} bytes back from U-Boot, which loaded {size}")
        with open(output, "wb") as file:
            file.write(data)
    finally:
        process.kill()
        process.wait()


if __name__ == "__main__":
    main()
