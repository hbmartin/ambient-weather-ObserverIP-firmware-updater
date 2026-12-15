# ObserverIP firmware deployment and passive startup capture

This guide covers the original Ambient Weather ObserverIP and the supplied [`WH26x2_v4.6.2_0xB064B0E2.bin`](WH26x2_v4.6.2_0xB064B0E2.bin). Ambient Weather specifies firmware **4.5.8** for the WS-0900-IP. The ObserverIP 2.0 uses a separate update procedure. [Original ObserverIP release notes](https://ambientweather.com/faqs/question/tags/tag/Observerip/) · [ObserverIP 2.0 update instructions](https://ambientweather.com/faqs/question/view/id/3372/)

## How firmware reaches the module

The computer running IP Tools serves the selected firmware file. The ObserverIP is the **TFTP client** and initiates the download by sending a TFTP Read Request (RRQ) to **UDP port 69 on the computer**. The two ends can use different UDP ports for the ensuing transfer. Telnet and the HTTP interface are independent of this process. [Ambient Weather update instructions](https://ambientweather.com/faqs/question/view/id/1722/) · [TFTP specification](https://www.rfc-editor.org/rfc/rfc1350.html)

| Mode | What starts the transfer | What IP Tools does |
| --- | --- | --- |
| Receiver selected | IP Tools signals the selected receiver to update. | Starts the TFTP service and waits for the receiver to request the file. |
| No receiver selected | The receiver powers on after IP Tools has started listening. | Runs a BOOTP/DHCP listener on UDP 67 alongside TFTP on UDP 69 so it can handle the startup exchange and serve the firmware. |

For a normal update, connect the computer and receiver by Ethernet to the same router, then identify the receiver in **Search** by the MAC address on its label. On Mac, open the outer [`IPTOOL.app`](IPTOOL.app) and use **Choose File → Update**. On Windows, install [`iptools64bit.exe`](iptools64bit.exe), open **IP Tools**, and use **Upgrade → Select File → Upgrade Firmware**. For startup recovery, leave Ethernet connected, power off the receiver, start the update with no receiver selected, and reconnect power once the updater is listening. Ambient Weather documents that sequence for Windows. The Mac binary also starts both listeners when no receiver is selected. [ObserverIP manual and update steps](https://ambientweather.com/mwdownloads/download/link/id/477#page=24) · [Startup recovery](https://ambientweather.com/mwdownloads/download/link/id/477#page=30)

Keep the receiver powered during the transfer. The Windows updater reports **Read session is completed successfully** and the supplied Mac app reports **Update Finished**. Follow the updater's rear-reset prompt after completion. After the receiver restarts, rediscover it by MAC and check for **4.6.2** in the web interface. The updater's completion message records the file transfer. The version displayed after reboot verifies which firmware is running. [Ambient Weather completion and verification steps](https://ambientweather.com/faqs/question/view/id/1722/)

### What the files showed

- **Firmware.** radare2 found an `ASIX` header at offset `0x0` and the internal version string `4.6.2`. The file is 374,319 bytes, with CRC-32 `B064B0E2`. A byte-for-byte comparison against Ambient Weather's download confirmed the supplied image. [Ambient Weather firmware download](https://ambientweather.com/firmware-update-alerts)
- **Mac updater.** Rizin identified the Intel launcher and nested `IpTools` executable. Ghidra traced the **Update** action to `Tableviewd::bn4:`. With a selection it calls `Tftpsocket`. Without a selection it calls `NetRexDataTftp` and `Dhcpsocket`. The transfer receive loop contains the completion and reset prompt. Its TFTP server treats any packet whose second byte is `0x01` as a read request and serves the selected file whatever name was requested. It never resends a block and waits without a timeout.
- **Windows updater.** radare2 identified the supplied `.exe` as an Inno Setup installer and found the status messages in the extracted 64-bit `IP Tools.exe`. Ghidra confirmed that the executable opens UDP 69 for TFTP and also opens UDP 67 in the no-selection mode. The code that processes the TFTP transfer reports the read request and completion. It accepts a read request from any address while no session is active and resends a block after 2 s. After five timeouts in one session it sends a `Drop session` error, reports **Read session aborted**, and listens for a new request. [Porting notes](../PORTING.md)

To verify the supplied image locally from this folder, run the following command.

```sh
shasum -a 256 WH26x2_v4.6.2_0xB064B0E2.bin
```

Expected SHA-256 is `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492`.

## Capture what the ObserverIP sends when it powers on

Keep IP Tools closed during this check. `tcpdump` listens for frames and saves a local file. It sends no discovery, BOOTP, DHCP, or TFTP traffic. On an ordinary LAN, the Mac and router can still send their usual background traffic. If you need to ensure the **capture computer cannot send any frames to the receiver**, use a receive-only Ethernet TAP monitor output or a switch mirror destination configured to drop ingress from the capture computer. [Wireshark guide to Ethernet capture](https://wiki.wireshark.org/CaptureSetup/Ethernet)

**Choose where to capture.** A Mac on the same wired LAN usually sees the receiver's broadcasts. A switch may forward a unicast TFTP request only to the destination port. To reliably observe unicast requests to another host, mirror traffic from the receiver's switch port to the Mac, or use a TAP on the receiver's Ethernet link. If setting a direction on a switch mirror, include frames entering the switch **from the receiver**. [Wireshark FAQ on switched Ethernet](https://www.wireshark.org/download/docs/faq)

1. **Find your capture interface.** On macOS, run `networksetup -listallhardwareports` and note the `Device` for the Ethernet adapter connected to the LAN, mirror port, or TAP. Read the receiver's MAC from its label. Filtering by MAC lets you see startup packets sent before the receiver has an IPv4 address.
2. **Start recording before restoring power.** Leave Ethernet connected with the receiver powered off. In Terminal, replace both example values below with your Ethernet interface and the receiver's MAC. Wait for `listening on …`, then reconnect power. Let the capture run for about 90 seconds, then press **Control-C**. The file is saved in the current directory.

   ```sh
   iface='en4'
   mac='00:0e:c6:00:00:00'
   capture="$PWD/observerip-power-on-$(date +%Y%m%d-%H%M%S).pcap"

   sudo tcpdump -i "$iface" -nn -s 0 -w - "ether src $mac" > "$capture"
   ```

3. **Read the saved capture.** In the same Terminal window, run `tcpdump -nn -e -vv -r "$capture"`. The `-r` command reads the local file, and `-nn` keeps addresses and ports numeric. You can also open the file in Wireshark with network name resolution disabled and apply this display filter. [Wireshark UDP fields](https://www.wireshark.org/docs/dfref/u/udp.html)

   ```text
   (udp.srcport == 68 && udp.dstport == 67) || udp.dstport == 69
   ```

### Interpret the capture

| What you see | What it establishes |
| --- | --- |
| UDP **68 → 67**, `BOOTREQUEST`, with DHCP option **53** showing Discover or Request | The receiver sent DHCP traffic. DHCP shares the BOOTP header, so a decoder may print `BOOTP/DHCP` even for a DHCP Discover. This can be ordinary address acquisition. |
| UDP **68 → 67**, a complete `BOOTREQUEST`, with no DHCP Message Type option | The receiver emitted a BOOTP request. Its source IP may be `0.0.0.0` and the destination may be `255.255.255.255`. |
| UDP **to 69**, TFTP opcode **1** (`RRQ`) | The receiver asked a server for a file. Record the destination IP and the requested filename from the packet. An RRQ establishes that the receiver requested a file, even if no server answered. |

[DHCP message format](https://www.rfc-editor.org/rfc/rfc2131.html) · [DHCP Message Type option](https://www.rfc-editor.org/rfc/rfc2132.html#section-9.6) · [TFTP read request](https://www.rfc-editor.org/rfc/rfc1350.html) · [Wireshark TFTP fields](https://www.wireshark.org/docs/dfref/t/tftp.html)

If you see BOOTP or DHCP but no RRQ on a TAP or mirrored port, the capture shows **no TFTP request during that boot window**. The receiver may only ask for a file after the updater signals it or after it receives applicable boot-server information. On an ordinary switch port, a unicast RRQ to another host could also be invisible. If you see no frames at all, start by checking the selected interface, the MAC from the label, the receiver's link light, and the mirror direction if applicable. The source-MAC filter saves the receiver's frames only, so the file cannot tell you which replies it received. [Startup recovery sequence](https://ambientweather.com/mwdownloads/download/link/id/477#page=30) · [Switched Ethernet capture visibility](https://www.wireshark.org/download/docs/faq)
