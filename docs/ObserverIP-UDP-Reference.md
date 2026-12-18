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
| Other ASIX management or multicast | Computer to the receiver's UDP **25124**, or **25122** for 193-byte requests. A multicast listener exists but is off in the defaults. | Settings, restore, reboot and version requests, each answered to the sender | The 4.6.2 image and [observerip-sim](#what-the-462-image-does-with-asix-requests). The multicast parameters require runtime evidence. |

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
| `0x09` | `00` | Configuration byte `0x88`, which the reply builder copies here (static analysis: `0x03163E`). A Set request's byte `0x09` replaces it whole. |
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

Both apps start the message with `ASIXXISA` and the Upgrade identifier `0x05` at offset `0x08`. The 16-byte receiver name begins at `0x0a`, the six-byte MAC at `0x1a`, the host IPv4 at `0x20`, and the 128-byte filename field at `0x24`. Unused bytes are zero-filled: the Mac `Tftpsocket` clears its 164-byte buffer on the stack, and the Windows sender calls `memset(…, 0, 0xa4)`. Both send exactly 164 bytes, the Mac with `sendto(…, 0xa4, …)` and Windows with `CAsyncSocket::SendTo(…, 0xa4, 0x6224, …)`. How each fills the filename field is under **File-name limits** below. The Rust CLI binds TFTP before sending the Upgrade request. The CLI's tests pin its bytes for the simulated module to `tests/fixtures/upgrade-request-4.6.2.bin`. [Porting notes](../PORTING.md)

The supplied apps send only Search and Upgrade requests. The Mac app's **Dhcp** button starts the same BOOTP/DHCP and TFTP listeners used for startup recovery. The **Open** button starts a browser session. [IP Tools controls and device list](https://ambientweather.com/mwdownloads/download/link/id/477#page=6)

### What the 4.6.2 image does with ASIX requests

The dispatcher and handler addresses, and the lengths each port takes, come from static analysis of the image. The last column of the second table, and the Upgrade request's details below, are what the tests `asix_upgrade` and `asix_udp` measure when they send each request to the image in [observerip-sim](ObserverIP-Simulator.md), and each entry names the port it was measured on. A request counts as ignored when the image sends nothing to the requester's port and no datagram starting with `ASIXXISA` to any address or port, does not reboot, and writes no flash. For each answer, `asix_upgrade` checks its source, the module's address and the listener's port, and its destination, the request's source address and port. `asix_udp` checks that the Search reply to UDP 25122 goes to the Ethernet and IPv4 broadcast address at the requester's UDP port. The Search reply on UDP 25124 is not measured. The simulator's boot loader is a stand-in, so what happens after the reboot on a real module, and whether it fetches the file, is not covered here.

Each listener copies a request to xDATA `0x373C`, compares the first eight bytes with `ASIXXISA` (`CODE 0x31B0`), and switches on byte `0x08` with `?C?CCASE`. Every type except Search, and on UDP 25124 the version request and type `0x12`, also needs the module's own MAC address at `0x1a`.

| | UDP 25122 | UDP 25124 |
| --- | --- | --- |
| Dispatcher | `CODE 0x03B345` | `CODE 0x03B73E` |
| Lengths taken | 9 or 193 bytes | 9 to 193 bytes |
| Further check for types that need the MAC | 193 bytes | At least 33 bytes |

