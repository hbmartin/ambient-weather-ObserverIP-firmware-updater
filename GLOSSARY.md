# ObserverIP firmware updates

This glossary describes delivering a firmware image to an original Ambient Weather ObserverIP and confirming the running version.

## Language

**ObserverIP module**

The original Ambient Weather Ethernet receiver that collects weather station readings. Its MAC address identifies it when requesting an update.

**Firmware image**

The file supplied for installation on an **ObserverIP module**.

**Selected-module update**

An update requested for a discovered **ObserverIP module** identified by its MAC address.

**Power-on recovery**

The vendor’s procedure for offering a **Firmware image** to a module at startup when its normal update path is unavailable.

**Read session**

One attempt to deliver the **Firmware image**, starting when the updater accepts a TFTP read request.

**Requester**

The peer whose TFTP read request starts a **Read session**.

**Dropped session**

A **Read session** the updater abandons after exhausting its wait for acknowledgments. A new read request can start another session.

**Peer abort**

A **Read session** ended by a TFTP error from the **Requester**. The updater stops serving the **Firmware image**, so the update must be started again.

**Transfer completion**

The point at which the updater accepts an acknowledgment of the final block of the **Firmware image** in a **Read session**. Checking the running firmware version on the selected **ObserverIP module** after restart verifies installation separately.
