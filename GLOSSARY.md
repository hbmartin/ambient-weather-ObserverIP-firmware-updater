# ObserverIP firmware updates

This glossary describes delivering a firmware image to an original Ambient Weather ObserverIP and confirming the running version.

## Language

**ObserverIP module**

The original Ambient Weather Ethernet receiver that collects weather station readings. Its MAC address identifies the module during an update.

**Firmware image**

The file supplied for installation on an **ObserverIP module**.

**Selected-module update**

An update requested for a discovered **ObserverIP module** identified by its MAC address.

**Power-on recovery**

The vendor’s procedure for offering a **Firmware image** to a module at startup when its normal update path is unavailable.

**Read session**

One attempt to deliver the **Firmware image**. It starts with the module's TFTP read request and ends in **Transfer completion**, a **Dropped session**, or a **Peer abort**.

**Dropped session**

A **Read session** the updater abandons after exhausting its wait for acknowledgments. The updater then waits for the module to request the **Firmware image** again.

**Peer abort**

A **Read session** ended by a TFTP error from the **ObserverIP module**. The updater stops serving the **Firmware image**, so the update must be started again.

**Transfer completion**

The point at which the **ObserverIP module** acknowledges the final block of the **Firmware image**. Checking the running firmware version after restart verifies installation separately.