| Byte `0x08` | Request | UDP 25122 handler | UDP 25124 handler | What the tests measure, and on which port |
| --- | --- | --- | --- | --- |
| `0x00` | Search | `0x02C0C0` | `0x04BCC4` | UDP 25122 (`asix_udp`): sends the [Search reply](#the-462-images-search-reply). UDP 25124 is not measured. Static analysis shows that `0x04BCC4` builds the reply with the same `0x031606` and sends it with `0x04A021`, the routine the other UDP 25124 handlers answer the sender with, not by broadcast. |
| `0x02` | Set | `0x045CAC` | `0x0463BB`, 193 bytes only | UDP 25124: a request in the Search reply's layout with a new TFTP server (`0x7b`) and file name (`0x7f`) changes both in RAM and flash, and gets an answer of type `0x03` that shows them. The module reboots, without the loader marker, only when bit 0 of byte `0x09` is set: it reboots for `0x01` and `0xFF`, and not for `0x00` or `0xFE`. The handler keeps only that bit (`ANL A,#0x01` at `0x0463DA`) and reboots when it is 1 (`CJNE A,#0x01` at `0x046476`, then `0x04C951`). Set also saves the whole of byte `0x09` as configuration byte `0x88` (the parser stores it at xDATA `0x3047`, `0x0383FE`), and the answer, RAM and flash all show it. Static analysis of the parser at `0x0383D9` shows that it reads bytes `0x09`, `0x20` and `0xbf` and the fields from `0x26` through the file name, but not the name at `0x0a` or the address at `0x22`. UDP 25122 is not measured. |
| `0x05` | Upgrade | `0x047175` | `0x0417D3` | UDP 25124: see below. A 164-byte Upgrade request to UDP 25122 is ignored, in a test of its own. |
| `0x08` | Reset | `0x048CDE` | `0x0497C8` | UDP 25124: an Upgrade request changes the TFTP server and file name in flash, flash still holds them right before the Reset, and after it they are the defaults again (static analysis: `0x035D9E` restores, `0x04FDAF` saves). The answer has type `0x09` and the Search reply's length; the test checks its endpoints, length and type. Its layout is the Search reply's by static analysis: the handler builds it with the shared builder (`LCALL 0x031606` at `0x0497EC`) and sends it with `0x04A021`. The module reboots only when bit 0 of byte `0x09` is set: for `0x01` and `0xFF`, and not for `0x00` or `0xFE` (`ANL A,#0x01` at `0x0497D5`, `CJNE A,#0x01` at `0x04984D`). UDP 25122 is not measured. |
| `0x0B` | Reboot | `0x047B9B` | `0x04816E` | UDP 25124: answers with the request as type `0x0C`, then reboots UDP 25122 is not measured. |
| `0x10` | Version | none | `0x0402D4` | UDP 25124: answers with 30 bytes: `ASIXXISA`, `11 00`, `4.6.2`, zero padding |
| `0x12` | Not named | none | `0x047647` | UDP 25124, only in the sweep's 164-byte Upgrade-request template: nothing the simulator shows, no answer, reboot or flash write. Other contents are not tested. |
| Any other | | none | none | Both ports: ignored, for the sweep's two templates. The sweep sends one template per port with byte `0x08` set to every value but five: the 164-byte Upgrade request on UDP 25124, without `0x00`, `0x05`, `0x08`, `0x0B` and `0x10`, and the 193-byte Search reply on UDP 25122, without `0x00`, `0x02`, `0x05`, `0x08` and `0x0B`. Not every value it leaves out is tested on that port: no test sends Search to UDP 25124, or Set, Reset or Reboot to UDP 25122, whose handlers are known only from static analysis, and the UDP 25122 Upgrade test sends 164 bytes, not the template's 193. On UDP 25124 the sweep also covers two types with a handler: Set, which takes only 193 bytes, so the 164-byte one is not handled, and `0x12` (see its row). In the 40 ms after each request the module sends nothing to the requester's port and no ASIX datagram anywhere, does not reboot, and writes no flash. The same holds for 300 ms after the last one, and the console prints no line with `gudpbc_Handle` from the first request to the end. |

Every answer but the Search reply goes from the listener's port to the request's source address and port. Set, Reset and Reboot are each three bits from Upgrade's `0x05`, so a single flipped bit cannot turn an Upgrade request into one of them. A request for another MAC address, with another signature, of 32, 9 or 194 bytes, or a 164-byte Upgrade request to UDP 25122, gets no answer and changes nothing. A broadcast Upgrade request is taken by the module whose MAC address it carries.

The multicast listener, off in the defaults (`MC:Off`), has a third dispatcher at `CODE 0x03BB2F`, registered after `UDP multicast init ok.` Its Upgrade path at `0x047CEC` also reaches the loader marker and the save. It is not traced further.

**The Upgrade request on UDP 25124.** This is the request IP Tools and the CLI send. The handler at `CODE 0x0417D3` reads the request in place, where the network stack received it, so a request shorter than a field takes the rest from whatever follows it there. Field by field against `asix::Module::upgrade_request`:

| Offset | The CLI and both apps send | The image |
| --- | --- | --- |
| `0x00` | `ASIXXISA` | Ignores the request unless it matches |
| `0x08` | `05` | Dispatches to the Upgrade handler |
| `0x09` | `00` | Not read |
| `0x0a` | The name from the Search reply | Not read. A request with any name is taken. |
| `0x1a` | The module's MAC address | Ignores the request unless it is the module's own |
| `0x20` | The computer's IPv4 address | Saves it as the TFTP server, configuration block offset `0x10` (`0x04F365`) |
| `0x24` | The 128-byte file-name field. How each sender fills it is under **File-name limits** below. | Saves at most 63 bytes, up to the first NUL, as the file name at configuration offset `0x14`, and ends it with a NUL (`0x04AD56`). Bytes outside ASCII are saved as sent. |
| Length | 164 | Takes 33 to 193 bytes |

Then the handler:

1. writes `asix` to internal RAM `0x31`–`0x34` and copies the interface's address, mask and gateway into the configuration block (`0x047D93`);
2. saves the configuration block to flash with a fresh checksum (`0x04FDAF`). Nothing else in the block changes. The saved block also carries settings the image changed in RAM since boot, such as `Dest Host`;
3. sets byte `0x08` to `0x06` and sends the request back to its sender as the answer (`0x04A021`);
4. waits on a short timer, then performs a **Software reboot** (`0x04C951`, then `CODE 0x00606F`).

After the reboot the image accepts the saved block: no `Invalid configuration data!`. The block is valid when its 16-bit ones' complement sum is `0xFFFF` (`0x02FACC`) and its length word at offset 2 is `0x014C` (`0x039FEC`).

**File-name limits.** Each part of the path to the module has its own:

- **The request.** The file-name field at `0x24` is 128 bytes.
- **The Mac app.** `bn2:` keeps the chosen file's display name (`displayNameAtPath:`), which can leave out a hidden extension. `Tftpsocket` copies as many bytes of the name's UTF-8 form as the name has UTF-16 code units into its zeroed buffer: `__memcpy_chk(…, [name UTF8String], [name length], 0x80)`. A name outside ASCII has more UTF-8 bytes than code units, so it loses its last bytes, and the copy can end inside a character. Below 128 code units, zero bytes follow the copy within the field. At 128 the app adds no terminator within the field, and above 128 `__memcpy_chk` stops the app.
- **The Windows app.** The sender at `0x14000a430` converts `CFileDialog::GetFileName()` with `WideCharToMultiByte(CP_THREAD_ACP)` into a buffer of 2 × (code units + 1) bytes, of which it sets only the first beforehand. It then copies `GetLength()` bytes, the name's count of UTF-16 code units, into its zeroed buffer, whatever length the conversion produced: when the conversion gives fewer bytes, the copy runs past their NUL into buffer bytes the sender never set. It checks no bound. Below 128 code units, zero bytes follow the copy within the field. At 128 the sender adds no terminator within the field, and a longer name runs past the field: the request carries its first 128 bytes, and the stack buffer it copies into holds 140.
- **The CLI.** It takes printable ASCII names of at most 127 bytes, without path separators. That is its own rule, so that the field always ends with a NUL.
- **The 4.6.2 image.** It keeps the first 63 bytes, as above.
- **The boot loader.** Whether it reads the saved name, and which name its TFTP read request carries, is unverified. The CLI serves its image whatever name the request asks for, so the 63-byte limit is no reason to lower the CLI's.

**No web form for the TFTP server or file name.** The shared script `axjs0.js` checks `tftps_ip` and `file_name` fields for a "firmware update mission" (`submitType` 2), but no 4.6.2 page has those fields or calls `setSubmitType(2)`. The two names appear nowhere else in the image, and the form tables the web server builds at run time do not include them. A POST of both fields to each settings page leaves the saved server and file name unchanged; a POST of them to the Live Data page gets a connection reset.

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
| Firmware `WH26x2_v4.6.2_0xB064B0E2.bin` | radare2 found the ASIX management diagnostics near file offset `0x37e0`, UDP data diagnostics near `0x3b36`, DHCP diagnostics near `0x3c51`, DNS diagnostics near `0x3eab`, and the multicast diagnostic at `0x3fd0`. The ASIX dispatchers are at `CODE 0x03B345` (UDP 25122), `0x03B73E` (UDP 25124) and `0x03BB2F` (multicast). SHA-256 is `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`. |

All evidence was collected from local files. The simulator measurements above still need confirming on a real module, and the enabled services on the receiver remain open.
