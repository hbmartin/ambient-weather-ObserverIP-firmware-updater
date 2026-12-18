# ObserverIP Live Data stalls at 192.168.0.226

**Incident investigation · 12 December 2026 · Firmware 4.5.8 baseline and 4.6.2 retest · 4.6.2 simulator study and packet capture, 18 December 2026**

Before the upgrade, one ordinary request to `/livedata.htm` established TCP in **8 ms**, then received **zero HTTP bytes in 12 seconds**. The receiver subsequently served its stylesheet and Local Network page in under **0.22 seconds** each. A later Live Data request returned the complete page and closed the connection in **0.88 seconds**. The stall occurred before any response reached the client. It remains unknown whether the request reached the HTTP receive callback, whether the header was queued, and why progress stopped.

The strongest general explanation is **contention or delayed progress in the receiver's limited HTTP/TCP service**. Ambient Weather documents the same class of slow or unresponsive web requests when requests overlap. The firmware and healthy response also show why Live Data is especially exposed. It holds a connection longer than the two controls and streams many more pieces of generated content. Each of those findings supports a mechanism. The actual trigger for the observed failed request remains unconfirmed. [Ambient Weather release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

A later simulator study of the 4.6.2 image explains why every Live Data load is slow, and measures what makes some loads much slower. The image sends the page as about 34 consecutive round trips, each one waiting for the client's acknowledgment, and copies every byte out of flash at a fixed speed. A slow client acknowledgment is therefore paid about 34 times, and each lost packet costs about a second. The study also found two ways the image reboots itself, and how long it keeps a connection that its client never closes. See [Why 4.6.2 serves Live Data slowly](#why-462-serves-live-data-slowly).

A packet capture of 68 Live Data loads from a Mac the same day found no stall. The Mac's Wi-Fi added about 0.4 s to each load, and overlapping requests added more. See [Live Data loads captured on 18 December](#live-data-loads-captured-on-18-december).

## Post-upgrade retest on 4.6.2

The receiver at `192.168.0.226` reported **AmbientWeather 4.6.2** in both Live Data responses and in the Local Network page. All four requests completed with HTTP 200 and an orderly peer close. Both Live Data responses contained the ending HTML tag and finished in under 0.9 seconds.

I repeated the original four GETs from the same Mac and LAN interface, in the same order and at the same start intervals. Each used a fresh TCP connection and the same 12-second deadline. Times are Pacific Standard Time. Latencies run from the start of the connection attempt.

| Start time | Request | TCP connected | First HTTP byte | Last data read | Peer EOF | HTTP body |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 14:28:42 | `/livedata.htm` | 7 ms | 31 ms | 866 ms | 874 ms | 13,600 bytes |
| 14:29:07 | `/axcss0.css` | 10 ms | 22 ms | 70 ms | 88 ms | 2,297 bytes |
| 14:29:17 | `/bscsetting.htm` | 6 ms | 31 ms | 198 ms | 212 ms | 8,046 bytes |
| 14:30:47 | `/livedata.htm` | 58 ms | 86 ms | 851 ms | 859 ms | 13,599 bytes |

On 4.5.8, one of two Live Data reads timed out before receiving an HTTP byte and the other finished in 883 ms. On 4.6.2, both reads completed, in 874 ms and 859 ms. Successful Live Data transfer times were similar across the two runs. The upgraded receiver still advertises `Connection: Keep-Alive` on these responses and still closes them from its side. The stylesheet body matched the bytes in the supplied firmware image and the pre-upgrade response.

The retest establishes that the upgraded receiver served Live Data normally during this short window. With two page reads per version, the longer-term recurrence rate remains unknown. The effect of the firmware change cannot be isolated from the restart associated with the upgrade or changes in other LAN traffic.

## Why 4.6.2 serves Live Data slowly

**Simulator study · 18 December 2026 · Firmware 4.6.2 only**

I ran the supplied 4.6.2 image in `observerip-sim` at 100 MHz, in the same process as a client that fetched `/livedata.htm` through a port forward. A tap between the virtual router and the module could delay or drop frames, and recorded each frame when the module's MAC received or sent it. The harness also sampled the program counter every 10 µs. No real receiver was contacted. The simulated module has no sensors, so its readings are placeholders such as `--`, and it has no route to the internet. Its TCP peer is the virtual router, with its delayed-acknowledgment timer set to 10 ms, not a Mac.

### How the image sends the page

The image keeps one flight of data unacknowledged at a time. It sends each stored chunk of the template and each substituted value as a separate flight, split into two segments: the first without PSH, the second with it. A chunk longer than one segment goes out as 1,456 bytes without PSH, then the remainder once that is acknowledged. After the remainder is acknowledged, the image sends it again. One page from the simulator began like this, with sizes in bytes:

