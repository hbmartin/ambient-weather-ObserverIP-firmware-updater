//! The TCP/IP offload engine behind TCIR and TDR (datasheet §4.14).
//!
//! Software describes two packet buffer rings in xDATA with a Buffer Descriptor
//! Page (BDP, Figure 103), whose page number it writes to TL4BDPR. The TOE moves
//! received frames from the MAC into the Receive Packet Buffer Ring (RPBR) and
//! transmits the packets that software queues in the Transmit Packet Buffer Ring
//! (TPBR). Each move is a DMA transfer: the TOE requests the xDATA bus, and the
//! [`Board`](crate::board::Board) runs [`Toe::transfer`] once software grants it.
//!
//! The model implements the L2 engine's transparent mode (TL2CR.RX_TRANS and
//! TX_TRANS), which the 4.6.2 image selects: whole frames pass through, software
//! handles ARP, and the TOE checks and inserts IPv4, TCP, UDP, ICMP and IGMP
//! checksums. Non-transparent mode, VLAN tags, SNAP, PPPoE transmit and IPv4 in
//! a PPPoE session stop the run; other PPPoE frames are Non-IP packets.
//!
//! Ring end pages are inclusive. The datasheet's worked examples size a ring from
//! RSPP 0x21 to REPP 0x2F as 15 pages (Figure 104), and the image's initial RFP of
//! 0x18 for pages 0x58–0x6F agrees.
//!
//! With TL4CR.ERCB clear, §4.14 stores every received packet contiguously, but
//! does not say what happens to a packet that does not fit between RTPR and REPP.
//! [`RingEnd`] selects one of the candidate behaviors. A real module running the
//! 4.6.2 image answers every request whatever its size, which rules out dropping,
//! halting and stopping, so the model writes a skip record by default.

use std::ops::Range;

use crate::board::Fault;
use crate::periph::indirect::{Command, Window};
use crate::periph::mac::{MAX_FRAME, Mac};

/// TOE command index register.
pub const TCIR: u8 = 0xAE;
/// TOE data register.
pub const TDR: u8 = 0xAF;

const TL2CR: u8 = 0x00;
const TACSR: u8 = 0x06;
const TACAR: u8 = 0x07;
const TACDR: u8 = 0x08;
const TCSR: u8 = 0x1C;
const TL4CR: u8 = 0x20;
const TL4CMR: u8 = 0x21;
const TL4BDPR: u8 = 0x22;
const TSR: u8 = 0x30;
const TIER: u8 = 0x31;

/// The registers of Table 36, by index and width in bytes.
const REGISTERS: [(u8, usize); 17] = [
    (TL2CR, 1),
    (0x02, 2), // TRVTR
    (0x04, 2), // TTVTR
    (TACSR, 1),
    (TACAR, 1),
    (TACDR, 6),
    (0x0E, 1), // TACTR
    (0x10, 4), // TSIAR
    (0x14, 4), // TSMR
    (0x18, 4), // TDGIAR
    (TCSR, 1),
    (TL4CR, 1),
    (TL4CMR, 1),
    (TL4BDPR, 2),
    (0x24, 1), // TL4DGR
    (TSR, 1),
    (TIER, 1),
];
const FILE_SIZE: usize = 0x32;

const TL2CR_RX_VLAN_EN: u8 = 1 << 0;
const TL2CR_RX_TRANS: u8 = 1 << 1;
const TL2CR_RX_SO: u8 = 1 << 3;
const TL2CR_TX_VLAN_EN: u8 = 1 << 4;
const TL2CR_TX_TRANS: u8 = 1 << 5;
const TL2CR_TX_SNAP_EN: u8 = 1 << 6;
const TL2CR_TX_SO: u8 = 1 << 7;

const TACSR_READ: u8 = 1 << 0;
const TACSR_GO: u8 = 1 << 1;
/// TACSR after reset: READ set.
const TACSR_RESET: u8 = TACSR_READ;

const TCSR_L3CSER: u8 = 1 << 0;
const TCSR_L4CSER: u8 = 1 << 4;

const TL4CR_DPCE: u8 = 1 << 0;
const TL4CR_EHCI: u8 = 1 << 1;
const TL4CR_ERCB: u8 = 1 << 2;
const TL4CR_ETCB: u8 = 1 << 3;
/// TL4CR after reset: drop checksum errors and insert checksums.
const TL4CR_RESET: u8 = TL4CR_DPCE | TL4CR_EHCI;

const TL4CMR_RPR: u8 = 1 << 0;
const TL4CMR_SP: u8 = 1 << 4;

/// TSR.RPBRNE: a packet was stored in the RPBR.
pub const TSR_RPBRNE: u8 = 1 << 1;
/// TSR.RPBRF: the RPBR had no room for a packet.
pub const TSR_RPBRF: u8 = 1 << 2;
/// TSR.TPBRE: SP found the TPBR empty.
pub const TSR_TPBRE: u8 = 1 << 5;
/// TSR.CSP: the TOE completed sending a packet.
pub const TSR_CSP: u8 = 1 << 6;

/// ARP cache SRAM words: 128 entries of two 48-bit words (Figure 101).
const ARP_WORDS: usize = 256;

const PAGE: usize = 256;
/// NPR, length, protocol and data offset or flags ahead of each packet in a ring.
const RECORD_HEADER: usize = 6;
/// Protocol byte of a Non-IP-type packet (Figures 110 and 115).
const NON_IP: u8 = 0xFF;
/// The TPBR flags byte bit that marks a PPPoE header (Figure 111).
const TX_PPPOE: u8 = 1 << 7;
/// The record length field is 12 bits wide in the RPBR (Figure 106).
const RX_LENGTH_MASK: u16 = 0x0FFF;

const ETHERNET_HEADER: usize = 14;
const ETHERTYPE_IPV4: [u8; 2] = [0x08, 0x00];
const ETHERTYPE_VLAN: [u8; 2] = [0x81, 0x00];
/// A PPPoE session frame (RFC 2516).
const ETHERTYPE_PPPOE_SESSION: [u8; 2] = [0x88, 0x64];
/// The PPP protocol number of IPv4, which follows the 6-byte PPPoE header.
const PPP_IPV4: [u8; 2] = [0x00, 0x21];
/// EtherType values below this are 802.3 lengths.
const ETHERTYPE_MIN: u16 = 0x0600;
/// An LLC/SNAP header carrying IPv4 (RFC 1042).
const SNAP_IPV4: [u8; 8] = [0xAA, 0xAA, 0x03, 0x00, 0x00, 0x00, 0x08, 0x00];

/// The UDP header, which its length field counts (RFC 768).
const UDP_HEADER: usize = 8;

const ICMP: u8 = 1;
const IGMP: u8 = 2;
const TCP: u8 = 6;
const UDP: u8 = 17;

