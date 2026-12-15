# Porting the ObserverIP update flow

The Rust CLI implements the vendor’s selected-module update path. The supplied Mac and Windows apps and firmware image were examined offline with radare2 6.2.6, Ghidra 12.2, and Rizin 0.9.1.

| Behavior | First-party evidence | Rust implementation |
| --- | --- | --- |
| Search and select by MAC | Mac `BroadcastSocket` at `0x1000033f6` and its reply parser at `0x10000376f`. Windows discovery at `0x140001160` and `0x140001240` in the extracted `IP Tools.exe`. | `asix::discover` and `asix::select_module` |
| Request an update | Mac `Tftpsocket` at `0x100005f80` and Windows send near `0x14000a754` build the 164-byte packet. Ghidra and the two disassemblers confirm the packet stores, destination port, and send length. | `asix::Module::upgrade_request` and `update::SelectedUpdate` |
| Serve the selected image | Mac `TftpFirstRecvFrom` at `0x100003d0b` serves the selected file on an RRQ. `TftpRecvFrom` at `0x1000040af` uses 512-byte blocks and prompts for reset after completion. Windows `0x140007f80` starts the read session and `0x140007530` serves blocks. | `tftp::serve` and `tftp::send_block` |
| Restart into the download path | In the 4.6.2 image, the Upgrade handler at `CODE 0x047175` prepares update state, sets the reply identifier, and reaches the reset routine through `CODE 0x04c8f6`. The application image maps to `CODE 0x6000` in Ghidra. | The CLI waits for the module to initiate its TFTP read. The installed bootloader’s flash-write and validation logic remain unverified from this image. |

The supplied Windows file is an Inno Setup installer. The embedded x86-64 `IP Tools.exe` was extracted without running the installer. Its restored PE checksum is `0x2F237`. The 4.6.2 firmware image begins with `ASIX`, has 374,319 bytes and CRC-32 `B064B0E2`, and ends with 47 payload bytes in TFTP block 732. Its SHA-256 is `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`.

The CLI binds both TFTP sockets before sending the update request so an immediate RRQ can queue. It serves the already-loaded image when the selected peer sends an octet RRQ, including when that request names a different file. This follows the Mac updater’s file-selection behavior. It retries unacknowledged blocks with a bounded deadline and reports completion after the terminal DATA block is acknowledged. The vendor’s no-selection power-on flow runs BOOTP/DHCP alongside TFTP and is documented in the [firmware deployment guide](docs/ObserverIP-Firmware-and-Passive-Capture.md).

The vendor binaries supplied no test suite. The loopback simulator checks the Search and Upgrade bytes, name and MAC selection, immediate RRQ, 732-block transfer, duplicate ACKs, retry exhaustion, and the terminal empty block for an exact multiple of 512 bytes. The test payload is generated locally so CI can run without the vendor binaries or firmware.

Formatting, Clippy with `-D warnings`, and all 11 tests passed on macOS arm64 and Ubuntu arm64. The Intel macOS target passed `cargo check --all-targets`. A separate Linux loopback run exercised the compiled CLI on the vendor ports and checked all 374,319 bytes of the supplied firmware. Flash installation and the running version still require hardware verification.