```text
  46 A    HTTP/1.0 200 OK …           the header, in two halves
  47 PA   … text/html
1456 A    <!DOCTYPE html …            a template chunk longer than one segment
1392 PA   … value="                   its remainder
1392 PA   (the same bytes again)      sent again after its acknowledgment
   6 A    01:01                       a substituted value, in two halves
   6 PA   0/0/0"
1456 A    maxlength="16"/> …          the next template chunk
…
   2 A    --                          one reading
   3 PA   --"
 454 A    maxlength="6" /> …          the template between two readings
 455 PA   … value="
```

Each page took 59 data segments and 17,657 bytes to deliver a 13,679-byte response, and waited for 34 acknowledgments. Three of the segments, 3,978 bytes, were repeats. The image sends the second half of a flight again whenever the client sends an acknowledgment that covers the first half but not the second, whether it arrives before or after the second half goes out. With the router's acknowledgment delays of 10, 40 and 100 ms, only the three 1,456-byte segments got such an acknowledgment, so each page had three repeats.

A client that acknowledges at once gets more. With smoltcp's acknowledgment delay turned off in the router, each page had 23–27 repeats, 6.6 KB of repeated bytes, yet took only 0.37 s, because the waits for acknowledgments almost vanished. When the router acknowledged at once but each acknowledgment reached the module 2 or 5 ms later, a page took 0.39–0.40 s or 0.46–0.47 s, with the same repeats. Across the baseline and these four runs, all 511 second halves that got an acknowledgment of the first half alone were sent again, and none of the other 133 were. On the real receiver, the 4.5.8 response arrived in 85 socket reads, 35 of them smaller than 32 bytes, which separate flights for short values would produce. The 4.5.8 image was not simulated.

### Where the time goes

A page took 0.51–0.52 s in the simulator. About 310 ms of that was waiting for the router's 34 acknowledgments, and about 205 ms was the module's own work, mostly one copy. For each segment, the routine at `CODE 0x03ab21` (called from `0x02b539`) copies the bytes out of code flash one at a time through the Keil generic-pointer helpers at `0x00675d` and `0x006878`, at 87 instructions per byte. A 1,456-byte segment took 127,019 instructions and 1,788,212 clocks: 17.9 ms at 100 MHz.

The flash sets that speed, not the clock. With its program in flash (CSREPR.4 clear), the image sets WTST to 7, 3 or 1 at 100, 50 or 25 MHz (`0x03ff57`, `0x03ff66`, `0x03ff75`, through the table at `0x03ff4a`), so a program byte takes 80 ns at every clock. The wait before a 1,456-byte segment was 23 ms at 100 MHz and 25 ms at 25 MHz.

The real receiver took 0.86–0.88 s from a Mac, and 31–37 ms to its first byte, against 0.51–0.52 s and 13–19 ms in the simulator. Those measurements did not record which of the Mac's interfaces they used. A later capture over the Mac's Wi-Fi accounted for most of a similar difference: gaps and slower round trips in the Mac's Wi-Fi (see [Live Data loads captured on 18 December](#live-data-loads-captured-on-18-december)).

### What makes a load much slower

| Condition in the simulator | Live Data time |
| --- | ---: |
| Baseline: the router's delayed-acknowledgment timer is 10 ms | 0.51–0.52 s |
| Every acknowledgment takes 40 ms | 1.37–1.38 s |
| Every acknowledgment takes 100 ms | 3.11–3.12 s |
| Acknowledgments of segments without PSH take 100 ms | 0.77 s |
| Acknowledgments of segments without PSH take 200 ms | 1.06–1.08 s |
| One data segment lost | 1.35 s |
| One acknowledgment lost | 1.42 s |
| Both segments of one flight lost | 1.36 s |
| Requested together with the stylesheet, script and logo | 0.72–0.74 s |
| Two Live Data requests at once | 0.68–0.71 s each |
| Four Live Data requests at once | 1.17–1.23 s each |
| Five Live Data requests at once | The fifth is reset after 61–67 ms |

The image can't send the next flight until the last one is acknowledged, so a delay added to every acknowledgment came back about 29 times in the page time. Delaying only the acknowledgments of segments sent without PSH, as a client that delays acknowledgments might, slows the three lone 1,456-byte segments. A lost segment or acknowledgment cost 0.83–0.91 s. With one flight outstanding, no later segments can prompt a fast retransmission, so only the image's retransmission timer recovers a loss. Its retransmissions came about 1, 2, 3.8, 7, 13.3 and 25.5 s after the connection started. Overlapping requests share the module's copying time.

A client that disappeared in the middle of a page held one of the four connections for about 62 s while the image retransmitted to it. Other clients were served in 0.51–0.52 s meanwhile, unless that page was the first Live Data response since a boot (see below).

### Two ways the image reboots itself