// Byte offsets in the BDP (Figure 103).
const BDP_RSPP: usize = 0x02;
const BDP_REPP: usize = 0x04;
const BDP_RTPR: usize = 0x08;
const BDP_RFP: usize = 0x0A;
const BDP_TSPP: usize = 0x80;
const BDP_TEPP: usize = 0x82;
const BDP_THPR: usize = 0x84;
const BDP_TTPR: usize = 0x86;
const BDP_TFP: usize = 0x88;

/// What the TOE does with a received packet that does not fit between RTPR and
/// REPP while TL4CR.ERCB is clear. The datasheet leaves this open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RingEnd {
    /// Stop the run with [`Fault::Unmodeled`].
    Fault,
    /// Write a zero-length record from RTPR to REPP whose NPR is RSPP, then store
    /// the packet at RSPP. The 4.6.2 image frees a zero-length record without
    /// handing it on (`0x0355CD`). When the pages left after the record cannot
    /// hold the packet, the record goes out alone and the packet waits, as for a
    /// full ring.
    #[default]
    Skip,
    /// Drop the packet. RTPR stays where it is.
    Drop,
    /// Stop receiving as if the ring were full (TSR.RPBRF) until TL4CMR.RPR.
    Halt,
}

/// A packet buffer ring: pages `start..=end` of xDATA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ring {
    /// First page.
    pub start: u16,
    /// Last page, inclusive.
    pub end: u16,
}

impl Ring {
    fn new(start: u16, end: u16, xram_len: usize) -> Result<Self, Fault> {
        if start > end || (usize::from(end) + 1) * PAGE > xram_len {
            return Err(Fault::Unmodeled {
                what: "packet buffer ring outside xDATA",
                address: u32::from(start) << 8,
            });
        }
        Ok(Self { start, end })
    }

    /// The number of pages in the ring.
    #[must_use]
    pub fn pages(self) -> u16 {
        self.end - self.start + 1
    }

    /// Whether `page` lies in the ring.
    #[must_use]
    pub fn contains(self, page: u16) -> bool {
        (self.start..=self.end).contains(&page)
    }

    /// The page `by` pages after `page`, wrapping from the end to the start.
    fn advance(self, page: u16, by: u16) -> u16 {
        self.start + (page - self.start + by) % self.pages()
    }

    /// Pages from `from` forward to `to`.
    fn distance(self, from: u16, to: u16) -> u16 {
        (to + self.pages() - from) % self.pages()
    }

    /// The xDATA address `offset` bytes after the start of `page`, wrapping from
    /// the end of the ring to its start.
    #[must_use]
    pub fn address(self, page: u16, offset: usize) -> usize {
        let start = usize::from(self.start) * PAGE;
        let size = usize::from(self.pages()) * PAGE;
        start + (usize::from(page) * PAGE - start + offset) % size
    }
}

/// The ring pointers of a Buffer Descriptor Page.
#[derive(Debug, Clone, Copy)]
pub struct Bdp {
    base: usize,
}

impl Bdp {
    /// The BDP at xDATA page `page`.
    fn at(page: u16, xram_len: usize) -> Result<Self, Fault> {
        let base = usize::from(page) * PAGE;
        if base + PAGE > xram_len {
            return Err(Fault::UnmappedXdata {
                address: u32::from(page) << 8,
            });
        }
        Ok(Self { base })
    }

    fn pointer(self, xram: &[u8], offset: usize) -> u16 {
        u16::from_be_bytes([xram[self.base + offset], xram[self.base + offset + 1]])
    }

    fn set_pointer(self, xram: &mut [u8], offset: usize, page: u16) {
        xram[self.base + offset..self.base + offset + 2].copy_from_slice(&page.to_be_bytes());
    }

    /// The receive ring, RSPP to REPP.
    ///
    /// # Errors
    ///
    /// Returns a fault when the ring does not fit in xDATA.
    pub fn receive_ring(self, xram: &[u8]) -> Result<Ring, Fault> {
        Ring::new(
            self.pointer(xram, BDP_RSPP),
            self.pointer(xram, BDP_REPP),
            xram.len(),
        )
    }

    /// The transmit ring, TSPP to TEPP.
    ///
    /// # Errors
    ///
    /// Returns a fault when the ring does not fit in xDATA.
    pub fn transmit_ring(self, xram: &[u8]) -> Result<Ring, Fault> {
        Ring::new(
            self.pointer(xram, BDP_TSPP),
            self.pointer(xram, BDP_TEPP),
            xram.len(),
        )
    }
}

/// The offload engine's registers, ARP cache and packet movers.
#[derive(Debug, Clone)]
pub struct Toe {
    file: [u8; FILE_SIZE],
    window: Window,
    arp_cache: Box<[[u8; 6]; ARP_WORDS]>,
    /// TSR flags, cleared when software reads TSR.
    status: u8,
    /// TCSR flags, cleared when software reads TCSR.
    checksum_errors: u8,
    /// RX stopped on a full RPBR until software sets TL4CMR.RPR.
    receive_halted: bool,
    /// TL4CMR.SP: a send is pending.
    send: bool,
    ring_end: RingEnd,
}

impl Default for Toe {
    fn default() -> Self {
        Self::new()
    }
}

impl Toe {
    /// The TOE after reset. Registers that the configuration EEPROM would load
    /// read 0, because the simulator loads no EEPROM.
    #[must_use]
    pub fn new() -> Self {
        let mut file = [0; FILE_SIZE];
        file[usize::from(TACSR)] = TACSR_RESET;
        file[usize::from(TL4CR)] = TL4CR_RESET;
        Self {
            file,
            window: Window::default(),
            arp_cache: Box::new([[0; 6]; ARP_WORDS]),
            status: 0,
            checksum_errors: 0,
            receive_halted: false,
            send: false,
            ring_end: RingEnd::default(),
        }
    }

    /// Selects what happens to a received packet that does not fit before REPP
    /// while TL4CR.ERCB is clear.
    pub fn set_ring_end(&mut self, ring_end: RingEnd) {
        self.ring_end = ring_end;
    }

    /// The behavior [`Toe::set_ring_end`] selected.
    #[must_use]
    pub fn ring_end(&self) -> RingEnd {
        self.ring_end
    }

    /// Reads TDR.
    pub fn read_data(&mut self) -> u8 {
        self.window.read_data()
    }

    /// Writes TDR.
    pub fn write_data(&mut self, value: u8) {
        self.window.write_data(value);
    }

