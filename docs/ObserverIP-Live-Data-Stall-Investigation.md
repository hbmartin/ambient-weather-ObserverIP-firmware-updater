# ObserverIP Live Data stalls at 192.168.0.226

**Incident investigation · 12 December 2026 · Firmware 4.5.8 baseline and 4.6.2 retest**

Before the upgrade, one ordinary request to `/livedata.htm` established TCP in **8 ms**, then received **zero HTTP bytes in 12 seconds**. The receiver subsequently served its stylesheet and Local Network page in under **0.22 seconds** each. A later Live Data request returned the complete page and closed the connection in **0.88 seconds**. The stall occurred before any response reached the client. It remains unknown whether the request reached the HTTP receive callback, whether the header was queued, and why progress stopped.

The strongest general explanation is **contention or delayed progress in the receiver's limited HTTP/TCP service**. Ambient Weather documents the same class of slow or unresponsive web requests when requests overlap. The firmware and healthy response also show why Live Data is especially exposed. It holds a connection longer than the two controls and streams many more pieces of generated content. Each of those findings supports a mechanism. The actual trigger for the observed failed request remains unconfirmed. [Ambient Weather release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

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
| 3 | **Live Data body work increases latency and exposure to overlap** | The renderer splices many replacements into its template. The healthy response spent approximately 0.84 seconds between the first byte and EOF, compared with 0.18 seconds for Local Network. This explains relative slowness and increases how long a connection holds state. | Future failures with a header and a truncated body, especially at the same page position, would implicate a body-stage failure. The observed zero-byte failure started earlier from the client's perspective. |
| 4 | **Delayed FIN can look like a hung download after the body arrives** | All successful responses advertised Keep-Alive and omitted both `Content-Length` and `Transfer-Encoding`. Clients rely on closure to finish reading them. The three healthy requests closed normally. | A complete-looking body followed by a prolonged wait for EOF identifies a different failure signature. This mechanism requires an HTTP response to have started. [HTTP response body delimiting](https://www.rfc-editor.org/rfc/rfc9112.html#section-6.3) |
| 5 | **Link, address, or receiver-wide interruptions** | Intermittent Ethernet/Wi-Fi bridging, IP-address conflicts, power, and resets can produce similar symptoms. The quick failed-request handshake and nearby successful requests weigh against a continuous network outage. | Look for loss across all normal services, different MACs claiming the address, link-state changes, or boot traffic. The successful post-stall reads alone cannot distinguish recovery from a restart. |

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

The complete Live Data response was about 1.7 times the size of the Local Network response and took about 4.2 times as long to finish. First-byte times on the healthy HTML requests were similar. Most of the observed difference therefore came after the server started returning bytes. That is consistent with the two pages' different substitution and send workloads. A single healthy sample per resource is a baseline for interpreting this incident, with throughput and latency distributions still unknown.

### Timeout and reset paths

The published 4.5.8 image contains `HTTP TIMEOUT` and `AX11000_SoftReset` in the diagnostic at file `0x3467`. Its Live Data event path sets a shared countdown from the send-progress stage. The periodic maintenance routine decrements the countdown. A later connection event can log the timeout and invoke the controller's reset routine. The same pattern is visible in 4.6.2. The reset requires the relevant connection event to run. A request that stalls before reaching send progress never reaches the point where it could arm the countdown.

The 4.5.8 callback sets the countdown to 15 service ticks and disarms the counter on its terminal branch. Its arm guard and counter are shared state. The traced callback does not implement a fresh independent deadline for every HTTP request. The precise on-device interval and whether a reset occurred during this investigation were unverified. The client's 12-second deadline is only a measurement cutoff. The Station Settings page's separate auto-reboot text refers to loss of communication with an upstream server for 20 minutes, so it describes a different policy.

| Evidence | 4.5.8 CODE | 4.6.2 CODE |
| --- | ---: | ---: |
| HTTP initializer and record counts | `0x0445c6`, six records | `0x044f37`, four records |
| HTTP new-connection callback | `0x042a03` | `0x04336b` |
| Request receive | `0x0225c6` | `0x0225c6` |
| Shared HTML preparation | `0x01addf` | `0x01ad97` |
| HTTP progress callback | `0x00f2d2` | `0x00f307` |
| Per-page substitution planner | `0x01f765` | `0x025564` |
| Countdown arm, decrement, reset call | `0x00f3fd`, `0x03de0f`, `0x00f357` | `0x00f432`, `0x0402ad`, `0x00f38c` |

The workspace README describes a memory leak and a once-per-minute scraping rule. The current evidence supports a finite connection pool, variable per-page cost, and a recovery routine. A progressive loss of free records, buffer allocation failure, and a fixed one-minute boundary are each unmeasured. Ambient Weather's original stability note emphasizes avoiding overlapped requests and limiting secondary pollers. The 16-second interval in both images describes the built-in browser timer. Sustainable polling capacity under other traffic remains unmeasured. [ObserverIP firmware release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

## What to capture during the next natural stall

For a low-impact mitigation, use **Stop Refresh** when leaving the Live Data tab open, and keep any software integration to one in-flight request with a delay before retrying a timeout. If a WeatherBridge or MeteoBridge is involved, note whether it also handles cloud uploads. Ambient Weather specifically discusses overlapping access and duplicate reporting in those configurations. [ObserverIP user manual, §3.8](https://ambientweather.com/mwdownloads/download/link/id/477#page=15) · [Ambient Weather WeatherBridge guidance](https://ambientweather.com/faqs/question/view/id/2095/)

The most informative evidence is a short capture that includes the first stalled request and traffic around it. For activity from every client, capture from a switch mirror of the receiver's Ethernet port or a suitable TAP. A capture on one ordinary client usually sees only that client's unicast exchanges. Record the time, resource, and whether the receiver's status LEDs or normal uploads change. The [passive capture guide](ObserverIP-Firmware-and-Passive-Capture.md) describes the network visibility requirements and setup. A browser Network panel can provide request timing from that browser if packet capture is unavailable.

| Signature during a natural incident | Next distinction |
| --- | --- |
| TCP establishes, then no HTTP response arrives | Determine whether the receiver acknowledged the GET, what other connections were open, and whether other services responded during the same window. |
| HTTP header arrives, then the body stops | Record the last data position and check whether it recurs at the same place in Live Data. |
| Complete-looking body arrives, but the request stays pending | Check for a peer FIN or RST to distinguish an unfinished close from slow body production. |
| Link goes down or multiple services disappear together | Look for a link or power interruption, address changes, or boot traffic. |
| Normal HTML arrives and the displayed readings stay unchanged | Compare the receiver-time field and a few sensor values. A stale sensor value and a failed HTTP transfer have different signatures. |

Ambient Weather specifically requires 4.5.8 for WS-0900-IP. For compatible receivers, its notes for 4.6.1 and 4.6.2 describe PM2.5 changes. That release history identifies request overlap as a stability issue in its 4.3.8 notes. Both sets of live measurements used read-only requests. [Ambient Weather firmware compatibility and changes](https://ambientweather.com/faqs/question/view/id/1718/)

## How the static evidence was checked

I used **Rizin 0.9.1** to cross-check the raw initializer, new-connection scan, and timeout-counter bytes. **radare2 6.2.6** located HTTP literals, firmware assets, and instruction anchors in both versions. **Ghidra 12.2**, using the `80390:BE:24:default` language, traced the 4.5.8 request, callback, send, and maintenance paths. For both raw images, `CODE = file offset + 0x6000`. The 4.5.8 reset instruction at file `0x1f` jumps to `CODE 0x009a0e`, where the mapped file offset `0x3a0e` contains the startup sequence. The [4.6.2 HTTP implementation report](ObserverIP-HTTP-Server-v4.6.2.md) contains the resource inventory and the corresponding architecture.

The incident measurement was on the live receiver. The attribution is static and comparative. The most useful missing evidence is an incident-time view of request ACKs, concurrent sessions, and whether response data left the receiver before the client timed out.
