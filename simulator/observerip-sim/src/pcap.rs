//! Classic pcap files of Ethernet frames, which Wireshark and tcpdump read.
//!
//! Each record's time is the station's clock, so a capture starts at the Unix
//! epoch. See [pcap-savefile(5)](https://www.tcpdump.org/manpages/pcap-savefile.5.html).

use std::io::{self, Read, Write};
use std::time::Duration;

/// The file's magic number for microsecond times, written little-endian.
const MAGIC: u32 = 0xA1B2_C3D4;
/// `LINKTYPE_ETHERNET`.
const ETHERNET: u32 = 1;
/// The longest frame a record holds whole.
const SNAPSHOT_LENGTH: u32 = 65_535;

/// Writes frames to a pcap file.
#[derive(Debug)]
pub struct Writer<W: Write> {
    out: W,
}

impl<W: Write> Writer<W> {
    /// Writes the file header to `out`.
    ///
    /// # Errors
    ///
    /// Returns the error from writing.
    pub fn new(mut out: W) -> io::Result<Self> {
        let mut header = Vec::with_capacity(24);
        header.extend(MAGIC.to_le_bytes());
        header.extend(2_u16.to_le_bytes());
        header.extend(4_u16.to_le_bytes());
        // The time zone offset and the time accuracy, both 0.
        header.extend([0; 8]);
        header.extend(SNAPSHOT_LENGTH.to_le_bytes());
        header.extend(ETHERNET.to_le_bytes());
        out.write_all(&header)?;
        Ok(Self { out })
    }

    /// Writes `frame`, seen at `at` on the station's clock.
    ///
    /// # Errors
    ///
    /// Returns the error from writing, or [`io::ErrorKind::InvalidInput`] for a
    /// time past 2106 or a frame longer than the snapshot length.
    pub fn write(&mut self, at: Duration, frame: &[u8]) -> io::Result<()> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what.to_owned());
        let seconds = u32::try_from(at.as_secs()).map_err(|_| invalid("a time past 2106"))?;
        let length = u32::try_from(frame.len())
            .ok()
            .filter(|&length| length <= SNAPSHOT_LENGTH)
            .ok_or_else(|| invalid("a frame longer than the snapshot length"))?;
        let mut record = Vec::with_capacity(16 + frame.len());
        record.extend(seconds.to_le_bytes());
        record.extend(at.subsec_micros().to_le_bytes());
        record.extend(length.to_le_bytes());
        record.extend(length.to_le_bytes());
        record.extend(frame);
        self.out.write_all(&record)
    }

    /// Flushes what was written.
    ///
    /// # Errors
    ///
    /// Returns the error from flushing.
    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Reads every record of a pcap file that [`Writer`] wrote: each frame and
/// its time. A record cut short at the end, as by a writer that is still
/// running, is left out.
///
/// # Errors
///
/// Returns the error from reading, or [`io::ErrorKind::InvalidData`] for a
/// file that is not a little-endian Ethernet capture with microsecond times,
/// or with a record whose header no writer could have written: longer than
/// the file's snapshot length or than the frame it came from, or with a
/// microsecond count of a second or more.
pub fn read(input: impl Read) -> io::Result<Vec<(Duration, Vec<u8>)>> {
    read_records(input, false)
}

/// Reads every record of a pcap file that a [`Writer`] has finished writing,
/// as [`read`] does, but refuses one that ends inside a record.
///
/// # Errors
///
/// As [`read`], and [`io::ErrorKind::InvalidData`] for bytes after the last
/// whole record.
pub fn read_complete(input: impl Read) -> io::Result<Vec<(Duration, Vec<u8>)>> {
    read_records(input, true)
}