    /// Writes TCIR: reads or writes the selected register.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for an index outside Table 36 and for more
    /// bytes than the register holds.
    pub fn write_command(&mut self, index: u8) -> Result<(), Fault> {
        match self.window.command(index) {
            Command::Abort => Ok(()),
            Command::Read { index } => {
                let width = width(index)?;
                let start = usize::from(index);
                let mut bytes = [0; 8];
                bytes[..width].copy_from_slice(&self.file[start..start + width]);
                match index {
                    TSR => bytes[0] = std::mem::take(&mut self.status),
                    TCSR => bytes[0] = std::mem::take(&mut self.checksum_errors),
                    TL4CMR => {
                        bytes[0] &= !(TL4CMR_RPR | TL4CMR_SP);
                        if self.send {
                            bytes[0] |= TL4CMR_SP;
                        }
                    }
                    _ => {}
                }
                self.window.load(&bytes[..width]);
                Ok(())
            }
            Command::Write { index, bytes } => {
                let width = width(index)?;
                if bytes.len() > width {
                    return Err(Fault::Unmodeled {
                        what: "TDR bytes beyond the TOE register",
                        address: u32::from(index),
                    });
                }
                if matches!(index, TSR | TCSR) {
                    // Status registers clear when read; writes do nothing.
                    return Ok(());
                }
                let start = usize::from(index);
                self.file[start..start + bytes.len()].copy_from_slice(&bytes);
                match index {
                    TACSR => self.access_arp_cache(),
                    TL4CMR => {
                        let command = bytes[0];
                        if command & TL4CMR_RPR != 0 {
                            self.receive_halted = false;
                        }
                        if command & TL4CMR_SP != 0 {
                            self.send = true;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
        }
    }

    /// Runs a TACSR.GO request against the ARP cache SRAM, which completes at once.
    fn access_arp_cache(&mut self) {
        let start = usize::from(TACSR);
        let command = self.file[start];
        if command & TACSR_GO == 0 {
            return;
        }
        self.file[start] = command & !TACSR_GO;
        let word = &mut self.arp_cache[usize::from(self.register(TACAR))];
        let data = usize::from(TACDR)..usize::from(TACDR) + 6;
        if command & TACSR_READ != 0 {
            self.file[data].copy_from_slice(word);
        } else {
            word.copy_from_slice(&self.file[data]);
        }
    }

    fn register(&self, index: u8) -> u8 {
        self.file[usize::from(index)]
    }

    /// The Buffer Descriptor Page that TL4BDPR names.
    ///
    /// # Errors
    ///
    /// Returns a fault when the page is outside xDATA.
    pub fn bdp(&self, xram_len: usize) -> Result<Bdp, Fault> {
        let start = usize::from(TL4BDPR);
        let page = u16::from_le_bytes([self.file[start], self.file[start + 1]]);
        Bdp::at(page, xram_len)
    }

    /// Whether the TOE requests INT4 (PISS1R.TOE_INT).
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        self.status & self.register(TIER) != 0
    }

    fn sending(&self) -> bool {
        self.send && self.register(TL2CR) & TL2CR_TX_SO != 0
    }

    fn receiving(&self, mac: &Mac) -> bool {
        self.register(TL2CR) & TL2CR_RX_SO != 0
            && !self.receive_halted
            && mac.received_frame().is_some()
    }

    /// Whether the TOE needs the xDATA bus: a send is pending, or the MAC holds a
    /// frame and the receive path is running.
    #[must_use]
    pub fn dma_requested(&self, mac: &Mac) -> bool {
        self.sending() || self.receiving(mac)
    }

    /// Runs the DMA work the TOE requested, once software granted the bus: sends
    /// the next queued packet, then stores frames from the MAC until it is empty or
    /// the RPBR is full.
    ///
    /// # Errors
    ///
    /// Returns a fault for a ring outside xDATA or an unmodeled TOE mode.
    pub fn transfer(
        &mut self,
        xram: &mut [u8],
        mac: &mut Mac,
        phy_link: bool,
    ) -> Result<(), Fault> {
        if self.sending() {
            self.send_packet(xram, mac, phy_link)?;
        }
        while self.receiving(mac) {
            let frame = mac.received_frame().expect("receiving").to_vec();
            if self.receive_frame(xram, &frame)? {
                mac.pop_received_frame();
            }
        }
        Ok(())
    }

    /// Stores `frame` in the RPBR. Returns `false` when it must wait for room.
    fn receive_frame(&mut self, xram: &mut [u8], frame: &[u8]) -> Result<bool, Fault> {
        let control = self.register(TL2CR);
        if control & TL2CR_RX_TRANS == 0 {
            return Err(Fault::Unmodeled {
                what: "TOE non-transparent receive",
                address: u32::from(TL2CR),
            });
        }
        let Some(record) = self.classify(frame)? else {
            // Filtered: the frame leaves the MAC without reaching the ring.
            return Ok(true);
        };
        let bdp = self.bdp(xram.len())?;
        let ring = bdp.receive_ring(xram)?;
        let mut tail = bdp.pointer(xram, BDP_RTPR);
        let mut free = u16::from(xram[bdp.base + BDP_RFP]);
        let pages = u16::try_from((RECORD_HEADER + frame.len()).div_ceil(PAGE)).expect("short");
        if !ring.contains(tail) {
            return Err(Fault::Unmodeled {
                what: "RTPR outside the receive ring",
                address: u32::from(tail) << 8,
            });
        }
        if free < pages {
            self.halt_receive();
            return Ok(false);
        }
        let before_end = ring.end - tail + 1;
        let mut crosses = pages > before_end;
        if crosses && self.register(TL4CR) & TL4CR_ERCB == 0 {
            match self.ring_end {
                RingEnd::Fault => {
                    return Err(Fault::Unmodeled {
                        what: "receive packet past REPP with TL4CR.ERCB clear",
                        address: u32::from(tail) << 8,
                    });
                }
                RingEnd::Drop => return Ok(true),
                RingEnd::Halt => {
                    self.halt_receive();
                    return Ok(false);
                }
                RingEnd::Skip => {
                    // The skip record holds the pages up to REPP, which are free
                    // because the packet's pages are.
                    let [start_high, start_low] = ring.start.to_be_bytes();
                    for (offset, byte) in
                        [start_high, start_low, 0, 0, 0, 0].into_iter().enumerate()
                    {
                        xram[ring.address(tail, offset)] = byte;
                    }
                    tail = ring.start;
                    free -= before_end;
                    crosses = false;
                    bdp.set_pointer(xram, BDP_RTPR, tail);
                    xram[bdp.base + BDP_RFP] = u8::try_from(free).expect("fits");
                    self.status |= TSR_RPBRNE;
                    if free < pages {
                        // The packet waits for software to free the skip record.
                        self.halt_receive();
                        return Ok(false);
                    }
                }
            }
        }
        let next = ring.advance(tail, pages);
        let length = u16::try_from(frame.len()).expect("short") & RX_LENGTH_MASK;
        let [length_high, length_low] = length.to_be_bytes();
        let boundary = if crosses {
            0x80 | (u8::try_from(before_end).expect("under 8 pages") << 4)
        } else {
            0
        };
        let [next_high, next_low] = next.to_be_bytes();
        let header = [
            next_high,
            next_low,
            boundary | length_high,
            length_low,
            record.protocol,
            record.data_offset,
        ];
        for (offset, &byte) in header.iter().chain(frame).enumerate() {
            xram[ring.address(tail, offset)] = byte;
        }
        bdp.set_pointer(xram, BDP_RTPR, next);
        xram[bdp.base + BDP_RFP] = u8::try_from(free - pages).expect("fits");
        self.status |= TSR_RPBRNE;
        Ok(true)
    }

    /// Stops the receive path with TSR.RPBRF until software sets TL4CMR.RPR.
    fn halt_receive(&mut self) {
        self.status |= TSR_RPBRF;
        self.receive_halted = true;
    }

    /// Checks a received frame the way the transparent L2, L3 and L4 engines do.
    /// Returns the record's protocol and data offset, or `None` to drop it.
    fn classify(&mut self, frame: &[u8]) -> Result<Option<RxRecord>, Fault> {
        if frame.len() < ETHERNET_HEADER {
            return Ok(None);
        }
        let ethertype = [frame[12], frame[13]];
        if ethertype == ETHERTYPE_VLAN {
            if self.register(TL2CR) & TL2CR_RX_VLAN_EN != 0 {
                return Err(Fault::Unmodeled {
                    what: "TOE VLAN receive",
                    address: u32::from(TL2CR),
                });
            }
            // Table 38: with RX_VLAN_EN clear, tagged frames are dropped.
            return Ok(None);
        }
        if u16::from_be_bytes(ethertype) < ETHERTYPE_MIN
            && frame.get(ETHERNET_HEADER..ETHERNET_HEADER + SNAP_IPV4.len()) == Some(&SNAP_IPV4[..])
        {
            return Err(Fault::Unmodeled {
                what: "TOE receive of SNAP-encapsulated IPv4",
                address: u32::from(TL2CR),
            });
        }
        // Figure 110 makes every other PPPoE frame a Non-IP packet. Its rule names
        // only the Ethertype and the PPP protocol field after the 6-byte PPPoE
        // header. It does not say whether the L2 engine also checks the PPPoE
        // length, so a frame with that protocol field stops the run, whatever its
        // length says.
        if ethertype == ETHERTYPE_PPPOE_SESSION
            && frame.get(ETHERNET_HEADER + 6..ETHERNET_HEADER + 8) == Some(&PPP_IPV4[..])
        {
            return Err(Fault::Unmodeled {
                what: "TOE receive of IPv4 in a PPPoE session",
                address: u32::from(TL2CR),
            });
        }
        let non_ip = RxRecord {
            protocol: NON_IP,
            data_offset: 0,
        };
        if ethertype != ETHERTYPE_IPV4 {
            return Ok(Some(non_ip));
        }
        let Some(ip) = Ipv4::parse(&frame[ETHERNET_HEADER..]) else {
            // Not version 4, or malformed: the L3 engine drops it.
            return Ok(None);
        };
        if !ip.header_checksum_ok() {
            self.checksum_errors |= TCSR_L3CSER;
            return Ok(None);
        }
        if !ip.payload_checksum_ok()? {
            self.checksum_errors |= TCSR_L4CSER;
            if self.register(TL4CR) & TL4CR_DPCE != 0 {
                return Ok(None);
            }
        }
        let header = ETHERNET_HEADER + ip.header_len;
        let data_offset = match ip.protocol {
            TCP => ip
                .payload()
                .get(12)
                .map(|&offset| header + usize::from(offset >> 4) * 4),
            UDP => Some(header + 8),
            _ => None,
        };
        let data_offset = data_offset.map_or(0, |offset| u8::try_from(offset).unwrap_or(0));
        Ok(Some(RxRecord {
            protocol: ip.protocol,
            data_offset,
        }))
    }

    /// Sends the packet at THPR.
    fn send_packet(&mut self, xram: &mut [u8], mac: &mut Mac, phy_link: bool) -> Result<(), Fault> {
        let control = self.register(TL2CR);
        if control & TL2CR_TX_TRANS == 0 {
            return Err(Fault::Unmodeled {
                what: "TOE non-transparent transmit",
                address: u32::from(TL2CR),
            });
        }
        if control & (TL2CR_TX_VLAN_EN | TL2CR_TX_SNAP_EN) != 0 {
            return Err(Fault::Unmodeled {
                what: "TOE VLAN or SNAP transmit",
                address: u32::from(TL2CR),
            });
        }
        self.send = false;
        let bdp = self.bdp(xram.len())?;
        let ring = bdp.transmit_ring(xram)?;
        let head = bdp.pointer(xram, BDP_THPR);
        if head == bdp.pointer(xram, BDP_TTPR) {
            self.status |= TSR_TPBRE;
            return Ok(());
        }
        if !ring.contains(head) {
            return Err(Fault::Unmodeled {
                what: "THPR outside the transmit ring",
                address: u32::from(head) << 8,
            });
        }
        let byte = |offset| xram[ring.address(head, offset)];
        let next = u16::from_be_bytes([byte(0), byte(1)]);
        let length = usize::from(u16::from_be_bytes([byte(2), byte(3)]));
        let protocol = byte(4);
        if byte(5) & TX_PPPOE != 0 {
            return Err(Fault::Unmodeled {
                what: "TOE PPPoE transmit",
                address: u32::from(head) << 8,
            });
        }
        let problem = if length < ETHERNET_HEADER {
            // The image enqueues one when it answers TCP before it has an address.
            Some("TPBR packet record shorter than an Ethernet header")
        } else if length > MAX_FRAME {
            Some("TPBR packet record longer than a frame")
        } else if !ring.contains(next) {
            Some("TPBR packet record whose NPR is outside the ring")
        } else {
            None
        };
        if let Some(what) = problem {
            return Err(Fault::Unmodeled {
                what,
                address: u32::from(head) << 8,
            });
        }
        let pages = (RECORD_HEADER + length).div_ceil(PAGE);
        let before_end = usize::from(ring.end - head) + 1;
        if pages > before_end && self.register(TL4CR) & TL4CR_ETCB == 0 {
            return Err(Fault::Unmodeled {
                what: "transmit packet past TEPP with TL4CR.ETCB clear",
                address: u32::from(head) << 8,
            });
        }
        let mut frame: Vec<u8> = (0..length)
            .map(|offset| byte(RECORD_HEADER + offset))
            .collect();
        if protocol != NON_IP && self.register(TL4CR) & TL4CR_EHCI != 0 {
            insert_checksums(&mut frame)?;
        }
        mac.transmit(frame, phy_link)?;
        let freed = ring.distance(head, next);
        bdp.set_pointer(xram, BDP_THPR, next);
        let free = &mut xram[bdp.base + BDP_TFP];
        *free = free.wrapping_add(u8::try_from(freed).expect("ring under 256 pages"));
        self.status |= TSR_CSP;
        Ok(())
    }
}

/// The protocol and data offset bytes of an RPBR record.
#[derive(Debug, Clone, Copy)]
struct RxRecord {
    protocol: u8,
    data_offset: u8,
}

fn width(index: u8) -> Result<usize, Fault> {
    REGISTERS
        .iter()
        .find(|&&(start, _)| start == index)
        .map(|&(_, width)| width)
        .ok_or(Fault::Unmodeled {
            what: "TOE register",
            address: u32::from(index),
        })
}

/// An IPv4 packet inside a frame.
struct Ipv4<'a> {
    packet: &'a [u8],
    header_len: usize,
    total_len: usize,
    protocol: u8,
}

impl<'a> Ipv4<'a> {
    fn parse(packet: &'a [u8]) -> Option<Self> {
        let first = *packet.first()?;
        let header_len = usize::from(first & 0x0F) * 4;
        if first >> 4 != 4 || header_len < 20 || packet.len() < header_len {
            return None;
        }
        let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
        if total_len < header_len || total_len > packet.len() {
            return None;
        }
        Some(Self {
            packet,
            header_len,
            total_len,
            protocol: packet[9],
        })
    }

    fn header_checksum_ok(&self) -> bool {
        fold(sum(&self.packet[..self.header_len], 0)) == 0xFFFF
    }

    fn payload(&self) -> &'a [u8] {
        &self.packet[self.header_len..self.total_len]
    }

    fn fragment(&self) -> bool {
        u16::from_be_bytes([self.packet[6], self.packet[7]]) & 0x3FFF != 0
    }

    /// The pseudo-header sum for an upper-layer length of `length` bytes.
    fn pseudo_header_sum(&self, length: u16) -> u32 {
        let mut pseudo = [0; 12];
        pseudo[..8].copy_from_slice(&self.packet[12..20]);
        pseudo[9] = self.protocol;
        pseudo[10..].copy_from_slice(&length.to_be_bytes());
        sum(&pseudo, 0)
    }

    /// The UDP datagram in the payload, as long as its length field says (RFC 768).
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for a length field shorter than the UDP
    /// header or longer than the IPv4 payload: the datasheet does not say what
    /// the L4 engine makes of one.
    fn udp_datagram(&self) -> Result<&'a [u8], Fault> {
        let payload = self.payload();
        let length = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
        if (UDP_HEADER..=payload.len()).contains(&length) {
            Ok(&payload[..length])
        } else {
            Err(Fault::Unmodeled {
                what: "UDP length field outside the IPv4 payload",
                address: u32::from(UDP),
            })
        }
    }

