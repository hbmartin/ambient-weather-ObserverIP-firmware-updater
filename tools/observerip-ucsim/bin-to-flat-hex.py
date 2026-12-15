"""Encode an ObserverIP runtime image at 0x6000 using Intel HEX type 04."""

from pathlib import Path
import sys


def record(address, record_type, payload):
    body = (
        bytes([len(payload)])
        + address.to_bytes(2, "big")
        + bytes([record_type])
        + payload
    )
    return ":" + (body + bytes([-sum(body) & 0xFF])).hex().upper()


source, output = sys.argv[1:]
data = Path(source).read_bytes()
load_address = 0x6000
previous_bank = None

with Path(output).open("w", encoding="ascii") as hex_file:
    for offset in range(0, len(data), 16):
        address = load_address + offset
        bank = address >> 16
        if bank != previous_bank:
            print(record(0, 4, bank.to_bytes(2, "big")), file=hex_file)
            previous_bank = bank

        print(record(address & 0xFFFF, 0, data[offset : offset + 16]), file=hex_file)

    print(record(0, 1, b""), file=hex_file)
