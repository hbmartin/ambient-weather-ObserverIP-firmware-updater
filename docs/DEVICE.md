**Ambient Weather observerip Module for WS-1000**

Manufactured by Fine Offset Electronics as the **WH2600**. It's a wired Ethernet bridge that listens to 915 MHz weather sensors and pushes readings online.

### Hardware Internals

Your MAC address prefix (`00-0E-C6`) confirms the core chip comes from ASIX Electronics. Here's what's inside the box:

- **Main SoC:** Runs an **ASIX microcontroller** (reported as the 100 MHz RISC **AX11025**) using the Intel 8051 / Dallas 80390 instruction set.
- **Integrated Networking:** That single ASIX chip handles the **Ethernet PHY**, **hardware TCP/IP acceleration**, **RAM**, and **internal flash**.
- **Local Storage:** There's no onboard data logging memory outside the chip's built-in flash.
- **Radio Receiver:** An onboard **915 MHz RF receiver** pulls data from indoor and outdoor sensors up to 300 feet line-of-sight (about 100 feet indoors).
- **Power & Reset:** Takes **5V DC at 1A** and uses a rear pinhole button for factory resets.

### Firmware & Flashing

The latest official Ambient Weather firmware is **version 4.6.2**. (If you're paired with a discontinued WS-0900-IP station, stay on **4.5.8** instead.)

- **Checking Your Version:** Open the module's IP address in a browser; the version number shows in the **upper-right corner**.
- **Version Milestones:** Version **4.0.1** added AmbientWeather.net support and static IP fixes. Version **4.4.x** added support for up to eight WH31B sensors. Versions **4.5.5 to 4.6.2** added outdoor/indoor PM2.5 sensor support and rain-event fixes.
- **How Updates Work:** You can't upload firmware through the web UI. The box flashes over your LAN using **BOOTP and TFTP (UDP port 69)**.
- **Flashing Tools:** Ambient's **IPTools (IPSE)** app runs a mini BOOTP/TFTP server on Windows or Mac. On other systems, you can flash manually using your own TFTP server.

### Networking, Protocols & Local Control

The firmware is lightweight and easy to intercept on a local network, though it has a few quirks:

- **Boot & IP Behavior:** Grabs an address via **DHCP or BOOTP** on startup. If it gets stuck on `192.168.0.99`, a pinhole reset clears the conflict.
- **Web UI & Scraping:** Runs a built-in HTTP server on **Port 80** with live sensor readings at `/livedata.htm`. Don't scrape it faster than **once per minute**—a known **memory leak** will lock up the device until you cycle power.
- **Outbound Protocol:** Sends sensor data via **unencrypted HTTP GET** to `/weatherstation/updateweatherstation.php`. It sends your Station ID and password in **cleartext**.
- **Local Redirects:** To log data locally (like with WeeWX or a custom script), spoof DNS for `rtupdate.wunderground.com` using a local resolver like `dnsmasq`.
- **Hidden CLI Commands:** Older community teardowns document Telnet commands like `setdsthn` (to change the upload hostname) plus `tftpserv`, `filename`, and `dlfirmware` for manual flashing.

Would you like help setting up a local DNS redirect to capture the `/weatherstation/updateweatherstation.php` feed without relying on the cloud?