    /// The shortest TCP, UDP, ICMP or IGMP header the L4 engine checks.
    fn minimum_header(&self) -> Option<usize> {
        match self.protocol {
            TCP => Some(20),
            UDP => Some(UDP_HEADER),
            ICMP | IGMP => Some(4),
            _ => None,
        }
    }

    /// The bytes of the packet that the TCP, UDP, ICMP or IGMP checksum covers,
    /// the offset of the checksum field in them, and the sum it starts from.
    /// `None` for other protocols, fragments and headers cut short.
    fn checksummed(&self) -> Result<Option<(Range<usize>, usize, u32)>, Fault> {
        let length = self.payload().len();
        if self.fragment() || self.minimum_header().is_none_or(|minimum| length < minimum) {
            return Ok(None);
        }
        let start = self.header_len;
        let pseudo = |length: usize| {
            self.pseudo_header_sum(u16::try_from(length).expect("within a u16 total length"))
        };
        Ok(Some(match self.protocol {
            TCP => (start..start + length, 16, pseudo(length)),
            UDP => {
                let length = self.udp_datagram()?.len();
                (start..start + length, 6, pseudo(length))
            }
            _ => (start..start + length, 2, 0),
        }))
    }

    /// Whether the TCP, UDP, ICMP or IGMP checksum verifies. Other protocols and
    /// fragments carry nothing the L4 engine can check.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for a UDP length field outside the payload.
    fn payload_checksum_ok(&self) -> Result<bool, Fault> {
        let Some((covered, field, initial)) = self.checksummed()? else {
            // A header cut short fails; anything else has nothing to check.
            let short = self
                .minimum_header()
                .is_some_and(|minimum| self.payload().len() < minimum);
            return Ok(self.fragment() || !short);
        };
        let datagram = &self.packet[covered];
        if self.protocol == UDP && datagram[field..field + 2] == [0, 0] {
            return Ok(true);
        }
        Ok(fold(sum(datagram, initial)) == 0xFFFF)
    }
}

