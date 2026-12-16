# ObserverIP simulator

`observerip-sim` runs the unmodified ObserverIP 4.6.2 image, instruction by instruction, on a model of the ASIX AX11015. It boots from reset, prints the firmware console, stores and reloads the module configuration, and reaches the firmware's main loop. With `--forward`, the module joins a [virtual LAN](#networking), takes a DHCP lease and serves its web pages to a browser on the host. The RF receiver and firmware updates are not modeled, so the live data page shows no sensor readings.

The model uses the [ASIX AX11015 datasheet (v1.09)](https://www.asix.com.tw/en/support/download/file/987) and the image itself as references. Some startup accesses use the register stubs described below. An unsupported access outside those stubs stops the run with the instruction address and the resource involved.

## Run

```sh
cargo build --release -p observerip-sim
target/release/observerip-sim run WH26x2_v4.6.2_0xB064B0E2.bin --flash-state module.flash
```

The firmware's UART0 console goes to stdout. The run summary and stops go to stderr. With `--flash-state`, the simulator saves complete flash states during and after the run and uses private file permissions on macOS and Linux. Each save replaces the destination atomically. If two runs write to the same path, the last successful save takes precedence. Start a fresh boot from an existing flash state by passing its path and leaving out the firmware argument.

### Serve the web pages

```sh
target/release/observerip-sim run --flash-state module.flash --forward 8080:80
```

Then open `http://127.0.0.1:8080/livedata.htm`. The run keeps to real time and has no instruction limit, so stop it with Ctrl-C. The virtual router's events, such as the lease and each forwarded connection, go to stderr:

```text
observerip-sim: forwarding 127.0.0.1:8080 to module port 80
observerip-sim: leased 192.168.0.100 to 00-00-00-00-00-00
observerip-sim: connection from 127.0.0.1:52144 to module port 80
observerip-sim: connection from 127.0.0.1:52144 closed
```

The image asks for its lease about 6 s after reset and starts its web server shortly after. A connection that arrives before the lease is closed at once.

### Upgrade an older flash state

An existing flash state boots the shim saved inside it. Use `upgrade-shim` to copy a state created with the built-in shim before the FARM fix, then pass the new path to `run`.

```sh
target/release/observerip-sim upgrade-shim module.flash module-upgraded.flash
target/release/observerip-sim run --flash-state module-upgraded.flash
```

The upgrade checks the entire 16 KiB boot sector against the known old shim before replacing its reset code. The copy retains the saved configuration, firmware and every other flash byte. The command keeps the source file and requires a new destination on a filesystem that supports hard links. It rejects custom loaders and states that already contain the fix.

### Run options

| Option | Effect |
| --- | --- |
| `--max-instructions N` | Stop after N retired instructions (default 100,000,000, or no limit with `--forward`). Interrupt entry uses clocks and does not count against this limit. |
| `--clock-mhz 25\|50\|100` | The SYSCK_SEL pins (default 100) |
| `--boot-image PATH` | Use a real boot loader below `0x6000` instead of the built-in shim |
| `--break ADDR`, `--trace N` | Stop before ADDR and print the last N executed instructions or interrupt entries with registers |
| `--forward [HOST:]PORT:MODULE_PORT` | Attach the module to the virtual LAN and forward TCP connections to HOST:PORT (HOST defaults to `127.0.0.1`; brackets for IPv6) to MODULE_PORT on the module. Repeatable. Port 0 picks a free port, which the first stderr line reports. Keeps the run to real time. |

When a retired instruction has an unmapped opcode or operand fetch, the trace shows the instruction address, unavailable program address, and post-step registers.

`observerip-sim dis <bin> <addr> [count]` disassembles mapped program bytes in FLAT mode. It reports the first unmapped address if an opcode or operand cannot be fetched. `info` prints the image header and CRC.

## First and second boot

On blank configuration flash, the first boot prints `Invalid configuration data!` and stores its defaults. The second boot from the same flash state accepts them. Without `--forward`, the Ethernet link is up but nothing answers, so both boots then continue:

```text
UART-0 init ok.
WH2600 Firmware-Version 4.6.2
DHCP init ok.
…
DHCP request... Failed to get IP address!
UDP broadcast init ok.
UDP unicast init ok.
HTTP init ok.
TCP data client init ok.
DNS Initial OK!
```

The main loop jumps from `0x02DD4E` back to `0x02DA80`. It runs while DHCP is still pending. The DNS and RF initialization messages provide separate checkpoints later in the run. On the virtual LAN the DHCP line reads `DHCP request... IP: 192.168.0.100` instead.

## Boot region

The image starts at `0x6000`. Flash below it holds the vendor boot loader, which the image files do not contain. The simulator fills it with a built-in **boot shim** that provides only what the image uses:

| Need | Evidence | Shim |
| --- | --- | --- |
| Reset | The core starts in LARGE mode at `0x0000`, and the image's reset jump at `0x601F` is a FLAT `LJMP`. The simulator keeps CSREPR.FARM across a watchdog reset if the configuration store had set it | `CSREPR.FARM=0; TA=AA,55; ACON=02`, then `LJMP 0x00601F` |
| Interrupt vectors | Hardware vectors to `0x03 + 8·i` (Table 18); the image's handlers sit at `0x6020 + v` | `LJMP 0x6020+v` for the vectors in the table below |
| INT2 (DMA) | The datasheet requires the INT2 routine in program SRAM (§4.6.2) | Grants the bus (`DBAR.BUS_GR`) and waits for `BUS_REQ` to clear |
| Configuration store | See [Configuration block](#configuration-block) | Erases SA1 and programs the block at `0x4000` |
| Other vectors | No handler in the image | The undefined opcode `0xA5`: taking one stops the run |

| Image slot | Vector | Handler, and the registers that identify it |
| --- | --- | --- |
| `0x6023` | INT0 `0x03` | — |
| `0x6033` | INT1 `0x13` | — |
| `0x6043` | UART0 `0x23` | `0x03E62A`: SBUF0 and SCON0 |
| `0x606B` | INT4 `0x4B` | `0x04996D`: PISS1R and PISS2R |
| `0x6073` | INT5 `0x53` | `0x049FA2`: EIF, EIE.3 and SDSTSR |
| `0x607B` | INT6 `0x5B` | `0x04DF52`: EIF and PCON |
| `0x6083` | Watchdog `0x63` | `0x04F485`: WDCON, TA and EIE.5 |

A real loader, once available, replaces the shim with `--boot-image`. The vendor's firmware update needs one, because the image contains no TFTP client.

## Configuration block

The image keeps its configuration in flash sector SA1, `0x4000–0x5FFF` (Table 11): SA0 is the loader that the hardware mirrors into program SRAM, and the image starts at SA2.

- **Read.** The generic code-pointer loader at `0x006771` reads the 0x14C-byte block from `CODE 0x004000`, and `0x039FEC` validates its length and checksum.
- **Write.** When the block is invalid, the image builds defaults in xDATA, then calls code `0x003F00` through a far pointer (`0x044977`). It passes a Keil generic pointer to the block in R3:R2:R1 (type `0x01`, xDATA) and the length in R4:R5. If R7 comes back 0, it prints `Failed to program Configration Data!!`.
- **Who writes flash.** The image never sets PCON.PWE, so this loader entry is its only way to write flash.

The shim's version of `0x003F00` runs from program SRAM with interrupts off. It erases SA1 and programs the block byte by byte, with the §4.6.4 command sequences and Data# Polling (Figure 59). It returns 1 once every byte reads back. The stored defaults include fields the image itself does not show on the console: 192.168.0.3, 255.255.255.0, 192.168.0.1, 192.168.0.2 and the file name `wh2602USA_v4.6.bin`. They look like the loader's update settings.

## Hardware model

| Block | Source | Modeled |
| --- | --- | --- |
| CPU | §4.4, FLAT and LARGE instruction lengths | The 1T 80390 core: dual DPTR, `MOVX @Ri` through MXAX, timed access, two-level interrupt priority, flash wait states |
| Memory | §4.6.3–4.6.4 | 16 KB writable program SRAM mirrored from flash at boot and reboot, 512 KB flash, FARM remap, 32 KB xDATA |
| Flash commands | Tables 11–13 | Byte program (clears bits only), sector and chip erase, reset; each completes at once |
| Timers 0–2 | §4.11.1–4.11.3 | Modes 0–3, Timer 2 auto-reload, capture and baud generation |
| Millisecond timer | §4.7.3, §4.11.4, Table 27 | MSTR through DCIR/DDR, SDSTSR, INT5 |
| UART0/1 | §4.12 | Modes 0–3 timing; UART0 goes to stdout |
| Watchdog | §4.9 | Intervals, WDIF interrupt, reset 512 clocks later, timed access |
| Resets | §4.2, Figures 50 and 52, Table 9, §4.9.3 | Every reset restores the modeled core-related registers, including the interrupt controls, P0–P3, Timers 0–2 and UART0/1. WDCON follows the watchdog exceptions described below. SW_RST and SW_RBT also reset CSREPR, the millisecond timer and the other startup peripheral stubs. |
| Ethernet PHY | §4.16 | EPCR/EPDR register access and auto-negotiation to 100 Mb/s full duplex while powered; PCR.IPRL holds it in reset |
| Ethernet MAC | §4.15 | MCIR/MDR registers, address filter (MACAR, broadcast, multicast hash, promiscuous), 8 KB receive buffer with pause or drop when full, padding to 60 bytes, link sampling every 200 ms into WPLS and INT4 |
| TCP/IP offload engine | §4.14 | TCIR/TDR registers, ARP cache SRAM, transparent-mode RPBR and TPBR rings through the BDP, IPv4/TCP/UDP/ICMP/IGMP checksum checking (TCSR, TL4CR.DPCE) and insertion (TL4CR.EHCI), TSR/TIER interrupts, RPR and SP |
| DMA arbitration | §4.6.2 | TOE and software DMA requests raise INT2 and DBAR.BUS_REQ; the transfers run when software sets BUS_GR |
| Software DMA | §4.7.3 | SDSSAR/SDTSAR/SDBCR/SDCSR, ring-aware source (SAIR) and target (TAIT), SDSTSR.SDC and INT5 |
| Peripheral interrupts | §4.5, p.124 | PISS1R (ETH_INT, TOE_INT) and PISS2R behind INT4 |

ASIX §4.9 describes a watchdog reset of the CPU core. Figure 50 shows software resets driving `system_rst_n`. The simulator uses the modeled registers that Table 9 classifies as core-related to define its watchdog reset boundary. Figure 52 draws a narrower processor block with peripherals on the SFR bus, so the exact reset behavior of those registers on hardware remains unverified.

The startup stubs retain GPIO port latch values for P0–P3 and byte values for the I²C command and data registers. Each data register holds its last written byte. In the simulator, every reset restores the port latches to `0xFF` (datasheet p. 165), so `MOVX @R0`/`@R1` uses page `0xFF` until P2 is written. Power-on, software reset and reboot also restore the I²C stubs to `0x00` (p. 231), and the MAC, TOE, DMA bus grant and software DMA to their reset state. A watchdog reset preserves them. These stubs supply no GPIO pin behavior or I²C transactions. Requests to enter STOP or power management mode (PMM) stop with a PCON diagnostic.

The image programs MSTR once, to `0x900A`: an interrupt every 10 ms that advances a 32-bit tick count at xDATA `0x471B` (`0x049FD7`).

The simulator preserves internal RAM, xDATA, flash and modeled Ethernet PHY state across software reset, software reboot and watchdog reset. Software reboot additionally reloads program SRAM from flash. The image relies on xDATA retention when it sets `0x44D9` before writing CSREPR.SW_RST at `0x04F121`.

A watchdog reset sets WDCON.WTRF and keeps EWT enabled, while software resets preserve WTRF and clear EWT. The 4.6.2 image contains a watchdog recovery branch that writes CSREPR.SW_RBT at `0x03FFA3`. In the simulator, CKCON returns to `0x07` and the still-enabled watchdog times out again during the 32 KiB xDATA clear at `0x009A6C`, before the image reaches that branch. The corrected shim restores the image mapping so startup can begin even when FARM was set.

## Networking

### The virtual LAN

`--forward` connects the module's MAC to a two-port virtual switch. On the other port is a virtual router built from [smoltcp](https://github.com/smoltcp-rs/smoltcp):

| Virtual router | Value |
| --- | --- |
| Address | `192.168.0.1/24`, the image's default gateway, hardware address `02-00-00-00-00-01` |
| DHCP | Leases `192.168.0.100` for 24 hours to the first client, with subnet mask, router and DNS server (the router itself). Replies are broadcast. |
| Services | ARP and ping. Nothing listens on port 53, so the image's DNS queries go unanswered. |
| Uplink | None. Frames for any other address go nowhere, so uploads never leave the host. |
| Port forwards | Each host connection to a forwarded port becomes a virtual router connection to the module. Bytes flow both ways until either side closes. |

The LAN polls once per millisecond of simulated time and uses the simulated clock for its TCP timers. The run sleeps whenever simulated time gets more than 5 ms ahead of real time, so the firmware's timeouts match the browser's. A run that cannot keep up falls behind real time instead.

### What the image does

The image drives the TOE in transparent mode: whole Ethernet frames pass through, its own uIP stack handles ARP and TCP, and the TOE checks and inserts the checksums (`TL2CR = 0xAA`, `TL4CR = 0x0B`). Its Buffer Descriptor Page is at xDATA `0x5700`, with a 24-page receive ring at `0x5800–0x6FFF` and a 16-page transmit ring at `0x7000–0x7FFF`. The main loop at `0x04683A` dequeues received packets until the receive ring is empty (`0x0354C9`). Sending a packet waits for TL4CMR.SP to clear, then sets it again (`0x04E371`). The INT4 handler at `0x04996D` reads PISS1R and services the link (`0x04F53F`) and TOE (`0x04F060`) events.

The MAC address is `00-00-00-00-00-00`. On a real module the boot-time I²C EEPROM loads MACAR, and the simulator loads no EEPROM. The virtual LAN works with this address. A real network would not.

### What stops the run

These cases stop with a fault, because the datasheet does not say what the hardware does or because the image never uses them:

- TOE non-transparent mode, VLAN tags, SNAP and PPPoE.
- A received packet that does not fit before the end of the receive ring while TL4CR.ERCB is clear (`receive packet past REPP with TL4CR.ERCB clear`). The image clears ERCB. §4.14 says such packets are always stored contiguously, but not what the TOE does when the pages before REPP are too few. Requests of more than about 250 bytes, which browsers send, can reach this case.
- The MAC's packet buffer debug access (RTSCR, RTSDR).
- Software DMA requests that end in DMAERR: a count of 0, equal or overlapping blocks, or a ring-aware address outside its ring.

### Load

The receive loop at `0x04683A` returns to the main loop, where the image restarts the watchdog (`0x04FDEA`), only when the receive ring is empty. The image does not enable the watchdog interrupt (EIE.5), and the watchdog interval is 2^26 clocks (0.67 s at 100 MHz). If packets keep arriving for 0.67 s, which several pages loading at once can cause, the watchdog resets the module. The image then meets the watchdog reset problem in [Resets](#hardware-model) and does not recover. Single pages load without this.

## Board facts

| Fact | Model | Evidence |
| --- | --- | --- |
| System clock | 100 MHz | `docs/DEVICE.md` reports the 100 MHz part. The image supports all three settings (it reads CSREPR.SCS at `0x03FEF5`, `0x03FF40`, `0x043677` and `0x04D986`), so the board's SYSCK_SEL pins are not confirmed. |
| PMS (external program SRAM) | 0 | `docs/DEVICE.md`: no memory outside the chip |
| ICD (boot-time I2C EEPROM) | 1, disabled | No EEPROM is loaded at boot, so MACAR, TSIAR and TSMR read 0 |

## Verification

```sh
OBSERVERIP_FIRMWARE=/path/to/WH26x2_v4.6.2_0xB064B0E2.bin \
    cargo test --release -p observerip-sim -- --include-ignored
```

| Test | Checks |
| --- | --- |
| `firmware_boot` | Executes the main-loop back edge and verifies a UART interrupt trace. Cold and warm CLI boots at 25, 50, and 100 MHz reach service initialization, accept saved configuration on the second boot, and preserve the loaded firmware bytes. |
| `ucsim_lockstep` | From the firmware's FLAT entry, compares PC, the active R0–R7 bank, A, B, SP, both DPTRs, and PSW excluding parity against µCsim 0.9.9's DS390F model after each of 169,357 instructions. Compares internal RAM and xDATA at the handoff, then checks the simulator's jump to `0x02D8EC`. |
| `ucsim_differential` | 40 seeds of random instruction sequences match µCsim step by step |
| `livedata` | A cold boot with `--forward 127.0.0.1:0:80` takes the DHCP lease and serves `/livedata.htm` with `HTTP/1.0 200 OK` and the `CurrTime` field |

The lockstep tests need `ucsim_51` from SDCC. The [µCsim probe](ObserverIP-uCsim-POC.md) reports 169,358 instructions because µCsim counts the breakpoint hit as an instruction.

Comparing against µCsim exposed these µCsim quirks:
- `pc` takes 16 bits, and instruction fetch wraps at 64 KB.
- `-C` runs commands before the HEX load.
- Commands piped on standard input are echoed out of order, so the tests run a script with `exec`.
- It keeps a value written to PSW.P until ACC changes.

## Open questions

- **System clock.** The SYSCK_SEL setting of the ObserverIP board needs confirming; see [Board facts](#board-facts).
- **PUSH and POP in FLAT mode.** The datasheet lists PUSH, POP and RET among the instructions that differ in FLAT mode without saying how. The core treats PUSH and POP as in LARGE mode, which matches µCsim and the image's startup; the ASIX CPU instruction guide, which is not public, would settle it.
- **MAC address.** MACAR reads 0 because the simulator loads no boot-time EEPROM, and the console shows `MAC Addr: 00 00 00 00 00 00`. The EEPROM's contents on a real module are not known.
- **Receive ring end with TL4CR.ERCB clear.** See [What stops the run](#what-stops-the-run). The image tolerates zero-length records in its receive ring (`0x0355CD`), which fits a TOE that writes a skip record and wraps, but the datasheet does not say so and the ASIX driver sources are not public.
- **Watchdog recovery.** Under sustained traffic the image's watchdog resets it (see [Load](#load)), and the simulator cannot reproduce the recovery, which depends on the vendor boot loader.
