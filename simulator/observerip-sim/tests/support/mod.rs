//! Shared helpers for tests that compare the core with µCsim's DS390F model.

#![allow(
    dead_code,
    reason = "each integration test binary uses a different subset"
)]

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use observerip_sim::cpu::{Bus, Interrupt, InterruptSet, Registers, SfrRead, SfrWrite};

/// Register state as printed by µCsim after each `step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UcsimState {
    pub pc: u32,
    pub r: [u8; 8],
    pub acc: u8,
    pub b: u8,
    pub psw: u8,
    pub dptr0: u32,
    pub dptr1: u32,
    pub sp: u8,
}

impl UcsimState {
    /// Whether our registers match the fields µCsim reports.
    ///
    /// The parity flag is excluded: µCsim keeps a value written to PSW.0 until ACC
    /// changes, while the MCS-51 definition (which the AX11015 claims compatibility
    /// with) recomputes it from ACC every cycle. Our core always reports ACC's parity.
    pub fn matches(&self, ours: &Registers) -> bool {
        const PARITY: u8 = 0x01;
        self.pc == ours.pc
            && self.r == ours.r
            && self.acc == ours.acc
            && self.b == ours.b
            && self.psw & !PARITY == ours.psw & !PARITY
            && ours.psw & PARITY == u8::from(ours.acc.count_ones() % 2 == 1)
            && self.dptr0 == ours.dptr0
            && self.dptr1 == ours.dptr1
            && self.sp == ours.sp
    }
}

/// Returns the µCsim binary, panicking with a clear message when it is missing.
pub fn ucsim_binary() -> PathBuf {
    let name = "ucsim_51";
    env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} from SDCC is required for this ignored test"))
}