Both end in a software reboot, through the CSREPR.SW_RBT helper at `0x00606f`. The web server was back about 12.4 s after the reboot, as after power-on. A connection open at the reboot gets no more bytes and stays open on the client until the client gives up. In the simulator, a connection that reaches the rebooted image before it has its address again stops the run, so what a real receiver does with one is not known (see the simulator's [open questions](ObserverIP-Simulator.md#open-questions), "Transmit records of length 0").

**Automatic Restart.** Once a second, the routine at `0x049347` checks how long the upload server has been silent. After 20 minutes without a response, or none in the 20 minutes since power-on, it prints `Info:<The server did not respond for more than 20 minute>` or `Info:<No server overresponse was received 20 minutes after power-on>` and reboots, at `0x0493a9` or `0x0493d4`. This is the policy the Station Settings page describes. The simulator has no upload server, so it rebooted at 1,212.8 s. A Live Data read in progress then stopped after 7,651 bytes.

**HTTP TIMEOUT.** The countdown described in [Timeout and reset paths](#timeout-and-reset-paths) guards only the first Live Data response after each boot:

- Of the five resources tested, only Live Data puts its connection in HTTP state 6. The stylesheet used state 1, Local Network 3, the script 2 and the logo 0.
- When a connection in state 6 starts sending (callback event 3) and the flag at xDATA `0x299b` is clear, `0x00f42b` sets the flag and `0x00f432` sets the countdown at xDATA `0x3b16` to 15. Nothing clears the flag again: the image's only references to it are two reads and that write.
- The countdown drops by one each second at `0x0402ad` until it reaches 0.
- When any connection in state 6 ends (callback event 0), a countdown that is not 0 is set to −1, which stops it for good. A countdown of 0 instead prints `Info:<HTTP TIMEOUT> AX11000_SoftReset ... ...` at `0x00f37a` and reboots 0.5 s later, at `0x00f38c`. Despite its name, this is a software reboot.

In the simulator, a connection whose page the module had finished sending ended, for this check, only once the client closed its side too, or once the image ended the connection itself 29 s after its FIN (see [Connections the client never closes](#connections-the-client-never-closes)). Until then it neither stopped the countdown nor triggered the reboot. Closing it brought event 0 about 1 ms later.

So the first Live Data response after a boot arms the countdown, and the module reboots when no Live Data connection ends before the countdown reaches 0 and a Live Data connection ends after that. What counts is each connection's end, not whether its page is finished. A finished page whose client keeps its side open leaves the countdown running until the image ends that connection. The connection that triggers the reboot can be the stalled first one or a later one served whole. In the simulator, a client that disappeared 0.2 s into the first Live Data page left the countdown at 0 from 27.3 s. A later Live Data read at 32.5 s got the whole page in 518 ms, and the module rebooted at 33.5 s.

A client that gives up also ends its connection, whether it closes it or resets it, even with the page unfinished. In the simulator, the module's segments on the first Live Data connection after boot were dropped from 0.2 s, so the page stalled. The client then gave up 3, 14 or 20 s after its request, once by closing and once by resetting:

- **At 3 and 14 s:** the countdown stopped for good. A Live Data read 5 s later got the whole page, and the module did not reboot.
- **At 20 s:** the countdown had reached 0 14.8 s after the module started sending. The client's own close or reset printed `HTTP TIMEOUT`, and the module rebooted about 0.5 s later.

The ignored `livedata_tcp` tests read the countdown itself, with the module's segments on that connection lost for good. It read 12 when a client closed after 3 s and 5 when one reset after 10 s, and −1 within 100 ms of the router passing the FIN or reset on. When a test run withheld that FIN or reset from the module, the countdown kept running, and a Live Data connection that ended after it reached 0 rebooted the module.

The countdown reaches 0 between 14 and 15 s after it is armed, depending on where its once-a-second tick falls. So a client avoids this reboot by giving up within about 14 s of its request. That limit counts from the request, not from the last byte received: a client that waits 15 s after its last byte always gives up too late.

### Connections the client never closes

The image ends a connection itself if its client never does. Two timers of its own decide when, and while either runs, the image sends nothing on that connection, not even a keep-alive probe. In the simulator:

| What the client did | What the image did |
| --- | --- |
| Read the whole page and kept its side open, acknowledging | Sent FIN after the page, then a reset 29.0–29.1 s later |
| Connected and never sent a request | Sent FIN 480 s after the connection opened, then a reset 29 s later |
| The same, with the client gone | Retransmitted that FIN on its usual schedule and sent a reset 62.2 s after it |
| Disappeared in the middle of a page | Retransmitted and gave up about 62 s after the first segment it missed |
| Connected, sent nothing, then closed | Answered the client's FIN at once |

Each of these ends released the connection's HTTP record. The end of a Live Data connection also ran the HTTP TIMEOUT check, and where that check found the countdown at 0, the image rebooted instead of sending its reset. A connection that never sent a request ran the check too when its record still held state 6 from an earlier Live Data page.

The reset 29 s after a page did not always end the client's side. With the router's default 10 ms acknowledgment delay, in all six such connections, it carried the FIN's own sequence number instead of the next one. The router dropped it as outside its window, as RFC 793 requires, so the router's side stayed half-closed. With a 200 ms delay, and after the idle connection's FIN, the reset carried the next number and ended the router's side. What in the exchange makes the difference is not known. The image had released its record either way.

A held connection keeps one of the four records. While all four were held, the image completed each new client's handshake and reset it at once. Four finished pages held open kept other clients out until the image reset the first of them, 29 s after its FIN. Four connections that never sent a request, with their clients then gone, kept other clients out for 9 minutes, until the image reset the first of them, 542 s after it opened.

A held first Live Data page after a boot reboots the module. The image's own end comes 29 s after the page, long after the countdown has reached 0. Holding the first page open after each of three boots rebooted the module all three times, 29.5–29.6 s after each page's FIN, and the image sent no reset first. So a client that never closes its connections reboots the module whenever it reads the first Live Data page after a boot. A client that disappeared 0.2 s into the first page, with no later read, rebooted it too: the image gave up 62.3 s after the request and rebooted 0.5 s later.

### What this means for the 12 December stall

Acknowledgment delay makes a load slower in proportion, and each loss adds about a second. Neither produces a 12-second wait with no bytes, unless the first flight and its first four retransmissions were all lost. A reboot leaves a connection open with nothing more to come, which matches the stall's shape. But in the simulator, the image acknowledges a request only with the first bytes of its response. A reboot before the response would have left the request unacknowledged, and the client would have retransmitted it, while the 12 December notes record no retransmissions. Since the 4.5.8 image was not simulated either, the stall remains unexplained.

## Live Data loads captured on 18 December

**Packet capture · 18 December 2026 · Firmware 4.6.2 · one Mac on Wi-Fi**

A packet capture on the Mac's Wi-Fi interface recorded 68 Live Data loads from the receiver at `192.168.0.226` between 09:07 and 09:44. Thirty were read-only `curl` requests, one every 30 s. The other 38 came from a logging integration on the same Mac that fetches the page once a minute. The capture saw only the Mac's own exchanges with the receiver and the receiver's broadcasts.

Every load returned the whole page and ended with the receiver's FIN. No segment was lost or retransmitted, and the receiver sent no DHCP request, so it did not reboot during the capture. Nothing resembled the 12 December stall.

| Loads | Count | Median | Range |
| --- | ---: | ---: | ---: |
| Alone | 44 | 0.95 s | 0.77–1.29 s |
| Overlapping another load | 24 | 1.27 s | 1.10–1.73 s |
| Alone, without the Wi-Fi gaps described below | 44 | 0.69 s | 0.63–0.81 s |

The overlaps happened because the 30-second schedule kept landing on the integration's once-a-minute fetch. Without the Wi-Fi gaps, an overlapping load still took about 0.1 s longer than one alone.

### The Mac's Wi-Fi adds about 0.4 s

In 65 of the 68 loads, traffic stopped for about 100 ms two to six times, a median of 0.38 s per load. Three findings place these gaps in the Mac's Wi-Fi, not in the receiver:

- They recur every 190 or 330 ms wherever the page happens to be, so they follow the clock, not the page's content.
- Some fall where the receiver has no reason to wait: between two segments it sends back to back, or before its reply to the connection request.
- A ping from the Mac to the router, 300 probes 0.1 s apart, took about 5 ms at the median. But 37% took 10–100 ms, and the slow ones came on the same alternating 200 and 300 ms spacing.

The Mac's AWDL interface, which AirDrop and Continuity features use, was active. AWDL takes the Wi-Fi radio off the network's channel at intervals, which would produce this pattern. Turning AWDL off, or capturing from a wired client, would confirm it. Neither was tried.

### The receiver's own time

The Mac acknowledged each segment within 0.1 ms at the median, sooner than the simulator's router, whose delayed-acknowledgment timer is set to 10 ms. The receiver sent a full-size segment 24–30 ms after the Mac acknowledged the one before, a round trip included, against 23 ms in the simulator, so it copies at about the same speed. Its first byte came a median 37 ms after the Mac's connection request, against 13–19 ms in the simulator. That difference is not explained.

The [repeat rule](#how-the-image-sends-the-page) holds on the real receiver too. All 459 second halves whose first half got an acknowledgment of its own were sent again, and none of the other 2,805 were. The Mac sent such an acknowledgment in 14% of flights, so each page had a median of 7 repeats, between 4 and 12. They were mostly short: a median of 1,693 repeated bytes per page, against 3,978 in the simulator. So repeats do not explain why the real receiver is slower.

The Wi-Fi round trip probably does. The Mac waited a median of 6.8 ms from its acknowledgment to the receiver's next short segment, against 1–2 ms in the simulator, and 17% of those waits took more than 10 ms. A page takes about 40 round trips. A few milliseconds on each, plus the delays under 80 ms that the gap count above leaves in, would account for most of the remaining 0.2 s. The capture cannot separate the receiver's time from the network's, so this is an estimate.

## What happened before the upgrade

I made four direct, ordinary HTTP/1.1 GETs from the same Mac over its LAN interface. Each used a fresh TCP connection, with a 12-second overall deadline, and the requests were sequential. The client read the named resource only. I chose the stylesheet as a static control and Local Network as a second HTML page that also uses firmware-side substitutions.

Times are Pacific Standard Time. Latencies are measured from the start of each connection attempt and rounded to the nearest millisecond.

| Start time | Request | TCP connected | First HTTP byte | Last data read | Result | HTTP body |
| --- | --- | ---: | ---: | ---: | --- | ---: |
| 13:15:09 | `/livedata.htm` | 8 ms | — | — | Client stopped waiting at 12.001 s. Socket still showed `ESTABLISHED`. | 0 bytes |
| 13:15:34 | `/axcss0.css` | 9 ms | 20 ms | 138 ms | HTTP 200, peer EOF at 148 ms. | 2,297 bytes |
| 13:15:44 | `/bscsetting.htm` | 7 ms | 34 ms | 202 ms | HTTP 200, peer EOF at 211 ms. | 8,046 bytes |
| 13:17:14 | `/livedata.htm` | 9 ms | 37 ms | 877 ms | HTTP 200, peer EOF at 883 ms. | 13,590 bytes |

```mermaid
flowchart LR
    A["13:15:09 · Live Data<br/>TCP connected, no HTTP bytes in 12 s"]
    B["13:15:34 · Stylesheet<br/>Completed in 148 ms"]
    C["13:15:44 · Local Network<br/>Completed in 211 ms"]
    D["13:17:14 · Live Data<br/>Completed in 883 ms"]
    A --> B --> C --> D
```

The failed socket accepted the client's write. The client kernel recorded no outgoing TCP retransmits for that socket, a useful observation with limited scope. The handshake establishes that the TCP endpoint was reachable at the start. The socket record does not prove delivery to the receiver's HTTP callback. Direct packet capture was unavailable because macOS denied access to its packet-capture device. These measurements are endpoint observations, so concurrent requests from other LAN clients, exact ACK timing, retransmissions from the receiver, and any restart between samples remain unknown.

For the healthy reads, EOF occurred while the client socket was still open. The local TCP state was `CLOSE_WAIT`, which supports a peer-initiated orderly close. Both HTML bodies contained the ending HTML tag. The Local Network and successful Live Data responses both displayed **AmbientWeather 4.5.8**. The responses were plaintext HTTP and used `HTTP/1.0 200 OK` even though the requests used HTTP/1.1. [TCP closing and half-closed connections](https://www.rfc-editor.org/rfc/rfc9293.html#section-3.6)

### Identifying the baseline firmware

I retrieved Ambient Weather's published 4.5.8 image and compared it with the receiver's pages and the supplied 4.6.2 file. The live Local Network page has the same 8,046-byte layout as the 4.5.8 template. Its only differing region is the configured DNS field, observed through the server's ordinary substitution. The stylesheet is byte-identical in both firmware images and in the live response. It corroborates the resource path but cannot distinguish versions. The version labels in the two live HTML pages are the strongest direct evidence of the running version. [Ambient Weather firmware release history](https://ambientweather.com/faqs/question/view/id/1718/) · [Official 4.5.8 image](https://ambientweather.com/mwdownloads/download/link/id/1273)

| Firmware used for static analysis | Bytes | SHA-256 |
| --- | ---: | --- |
| Vendor download `ambient_v4.5.8.bin` | 370,939 | `2f2344515e71d1919c9d21b1d68f97bcead89d7075687adba769b56dccdc7f42` |
| Supplied `WH26x2_v4.6.2_0xB064B0E2.bin` | 374,319 | `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492` |

The error analysis below leads with the 4.5.8 code. Addresses for 4.6.2 are included where they corroborate an implementation detail or show a material difference. The running flash contents were inferred from the UI and matching assets. A full readback would be needed for a byte-for-byte identification.

## Candidate causes and what would distinguish them

| Priority | Candidate | Why it fits | Evidence that would distinguish it |
| --- | --- | --- | --- |
| 1 | **HTTP connection pressure or delayed connection cleanup** | Ambient Weather documents degraded service with overlapping reads. 4.5.8 has a fixed HTTP context pool. A successful Live Data read occupied its connection roughly four times as long as the Local Network control. Other clients could contribute even while this Mac makes only one request. | A device-port mirror shows other HTTP connections active during the stall, reconnections while requests are pending, or connections remaining open anomalously long. A future natural stall with no other HTTP sessions would lower confidence in overlap as the immediate trigger. |
| 2 | **Request dispatch or header-send progress stops before the first byte** | The failed probe completed the TCP handshake and delivered no HTTP bytes to the client. The 4.5.8 path must accept the application record, receive the request, prepare HTML values, and queue a header before a byte becomes visible. The two control pages and later Live Data prove the service could progress at those later times. | A capture shows whether the receiver ACKed the GET and whether any payload left it. An ACK with no response points toward receiver-side dispatch, formatting, or transmission scheduling. Repetition confined to Live Data during quiet periods would raise the priority of page-specific state. |
| 3 | **Live Data body work increases latency and exposure to overlap** | The renderer splices many replacements into its template. The healthy response spent approximately 0.84 seconds between the first byte and EOF, compared with 0.18 seconds for Local Network. This explains relative slowness and increases how long a connection holds state. The 4.6.2 simulator study measures the mechanism: about 34 acknowledgment waits per page, and a fixed per-byte copy cost. | Future failures with a header and a truncated body, especially at the same page position, would implicate a body-stage failure. The observed zero-byte failure started earlier from the client's perspective. |
| 4 | **Delayed FIN can look like a hung download after the body arrives** | All successful responses advertised Keep-Alive and omitted both `Content-Length` and `Transfer-Encoding`. Clients rely on closure to finish reading them. The three healthy requests closed normally. | A complete-looking body followed by a prolonged wait for EOF identifies a different failure signature. This mechanism requires an HTTP response to have started. [HTTP response body delimiting](https://www.rfc-editor.org/rfc/rfc9112.html#section-6.3) |
| 5 | **Link, address, or receiver-wide interruptions** | Intermittent Ethernet/Wi-Fi bridging, IP-address conflicts, power, and resets can produce similar symptoms. The quick failed-request handshake and nearby successful requests weigh against a continuous network outage. The 4.6.2 image also reboots itself in two cases, described in [Two ways the image reboots itself](#two-ways-the-image-reboots-itself). | Look for loss across all normal services, different MACs claiming the address, link-state changes, or boot traffic. The successful post-stall reads alone cannot distinguish recovery from a restart. |

The first two entries can coexist. Pressure on a small pool can leave a working TCP endpoint with an HTTP request waiting for progress. The failed sample establishes the symptom, while the pool and callback evidence explain how such a symptom can arise. It does not identify which resource was unavailable or establish that a leak has occurred.

### HTTP connection pressure

The 4.5.8 initialization at `CODE 0x0445c6` initializes **six** HTTP application records, each `0x92` bytes. The new-connection callback at `0x042a03` scans for an unused record and has a distinct exit when all slots are occupied. The corresponding 4.6.2 initializer at `0x044f37` and callback at `0x04336b` use **four** records of `0x9c` bytes. The two versions register TCP port 80 through their respective listener routines.

Ambient Weather's documented limit concerns reliable service under overlapping requests. A firmware table's allocation count measures internal bookkeeping capacity. In 4.5.8, six entries can exist even if fewer simultaneous requests are practical due to shared TCP resources, request overlap, or delay in returning slots. The available data do not establish the occupancy of those records during the failed read. [Ambient Weather release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

Both images' Live Data templates start a **16-second full-page refresh** from JavaScript. The page references a shared stylesheet, script, and logo, which the browser can load independently depending on cache state. Extra tabs or devices that read the page introduce additional traffic. The diagnostic client did not execute the JavaScript or fetch linked assets, so browser refresh or asset loading from that client cannot explain the observed direct-read stall. Existing readers elsewhere on the LAN were outside its view. [ObserverIP manual, §3.8](https://ambientweather.com/mwdownloads/download/link/id/477#page=15)

### What must happen before the first response byte

In 4.5.8, the HTTP receive routine at `CODE 0x0225c6` checks the connection state and resolves the resource. It sends the request through the HTML path if the lookup chooses a page. That path calls the formatting routine at `0x01addf` from `0x022fd8`, then hands the header to the lower send routine at `0x046943` from `0x023044`. The caller records a new response phase after that handoff. Further progress depends on events from the TCP stack.

The HTML preparation call is shared with Local Network. Its successful read shows that the shared path could complete at that later time. The failed Live Data request could still have been delayed at receive dispatch, preparation, the first transmission, or a transient interruption between endpoints. With zero visible response bytes it is premature to identify any one sensor formatter or the later Live Data splice routine as the cause.

### Why ordinary Live Data reads are slower

After header progress, the HTTP event callback at `CODE 0x00f2d2` invokes the substitution planner at `0x01f765`. That planner selects field records for the page. The event callback feeds ranges of stored HTML and generated field text to the TCP sender as it advances through the body. The 4.5.8 template occupies 13,592 bytes. The successful 13,590-byte response changed **24 of 27 named text input values** relative to the stored template. The Live Data response arrived in **85 nonempty socket reads**, including 35 reads smaller than 32 bytes. The Local Network response used 11 nonempty reads, and the stylesheet used two. Socket reads can combine or split transport deliveries, so these counts cannot be converted directly to TCP segment counts.

The complete Live Data response was about 1.7 times the size of the Local Network response and took about 4.2 times as long to finish. First-byte times on the healthy HTML requests were similar. Most of the observed difference therefore came after the server started returning bytes. That is consistent with the two pages' different substitution and send workloads. A single healthy sample per resource is a baseline for interpreting this incident, with throughput and latency distributions still unknown. For 4.6.2, [Why 4.6.2 serves Live Data slowly](#why-462-serves-live-data-slowly) traces that send workload segment by segment in the simulator.

### Timeout and reset paths

The published 4.5.8 image contains `HTTP TIMEOUT` and `AX11000_SoftReset` in the diagnostic at file `0x3467`. Its Live Data event path sets a shared countdown from the send-progress stage. The periodic maintenance routine decrements the countdown. A later connection event can log the timeout and invoke the controller's reset routine. The same pattern is visible in 4.6.2. The reset requires the relevant connection event to run. A request that stalls before reaching send progress never reaches the point where it could arm the countdown.

The 4.5.8 callback sets the countdown to 15 service ticks and disarms the counter on its terminal branch. Its arm guard and counter are shared state. The traced callback does not implement a fresh independent deadline for every HTTP request. The precise on-device interval and whether a reset occurred during this investigation were unverified. The client's 12-second deadline is only a measurement cutoff. The Station Settings page's separate auto-reboot text refers to loss of communication with an upstream server for 20 minutes, so it describes a different policy.

In 4.6.2, the simulator shows the countdown's interval and what it restarts. It ticks once a second, and it ends in a software reboot, although its text says `AX11000_SoftReset`. Its arm flag is never cleared, so it guards only the first Live Data response after each boot. The 20-minute policy is the image's Automatic Restart, which also ends in a software reboot. Both are described in [Two ways the image reboots itself](#two-ways-the-image-reboots-itself).

| Evidence | 4.5.8 CODE | 4.6.2 CODE |
| --- | ---: | ---: |
| HTTP initializer and record counts | `0x0445c6`, six records | `0x044f37`, four records |
| HTTP new-connection callback | `0x042a03` | `0x04336b` |
| Request receive | `0x0225c6` | `0x0225c6` |
| Shared HTML preparation | `0x01addf` | `0x01ad97` |
| HTTP progress callback | `0x00f2d2` | `0x00f307` |
| Per-page substitution planner | `0x01f765` | `0x025564` |
| Countdown arm, decrement, restart call | `0x00f3fd`, `0x03de0f`, `0x00f357` | `0x00f432`, `0x0402ad`, `0x00f38c` (software reboot) |

The workspace README describes a memory leak and a once-per-minute scraping rule. The current evidence supports a finite connection pool, variable per-page cost, and a recovery routine. A progressive loss of free records, buffer allocation failure, and a fixed one-minute boundary are each unmeasured. Ambient Weather's original stability note emphasizes avoiding overlapped requests and limiting secondary pollers. The 16-second interval in both images describes the built-in browser timer. Sustainable polling capacity under other traffic remains unmeasured. [ObserverIP firmware release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

## What to capture during the next natural stall

For a low-impact mitigation, use **Stop Refresh** when leaving the Live Data tab open, and keep any software integration to one in-flight request with a delay before retrying a timeout. On 4.6.2, give each request an overall time limit well under 14 s, such as 10 s, so that giving up on a stalled first page after a boot cannot [reboot the receiver](#two-ways-the-image-reboots-itself). Close each connection as soon as its page ends, and connect only when the request can follow at once: a first page left open after a boot reboots the receiver too, and every held connection keeps one of its four connection records [for 29 s to 9 minutes](#connections-the-client-never-closes). If a WeatherBridge or MeteoBridge is involved, note whether it also handles cloud uploads. Ambient Weather specifically discusses overlapping access and duplicate reporting in those configurations. [ObserverIP user manual, §3.8](https://ambientweather.com/mwdownloads/download/link/id/477#page=15) · [Ambient Weather WeatherBridge guidance](https://ambientweather.com/faqs/question/view/id/2095/)

The most informative evidence is a short capture that includes the first stalled request and traffic around it. For activity from every client, capture from a switch mirror of the receiver's Ethernet port or a suitable TAP. A capture on one ordinary client usually sees only that client's unicast exchanges. Record the time, resource, and whether the receiver's status LEDs or normal uploads change. The [passive capture guide](ObserverIP-Firmware-and-Passive-Capture.md) describes the network visibility requirements and setup. A browser Network panel can provide request timing from that browser if packet capture is unavailable.

| Signature during a natural incident | Next distinction |
| --- | --- |
| TCP establishes, then no HTTP response arrives | Determine whether the receiver acknowledged the GET, what other connections were open, and whether other services responded during the same window. |
| HTTP header arrives, then the body stops | Record the last data position and check whether it recurs at the same place in Live Data. |
| Complete-looking body arrives, but the request stays pending | Check for a peer FIN or RST to distinguish an unfinished close from slow body production. |
| Link goes down or multiple services disappear together | Look for a link or power interruption, address changes, or boot traffic. |
| The page arrives whole, but every flight waits longer for the client's acknowledgment | Measure the client's acknowledgment delay. In the simulator the page time grows by about 29 times that delay. |
| The page pauses for about a second, or for longer pauses that roughly double, before data resumes | Look for a lost segment or acknowledgment just before the pause, and the image's retransmission after it. |
| Traffic stops for about 100 ms several times per load, a few tenths of a second apart, on a client using Wi-Fi | Ping the router from the same client. If its replies show the same periodic delays, the client's Wi-Fi is the cause. On 18 December a Mac's Wi-Fi added about 0.4 s to each load this way. |
| Live Data is slow only while other pages or clients are loading | Count the receiver's open connections. Four share its time, and a fifth is reset. |
| A page stops, the receiver sends a DHCP request, and its web server stays silent for about 12 s | A self-reboot. Check whether the receiver had reached its upload server in the previous 20 minutes, and whether the first Live Data load after the previous boot was left unfinished or left open. A reboot about 30 s after a whole page points to a client that kept its side open. |
| Normal HTML arrives and the displayed readings stay unchanged | Compare the receiver-time field and a few sensor values. A stale sensor value and a failed HTTP transfer have different signatures. |

Ambient Weather specifically requires 4.5.8 for WS-0900-IP. For compatible receivers, its notes for 4.6.1 and 4.6.2 describe PM2.5 changes. That release history identifies request overlap as a stability issue in its 4.3.8 notes. Both sets of live measurements used read-only requests. [Ambient Weather firmware compatibility and changes](https://ambientweather.com/faqs/question/view/id/1718/)

## How the static evidence was checked

I used **Rizin 0.9.1** to cross-check the raw initializer, new-connection scan, and timeout-counter bytes. **radare2 6.2.6** located HTTP literals, firmware assets, and instruction anchors in both versions. **Ghidra 12.2**, using the `80390:BE:24:default` language, traced the 4.5.8 request, callback, send, and maintenance paths. For both raw images, `CODE = file offset + 0x6000`. The 4.5.8 reset instruction at file `0x1f` jumps to `CODE 0x009a0e`, where the mapped file offset `0x3a0e` contains the startup sequence. The [4.6.2 HTTP implementation report](ObserverIP-HTTP-Server-v4.6.2.md) contains the resource inventory and the corresponding architecture.

The 18 December study ran the 4.6.2 image in `observerip-sim` through its library, from a scratch harness that is not in this repository. The ignored `livedata_tcp` tests now check the repeat rule and the give-up results in process, with a client that closes after 3 s, resets after 10 s, or does either after 20 s; see [Verification](ObserverIP-Simulator.md#verification). The harness polled the virtual LAN once per millisecond of simulated time and kept to real time once the module had its lease, as `observerip-sim run --forward` does. It ran the 20-minute case without pacing until shortly before the reboot. The baseline, the acknowledgment delays and the concurrent requests ran at least three times each, and repeats differed by at most 60 ms. Each loss case and the `HTTP TIMEOUT` reboot ran once, as did each of the six give-up cases. For those, the harness dropped the module's segments on the first connection from 0.2 s until 0.1 s after the client gave up, and a reset was a close with a zero linger time. The Automatic Restart came at 1,212.8 s in both of its runs. The [simulator report](ObserverIP-Simulator.md) describes the hardware model and what it leaves out.

The runs on connections the client never closes used the same station harness as the ignored `livedata_tcp` tests, from a scratch test file that is not in this repository. The 29 s end came in every run that held a finished page open, 12 connections in all, and the held first page ran across three boots. Each other case ran once. The router's own 30 s timeout would otherwise end a silent connection first, so its resets toward the module on those connections were dropped. For a client that stays alive and acknowledges, a scratch copy of the simulator raised that timeout to an hour. The idle connection's 480 s and the six resets with the FIN's sequence number came from the router with its usual timeout and from that copy alike.

The 18 December packet capture used tcpdump 4.99.7 on the Mac's Wi-Fi interface, filtered to the receiver's IP and MAC addresses, so it also recorded the receiver's ARP and DHCP broadcasts. The read-only requests were `curl` GETs of `/livedata.htm` with no query and a 60 s timeout. A script that is not in this repository split the capture into connections. It measured each one's timing, repeated segments and gaps, and it counted the Wi-Fi gaps as waits of more than 80 ms.

The runs with immediate acknowledgments used a scratch copy of the simulator, in which the router's TCP socket had smoltcp's acknowledgment delay turned off. Each run fetched five pages. The run at 0 ms ran twice, and a control run of the same copy with the delay left on matched the baseline. `observerip-sim run --router-ack-delay 0` now does the same, and the ignored `livedata_tcp` tests check the repeat rule.

The incident measurement was on the live receiver. The attribution is static and comparative. The most useful missing evidence is an incident-time view of request ACKs, concurrent sessions, and whether response data left the receiver before the client timed out.
