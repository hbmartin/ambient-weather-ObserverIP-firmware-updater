use std::collections::BTreeMap;

use super::*;

/// A bus with flat program and data memory and plain SFR storage.
struct TestBus {
    code: BTreeMap<u32, u8>,
    code_writes: Vec<(u32, u8)>,
    xdata: BTreeMap<u32, u8>,
    sfrs: BTreeMap<u8, u8>,
    timed_writes: Vec<(u8, u8)>,
    requests: InterruptSet,
    taken: Vec<Interrupt>,
}

impl TestBus {
    fn with_code_at(address: u32, program: &[u8]) -> Self {
        let mut code = BTreeMap::new();
        for (address, &byte) in (address..).zip(program) {
            code.insert(address, byte);
        }
        Self {
            code,
            code_writes: Vec::new(),
            xdata: BTreeMap::new(),
            sfrs: BTreeMap::from([(sfr::P2, 0)]),
            timed_writes: Vec::new(),
            requests: InterruptSet::EMPTY,
            taken: Vec::new(),
        }
    }
}

impl Bus for TestBus {
    fn code_read(&mut self, address: u32) -> u8 {
        self.code.get(&address).copied().unwrap_or(0)
    }

    fn code_write(&mut self, address: u32, value: u8) {
        self.code_writes.push((address, value));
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

    fn sfr_write(&mut self, address: u8, value: u8, access: SfrWrite) {
        if access == SfrWrite::Timed {
            self.timed_writes.push((address, value));
        }
        self.sfrs.insert(address, value);
    }

    fn interrupt_requests(&mut self) -> InterruptSet {
        self.requests
    }

    fn interrupt_taken(&mut self, source: Interrupt) {
        self.taken.push(source);
        self.requests = InterruptSet::EMPTY;
    }
}

fn flat_cpu(pc: u32) -> Cpu {
    let mut cpu = Cpu::new();
    cpu.set_mode(AddressMode::Flat);
    cpu.set_pc(pc);
    cpu
}

fn run(cpu: &mut Cpu, bus: &mut TestBus, steps: usize) {
    for _ in 0..steps {
        cpu.step(bus).expect("test programs use defined opcodes");
    }
}

#[test]
fn add_sets_carry_auxiliary_carry_overflow_and_parity() {
    // MOV A,#0x7F ; ADD A,#0x01 ; ADD A,#0x80
    let mut bus = TestBus::with_code_at(0, &[0x74, 0x7F, 0x24, 0x01, 0x24, 0x80]);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 2);
    let registers = cpu.registers();
    assert_eq!(registers.acc, 0x80);
    assert_eq!(registers.psw, PSW_AC | PSW_OV | PSW_P);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.registers().acc, 0x00);
    assert_eq!(cpu.registers().psw, PSW_CY | PSW_OV);
}

#[test]
fn subb_borrows_through_carry() {
    // SETB C ; MOV A,#0x10 ; SUBB A,#0x01
    let mut bus = TestBus::with_code_at(0, &[0xD3, 0x74, 0x10, 0x94, 0x01]);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.registers().acc, 0x0E);
    assert_eq!(cpu.registers().psw, PSW_AC | PSW_P);
}

#[test]
fn decimal_adjust_produces_bcd_carry() {
    // MOV A,#0x99 ; ADD A,#0x01 ; DA A
    let mut bus = TestBus::with_code_at(0, &[0x74, 0x99, 0x24, 0x01, 0xD4]);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.registers().acc, 0x00);
    assert!(cpu.carry());
}

#[test]
fn mul_and_div_follow_the_8051_definition() {
    // MOV A,#0x40 ; MOV B,#0x10 ; MUL AB ; MOV A,#250 ; MOV B,#7 ; DIV AB ; MOV B,#0 ; DIV AB
    let program = [
        0x74, 0x40, 0x75, 0xF0, 0x10, 0xA4, 0x74, 250, 0x75, 0xF0, 7, 0x84, 0x75, 0xF0, 0, 0x84,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 3);
    assert_eq!((cpu.registers().acc, cpu.registers().b), (0x00, 0x04));
    assert_eq!(cpu.psw & PSW_OV, PSW_OV);
    run(&mut cpu, &mut bus, 3);
    assert_eq!((cpu.registers().acc, cpu.registers().b), (35, 5));
    assert_eq!(cpu.psw & (PSW_OV | PSW_CY), 0);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.psw & PSW_OV, PSW_OV);
}