/// A scratch directory unique to this process and call.
pub fn scratch_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = env::temp_dir().join(format!(
        "observerip-sim-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).expect("temporary directory is writable");
    dir
}

/// Writes `bytes` loaded at `base` as Intel HEX with type 04 extended linear records.
///
/// `sdobjcopy` emits type 02 records that µCsim 0.9.9 misreads (see
/// `docs/ObserverIP-uCsim-POC.md`), so the tests encode their own.
pub fn write_ihex(path: &Path, base: u32, bytes: &[u8]) {
    fn record(out: &mut String, address: u16, kind: u8, payload: &[u8]) {
        let mut body = vec![u8::try_from(payload.len()).expect("records hold <= 16 bytes")];
        body.extend_from_slice(&address.to_be_bytes());
        body.push(kind);
        body.extend_from_slice(payload);
        let checksum = body
            .iter()
            .fold(0_u8, |sum, &b| sum.wrapping_add(b))
            .wrapping_neg();
        out.push(':');
        for byte in body.iter().chain([&checksum]) {
            write!(out, "{byte:02X}").expect("writing to a String cannot fail");
        }
        out.push('\n');
    }

    let mut out = String::new();
    let mut bank = None;
    for (offset, chunk) in (0_u32..).step_by(16).zip(bytes.chunks(16)) {
        let address = base + offset;
        let high = u16::try_from(address >> 16).expect("24-bit address");
        if bank != Some(high) {
            record(&mut out, 0, 4, &high.to_be_bytes());
            bank = Some(high);
        }
        let low = u16::try_from(address & 0xFFFF).expect("masked to 16 bits");
        record(&mut out, low, 0, chunk);
    }
    record(&mut out, 0, 1, &[]);
    fs::write(path, out).expect("scratch directory is writable");
}

/// Runs µCsim's DS390F model on `hex`, executing `commands` from a script file.
///
/// Commands piped on stdin are echoed through a separately buffered stream whose
/// fragments land in the middle of command output, so the script goes through
/// `exec`, which echoes each command in order. The leading `state` lets µCsim finish
/// loading `hex` first; otherwise the load resets PC after the script sets it.
pub fn run_ucsim(hex: &Path, commands: &str) -> String {
    let script = hex.with_extension("ucsim");
    fs::write(&script, commands).expect("scratch directory is writable");
    let script = script.to_str().expect("scratch paths are UTF-8");
    assert!(!script.contains('"'), "µCsim cannot quote {script}");
    let console = format!("state\nexec \"{script}\"\nquit\n");

    let mut child = Command::new(ucsim_binary())
        .args(["-t", "DS390F", "-R", "1", "-b", "-c", "-"])
        .arg(hex)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("µCsim starts");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(console.as_bytes())
        .expect("µCsim accepts commands");
    let output = child.wait_with_output().expect("µCsim exits");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn hex_after(line: &str, key: &str) -> Option<u32> {
    let rest = line.split(key).nth(1)?.trim_start();
    let digits = rest.strip_prefix("0x")?;
    let end = digits
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(digits.len());
    u32::from_str_radix(&digits[..end], 16).ok()
}

fn byte_after(line: &str, key: &str) -> Option<u8> {
    hex_after(line, key).and_then(|value| u8::try_from(value).ok())
}

/// Parses the register block µCsim prints after every `step`.
pub fn parse_steps(output: &str) -> Vec<UcsimState> {
    let lines: Vec<&str> = output.lines().collect();
    let mut states = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        index += 1;
        let Some(pc) = hex_after(line, "Stop at") else {
            continue;
        };
        let block = &lines[index..(index + 8).min(lines.len())];
        let registers = block
            .iter()
            .position(|l| l.trim_start().starts_with("R0 R1"))
            .and_then(|i| block.get(i + 1))
            .expect("register header follows Stop at");
        let mut r = [0; 8];
        for (slot, field) in r.iter_mut().zip(registers.split_whitespace()) {
            *slot = u8::from_str_radix(field, 16).expect("register value is hex");
        }
        let find = |key: &str| {
            block
                .iter()
                .find_map(|l| hex_after(l, key))
                .unwrap_or_else(|| panic!("missing {key} after Stop at {pc:#x}"))
        };
        let find_byte = |key: &str| {
            block
                .iter()
                .find_map(|l| byte_after(l, key))
                .unwrap_or_else(|| panic!("missing {key} after Stop at {pc:#x}"))
        };
        states.push(UcsimState {
            pc,
            r,
            acc: find_byte("ACC="),
            b: find_byte(" B="),
            psw: find_byte("PSW="),
            dptr0: find("DPTR0="),
            dptr1: find("DPTR1="),
            sp: block
                .iter()
                .find_map(|l| {
                    let value = l.strip_prefix("SP 0x")?.split_whitespace().next()?;
                    u8::from_str_radix(value, 16).ok()
                })
                .expect("SP line follows Stop at"),
        });
    }
    states
}

/// Console commands that dump `memory` between markers that [`parse_dump`] finds.
pub fn dump_commands(label: &str, memory: &str, start: u32, end: u32) -> String {
    format!("echo BEGIN-{label}\ndump /h {memory} {start:#x} {end:#x} 16\necho END-{label}\n")
}

/// Parses the dump emitted by [`dump_commands`] into address → byte.
///
/// The markers are whole output lines; the echoed `echo BEGIN-…` command is not.
pub fn parse_dump(output: &str, label: &str) -> BTreeMap<u32, u8> {
    let begin = format!("BEGIN-{label}");
    let end = format!("END-{label}");
    let mut bytes = BTreeMap::new();
    let lines = output
        .lines()
        .skip_while(|line| line.trim() != begin)
        .skip(1)
        .take_while(|line| line.trim() != end);
    for line in lines {
        let mut fields = line.split_whitespace();
        let Some(address) = fields
            .next()
            .and_then(|a| a.strip_prefix("0x"))
            .and_then(|a| u32::from_str_radix(a, 16).ok())
        else {
            continue;
        };
        let values = fields.take(16).map_while(|f| {
            (f.len() == 2)
                .then(|| u8::from_str_radix(f, 16).ok())
                .flatten()
        });
        for (offset, value) in (0..).zip(values) {
            bytes.insert(address + offset, value);
        }
    }
    bytes
}

/// Flat program memory and sparse data memory with plain SFR storage.
///
/// Port SFRs read back `0xFF` like µCsim's reset state; everything else reads as the
/// last value written, or zero.
pub struct FlatBus {
    pub code: BTreeMap<u32, u8>,
    pub xdata: BTreeMap<u32, u8>,
    pub sfrs: BTreeMap<u8, u8>,
}

impl FlatBus {
    pub fn new(base: u32, program: &[u8]) -> Self {
        let code = (base..).zip(program.iter().copied()).collect();
        let sfrs = BTreeMap::from([(0x80, 0xFF), (0x90, 0xFF), (0xA0, 0xFF), (0xB0, 0xFF)]);
        Self {
            code,
            xdata: BTreeMap::new(),
            sfrs,
        }
    }
}

impl Bus for FlatBus {
    fn code_read(&mut self, address: u32) -> u8 {
        self.code.get(&address).copied().unwrap_or(0)
    }

    fn code_write(&mut self, address: u32, value: u8) {
        panic!("unexpected program write of {value:#04x} at {address:#08x}");
    }

    fn xdata_read(&mut self, address: u32) -> u8 {
        self.xdata.get(&address).copied().unwrap_or(0)
    }

    fn xdata_write(&mut self, address: u32, value: u8) {
        self.xdata.insert(address, value);
    }

    fn sfr_read(&mut self, address: u8, _kind: SfrRead) -> u8 {
        self.sfrs.get(&address).copied().unwrap_or(0)
    }

    fn sfr_write(&mut self, address: u8, value: u8, _access: SfrWrite) {
        self.sfrs.insert(address, value);
    }

    fn interrupt_requests(&mut self) -> InterruptSet {
        InterruptSet::EMPTY
    }

    fn interrupt_taken(&mut self, source: Interrupt) {
        panic!("unexpected interrupt {source}");
    }
}

/// A small deterministic generator (xorshift64*), so failures reproduce by seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn byte(&mut self) -> u8 {
        self.next_u64().to_le_bytes()[0]
    }

    pub fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next_u64() % u64::try_from(limit).expect("small limit"))
            .expect("result is below a usize limit")
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}
