# Ambient Weather ObserverIP HTTP server

**Firmware 4.6.2** · Static implementation report · 12 December 2026

The ObserverIP serves its local web interface on **TCP port 80**. It registers a small event-driven server with the firmware's TCP stack, looks up requests in a **17-resource table**, and serves pages and assets embedded in the firmware image. For Live Data, it formats readings on the receiver and inserts them into the HTML before transmission. The browser displays those values and ordinarily reloads the whole page every **16 seconds**. Ambient Weather documents that the Live Data tab is reachable by opening the module's LAN address. [Ambient Weather Live Data instructions](https://ambientweather.com/faqs/question/view/id/2157/)

| If you are trying to determine… | What the firmware shows |
| --- | --- |
| Which port to open | Open the module's IP address using plain HTTP on port 80. The Local Network form also displays a configurable **Server Listening Port** with a template value of 5000. The TCP data server and the web listener have separate initialization paths. |
| Where current readings appear | `/livedata.htm` returns HTML with the readings in named input elements. Its refresh script reloads that page. |
| Why the initial page may involve two requests | The root request selects a small HTML page whose meta refresh takes the browser to `/bscsetting.htm`. |
| Why a scraper and browser might behave differently | The browser tolerates legacy markup and makes its own asset requests. The text response headers carry no body length and advertise Keep-Alive. In the simulator, the image nevertheless sent FIN after each page, and reset the connection 29 s later if the client kept its side open. A capture can show how the connection actually ends on a receiver. |
| What is known about slow or stalled pages | Four HTTP connection records are visible in the firmware. The vendor separately documents slow or unresponsive pages when requests overlap. The static evidence here establishes the record count and a timeout recovery path. [ObserverIP release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/) |

**Scope.** This is static analysis of the supplied update image, supplemented by the original ObserverIP documentation. Function names in this report describe the roles inferred from instructions and data. Actual TCP packet timing, connection reuse, and sensor values require observations from a running unit. Ambient Weather lists 4.6.2 for the original ObserverIP and specifies 4.5.8 for the discontinued WS-0900-IP. [Ambient Weather firmware compatibility](https://ambientweather.com/faqs/question/view/id/1718/)

## 1. Image and address map

| Item | Verified value |
| --- | --- |
| Input | [WH26x2_v4.6.2_0xB064B0E2.bin](WH26x2_v4.6.2_0xB064B0E2.bin) |
| File size | 374,319 bytes (`0x5b62f`) |
| SHA-256 | `6cbd4fe57cbceb948a7cd2978a7e0a125979fb77b505acded244f38f1f85b492` |
| CRC-32 of the complete file | `B064B0E2`, matching the filename suffix |
| Container evidence | ASCII `ASIX` at file `0x000000`. Big-endian words at `0x08` and `0x0c` hold `0x20` and `0x5b62f`. Their exact container semantics were unverified. The 16-bit word at `0x10`, `0xF592`, is a checksum: the complement of the file's 16-bit ones' complement sum with that word zeroed, so the whole file sums to `0xFFFF`. No instruction in the image addresses it directly. |
| Executable mapping | `CODE address = file offset + 0x6000` |
| Processor model for analysis | Ghidra `80390:BE:24:default` |

The raw mapping includes the complete image, including its prefix. File offset `0x1f` contains `02 00 9a 52`, the four-byte reset jump to `CODE 0x009a52`. The destination at file `0x3a52` begins with controller setup and RAM initialization. Other jumps corroborate the mapping. For example, the vector at file `0x23` targets `CODE 0x04d942` and lands at an interrupt register-save prologue at file `0x47942`. A separate check uses `LCALL 0x006b35`, whose mapped destination at file `0x0b35` stores four register bytes through DPTR and returns. These checks are important because the generic 8051 disassemblers can consume three bytes for the long instructions in a four-byte instruction stream. ASIX documents an 8051/80390 core in the AX110xx family. The image establishes instruction-set compatibility, while the precise chip part on an individual receiver requires hardware identification. [ASIX AX110xx announcements](https://www.asix.com.tw/en/news/News/90) · [Arm Cx51 ROM compiler directive](https://support.arm.com/documentation/101655/latest/Cx51-User-s-Guide/Compiling-Programs/Directives/Reference/ROM-Compiler-Directive)

**Address notation.** `CODE` denotes the microcontroller's program-memory address space. **File** denotes a zero-based offset in the supplied binary. `XDATA` denotes external data memory as addressed by the processor, including RAM structures built at startup. Ghidra displays that space as `EXTMEM`. XDATA addresses do not have a direct file-offset conversion. Resource entries store tagged code pointers. In the recovered resource records, `86 49 ad` means `CODE 0x0549ad`, so the corresponding data starts at file `0x04e9ad`.

## 2. Startup and connection lifecycle

```mermaid
flowchart LR
    Browser["Browser on the LAN"] --> TCP["TCP listener on port 80"]
    TCP --> Conn["Allocate an HTTP connection record"]
    Conn --> Request["Receive and select a resource"]
    Request --> Header["Queue the HTTP header"]
    Header --> Event["TCP progress callback"]
    Event --> Body["Send stored asset or stream rendered HTML"]
    Body --> Finish["Finish response and release connection state"]
    ROM["Firmware pages, assets, and field metadata"] --> Body
    Readings["Receiver settings and sensor readings"] --> Body
```

The reset vector leads through startup at `0x009a52` to the application at `0x02d8ec`. The application calls network bring-up at `0x03fa7b`, which calls the service wrapper at `0x04c0bd`. That wrapper calls HTTP initialization at `0x044f37`. The HTTP initializer clears four records of stride `0x9c`, registers three callbacks through `0x046c91`, and calls the common TCP listener setup at `0x049e1c` with port `0x0050`. It initializes the resources and formatted data during the same call, then references the log string `HTTP init ok.` at file `0x348b`.

| Role | CODE | File | Evidence |
| --- | ---: | ---: | --- |
| Service startup wrapper | `0x04c0bd` | `0x0460bd` | Calls HTTP initialization at `CODE 0x04c105`. |
| HTTP initialization | `0x044f37` | `0x03ef37` | Four-record initialization loop and callback setup. |
| Common TCP listener setup | `0x049e1c` | `0x043e1c` | HTTP caller loads `R7 = 0x50`, `R6 = 0` before the call at `CODE 0x044feb`. |
| New connection callback | `0x04336b` | `0x03d36b` | Finds an unused HTTP record and associates it with the socket and peer. |
| TCP event callback | `0x00f307` | `0x009307` | Advances the response after the header, dispatches body sends, and handles closing or completion events. |
| Request receive callback | `0x0225c6` | `0x01c5c6` | Selects the request path, resolves the resource, and initiates the response. |
| Lower TCP send routine | `0x047598` | `0x041598` | Shared by the receive callback and subsequent body stages. |

The HTTP record retains the selected resource, current phase, and body progress across stack callbacks. Static analysis shows four entries in this bookkeeping table. The records are `0x9C` bytes apart in xDATA. The new-connection callback stores record *i*'s peer port, high byte first, at `0x2a93 + i × 0x9C`, and the TCP event callback reads its HTTP state at `0x2a99 + i × 0x9C`. In the simulator, two connections open at once held their router ports in records 0 and 1. A record was released when its connection ended: when the client closed it, or when the image reset it 29 s after its own FIN, or about 62 s after it if the client was gone. The image sent that FIN after the page, or 480 s after a connection that sent no request had opened. While all four records were held, the image reset each new connection right after its handshake. See [Connections the client never closes](ObserverIP-Live-Data-Stall-Investigation.md#connections-the-client-never-closes). A browser can generate multiple requests while rendering one screen because the principal pages load CSS, JavaScript, and a logo as separate resources. The number of free HTTP records at any given moment depends on traffic and teardown timing.

The port in the Local Network page's `c_desport` form field is a different setting. The firmware contains a distinct TCP data-server initializer which takes its listener port from a configuration value at the call at `CODE 0x03f9df` and references `TCP data server init ok.` at file `0x2591`. The HTTP initializer always supplies the immediate value 80 to the listener setup. The vendor manual describes the Local Network setting and its default of 5000 separately from opening the receiver's IP in a browser. [ObserverIP user manual, §§3.4–3.5](https://ambientweather.com/mwdownloads/download/link/id/477#page=7)

The HTTP text near file `0x21a2` and `0x24a3` belongs to outgoing weather reporting. These regions contain request strings for `GET /endpoint?` and `GET /weatherstation/updateweatherstation.php?` respectively, with adjacent cloud host or request-construction strings. The Local Network and Live Data pages use the incoming listener and the resource table below. This is the distinction to use when reading HTTP traffic to and from the module.

## 3. Request handling and browser forms

The receive callback takes the current connection record and the data delivered by the TCP stack. In the initial request phase, it compares the start of the request with the four-byte literal `POST` using a helper at `CODE 0x049f20`. Ordinary retrieval and POST then take separate paths. The method test is small. The evidence covers the browser's normal GET and POST operations, with other HTTP methods and extensions uncharacterized.

The target scanner at `CODE 0x03b142` locates the name to look up and recognizes a query delimiter. It skips the leading slash and translates a subsequent slash to an underscore for the table lookup, which explains the page's `img/1.jpg` reference and table key `img_1.jpg`. The lookup at `CODE 0x043cea` walks the active resource entries and compares name bytes. A normal GET with an empty resource name selects entry 5 in the branch at `CODE 0x022c7e`. That entry's meta refresh points at `./bscsetting.htm`. The named lookup-miss path calls the lower close routine at `CODE 0x022c56`, with no 404 response selected on that path. The exact browser error for a missing file depends on the observed connection behavior.

All five principal page templates contain an HTML form with `method="POST"` and no explicit action or encoding. In normal browser operation the form therefore targets its current page using URL-encoded form data. The shared script's `chkForm` function starts at file `0x5831c` and performs browser-side checks before submission. The firmware has a separate form-processing branch. It matches submitted names against the field table associated with the resource. The receive callback can retain the selected resource and a continuation flag when the parser needs another receive event. The calls at `CODE 0x022a6f` and `0x022aa3` lead to form processing at `0x020000` and follow-on dispatch at `0x02cf7d`. Some handler outcomes select a status template as the response.

| Main page | Normal browser workflow |
| --- | --- |
| Local Network | View the module's network settings. Configure DHCP or static addressing, with controls for address, mask, gateway, DNS, and the data-server port. The page also links to reboot and restore workflows. |
| Weather Network | View the MAC address and configure the weather-upload interval and Weather Underground station settings. Uploads themselves use a separate outbound client. |
| Station Settings | Select station model and radio frequency, set time zone and daylight saving, and choose display units for wind, rain, pressure, temperature, solar radiation, and particulate matter. The page also exposes an automatic reboot setting. |
| Live Data | Read receiver time and sensor measurements. The page also has controls for changing rainfall totals and a Rain Reset button. The read path uses GET. |
| Calibration | View and apply offsets for temperatures, humidity, pressure, and wind direction. The page also has gains for solar radiation, UV, wind, and rain, plus a calibration-defaults workflow. |

Vendor documentation describes these workflows in the original receiver manual. Its Live Data section covers stopping refresh and the rainfall controls. Changes to the module's local network settings can affect the IP address the browser needs for subsequent requests. [ObserverIP user manual, §§3.5–3.9](https://ambientweather.com/mwdownloads/download/link/id/477#page=7)

## 4. Resource inventory

The initializer at `CODE 0x021ae5` builds 17 descriptors in XDATA, starting at `0x0c19` with a stride of `0x29` bytes. It writes the names as individual bytes into memory, which explains why a general string scan produces an incomplete route inventory. The byte counts below describe the stored resources, before any HTML substitutions. Runtime selection can depend on the request or configuration.

| Descriptor offset | Observed role |
| ---: | --- |
| `+0x00` | Active flag checked during resource lookup. |
| `+0x01` | Media selector. HTML is 0, JPEG is 1, JavaScript is 2, and CSS is 3. |
| `+0x02` | Start of the NUL-terminated lookup name. |
| `+0x20` | Two-byte big-endian stored body length. |
| `+0x22` | Three-byte tagged pointer to the body in program memory. |
| `+0x25` | Resource ID. |
| `+0x26` | Three-byte auxiliary pointer initialized to zero in the resource setup. |

| ID | Resource or lookup key | File offset | Stored bytes | Role |
| ---: | --- | ---: | ---: | --- |
| 0 | `img_1.jpg` | `0x05a000` | 3,378 | Logo referenced by pages as `img/1.jpg`. |
| 1 | `axcss0.css` | `0x05ad34` | 2,297 | Shared stylesheet. |
| 2 | `axjs0.js` | `0x057dc9` | 7,136 | Shared controls and form validation. |
| 3 | `bscsetting.htm` | `0x04a12b` | 8,046 | Local Network. |
| 4 | `correction.htm` | `0x04c099` | 10,118 | Calibration. |
| 5 | `jmpindex.htm` | `0x04e81f` | 398 | Immediate browser redirect to Local Network. |
| 6 | `livedata.htm` | `0x04e9ad` | 13,595 | Live Data. |
| 7 | `msgaccerr.htm` | `0x051ec8` | 1,197 | Resource access message. |
| 8 | `msgadverr.htm` | `0x052375` | 1,259 | Validation message with a two-second browser return to Station Settings. |
| 9 | `msgauthok.htm` | `0x052860` | 408 | Immediate browser return to Local Network. |
| 10 | `msgbscerr.htm` | `0x0529f8` | 1,262 | Validation message with a two-second browser return to Local Network. |
| 11 | `msgcoredef.htm` | `0x052ee6` | 408 | Calibration defaults workflow, with a browser return to Calibration. |
| 12 | `msgraindef.htm` | `0x05307e` | 406 | Rain reset workflow, with a browser return to Live Data. |
| 13 | `msgreboot.htm` | `0x053214` | 1,626 | Reboot status page with a 30-second browser countdown. |
| 14 | `msgrestore.htm` | `0x05386e` | 1,623 | Restore status page with a 30-second browser countdown. |
| 15 | `station.htm` | `0x053ec5` | 10,417 | Station Settings. |
| 16 | `weather.htm` | `0x056776` | 5,715 | Weather Network. |

The HTML documents are packed back to back. For example, `0x04e9ad + 13595 = 0x051ec8`, the start of the next resource. Plain string extraction can combine an adjacent printable instruction byte with the first document. Local Network begins with the `<` at file `0x04a12b`, immediately after an 80390 return instruction. For the three non-HTML assets, the initializer reads a two-byte big-endian length immediately after each stored body. The JPEG body starts with `ff d8` and ends with `ff d9`.

The message and redirect entries contain HTML in the same resource table. An HTTP success status establishes that a response was served. Its title, content, and subsequent navigation identify whether a settings operation completed or returned a validation page.

## 5. Response headers, body scheduling, and completion

The receive callback sends a header first and records that phase in the connection entry. The TCP event callback then schedules the resource body. For a static body, the callback passes the stored pointer and length to the shared send routine. For a page with substitutions, it schedules original template ranges and generated text across successive send events. The lower send calls operate on ranges of bytes. The selected HTTP headers contain no `Transfer-Encoding: chunked` field.

| Embedded header | File | CODE | Bytes sent if selected | Content type and length fields |
| --- | ---: | ---: | ---: | --- |
| HTML | `0x003501` | `0x009501` | 93 | `text/html`. No length in the literal. |
| CSS | `0x00355f` | `0x00955f` | 92 | `text/css`. No length in the literal. |
| JavaScript | `0x0035bc` | `0x0095bc` | 106 | `application/javascript`. No length in the literal. |
| JPEG | `0x00129b` | `0x00729b` | 117 | `image/jpeg` and a five-character `Content-Length: xxxxx` placeholder. The observed branch selects the CSS header. |

All four literals start with `HTTP/1.0 200 OK`, include `Cache-control: no-cache` and `Connection: Keep-Alive`, and end in `CRLF CRLF`. The HTML and JavaScript branches select their respective header pointers at `CODE 0x022fef` and `0x022fc9`.

**JPEG header selection.** Startup copies the JPEG header literal to a writable buffer. The branch for odd media selectors writes the stored body length into the five decimal positions in that buffer. It then sets the low bit of the header selector with `ORL A,#0x01` at `CODE 0x022efa`. The jump at `0x022efe` would enter the JPEG header send path only with zero in the accumulator. With the low bit set, execution instead takes the CSS header path at `0x022f00`. The body selection is separate and uses the chosen resource descriptor, which points to a valid JPEG for the logo. This gives a specific item to check if a client reports an unexpected content type for `/img/1.jpg`. The report records the instruction path and stored image signature. The result on a live receiver remains unverified.

**Response framing.** The traced send paths mark the final body span differently from intermediate spans and move the HTTP record into a finishing phase. The text header literals advertise Keep-Alive without including a body delimiter in the header. For an ordinary HTTP response with a body and neither a length nor transfer coding, a client depends on connection close to identify the body boundary. The header string alone is insufficient to establish persistence, socket reuse, or when the final TCP FIN appears. [HTTP/1.0 entity body length](https://www.rfc-editor.org/rfc/rfc1945#section-7.2.2) · [HTTP message body length](https://www.rfc-editor.org/rfc/rfc9112.html#section-6.3)

The request callback also has a configuration-gated source-address check that can select the resource-access message. The settings on any particular receiver and the full reachability conditions for each status page remain unverified. Error and redirect pages served through the ordinary HTML path use the same response header template as the main pages.

## 6. How the server renders Live Data

The firmware stores the page as an XHTML-style document containing literal HTML syntax, default values, and JavaScript. It also stores field metadata that identifies locations within specific pages. Live Data uses **resource ID 6**, so the rendering stages can select its fields without scanning the entire document for text markers.

1. **Initialize the field catalog.** At startup, the resource initializer calls `CODE 0x010000`. The HTTP form and rendering paths use a catalog of 61 candidate records with a stride of `0x16` bytes. Records identify a resource and type and refer to a control or value record. The catalog covers several pages and supports text inputs and choice controls.
2. **Prepare the values.** For HTML, the receive callback calls `CODE 0x01ad97` before sending the header. This routine gathers receiver state and formats text into writable buffers. Individual paths obtain the current time, sensor measurements, and relevant display settings.
3. **Plan edits for that page.** Once the header is sent, the event callback calls `CODE 0x025564`. It selects field records for the resource ID and builds the list of template offsets and replacement records for that connection. The text-field path compares equal-length replacements against the original bytes and can omit identical output.
4. **Stream the combined body.** The event callback queues the original bytes up to a replacement offset, queues the formatted bytes, then advances past the original placeholder. The original skip length and generated length are tracked separately. Representative sends of original spans are at `CODE 0x00f847` and `0x00f8a5`. Examples of replacement sends are at `0x00fc68` and `0x00fcf0`. This path can render the 13,595-byte template by referencing existing byte ranges throughout the send.

### Worked examples

| Field | Stored value start | Template-relative offset | Firmware work |
| --- | ---: | ---: | --- |
| `CurrTime` | File `0x04f4cd` | `0x0b20` | The initializer writes the position at `CODE 0x01272b` and the 17-byte original span length at `0x012751`. The span covers `----/--/-- --:--` and the closing quote. The prep block at `0x01b5d6` calls the clock renderer at `0x01b602` and appends a closing quote to the formatted output. |
| `inTemp` | File `0x04fc7e` | `0x12d1` | The initializer at `CODE 0x013600` sets the position. The five-byte original span covers `--.-` and the closing quote. The prep code calls the sensor getter at `0x01ba2a` and a formatter at `0x01ba48`, then records the outgoing length and quote. The formatter has an explicit missing-value branch and formats an available value to one decimal place. |
| `pm25out`, `pm25in` | File `0x050b0d`, `0x050c49` | `0x2160`, `0x229c` | Each is a separate substitution position in the Live Data template. Both stored values are `----`. Ambient Weather's release history identifies the missing-indoor-sensor display as a 4.6.2 fix. [ObserverIP 4.6.2 release notes](https://ambientweather.com/faqs/question/view/id/1718/) |

### Fields visible in the Live Data HTML

The first 23 reading fields are disabled input elements. Read their HTML `value` attributes by `name`. Disabled inputs are still visible to a DOM parser, and ordinary form submission excludes them. Four rain totals below the readings are editable. The stored markup includes a nested form around the rainfall section, so a DOM parser may repair the form tree when it reads the page. The input names provide a more direct lookup than assumptions about form nesting.

| Group | HTML input names |
| --- | --- |
| Receiver time | `CurrTime` |
| Indoor sensor ID and battery | `IndoorID`, `inBattSta` |
| Outdoor sensor IDs and battery | `Outdoor1ID`, `outBattSta1`, `Outdoor2ID`, `outBattSta2` |
| Indoor temperature and humidity | `inTemp`, `inHumi` |
| Outdoor temperature and humidity | `outTemp`, `outHumi` |
| Barometric pressure | `AbsPress`, `RelPress` |
| Wind | `windir`, `avgwind`, `gustspeed`, `dailygust` |
| Solar radiation and UV | `solarrad`, `uvi` |
| Outdoor and indoor PM2.5 | `pm25out`, `pm25in` |
| Hourly rain rate and event rain | `rainofhourly`, `eventrain` |
| Editable rain totals | `rainofdaily`, `rainofweekly`, `rainofmonthly`, `rainofyearly` |

The raw firmware contains placeholder strings such as `----`, `--.-`, `-.--`, `0x--`, and `- -`. It also contains a literal relative-pressure seed of `1013.2`. Values extracted directly from the image are template data. When parsing a served page, preserve missing readings and use the accompanying unit labels or the Station Settings rather than assuming zero, a fixed unit, or a universal numeric format.

### What the browser does after the first load

At file `0x051bca`, the inline script calls `uiCtrl('Refresh')`. The refresh path calls `setInterval("ss()", 16000)` at file `0x051cfc`. The timer function calls `window.location.reload()` at file `0x051e72` while refresh is enabled. **Stop Refresh** clears the interval at file `0x051dfc`. This page gets updated values through a full-page reload, so a plain GET can retrieve its HTML with readings without running JavaScript. The timer specifies browser behavior. A sustainable automated request frequency would depend on the receiver and other traffic. [ObserverIP user manual, §3.8](https://ambientweather.com/mwdownloads/download/link/id/477#page=15)

## 7. Interpreting a receiver that is slow or unresponsive

The event callback includes a Live Data timeout recovery branch. It references `Info:<HTTP TIMEOUT> AX11000_SoftReset ... ...` at file `0x349b` through `CODE 0x00f37a`, then calls a short delay and the controller reset routine at `0x00606f` when the branch conditions hold. A periodic code path around `CODE 0x0402ad` updates the timeout state used by the callback. This establishes programmed recovery behavior for a particular Live Data condition. It does not establish a heap leak, how often a given receiver enters that branch, or a fixed 60-second minimum polling interval.

Ambient Weather describes intermittent timeouts and slow responses, particularly with overlapping requests and secondary devices. Its release history advises using at most one secondary device and keeping that device to one request at a time. That guidance and the firmware's four connection records are consistent, but the record count alone does not measure safe capacity or throughput. [ObserverIP release history, version 4.3.8](https://ambientweather.com/faqs/question/view/id/1718/)

For a single read on your own receiver, the command below saves the response header and the received HTML separately. Replace the documentation address with the receiver's LAN IP. This makes one HTTP request and does not fetch the page's stylesheet, script, or image.

```sh
receiver_ip=192.0.2.10
curl --http1.0 --max-time 15 --silent --show-error \
  --dump-header livedata.headers --output livedata.html \
  "http://${receiver_ip}/livedata.htm"
```

| Observation | What it helps establish |
| --- | --- |
| A header and body with named inputs arrive | The HTTP listener, resource lookup, and page retrieval worked for that request. `CurrTime` and the sensor inputs distinguish the Live Data page from a status page. |
| A header arrives and the client times out | The connection reached the header stage. The received body length, whether it contains the closing HTML, and the presence of a FIN in a capture help narrow down the remaining stage. The client timeout alone does not identify the receiver's internal cause. |
| The body is a small page that directs a browser to Local Network | This is expected for the root URL. Command-line clients generally return the HTML itself and leave the meta refresh to the browser. |
| The root responds but logo or styling behaves differently | Those assets use independent requests and resource entries. Inspect their response headers and bodies separately when diagnosing the display. |
| The page renders with unset sensor fields | The server did deliver a page. Check which fields have values and which show placeholders before interpreting that as a networking problem. |

## 8. Reproducing the static observations

| Tool actually used | Version | Contribution |
| --- | --- | --- |
| Rizin and `rz-bin` | `0.9.1` | Inspected image bytes, header literals, and resource size footers. Traced descriptor and field-control stores using its 8051 decoder with flat-mode operand widths corrected against the bytes. |
| radare2 and `rabin2` | `6.2.6` | Independently checked file-offset bytes and strings, the reset and vector mapping, resource names assembled instruction by instruction, and the embedded page and script boundaries. |
| Ghidra | `12.2` | Imported the raw image at `0x6000` as `80390:BE:24:default`. Disassembled and selectively decompiled the listener, callbacks, form dispatch, resource initialization, and rendering paths. |

The commands below are read-only with respect to the binary. Run them from the directory containing the supplied file.

```sh
firmware='WH26x2_v4.6.2_0xB064B0E2.bin'
shasum -a 256 "$firmware"
rabin2 -N 8 -zz "$firmware" | rg 'HTTP/1\.[01]|HTTP init|Content-type'
r2 -q -nn -c 'px 16 @ 0x1f; px 24 @ 0x3a52; px 32 @ 0x1cef0' "$firmware"
rizin -N -q -nn -c 'px 128 @ 0x129b; px 32 @ 0x4f4cd; px 24 @ 0x5ad24' "$firmware"
```

On this Homebrew installation, the equivalent Ghidra import is the following. Open the saved project and disassemble from the reset vector and the function entries in the startup table. The image is mapped at `0x6000` and the reset instruction starts at `0x601f`.

```sh
firmware='WH26x2_v4.6.2_0xB064B0E2.bin'
observer_ghidra_project=$(mktemp -d)
ghidra_headless='/opt/homebrew/opt/ghidra/libexec/support/analyzeHeadless'
"$ghidra_headless" "$observer_ghidra_project" ObserverIP \
  -import "$PWD/$firmware" -loader BinaryLoader -loader-baseAddr 0x6000 \
  -processor 80390:BE:24:default -noanalysis
```

An analyst following the URL scanner will encounter an inline compiler switch table immediately after the call at `CODE 0x03b1b9`. Ghidra can interpret those table bytes as instructions and truncate the pseudocode. The branches at `0x03b1c7` and `0x03b218`, along with the default at `0x03b2f0`, should be followed in the listing. The branches and raw immediates were used to verify this part of the scanner. Similar decompiler limits apply to full reconstruction of some of the dispatcher and rendering functions, so this report uses instruction evidence where the pseudocode lost control flow.

### Evidence index

| Claim | Main image evidence |
| --- | --- |
| Correct CPU address translation | Raw vectors at `0x1f`, `0x23`, `0x33` and their mapped destinations. The helper at `CODE 0x006b35` independently corroborates the translation. |
| TCP port 80 and four HTTP records | `CODE 0x044f37` and the port argument at `0x044fe7`–`0x044feb`. |
| Resource table built from code | `CODE 0x021ae5` with Live Data descriptor stores around `0x021ec3`–`0x021f66`. |
| Root page resolves to Local Network | Resource ID 5 selected around `CODE 0x022c7e` and meta refresh at file `0x04e8b4`. |
| Named image request | `img/1.jpg` at file `0x04a4b3`, the underscore write around `CODE 0x03b2ab`, and resource ID 0. |
| Static header selection and JPEG discrepancy | Header data at file `0x129b` and `0x3501`–`0x3626`. Odd-selector branch at `CODE 0x022eda`–`0x022f4c`. |
| Live Data substitutions | Text preparation at `CODE 0x01ad97`, per-resource selection at `0x025564`, and body sends from `0x00f307`. Concrete fields at file `0x04f4cd` and `0x04fc7e`. |
| Browser refresh interval | Inline script at file `0x051cfc` and reload call at `0x051e72`. |

[Companion report on firmware deployment and passive capture](ObserverIP-Firmware-and-Passive-Capture.md)