#[test]
fn flat_ljmp_and_lcall_use_24_bit_addresses_and_3_byte_returns() {
    // At 0x601F: LCALL 0x012345 ; at 0x012345: RET
    let mut bus = TestBus::with_code_at(0x601F, &[0x12, 0x01, 0x23, 0x45]);
    bus.code.insert(0x01_2345, 0x22);
    let mut cpu = flat_cpu(0x601F);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x01_2345);
    assert_eq!(cpu.registers().sp, 0x0A);
    assert_eq!(&cpu.iram()[0x08..=0x0A], &[0x23, 0x60, 0x00]);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x6023);
    assert_eq!(cpu.registers().sp, 0x07);
}

#[test]
fn large_mode_uses_16_bit_jumps_and_2_byte_returns() {
    // LCALL 0x0100 ; at 0x0100: RET
    let mut bus = TestBus::with_code_at(0, &[0x12, 0x01, 0x00]);
    bus.code.insert(0x100, 0x22);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x0100);
    assert_eq!(cpu.registers().sp, 0x09);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x0003);
}

#[test]
fn flat_ajmp_and_acall_take_19_bit_targets() {
    // At 0x03_FFF0: ACALL with page bits 0b101 and offset 0x1234
    let mut bus = TestBus::with_code_at(0x03_FFF0, &[0xB1, 0x12, 0x34]);
    let mut cpu = flat_cpu(0x03_FFF0);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x05_1234);
    assert_eq!(cpu.registers().sp, 0x0A);
}

#[test]
fn large_ajmp_takes_an_11_bit_target() {
    // At 0x1234: AJMP page 0b011 offset 0x45
    let mut bus = TestBus::with_code_at(0x1234, &[0x61, 0x45]);
    let mut cpu = Cpu::new();
    cpu.set_pc(0x1234);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x1345);
}

#[test]
fn flat_mov_dptr_and_inc_dptr_carry_into_the_extended_byte() {
    // MOV DPTR,#0x01FFFF ; INC DPTR ; MOVX @DPTR,A
    let mut bus = TestBus::with_code_at(0, &[0x90, 0x01, 0xFF, 0xFF, 0xA3, 0xF0]);
    let mut cpu = flat_cpu(0);
    cpu.acc = 0x5A;
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.registers().dptr0, 0x02_0000);
    assert_eq!(bus.xdata.get(&0x02_0000), Some(&0x5A));
}