/// Inserts the IPv4 header checksum and the TCP, UDP, ICMP or IGMP checksum of a
/// frame, as TL4CR.EHCI asks the transmit path to.
///
/// # Errors
///
/// Returns [`Fault::Unmodeled`] for a UDP length field outside the payload.
fn insert_checksums(frame: &mut [u8]) -> Result<(), Fault> {
    if frame.get(12..14) != Some(&ETHERTYPE_IPV4[..]) {
        return Ok(());
    }
    let packet = &mut frame[ETHERNET_HEADER..];
    let Some(ip) = Ipv4::parse(packet) else {
        return Ok(());
    };
    let (header_len, protocol) = (ip.header_len, ip.protocol);
    let checksummed = ip.checksummed()?;
    packet[10..12].fill(0);
    let checksum = !fold(sum(&packet[..header_len], 0));
    packet[10..12].copy_from_slice(&checksum.to_be_bytes());
    let Some((covered, field, initial)) = checksummed else {
        return Ok(());
    };
    let datagram = &mut packet[covered];
    datagram[field..field + 2].fill(0);
    let mut checksum = !fold(sum(datagram, initial));
    if protocol == UDP && checksum == 0 {
        checksum = 0xFFFF;
    }
    datagram[field..field + 2].copy_from_slice(&checksum.to_be_bytes());
    Ok(())
}

/// Adds `data` as big-endian 16-bit words to a one's complement sum.
fn sum(data: &[u8], initial: u32) -> u32 {
    let (words, remainder) = data.as_chunks::<2>();
    let mut total = initial;
    for &word in words {
        total += u32::from(u16::from_be_bytes(word));
    }
    if let [last] = remainder {
        total += u32::from(*last) << 8;
    }
    total
}

