# Porting the ObserverIP update flow

The Rust CLI implements the vendor’s selected-module update path. The supplied Mac and Windows apps and firmware image were examined offline with radare2 6.2.6, Ghidra 12.2, and Rizin 0.9.1.

| Behavior | First-party evidence | Rust implementation |
| --- | --- | --- |
| Search and select by MAC | Mac `BroadcastSocket` at `0x1000033f6` and its reply parser at `0x10000376f`. Windows discovery at `0x140001160` and `0x140001240` in the extracted `IP Tools.exe`. | `asix::discover` and `asix::select_module` |
| Request an update | Mac `Tftpsocket` at `0x100005f80` and Windows send near `0x14000a754` build the 164-byte packet. Ghidra and the two disassemblers confirm the packet stores, destination port, and send length. | `asix::Module::upgrade_request` and `update::SelectedUpdate` |
| Accept a read request | Mac `TftpFirstRecvFrom` at `0x100003d0b` checks only that byte 1 is `0x01`, then replies to the sender. Windows `0x140007280` checks for opcode 1 and starts a **Read session** only when none is active. Neither checks the source address, mode, or options. Neither binary contains `octet`, `netascii`, or `blksize`. Both wait for the request until the user stops them. | `tftp::serve` and `tftp::read_request_filename` |
| Serve the selected image | The Mac serves the selected file whatever the RRQ names and ignores options. `TftpRecvFrom` at `0x1000040af` sends 512-byte blocks, sends an empty terminal block for an exact multiple of 512, and prompts for reset after the final ACK. Windows `0x140007f80` opens the RRQ's filename in the selected file's folder and `0x140007530` serves blocks. | `tftp::run_session` |
| Resend and drop | Windows arms a 2 s timer for each DATA block (`0x140007619`). Its `WM_TIMER` handler at `0x140009f20` resends until the session's fifth timeout. Then `0x140007940` sends the 16-byte ERROR code 0 `Drop session` with no trailing NUL and returns to listening. The counter resets only when a request starts a session (`0x140007498`). An ACK past the current block triggers a resend (`0x1400076f9`). The Mac never resends. | `tftp::Timing::STANDARD`, `tftp::run_session`, and `tftp::await_reply` |
| Track the peer | Windows replies to the RRQ's source and ignores RRQs during a session. Both apps accept an ACK from any source, use an unconnected socket, and ignore send failures. | `tftp::run_session` replies to the RRQ's source on an unconnected socket. `tftp::serve` discards packets queued between sessions. |
| Restart into the download path | In the 4.6.2 image, the Upgrade handler at `CODE 0x047175` prepares update state, sets the reply identifier, and reaches the reset routine through `CODE 0x04c8f6`. The application image maps to `CODE 0x6000` in Ghidra. | The CLI waits for the module to initiate its TFTP read. The installed bootloader’s flash-write and validation logic remain unverified from this image. |

The supplied Windows file is an Inno Setup installer. The embedded x86-64 `IP Tools.exe` was extracted without running the installer. Its restored PE checksum is `0x2F237`. The 4.6.2 firmware image begins with `ASIX`, has 374,319 bytes and CRC-32 `B064B0E2`, and ends with 47 payload bytes in TFTP block 732. Its SHA-256 is `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`.

The CLI binds both TFTP sockets before sending the update request, as the Windows app does, so an immediate RRQ can queue. Where the two apps agree, the CLI matches them. It accepts an RRQ from any address and in any mode, waits for one until the user presses Ctrl-C, and accepts ACKs from any source.

Where the apps differ, the CLI follows the Mac for the request. It serves the loaded image whatever the RRQ names, ignores options, and sends an empty terminal block for an exact multiple of 512 bytes. It follows Windows for the session: 2 s resends, a budget of five timeouts per session, the `Drop session` error, replies to the RRQ's source, and RRQs ignored mid-session. After a **Dropped session** or a peer error, it discards the queued packets and listens again. It reports **Transfer completion** after the final DATA block is acknowledged.

Two Windows defects are not copied. Windows stops its timer on any ACK, so a duplicate ACK followed by a lost DATA block stalls the session, and it sends no terminal block for an exact multiple of 512 bytes. The vendor's no-selection power-on flow runs BOOTP/DHCP alongside TFTP and is documented in the [firmware deployment guide](docs/ObserverIP-Firmware-and-Passive-Capture.md).

The vendor binaries supplied no test suite. The loopback simulator checks:
- the Search and Upgrade bytes, name and MAC selection, and an immediate RRQ;
- the 732-block transfer and the empty terminal block for an exact multiple of 512 bytes;
- RRQs in any mode, ACKs from another port, and stale and later ACKs;
- the session-wide timeout budget, `Drop session` and a fresh RRQ after it, RRQs during a session, and recovery after a peer error.

Eight session behaviors were each reverted in turn in a copy of `src/tftp.rs`, and a test failed every time: the per-session timeout budget, the unconnected socket, both drains, the later-ACK resend, continuing after a peer error, accepting any mode, and the fifth-timeout drop. The test payload is generated locally so CI can run without the vendor binaries or firmware.

Formatting, Clippy with `-D warnings`, and all 17 tests passed on macOS arm64. CI runs the same checks on Ubuntu and macOS. Flash installation and the running version still require hardware verification.
