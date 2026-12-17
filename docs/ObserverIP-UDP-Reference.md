# ObserverIP UDP protocol reference

This reference covers the original Ambient Weather ObserverIP, the supplied [WH26x2 firmware 4.6.2](WH26x2_v4.6.2_0xB064B0E2.bin), and the supplied [Mac](IPTOOL.app) and [Windows](iptools64bit.exe) IP Tools builds. The endpoint and packet details below come from static analysis. Which optional services run, what the installed bootloader sends, and what this receiver does at power-on still require packet captures from the unit. [Ambient Weather ObserverIP manual](https://ambientweather.com/mwdownloads/download/link/id/477)

## UDP traffic at a glance

| Traffic | Initiator and destination | What travels over UDP | Evidence |
| --- | --- | --- | --- |
| IP Tools discovery | Computer UDP **25120 → 25122** at the discovery destination, normally an IPv4 broadcast address | A 9-byte ASIX search request | Both updater builds |
| Search reply | Receiver UDP **25122** → `255.255.255.255`, at the request's source port (**25120** from IP Tools) | Receiver identity, addresses, network configuration flags, application port and status | Mac response parser, both builds' receive sockets, and the 4.6.2 image in [observerip-sim](ObserverIP-Simulator.md#udp-forwards) |
| Selected-device update | Computer UDP **25125 → 25124** at the selected receiver IPv4 address | A 164-byte ASIX control message naming the update host and file | Both updater builds. On Mac, 25125 is the requested bind port. |
| IPv4 address setup | Receiver UDP **68 → 67**, server reply normally **67 → 68** | BOOTP or DHCP fields and options | Firmware DHCP diagnostics, both updater builds, and protocol specifications |
| Firmware download | Receiver's transfer port → computer UDP **69** for the initial request. Both peers use their session ports thereafter. | TFTP read request, firmware blocks, acknowledgments and possible errors | Both updater builds and Ambient Weather's procedure |
| DNS | Receiver's client port → configured resolver UDP **53**, with a reply to the client port | Hostname lookup and DNS response | Firmware DNS diagnostics and documented resolver setting |
| Optional application data | Receiver or computer initiates, depending on client/server mode and configuration | UDP data path present in the image. The protocol selection, actual port and payload need capture confirmation. | Firmware diagnostics and manual. The manual lists **5000** as the default configurable server listening port. |
| Other ASIX management or multicast | Firmware contains additional command handlers and transport initialization messages | Configuration, reset, reboot, and possible multicast traffic | Firmware evidence. Which handlers are active and the multicast parameters require runtime evidence. |

The computer is the peer for discovery, the selected-device update, and TFTP. A router or another server normally handles ordinary DHCP and DNS. During recovery, the IP Tools computer can also be the BOOTP/DHCP peer. [ObserverIP network settings](https://ambientweather.com/mwdownloads/download/link/id/477#page=7) · [ObserverIP update procedure](https://ambientweather.com/faqs/question/view/id/1722/)

## ASIX discovery

**Search** opens a UDP listener on the computer's port **25120** and sends to destination port **25122**. The Mac build sends three copies per Search action. Its initial destination is `255.255.255.255`. Changing the selected host interface can change the broadcast destination. The Windows build sends the same 9-byte request to the discovery address selected in its UI. [Ambient Weather discovery instructions](https://ambientweather.com/faqs/question/view/id/1723/)

The request payload has the eight ASCII bytes `ASIXXISA` followed by the one-byte Search identifier `0x00`. A candidate response arrives at the listening socket on UDP 25120 and begins with the same eight-byte identifier. The Mac parser groups responses by the six-byte device MAC. These are fields verified in that parser. Offsets are zero-based from the start of the **UDP payload**.

| Offset | Size | Interpretation in the Mac device list |
| --- | --- | --- |
| `0x00` | 8 | ASCII `ASIXXISA` signature |
| `0x0a` | 16 | Receiver name. The parser supplies a `DSM`-style name when the name field is empty. |
| `0x1a` | 6 | Receiver MAC address in octet order |
| `0x20` | 1 | Configuration flags. Bit `0x40` controls the DHCP label. Bit `0x80` selects the Client label. |
| `0x22` | 4 | Receiver IPv4 address in octet order |
| `0x2a` | 2 | Port shown in Server mode, unsigned big-endian |
| `0x34` | 2 | Port shown in Client mode, unsigned big-endian |
| `0x45` | 1 | Status. The app displays Idle for `0`, Connected for `1`, and Unknown otherwise. |

The **Port** column describes the receiver's application configuration. Discovery itself uses the fixed UDP ports above. The UDP source address of a response and the receiver IP inside the payload are separate fields worth comparing in a trace.

### The 4.6.2 image's Search reply

Measured in [observerip-sim](ObserverIP-Simulator.md) running the 4.6.2 image with MAC `00-0E-C6-00-00-01` and the lease `192.168.0.100` (test `asix_udp`). A capture from a real module would confirm it on real hardware. The image answers every Search the same way, whether it went to the module's address or to a broadcast address, and whether it came from port 25120 or another port:

- one datagram per request, from the module's address and port **25122**;
- to `255.255.255.255` in a broadcast Ethernet frame, at the **request's source port**;
- a 193-byte payload, the same for each request. The CLI's tests read it from `tests/fixtures/search-reply-4.6.2.bin`.

The console prints `GUDPBC_NewConn(id=0, remotePort=25120, socket=1)` and `gudpbc_HandleSearchReq()...` for each request. It prints the remote port as a signed 16-bit number, so port 40000 appears as `-25536`.

The fields below match values the image prints in its configuration dump at boot, or the lease. Fields not listed are not yet identified.

| Offset | Bytes in the fixture | Matches |
| --- | --- | --- |
| `0x08` | `01` | The Search reply identifier (the request has `00`) |
| `0x0a` | 16 zero bytes | `Device Name`, empty in the defaults. The CLI prints an empty name. The Mac app would show a `DSM`-style name. |
| `0x1a` | `00 0E C6 00 00 01` | MACAR |
| `0x20` | `C5` | `SC:Cli DHCP:On`: bits `0x80` and `0x40` set, as the Mac parser reads them |
| `0x22` | `192.168.0.100` | The leased address |
| `0x26` | `192.168.0.99` | `SIP:192 168 0 99` |
| `0x2a`, `0x2c`, `0x2e` | `5000`, `25123`, `25122` | `DA: 5000 MC: 25123 BC: 25122` |
| `0x34` | `5000` | The port the Mac app shows in Client mode |
| `0x36`, `0x3a`, `0x3e` | `255.255.255.0`, `192.168.0.1`, `192.168.0.1` | The lease's subnet mask, router and DNS server |
| `0x45` | `00` | Status: Idle in the Mac app |
| `0x57` | `rtupdate.wunderground.com`, NUL, `FF` padding | `Dest Host` |
| `0x7b` | `192.168.0.2` | The TFTP server address in the stored defaults (configuration block offset `0x10`) |
| `0x7f` | `wh2602USA_v4.6.bin`, NUL, `FF` padding | The file name in the stored defaults (configuration block offset `0x14`) |

## Management traffic and firmware transfer

With a receiver selected, IP Tools sends a **164-byte ASIX control payload** to that receiver's UDP port **25124**. It carries the selected receiver's identity, the computer's HostIP as binary IPv4, and the firmware filename. On Mac the **Update** handler `Tableviewd::bn4:` calls `Tftpsocket`, which issues one `sendto()` and then calls `NetRexDataTftp` to start the TFTP listener. If the source-port bind fails, the Mac code logs the failure and still attempts the send. A capture can therefore show a different source port. The Windows selected-device sender uses the same intended UDP port pair and payload length.

Both apps start the message with `ASIXXISA` and the Upgrade identifier `0x05` at offset `0x08`. The 16-byte receiver name begins at `0x0a`, the six-byte MAC at `0x1a`, the host IPv4 at `0x20`, and the 128-byte filename field at `0x24`. Unused bytes are zero-filled. The Rust CLI binds TFTP before sending the trigger. [Porting notes](../PORTING.md)

The firmware image contains separate diagnostic labels for **Search**, **Set**, **Upgrade**, **Reset**, and **Reboot**. The supplied apps substantiate the Search and selected-device Upgrade flows. The port and ASIX signature identify the protocol family. Identifying a settings write, reset, or reboot in a trace would require correlating it with a known operation or response. The Mac app's **Dhcp** button starts the same BOOTP/DHCP and TFTP listeners used for startup recovery. The **Open** button starts a browser session. [IP Tools controls and device list](https://ambientweather.com/mwdownloads/download/link/id/477#page=6)

### BOOTP/DHCP and the next server

At startup a request can come from `0.0.0.0:68` to `255.255.255.255:67`. BOOTP and DHCP share the same header. A complete request with `op = 1` and a DHCP Message Type option (53) is DHCP. A complete BOOTREQUEST without that option is the pattern for a BOOTP request. Correlate replies by the client MAC (`chaddr`) and transaction ID. DHCP includes Discover, Offer, Request, ACK, and other lease-management messages. Ordinary lease acquisition alone provides no evidence that a firmware transfer began. [BOOTP](https://www.rfc-editor.org/rfc/rfc951.html) · [DHCP](https://www.rfc-editor.org/rfc/rfc2131.html) · [DHCP options](https://www.rfc-editor.org/rfc/rfc2132.html)

When no receiver is selected, IP Tools listens on **UDP 67** and **UDP 69** before the receiver boots. In the Mac binary, the BOOTP reply and the DHCP Offer and ACK builders write the computer's **HostIP** into `siaddr`, the next-server IP field. The reply also includes a boot filename. `yiaddr` is the address offered to the receiver. Wireshark exposes `siaddr` as `dhcp.ip.server`. The firmware download itself begins when the receiver sends a TFTP read request. [Ambient Weather startup recovery procedure](https://ambientweather.com/mwdownloads/download/link/id/477#page=30) · [Wireshark DHCP field reference](https://www.wireshark.org/docs/dfref/d/dhcp.html)

### TFTP command and data packets

| Opcode | Packet | Meaning in a trace |
| --- | --- | --- |
| 1 | RRQ | The receiver requests a filename and mode from the computer's UDP 69 listener. This starts the documented firmware download. |
| 2 | WRQ | TFTP write request. Defined by the protocol. The normal ObserverIP upgrade uses an RRQ. |
| 3 | DATA | Contains a 16-bit block number and bytes of the file. In the upgrade flow the computer sends DATA from its transfer port. |
| 4 | ACK | Acknowledges a block number. The receiver sends these back to the computer's transfer port. |
| 5 | ERROR | Reports a TFTP error code and message. Either side can send an error. |
| 6 | OACK | Optional confirmation of negotiated settings such as block size. Whether a particular build negotiates options must be confirmed from the transfer. |

The standard block size is 512 bytes. A DATA block shorter than the negotiated size marks the end of the file. An exact multiple uses a final empty DATA block. File-transfer completion and the firmware version shown after reboot are two separate checks. The TFTP session moves to transfer ports once it starts, so filtering only on UDP 69 can hide the DATA and ACK packets. [TFTP specification](https://www.rfc-editor.org/rfc/rfc1350.html) · [TFTP option extension](https://www.rfc-editor.org/rfc/rfc2347.html) · [Wireshark TFTP fields](https://www.wireshark.org/docs/dfref/t/tftp.html)

## Other UDP paths in the firmware

- **DNS.** The firmware contains a DNS client and hostname strings for `api.ambientweather.net` and `rtupdate.wunderground.com`. Watch for DNS queries and answers between the receiver and its configured resolver. The image's weather-upload requests use HTTP. The DNS lookup is a separate transaction from the upload. [DNS specification](https://www.rfc-editor.org/rfc/rfc1035.html) · [ObserverIP network and weather settings](https://ambientweather.com/mwdownloads/download/link/id/477#page=7)
- **Configurable UDP data.** The image identifies UDP data client and server paths. The local [Telnet notes](Telnet.md) describe separate destination and listening ports and a TCP/UDP setting. The receiver can be a listener in server mode or address a configured host in client mode. The presence of those settings and the value `5000` in documentation establish neither a UDP listener on this unit nor the datagram payload for either mode.
- **Broadcast, unicast, and multicast.** The image contains initialization diagnostics for all three. Discovery confirms a broadcast use and the selected update confirms a unicast use. The multicast address, UDP port, enablement, and payload remain unverified. The image also has clock-setting messages, which do not establish an NTP or SNTP exchange. Ports for unrelated services or defaults for other ASIX products are insufficient evidence for this firmware. [ASIX AX110xx reference documentation](https://www.asix.com.tw/en/product/Microcontrollers/Ethernet_SoC/AX11015)

## Classify a capture without sending traffic

Use a receive-only TAP or a switch mirror that copies **both directions** of the ObserverIP's Ethernet port. See the [passive capture guide](ObserverIP-Firmware-and-Passive-Capture.md) for capture setup. For this inventory, capture the mirrored link without the guide's source-MAC restriction. A reply may have the computer or router as its source, and a broadcast BOOTP reply for the ObserverIP can contain the receiver MAC inside BOOTP while using the broadcast Ethernet destination. Save the complete capture before filtering so unfamiliar ports and the TFTP transfer ports remain available. [Wireshark Ethernet capture guide](https://wiki.wireshark.org/CaptureSetup/Ethernet)

Open the capture with network name resolution disabled. Replace the example MAC in the first filter, then use the others to inspect specific flows.

| What to view | Wireshark display filter |
| --- | --- |
| UDP associated with the receiver, plus discovery requests that may be broadcast | `udp and (eth.addr == 00:0e:c6:00:00:00 or dhcp.hw.mac_addr == 00:0e:c6:00:00:00 or udp.dstport == 25122)` |
| ASIX discovery and replies on the IP Tools ports | `udp.port == 25120 or udp.port == 25122` |
| Selected-device ASIX update message. UDP length includes the eight-byte UDP header. | `udp.dstport == 25124 && udp.length == 172` |
| BOOTP/DHCP and boot-server fields | `udp.port == 67 or udp.port == 68` |
| TFTP negotiation and transfer | `tftp or udp.port == 69` |
| DNS | `udp.port == 53 and dns` |

If Wireshark does not associate the TFTP transfer with the RRQ, record the source port of the first DATA or OACK and the receiver port used in the RRQ. Follow that address and port pair in both directions. To analyze a saved Ethernet capture in Terminal, use `tcpdump -nn -e -vv -r observerip-udp.pcap 'ip proto 17 or ip6 proto 17'` for an untagged capture. On a tagged mirror, read the complete file and apply the Wireshark display filters after capture. [Wireshark UDP fields](https://www.wireshark.org/docs/dfref/u/udp.html) · [Wireshark DHCP fields](https://www.wireshark.org/docs/dfref/d/dhcp.html)

For each flow, record direction, source and destination IP and port, payload length, the operation that preceded it, and the reply. Ordinary power-on with IP Tools closed can establish the startup baseline. Existing captures of **Search** and a supported update can establish the discovery and transfer paths. Repeating a capture on the same hardware and firmware under different configured modes is how to confirm optional paths. A single successful trace cannot establish all traffic that every setting or bootloader can produce.

## Static analysis anchors

| Artifact | Offline evidence |
| --- | --- |
| Nested Mac `IpTools` binary | Ghidra `BroadcastSocket` at `0x1000033f6`, `BroadRecvFrom` at `0x10000361c`, reply parser at `0x10000376f`, update handler `bn4:` at `0x10000661a`, and `Tftpsocket` at `0x100005f80`. Rizin cross-checked the socket operands and reply parser. |
| Extracted Windows `IP Tools.exe` | radare2 discovery setup and send near `0x140001197` and `0x1400012c1`, and selected-device update send near `0x14000a754`. Ghidra located the TFTP listener and recovery DHCP listener in the update procedure at `0x140009690`. |
| Firmware `WH26x2_v4.6.2_0xB064B0E2.bin` | radare2 found the ASIX management diagnostics near file offset `0x37e0`, UDP data diagnostics near `0x3b36`, DHCP diagnostics near `0x3c51`, DNS diagnostics near `0x3eab`, and the multicast diagnostic at `0x3fd0`. SHA-256 is `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`. |

All evidence was collected from local files. Runtime observations such as the discovery reply's source port and the enabled services on the receiver remain open.