/// Folds a one's complement sum to 16 bits.
fn fold(mut total: u32) -> u16 {
    while total > 0xFFFF {
        total = (total & 0xFFFF) + (total >> 16);
    }
    u16::try_from(total).expect("folded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::SystemClock;
    use crate::periph::mac::Delivery;

    const XRAM: usize = 0x8000;
    const BDP_PAGE: u16 = 0x57;
    const RX: (u16, u16) = (0x58, 0x6F);
    const TX: (u16, u16) = (0x70, 0x7F);

    fn write(toe: &mut Toe, index: u8, bytes: &[u8]) {
        for &byte in bytes {
            toe.write_data(byte);
        }
        toe.write_command(index).expect("write");
    }

    fn read(toe: &mut Toe, index: u8, width: usize) -> Vec<u8> {
        toe.write_command(index).expect("select");
        (0..width).map(|_| toe.read_data()).collect()
    }

    fn put(xram: &mut [u8], offset: usize, page: u16) {
        let base = usize::from(BDP_PAGE) * PAGE;
        xram[base + offset..base + offset + 2].copy_from_slice(&page.to_be_bytes());
    }

    fn get(xram: &[u8], offset: usize) -> u16 {
        let base = usize::from(BDP_PAGE) * PAGE;
        u16::from_be_bytes([xram[base + offset], xram[base + offset + 1]])
    }

    /// A TOE and xDATA set up the way the 4.6.2 image sets them up.
    fn setup() -> (Toe, Vec<u8>, Mac) {
        let mut toe = Toe::new();
        let mut xram = vec![0; XRAM];
        put(&mut xram, BDP_RSPP, RX.0);
        put(&mut xram, BDP_REPP, RX.1);
        put(&mut xram, 0x06, RX.0); // RHPR, which only software moves
        put(&mut xram, BDP_RTPR, RX.0);
        xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP] = 0x18;
        put(&mut xram, BDP_TSPP, TX.0);
        put(&mut xram, BDP_TEPP, TX.1);
        put(&mut xram, BDP_THPR, TX.0);
        put(&mut xram, BDP_TTPR, TX.0);
        xram[usize::from(BDP_PAGE) * PAGE + BDP_TFP] = 0x10;
        write(&mut toe, TL4CR, &[TL4CR_DPCE | TL4CR_EHCI | TL4CR_ETCB]);
        write(&mut toe, TL4BDPR, &BDP_PAGE.to_le_bytes());
        write(&mut toe, TIER, &[TSR_RPBRNE | TSR_RPBRF]);
        write(
            &mut toe,
            TL2CR,
            &[TL2CR_TX_SO | TL2CR_TX_TRANS | TL2CR_RX_SO | TL2CR_RX_TRANS],
        );
        let mut mac = Mac::new();
        // MACAR stays 0; accept everything while testing the TOE.
        for (index, value) in [(0x20, 0xF4), (0x0A, 0xC9)] {
            mac.write_data(value);
            mac.write_command(index).expect("MAC setup");
        }
        let clock = SystemClock::Mhz100;
        mac.tick(clock.hz() / 5, clock, true);
        (toe, xram, mac)
    }

    /// A UDP frame from 192.168.0.1:67 to 255.255.255.255:68 with `payload`,
    /// with checksums from smoltcp.
    fn udp_frame(payload: &[u8]) -> Vec<u8> {
        udp_frame_with_trailer(payload, &[])
    }

    /// A UDP frame whose IPv4 payload carries `trailer` after the datagram.
    fn udp_frame_with_trailer(payload: &[u8], trailer: &[u8]) -> Vec<u8> {
        use smoltcp::phy::ChecksumCapabilities;
        use smoltcp::wire::{
            EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, IpAddress, IpProtocol,
            Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
        };
        use std::net::Ipv4Addr;

        let udp = UdpRepr {
            src_port: 67,
            dst_port: 68,
        };
        let datagram_len = udp.header_len() + payload.len();
        let ip = Ipv4Repr {
            src_addr: Ipv4Addr::new(192, 168, 0, 1),
            dst_addr: Ipv4Addr::BROADCAST,
            next_header: IpProtocol::Udp,
            payload_len: datagram_len + trailer.len(),
            hop_limit: 64,
        };
        let ethernet = EthernetRepr {
            src_addr: EthernetAddress([0x02, 0, 0, 0, 0, 1]),
            dst_addr: EthernetAddress::BROADCAST,
            ethertype: EthernetProtocol::Ipv4,
        };
        let mut bytes = vec![0; ethernet.buffer_len() + ip.buffer_len() + ip.payload_len];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        ethernet.emit(&mut frame);
        let checksums = ChecksumCapabilities::default();
        let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
        ip.emit(&mut packet, &checksums);
        let (datagram, rest) = packet.payload_mut().split_at_mut(datagram_len);
        rest.copy_from_slice(trailer);
        udp.emit(
            &mut UdpPacket::new_unchecked(datagram),
            &IpAddress::Ipv4(ip.src_addr),
            &IpAddress::Ipv4(ip.dst_addr),
            payload.len(),
            |buffer| buffer.copy_from_slice(payload),
            &checksums,
        );
        bytes
    }

    #[test]
    fn registers_round_trip_and_status_clears_on_read() {
        let (mut toe, _, _) = setup();
        write(&mut toe, 0x10, &[1, 0, 168, 192]);
        assert_eq!(read(&mut toe, 0x10, 4), [1, 0, 168, 192]);
        assert_eq!(read(&mut toe, TL4CR, 1), [0x0B]);
        toe.status = TSR_CSP;
        assert!(!toe.interrupt_pending(), "CSP is not enabled");
        toe.status |= TSR_RPBRNE;
        assert!(toe.interrupt_pending());
        assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRNE | TSR_CSP]);
        assert_eq!(read(&mut toe, TSR, 1), [0]);
        assert!(toe.write_command(0x01).is_err(), "reserved index");
    }

    #[test]
    fn arp_cache_sram_reads_back_what_was_written() {
        let mut toe = Toe::new();
        write(&mut toe, TACDR, &[1, 2, 3, 4, 5, 6]);
        write(&mut toe, TACAR, &[0x21]);
        write(&mut toe, TACSR, &[TACSR_GO]);
        write(&mut toe, TACDR, &[0; 6]);
        write(&mut toe, TACSR, &[TACSR_GO | TACSR_READ]);
        assert_eq!(read(&mut toe, TACSR, 1), [TACSR_READ], "GO completes");
        assert_eq!(read(&mut toe, TACDR, 6), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn received_udp_frame_lands_in_the_rpbr() {
        let (mut toe, mut xram, mut mac) = setup();
        let frame = udp_frame(b"hello");
        assert_eq!(mac.receive(&frame, true), Delivery::Accepted);
        assert!(toe.dma_requested(&mac));
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert!(!toe.dma_requested(&mac));
        let record = usize::from(RX.0) * PAGE;
        let length = u16::try_from(frame.len()).expect("short");
        assert_eq!(&xram[record..record + 2], &[0x00, 0x59], "NPR");
        assert_eq!(&xram[record + 2..record + 4], &length.to_be_bytes());
        assert_eq!(xram[record + 4], UDP);
        assert_eq!(xram[record + 5], 42, "data offset for transparent UDP");
        assert_eq!(&xram[record + 48..record + 53], b"hello");
        assert_eq!(get(&xram, BDP_RTPR), 0x59);
        assert_eq!(xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP], 0x17);
        assert!(toe.interrupt_pending());
    }

    #[test]
    fn bad_checksums_are_counted_and_dropped() {
        let (mut toe, mut xram, mut mac) = setup();
        let mut frame = udp_frame(b"hello");
        frame[40] ^= 0xFF;
        mac.receive(&frame, true);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(get(&xram, BDP_RTPR), RX.0, "dropped");
        assert_eq!(read(&mut toe, TCSR, 1), [TCSR_L4CSER]);
        let mut frame = udp_frame(b"hello");
        frame[24] ^= 0xFF;
        mac.receive(&frame, true);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(read(&mut toe, TCSR, 1), [TCSR_L3CSER]);
        assert_eq!(mac.received_frame(), None);
    }

    #[test]
    fn udp_checksums_cover_the_udp_length() {
        // The IPv4 payload runs two bytes past the datagram, which RFC 768 leaves
        // out of the checksum.
        let (mut toe, mut xram, mut mac) = setup();
        mac.receive(&udp_frame_with_trailer(b"hello", &[0xAB, 0xCD]), true);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(read(&mut toe, TCSR, 1), [0], "the checksum verifies");
        assert_eq!(get(&xram, BDP_RTPR), 0x59, "stored");

        // Transmitting it inserts the same checksum.
        let expected = udp_frame_with_trailer(&[0x5A; 300], &[0xAB, 0xCD]);
        let mut unchecked = expected.clone();
        unchecked[24..26].fill(0);
        unchecked[40..42].fill(0);
        insert_checksums(&mut unchecked).expect("checksums");
        assert_eq!(unchecked, expected);

        // A length field past the payload stops the run either way.
        let mut frame = udp_frame(b"hello");
        frame[38..40].copy_from_slice(&100_u16.to_be_bytes());
        assert!(insert_checksums(&mut frame.clone()).is_err());
        mac.receive(&frame, true);
        assert!(toe.transfer(&mut xram, &mut mac, true).is_err());
    }

    #[test]
    fn a_full_ring_halts_receive_until_resumed() {
        let (mut toe, mut xram, mut mac) = setup();
        xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP] = 0;
        mac.receive(&udp_frame(b"x"), true);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert!(mac.received_frame().is_some(), "waits in the MAC");
        assert!(!toe.dma_requested(&mac), "halted");
        assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRF]);
        xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP] = 0x18;
        write(&mut toe, TL4CMR, &[TL4CMR_RPR]);
        assert!(toe.dma_requested(&mac));
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(mac.received_frame(), None);
    }

    /// The TOE and ring with RTPR two pages before REPP, holding a frame that
    /// needs three pages.
    fn near_ring_end(ring_end: RingEnd) -> (Toe, Vec<u8>, Mac) {
        let (mut toe, mut xram, mut mac) = setup();
        toe.set_ring_end(ring_end);
        put(&mut xram, 0x06, 0x6E);
        put(&mut xram, BDP_RTPR, 0x6E);
        let frame = udp_frame(&[0x5A; 500]);
        assert_eq!((RECORD_HEADER + frame.len()).div_ceil(PAGE), 3);
        assert_eq!(mac.receive(&frame, true), Delivery::Accepted);
        (toe, xram, mac)
    }

    #[test]
    fn a_skip_record_wraps_a_packet_that_does_not_fit_before_repp() {
        let (mut toe, mut xram, mut mac) = near_ring_end(RingEnd::Skip);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(mac.received_frame(), None);
        assert_eq!(
            &xram[0x6E00..0x6E04],
            [0x00, 0x58, 0x00, 0x00],
            "skip record"
        );
        assert_eq!(&xram[0x5800..0x5802], [0x00, 0x5B], "packet at RSPP");
        assert_eq!(get(&xram, BDP_RTPR), 0x5B);
        assert_eq!(xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP], 24 - 2 - 3);
        assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRNE]);
    }

    fn rfp(xram: &mut [u8]) -> &mut u8 {
        &mut xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP]
    }

    #[test]
    fn a_skip_record_goes_out_alone_when_the_packet_does_not_fit_after_it() {
        let (mut toe, mut xram, mut mac) = near_ring_end(RingEnd::Skip);
        *rfp(&mut xram) = 4;
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(
            &xram[0x6E00..0x6E04],
            [0x00, 0x58, 0x00, 0x00],
            "skip record"
        );
        assert_eq!(get(&xram, BDP_RTPR), 0x58);
        assert_eq!(*rfp(&mut xram), 2);
        assert!(
            mac.received_frame().is_some(),
            "the packet waits in the MAC"
        );
        assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRNE | TSR_RPBRF]);

        // Software frees the skip record and resumes the receive path.
        *rfp(&mut xram) = 4;
        write(&mut toe, TL4CMR, &[TL4CMR_RPR]);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(mac.received_frame(), None);
        assert_eq!(&xram[0x5800..0x5802], [0x00, 0x5B], "packet at RSPP");
        assert_eq!(*rfp(&mut xram), 1);
    }

    #[test]
    fn a_packet_larger_than_the_pages_left_fills_a_small_ring() {
        // An 8-page ring, empty, with RTPR five pages before its end, and a
        // packet of six pages: it fits only at the ring's start, once the skip
        // record is freed.
        let (mut toe, mut xram, mut mac) = setup();
        put(&mut xram, BDP_REPP, 0x5F);
        put(&mut xram, 0x06, 0x5B);
        put(&mut xram, BDP_RTPR, 0x5B);
        *rfp(&mut xram) = 8;
        let frame = udp_frame(&[0x5A; 1472]);
        assert_eq!((RECORD_HEADER + frame.len()).div_ceil(PAGE), 6);
        assert_eq!(mac.receive(&frame, true), Delivery::Accepted);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(
            &xram[0x5B00..0x5B04],
            [0x00, 0x58, 0x00, 0x00],
            "skip record"
        );
        assert_eq!(*rfp(&mut xram), 3);
        assert!(mac.received_frame().is_some(), "waits for the skip record");
        *rfp(&mut xram) = 8;
        write(&mut toe, TL4CMR, &[TL4CMR_RPR]);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(mac.received_frame(), None);
        assert_eq!(&xram[0x5800..0x5802], [0x00, 0x5E], "packet at RSPP");
        assert_eq!(*rfp(&mut xram), 2);
    }

    #[test]
    fn a_full_ring_waits_before_any_ring_end_behavior() {
        for ring_end in [RingEnd::Skip, RingEnd::Drop, RingEnd::Halt, RingEnd::Fault] {
            let (mut toe, mut xram, mut mac) = near_ring_end(ring_end);
            *rfp(&mut xram) = 2;
            toe.transfer(&mut xram, &mut mac, true)
                .unwrap_or_else(|fault| panic!("{ring_end:?}: {fault}"));
            assert!(mac.received_frame().is_some(), "{ring_end:?}: waits");
            assert_eq!(get(&xram, BDP_RTPR), 0x6E, "{ring_end:?}");
            assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRF], "{ring_end:?}");
        }
    }

    #[test]
    fn other_ring_end_behaviors_drop_halt_or_stop() {
        let (mut toe, mut xram, mut mac) = near_ring_end(RingEnd::Drop);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert_eq!(mac.received_frame(), None, "dropped");
        assert_eq!(get(&xram, BDP_RTPR), 0x6E);
        assert_eq!(xram[usize::from(BDP_PAGE) * PAGE + BDP_RFP], 24);
        assert_eq!(read(&mut toe, TSR, 1), [0]);

        let (mut toe, mut xram, mut mac) = near_ring_end(RingEnd::Halt);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert!(mac.received_frame().is_some(), "waits in the MAC");
        assert!(!toe.dma_requested(&mac), "halted");
        assert_eq!(read(&mut toe, TSR, 1), [TSR_RPBRF]);
        write(&mut toe, TL4CMR, &[TL4CMR_RPR]);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        assert!(!toe.dma_requested(&mac), "halts again at the same RTPR");

        let (mut toe, mut xram, mut mac) = near_ring_end(RingEnd::Fault);
        assert!(toe.transfer(&mut xram, &mut mac, true).is_err());
    }

    #[test]
    fn non_ip_frames_keep_their_header() {
        let (mut toe, mut xram, mut mac) = setup();
        let mut arp = vec![0xFF; 6];
        arp.extend_from_slice(&[2, 0, 0, 0, 0, 1, 0x08, 0x06]);
        arp.resize(60, 0);
        mac.receive(&arp, true);
        toe.transfer(&mut xram, &mut mac, true).expect("receive");
        let record = usize::from(RX.0) * PAGE;
        assert_eq!(xram[record + 4], NON_IP);
        assert_eq!(&xram[record + 6..record + 66], &arp[..]);
    }

    #[test]
    fn pppoe_frames_pass_as_non_ip_except_ipv4_sessions() {
        /// A broadcast PPPoE frame with `ethertype` whose PPP protocol is `protocol`.
        fn pppoe(ethertype: [u8; 2], protocol: [u8; 2]) -> Vec<u8> {
            let mut frame = vec![0xFF; 6];
            frame.extend_from_slice(&[2, 0, 0, 0, 0, 1]);
            frame.extend_from_slice(&ethertype);
            frame.extend_from_slice(&[0x11, 0x00, 0x00, 0x01, 0x00, 0x02]);
            frame.extend_from_slice(&protocol);
            frame.resize(60, 0);
            frame
        }
        let discovery = pppoe([0x88, 0x63], [0x01, 0x01]);
        let lcp = pppoe(ETHERTYPE_PPPOE_SESSION, [0xC0, 0x21]);
        for (index, frame) in [discovery, lcp].iter().enumerate() {
            let (mut toe, mut xram, mut mac) = setup();
            mac.receive(frame, true);
            toe.transfer(&mut xram, &mut mac, true).expect("receive");
            let record = usize::from(RX.0) * PAGE;
            assert_eq!(xram[record + 4], NON_IP, "frame {index}");
        }
        let (mut toe, mut xram, mut mac) = setup();
        mac.receive(&pppoe(ETHERTYPE_PPPOE_SESSION, PPP_IPV4), true);
        assert!(toe.transfer(&mut xram, &mut mac, true).is_err());
    }

    #[test]
    fn transmit_inserts_checksums_and_advances_thpr() {
        let (mut toe, mut xram, mut mac) = setup();
        let expected = udp_frame(&[0x5A; 300]);
        let mut unchecked = expected.clone();
        unchecked[24..26].fill(0);
        unchecked[40..42].fill(0);
        // Queue the two-page packet on the last page, so it crosses TEPP
        // (TL4CR.ETCB) and its NPR wraps to the second page of the ring.
        let ring = Ring::new(TX.0, TX.1, XRAM).expect("ring");
        let [length_high, length_low] =
            u16::try_from(unchecked.len()).expect("short").to_be_bytes();
        let header = [0x00, 0x71, length_high, length_low, UDP, 0];
        for (offset, &byte) in header.iter().chain(&unchecked).enumerate() {
            xram[ring.address(TX.1, offset)] = byte;
        }
        put(&mut xram, BDP_THPR, TX.1);
        put(&mut xram, BDP_TTPR, 0x71);
        xram[usize::from(BDP_PAGE) * PAGE + BDP_TFP] = 0x0E;
        write(&mut toe, TL4CMR, &[TL4CMR_SP]);
        assert_eq!(
            read(&mut toe, TL4CMR, 1),
            [TL4CMR_SP],
            "SP stays until sent"
        );
        assert!(toe.dma_requested(&mac));
        toe.transfer(&mut xram, &mut mac, true).expect("send");
        assert_eq!(read(&mut toe, TL4CMR, 1), [0]);
        assert_eq!(mac.take_transmitted(), [expected]);
        assert_eq!(get(&xram, BDP_THPR), 0x71);
        assert_eq!(xram[usize::from(BDP_PAGE) * PAGE + BDP_TFP], 0x10);
        assert_eq!(read(&mut toe, TSR, 1), [TSR_CSP]);

        write(&mut toe, TL4CMR, &[TL4CMR_SP]);
        toe.transfer(&mut xram, &mut mac, true).expect("empty ring");
        assert_eq!(read(&mut toe, TSR, 1), [TSR_TPBRE]);
    }

    #[test]
    fn transmit_records_the_datasheet_leaves_open_stop() {
        for (length, next, what) in [
            (0, 0x71_u16, "shorter than an Ethernet header"),
            (MAX_FRAME + 1, 0x77, "longer than a frame"),
            (60, 0x6F, "NPR is outside the ring"),
        ] {
            let (mut toe, mut xram, mut mac) = setup();
            let [length_high, length_low] = u16::try_from(length).expect("short").to_be_bytes();
            let [next_high, next_low] = next.to_be_bytes();
            let start = usize::from(TX.0) * PAGE;
            xram[start..start + RECORD_HEADER].copy_from_slice(&[
                next_high,
                next_low,
                length_high,
                length_low,
                TCP,
                0,
            ]);
            put(&mut xram, BDP_THPR, TX.0);
            put(&mut xram, BDP_TTPR, 0x71);
            write(&mut toe, TL4CMR, &[TL4CMR_SP]);
            match toe.transfer(&mut xram, &mut mac, true) {
                Err(Fault::Unmodeled { what: got, address }) => {
                    assert!(got.ends_with(what), "{got}");
                    assert_eq!(address, u32::from(TX.0) << 8);
                }
                other => panic!("{other:?} for a {length}-byte record"),
            }
            assert!(mac.take_transmitted().is_empty());
        }
    }

    #[test]
    fn unmodeled_modes_stop() {
        let (mut toe, mut xram, mut mac) = setup();
        write(&mut toe, TL2CR, &[TL2CR_RX_SO]);
        mac.receive(&udp_frame(b"x"), true);
        assert!(toe.transfer(&mut xram, &mut mac, true).is_err());
    }

    #[test]
    fn ring_addresses_wrap_from_the_last_page() {
        let ring = Ring::new(0x58, 0x6F, XRAM).expect("ring");
        assert_eq!(ring.pages(), 24);
        assert_eq!(ring.advance(0x6E, 3), 0x59);
        assert_eq!(ring.distance(0x6E, 0x59), 3);
        assert_eq!(ring.address(0x6F, 0x100), 0x5800);
        assert!(Ring::new(0x70, 0x80, XRAM).is_err());
    }
}
