#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    printf 'Usage: sh %s /path/to/WH26x2_v4.6.2_0xB064B0E2.bin\n' "$0" >&2
    exit 2
fi

case $1 in
    /*) firmware=$1 ;;
    *) firmware=$PWD/$1 ;;
esac
probe_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
output_dir=$probe_dir/../../target/observerip-ucsim

timeout_command=timeout
if command -v gtimeout >/dev/null 2>&1; then
    timeout_command=gtimeout
fi
for tool in ucsim_51 sdobjcopy python3 shasum rg "$timeout_command"; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        printf 'Missing local tool: %s\n' "$tool" >&2
        exit 1
    fi
done

expected_sha=6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492
observed_sha=$(shasum -a 256 "$firmware" | cut -d ' ' -f 1)
if [ "$observed_sha" != "$expected_sha" ]; then
    printf 'Expected the original ObserverIP 4.6.2 image, SHA-256 %s\n' "$expected_sha" >&2
    exit 1
fi

mkdir -p "$output_dir"
cd "$output_dir"
ucsim_51 -v > simulator-version.log
head -c $((0x20000 - 0x6000)) "$firmware" > prefix.bin
for image in full prefix; do
    source_image=prefix.bin
    if [ "$image" = full ]; then
        source_image=$firmware
    fi
    python3 "$probe_dir/bin-to-flat-hex.py" "$source_image" "$image.hex"
    sdobjcopy -I ihex -O binary "$image.hex" "$image-roundtrip.bin"
    cmp "$source_image" "$image-roundtrip.bin"
done
shasum -a 256 "$firmware" full-roundtrip.bin prefix.bin prefix-roundtrip.bin > image.log

simulate() {
    "$timeout_command" 60 ucsim_51 -t DS390F -R 1 -b -c - "$@"
}

simulate < "$probe_dir/preflight.ucsim" > preflight.log 2>&1
simulate prefix.hex < "$probe_dir/rom-readback.ucsim" > rom-readback.log 2>&1
python3 - <<'PY' > rom-verify.log
from hashlib import sha256
from pathlib import Path

expected = Path("prefix.bin").read_bytes()
observed = bytearray()
for line in Path("rom-readback.log").read_text().splitlines():
    if not line.startswith("0x"):
        continue
    address, *fields = line.split()
    if int(address, 16) != 0x6000 + len(observed):
        raise SystemExit(f"Unexpected ROM address {address}")
    observed.extend(int(value, 16) for value in fields[:16])

if observed != expected:
    raise SystemExit(f"ROM content mismatch after reading {len(observed)} bytes")

print(f"Verified {len(observed)} loaded ROM bytes, SHA-256 {sha256(observed).hexdigest()}")
PY

for stage in entry ram-clear ram-sentinels handoff handoff-repeat; do
    commands=$stage
    if [ "$stage" = handoff-repeat ]; then
        commands=handoff
    fi
    simulate -S "uart=0,out=$stage.uart" prefix.hex \
        < "$probe_dir/$commands.ucsim" > "$stage.log" 2>&1
done

rg -q '^Stop at 0x009a52:' entry.log
rg -q '^Stop at 0x009a5b:' entry.log
rg -q '^Stop at 0x009a7d:' ram-clear.log
for stage in handoff handoff-repeat; do
    rg -q '^Stop at 0x009a81:.*Breakpoint' "$stage.log"
    rg -q '^0x09a81 02 02 d8 ec' "$stage.log"
done

cat rom-verify.log
rg '^Stop at|^Inst=' handoff.log handoff-repeat.log
printf 'Traces saved in %s\n' "$PWD"
