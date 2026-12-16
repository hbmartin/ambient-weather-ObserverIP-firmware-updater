# ObserverIP 4.6.2 startup in µCsim

The startup code from the stock ObserverIP 4.6.2 image ran for **169,358 instructions** and stopped at `CODE 0x009A81` in two fresh µCsim processes. The next instruction jumps to the main program at `0x02D8EC`. The tested µCsim 0.9.9 `DS390F` model maps ROM only through `0x01FFFF`, so it cannot fetch the application entry. This is the first confirmed execution blocker.

## Image and checkpoints

The 374,319-byte Ambient Weather image matched SHA-256 `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`. Loaded at `0x6000`, it ends at `0x06162E`. The probe round-tripped the full Intel HEX image and the 106,496-byte prefix that fits in the tested ROM. It also read back the entire loaded prefix from µCsim and compared it with the original bytes before stepping. [Firmware address map](ObserverIP-HTTP-Server-v4.6.2.md#1-image-and-address-map)

| Checkpoint | Observation |
| --- | --- |
| `0x00601F → 0x009A52` | The unmodified application entry executed the expected four-byte jump. |
| `0x009A5B` | The three startup register writes executed. The Dallas model was already in flat mode and read back `ACON = 0xFA`. |
| `0x009A7D` | The RAM-clear sequence completed after 98,702 instructions with `DPTR0 = 0x008000`. A separate run confirmed that firmware cleared seeded bytes at two internal RAM locations and at XRAM addresses `0x0000`, `0x3FFF`, and `0x7FFF`. |
| `0x009A81` | Both baseline runs reached the jump to the main program with identical instruction and operation counts. |

Both handoff runs recorded the same breakpoint, instruction counts, and jump bytes.

~~~text
Stop at 0x009a81: (104) Breakpoint
Inst= 169358 Fetch= 234531 Read= 13870 Write= 20389
0x09a81 02 02 d8 ec ....
~~~

The debugger rejected a larger ROM decoder and clamped direct PC assignments above the ROM ceiling to `0x01FFFF`. The firmware runs stopped before taking the jump. This direct-entry probe used the simulator's default register state in flat mode. Cold boot, actual ASIX timing, and network and HTTP initialization remain unverified.

## Reproduce offline

The probe uses the locally installed `ucsim_51` and `sdobjcopy` from SDCC, Python 3, `rg`, `shasum`, and GNU `timeout` (named `gtimeout` in Homebrew). Supply a local copy of the original vendor image. It uses a fixed simulator seed, standard input for debugger commands, and local UART output files. [Probe script](../simulator/observerip-ucsim/run-probe.sh)

~~~sh
sh simulator/observerip-ucsim/run-probe.sh /path/to/WH26x2_v4.6.2_0xB064B0E2.bin
~~~

The script writes verified HEX images and raw logs under the ignored `target/observerip-ucsim/` directory. Useful outputs include `preflight.log` for the ROM limit, `rom-verify.log` for the byte check, `ram-sentinels.log` for the memory test, and `handoff.log` and `handoff-repeat.log` for the two runs. The UART files were empty in these runs.

The helper emits Intel HEX type 04 extended linear address records. The tested `sdobjcopy` produced type 02 segment records when converting directly from binary. µCsim reported those records as unknown and loaded incorrect bytes at the entry point. The probe verifies the replacement encoding by round-tripping both images and checking the simulator's loaded ROM.

µCsim counts the breakpoint hit as an instruction, so the startup itself is 169,357 instructions. The [ObserverIP simulator](ObserverIP-Simulator.md) compares PC, the active register bank, A, B, SP, both DPTRs, and PSW excluding parity at every step through this handoff and continues into the main program. A full-image run in µCsim would require a local build that can load and fetch ROM through `0x06162E`. The next checkpoints are the application entry at `0x02D8EC`, network initialization at `0x03FA7B`, and HTTP initialization at `0x044F37`. [Application startup analysis](ObserverIP-HTTP-Server-v4.6.2.md#2-startup-and-connection-lifecycle)