#[test]
fn dps_toggle_select_and_decrement_follow_the_datasheet() {
    // MOV DPS,#(TSL|ID1) ; MOV DPTR,#0x000010 ; MOV DPTR,#0x000020 ; INC DPTR ; INC DPTR
    let program = [
        0x75, 0x86, 0xA0, 0x90, 0x00, 0x00, 0x10, 0x90, 0x00, 0x00, 0x20, 0xA3, 0xA3,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = flat_cpu(0);
    run(&mut cpu, &mut bus, 5);
    let registers = cpu.registers();
    assert_eq!(registers.dptr0, 0x11, "DPTR0 increments (ID0 clear)");
    assert_eq!(registers.dptr1, 0x1F, "DPTR1 decrements (ID1 set)");
    assert_eq!(registers.dps & DPS_SEL, 0);
}

#[test]
fn movx_ri_uses_mxax_and_p2_for_the_upper_address_bytes() {
    // MOV MXAX,#0x01 ; MOV R0,#0x34 ; MOVX @R0,A
    let mut bus = TestBus::with_code_at(0, &[0x75, 0xEA, 0x01, 0x78, 0x34, 0xF2]);
    bus.sfrs.insert(sfr::P2, 0x12);
    let mut cpu = flat_cpu(0);
    cpu.acc = 0xA5;
    run(&mut cpu, &mut bus, 3);
    assert_eq!(bus.xdata.get(&0x01_1234), Some(&0xA5));
}

#[test]
fn program_write_enable_redirects_movx_to_program_memory() {
    // ORL PCON,#0x10 ; MOV DPTR,#0x004555 ; MOVX @DPTR,A
    let program = [0x43, 0x87, 0x10, 0x90, 0x00, 0x45, 0x55, 0xF0];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = flat_cpu(0);
    cpu.acc = 0xAA;
    run(&mut cpu, &mut bus, 3);
    assert_eq!(bus.code_writes, [(0x4555, 0xAA)]);
    assert!(bus.xdata.is_empty());
}

#[test]
fn reserved_dps_bits_cannot_carry_into_auto_toggle() {
    let mut bus = TestBus::with_code_at(0, &[0x05, sfr::DPS]); // INC DPS
    let mut cpu = Cpu::new();
    for iteration in 1..=32 {
        cpu.set_pc(0);
        run(&mut cpu, &mut bus, 1);
        assert_eq!(cpu.registers().dps, iteration % 2);
    }
}

#[test]
fn entering_large_mode_masks_the_pc_before_fetch() {
    // Unlock ACON and switch to LARGE, followed by a different opcode in each bank.
    let program = [
        0x75,
        sfr::TA,
        0xAA,
        0x75,
        sfr::TA,
        0x55,
        0x75,
        sfr::ACON,
        0,
        0xE4,
    ];
    let mut bus = TestBus::with_code_at(0x01_0000, &program);
    bus.code.extend([(9, 0x74), (10, 0x42)]); // MOV A,#0x42 at the low alias
    let mut cpu = flat_cpu(0x01_0000);
    run(&mut cpu, &mut bus, 3);
    assert_eq!((cpu.mode(), cpu.pc()), (AddressMode::Large, 9));
    run(&mut cpu, &mut bus, 1);
    assert_eq!((cpu.pc(), cpu.registers().acc), (11, 0x42));

    cpu.set_mode(AddressMode::Flat);
    cpu.set_pc(0x01_0009);
    cpu.set_mode(AddressMode::Large);
    assert_eq!(cpu.pc(), 9);
}

#[test]
fn movx_write_timing_follows_the_selected_bus() {
    for opcode in [0xF0, 0xF2, 0xF3] {
        for (pwe, address, expected_clocks) in
            [(PCON_PWE, 0x4555, 9), (PCON_PWE, 0x1355, 2), (0, 0x4555, 2)]
        {
            let mut bus = TestBus::with_code_at(0, &[opcode]);
            let mut cpu = Cpu::new();
            cpu.pcon = pwe;
            cpu.wtst = 7;
            cpu.ckcon = 0;
            let [low, high, _, _] = u32::to_le_bytes(address);
            cpu.dptr[0].low = low;
            cpu.dptr[0].high = high;
            cpu.iram_mut()[usize::from(opcode & 1)] = low;
            bus.sfrs.insert(sfr::P2, high);
            run(&mut cpu, &mut bus, 1);
            assert_eq!(
                cpu.clocks(),
                expected_clocks,
                "{opcode:#04x} at {address:#x}"
            );
            if pwe != 0 {
                assert_eq!(bus.code_writes, [(address, 0)]);
            } else {
                assert_eq!(bus.xdata.get(&address), Some(&0));
            }
        }
    }
}

#[test]
fn acon_changes_only_inside_a_timed_access_window() {
    // MOV ACON,#2 ; MOV TA,#0xAA ; MOV TA,#0x55 ; MOV ACON,#2
    let program = [
        0x75, 0x9D, 0x02, 0x75, 0xEB, 0xAA, 0x75, 0xEB, 0x55, 0x75, 0x9D, 0x02,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.mode(), AddressMode::Large);
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.mode(), AddressMode::Flat);
}

#[test]
fn the_timed_access_window_lasts_one_instruction() {
    // MOV TA,#0xAA ; MOV TA,#0x55 ; NOP ; MOV WDCON,#1 ; MOV TA,#0xAA ; MOV TA,#0x55 ; MOV WDCON,#2
    let program = [
        0x75, 0xEB, 0xAA, 0x75, 0xEB, 0x55, 0x00, 0x75, 0xD8, 0x01, 0x75, 0xEB, 0xAA, 0x75, 0xEB,
        0x55, 0x75, 0xD8, 0x02,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 7);
    assert_eq!(bus.timed_writes, [(sfr::WDCON, 0x02)]);
}

#[test]
fn bit_operations_reach_internal_ram_and_sfrs() {
    // SETB 0x00 ; SETB 0x7F ; SETB PSW.3 (0xD3) ; CPL 0x00 ; MOV C,0x7F ; JBC 0x7F,+0
    let program = [
        0xD2, 0x00, 0xD2, 0x7F, 0xD2, 0xD3, 0xB2, 0x00, 0xA2, 0x7F, 0x10, 0x7F, 0x00,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 6);
    assert_eq!(cpu.iram()[0x20], 0x00);
    assert_eq!(cpu.iram()[0x2F], 0x00, "JBC cleared bit 0x7F");
    assert_eq!(cpu.psw & 0x08, 0x08, "register bank 1 selected");
    assert!(cpu.carry());
}

#[test]
fn register_banks_alias_internal_ram() {
    // MOV PSW,#0x18 ; MOV R7,#0x42
    let mut bus = TestBus::with_code_at(0, &[0x75, 0xD0, 0x18, 0x7F, 0x42]);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.iram()[0x1F], 0x42);
    assert_eq!(cpu.registers().r[7], 0x42);
}

