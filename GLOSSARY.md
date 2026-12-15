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

The point at which the **ObserverIP module** acknowledges receipt of the entire **Firmware image**. The running firmware version can be checked after the module restarts.

## Simulation

**Simulator**

Software that runs an unmodified **Firmware image** the way an **ObserverIP module** would, with no module present.
_Avoid_: Emulator

**Boot region**

The flash below the **Firmware image** that holds the module's boot loader. The vendor's **Firmware image** files do not include it.

**Boot shim**

The **Simulator**'s stand-in for the vendor boot loader in the **Boot region**. It provides only what the **Firmware image** needs from a loader.
_Avoid_: Fake loader, stub loader

**Configuration block**

The module's saved settings, such as its network, upload and account settings, which the **Firmware image** keeps in flash apart from itself.
_Avoid_: Config sector, EEPROM settings

**Flash state**

A saved copy of a simulated module's whole flash, including its **Boot region**, **Configuration block** and **Firmware image**. The **Simulator** starts a fresh boot from these bytes on a later run.
_Avoid_: Snapshot, disk image

**Fault**

A stop the **Simulator** makes when the **Firmware image** uses hardware behavior that the **Simulator** does not model.
_Avoid_: Crash, error