/// The records of a pcap file. With `complete`, bytes after the last whole
/// record are an error; otherwise they are a record still being written.
fn read_records(mut input: impl Read, complete: bool) -> io::Result<Vec<(Duration, Vec<u8>)>> {
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    let word = |at: usize| {
        bytes
            .get(at..at.checked_add(4)?)
            .map(|word| u32::from_le_bytes(word.try_into().expect("four bytes")))
    };
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    if word(0) != Some(MAGIC) || word(20) != Some(ETHERNET) {
        return Err(invalid(
            "not a little-endian Ethernet pcap file with microsecond times",
        ));
    }
    let snapshot_length = word(16).ok_or_else(|| invalid("no snapshot length"))?;
    let mut records = Vec::new();
    let mut at: usize = 24;
    while let Some(start) = at.checked_add(16) {
        let (Some(seconds), Some(micros), Some(length), Some(original)) =
            (word(at), word(at + 4), word(at + 8), word(at + 12))
        else {
            break;
        };
        if length > snapshot_length || length > original {
            return Err(invalid(&format!(
                "a record at byte {at} holds {length} bytes of a {original}-byte frame, \
                 with a snapshot length of {snapshot_length}"
            )));
        }
        if micros >= 1_000_000 {
            return Err(invalid(&format!(
                "a record at byte {at} has {micros} microseconds"
            )));
        }
        let Some(frame) = usize::try_from(length)
            .ok()
            .and_then(|length| start.checked_add(length))
            .and_then(|end| bytes.get(start..end))
        else {
            break;
        };
        let time =
            Duration::from_secs(u64::from(seconds)) + Duration::from_micros(u64::from(micros));
        records.push((time, frame.to_vec()));
        at = start + frame.len();
    }
    if complete && at != bytes.len() {
        return Err(invalid(&format!(
            "the file ends inside a record, {} bytes after the last whole one",
            bytes.len() - at
        )));
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_read_back_with_their_times() {
        let mut writer = Writer::new(Vec::new()).expect("header");
        let first = Duration::from_millis(1_500);
        let second = Duration::new(3, 250_000);
        writer.write(first, &[1; 60]).expect("write");
        writer.write(second, &[2; 1514]).expect("write");
        let bytes = writer.out;
        assert_eq!(bytes.len(), 24 + 16 + 60 + 16 + 1514);
        assert_eq!(bytes[..4], [0xD4, 0xC3, 0xB2, 0xA1]);
        assert_eq!(
            read(&bytes[..]).expect("read"),
            [(first, vec![1; 60]), (second, vec![2; 1514])]
        );
        // A record cut short is left out, unless the file is finished.
        assert_eq!(read(&bytes[..bytes.len() - 1]).expect("read").len(), 1);
        assert_eq!(read_complete(&bytes[..]).expect("read").len(), 2);
        assert_eq!(read_complete(&bytes[..24]).expect("only a header"), []);
        for end in [bytes.len() - 1, 24 + 16 + 60 + 15, 24 + 1] {
            assert_eq!(
                read_complete(&bytes[..end]).expect_err("cut short").kind(),
                io::ErrorKind::InvalidData,
                "{end}"
            );
        }
        assert_eq!(
            read(&bytes[1..]).expect_err("no header").kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// A record header no writer could have written is refused, not read as
    /// a frame or taken for the end of the file.
    #[test]
    fn a_record_that_cannot_be_is_refused() {
        let mut writer = Writer::new(Vec::new()).expect("header");
        writer.write(Duration::ZERO, &[1; 60]).expect("write");
        let valid = writer.out;
        let record = |length: u32, original: u32, micros: u32| {
            let mut bytes = valid.clone();
            bytes.extend(0_u32.to_le_bytes());
            bytes.extend(micros.to_le_bytes());
            bytes.extend(length.to_le_bytes());
            bytes.extend(original.to_le_bytes());
            bytes.extend([0; 60]);
            bytes
        };
        assert_eq!(read(&record(60, 60, 0)[..]).expect("read").len(), 2);
        for (length, original, micros) in [
            (65_536, 65_536, 0),
            (u32::MAX, u32::MAX, 0),
            (60, 59, 0),
            (60, 60, 1_000_000),
        ] {
            let error = read(&record(length, original, micros)[..]).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        }
        // A record cut short by a writer still running is only left out.
        let cut = record(60, 60, 0);
        assert_eq!(read(&cut[..cut.len() - 1]).expect("read").len(), 1);
    }

    #[test]
    fn a_frame_past_the_snapshot_length_is_refused() {
        let mut writer = Writer::new(Vec::new()).expect("header");
        let frame = vec![0; 65_536];
        let error = writer.write(Duration::ZERO, &frame).expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