#[test]
fn cjne_sets_carry_when_less_and_branches_when_unequal() {
    // MOV A,#3 ; CJNE A,#5,+2 ; NOP ; NOP ; CJNE A,#3,+2
    let program = [0x74, 0x03, 0xB4, 0x05, 0x02, 0x00, 0x00, 0xB4, 0x03, 0x02];
    let mut bus = TestBus::with_code_at(0, &program);
    let mut cpu = Cpu::new();
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.pc(), 0x07);
    assert!(cpu.carry());
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x0A);
    assert!(!cpu.carry());
}

#[test]
fn movc_reads_relative_to_dptr_and_pc() {
    // MOV DPTR,#0x000100 ; MOV A,#2 ; MOVC A,@A+DPTR ; MOV A,#1 ; MOVC A,@A+PC ; DB 0x77
    let program = [
        0x90, 0x00, 0x01, 0x00, 0x74, 0x02, 0x93, 0x74, 0x01, 0x83, 0x00, 0x77,
    ];
    let mut bus = TestBus::with_code_at(0, &program);
    bus.code.insert(0x102, 0x66);
    let mut cpu = flat_cpu(0);
    run(&mut cpu, &mut bus, 3);
    assert_eq!(cpu.registers().acc, 0x66);
    run(&mut cpu, &mut bus, 2);
    assert_eq!(cpu.registers().acc, 0x77);
}

#[test]
fn an_enabled_interrupt_vectors_and_reti_returns() {
    // MOV IE,#0x90 (EA|ES0) ; NOP ; NOP …; vector 0x23: RETI
    let mut bus = TestBus::with_code_at(0x6000, &[0x75, 0xA8, 0x90, 0x00, 0x00]);
    bus.code.insert(0x23, 0x32);
    let mut cpu = flat_cpu(0x6000);
    run(&mut cpu, &mut bus, 1);
    bus.requests = InterruptSet::EMPTY.with(Interrupt::Uart0);
    assert!(
        matches!(cpu.step(&mut bus), Ok(Step::Instruction { .. })),
        "one instruction follows an IE write before vectoring"
    );
    assert_eq!(cpu.step(&mut bus), Ok(Step::Interrupt(Interrupt::Uart0)));
    assert_eq!(cpu.pc(), 0x23);
    assert_eq!(bus.taken, [Interrupt::Uart0]);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.pc(), 0x6004);
}

#[test]
fn high_priority_preempts_low_but_not_the_reverse() {
    let mut bus = TestBus::with_code_at(0, &[0x00; 8]);
    let mut cpu = flat_cpu(0);
    cpu.ie = IE_EA | 0x01;
    cpu.eie = 0x20;
    cpu.eip = 0x20;
    bus.requests = InterruptSet::EMPTY.with(Interrupt::Int0);
    assert_eq!(cpu.step(&mut bus), Ok(Step::Interrupt(Interrupt::Int0)));
    bus.requests = InterruptSet::EMPTY.with(Interrupt::Watchdog);
    assert_eq!(cpu.step(&mut bus), Ok(Step::Interrupt(Interrupt::Watchdog)));
    bus.requests = InterruptSet::EMPTY.with(Interrupt::Int0);
    assert!(matches!(cpu.step(&mut bus), Ok(Step::Instruction { .. })));
}

#[test]
fn interrupt_vectors_match_table_18() {
    let vectors: Vec<u8> = Interrupt::ALL.into_iter().map(Interrupt::vector).collect();
    assert_eq!(
        vectors,
        [
            0x03, 0x0B, 0x13, 0x1B, 0x23, 0x2B, 0x33, 0x3B, 0x43, 0x4B, 0x53, 0x5B, 0x63
        ]
    );
    assert_eq!(Interrupt::from_vector(0x4B), Some(Interrupt::Int4));
    assert_eq!(Interrupt::from_vector(0x4C), None);
}

#[test]
fn undefined_opcode_leaves_state_untouched() {
    let mut bus = TestBus::with_code_at(0x10, &[0xA5]);
    let mut cpu = flat_cpu(0x10);
    let before = cpu.registers();
    assert_eq!(
        cpu.step(&mut bus),
        Err(UndefinedOpcodeError {
            pc: 0x10,
            opcode: 0xA5
        })
    );
    assert_eq!(cpu.registers(), before);
}

#[test]
fn flash_fetches_pay_wait_states_but_program_sram_does_not() {
    let mut bus = TestBus::with_code_at(0x3FFF, &[0x00, 0x00]);
    let mut cpu = flat_cpu(0x3FFF);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(cpu.clocks(), 1);
    run(&mut cpu, &mut bus, 1);
    assert_eq!(
        cpu.clocks(),
        1 + 8,
        "reset WTST is 7, so 8 clocks per flash byte"
    );
}
