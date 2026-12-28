/*
 * Compare each fast burst to the same number of reference ticks. A seeded
 * stream exercises the hot decoder, and small directed sequences cover fault
 * ordering and changes to the state that licenses cached translations.
 */

use super::*;
use crate::emulator::interrupts::TIMER_INTERRUPT_BIT;
use crate::isa::{OP_ADD, OP_DIV, OP_LSL, OP_MODU, OP_MUL, OP_OR, OP_SUBB, OP_XOR, PAGE_BYTES};
use crate::memory::{PIT_START, SD_INTERRUPT_BIT};
use std::sync::mpsc;
use std::thread;

const CODE: u32 = 0x1000;
const HANDLER: u32 = 0x1800;
const DATA: u32 = 0x4000;
const VIRTUAL_CODE: u32 = 0x8000_1000;
const VIRTUAL_DATA: u32 = 0x8000_4000;
// Private user mapping with all three access permissions (ISA "TLB Structure").
const USER_RWX: u32 = 0b0_1111;
const PRIV: u32 = OPC_PRIVILEGED << 27;
const HALT: u32 = PRIV | (2 << 12) | (2 << 10);
const SLEEP: u32 = PRIV | (2 << 12) | (1 << 10);
const RFE: u32 = PRIV | (3 << 12);
const TLB_WRITE: u32 = PRIV | (1 << 10) | (1 << 22) | (2 << 17);
const TLB_INVALIDATE: u32 = PRIV | (2 << 10) | (2 << 17);
const TLB_CLEAR: u32 = PRIV | (3 << 10);
// crmv r6, tlba
const READ_TLBA: u32 = PRIV | (1 << 12) | (1 << 10) | (6 << 22) | ((CREG_TLB as u32) << 17);

// Two isolated machines with identical initialization. Cache state lives on
// only one side and is deliberately kept between comparisons.
struct Pair<'a> {
    exact: Emulator,
    cpu: Emulator,
    fast: FastCore<'a>,
}

impl<'a> Pair<'a> {
    // Give every tested vector a physical handler with a known address.
    fn new(memory: &'a Arc<Memory>) -> Self {
        let exact = Emulator::standalone(HashMap::new(), false, 3, None, None);
        let cpu = Emulator::from_shared(Arc::clone(memory), InterruptController::new(1, false), 0);
        let mut pair = Self {
            exact,
            cpu,
            fast: FastCore::new(memory),
        };
        pair.pc(CODE);
        for vector in [
            VEC_TRAP,
            VEC_INVALID_INSTR,
            VEC_PRIVILEGE,
            VEC_TLB_MISS,
            VEC_MISALIGNED_PC,
            VEC_INTERRUPT_BASE,
        ] {
            pair.write(vector * 4, HANDLER);
        }
        pair.write(HANDLER, HALT);
        pair
    }

    // Change PC without disturbing a translation cached by the previous case.
    fn pc(&mut self, addr: u32) {
        self.exact.pc = addr;
        self.cpu.pc = addr;
    }

    // Seed an architectural register in both machines.
    fn reg(&mut self, index: usize, value: u32) {
        self.exact.regfile[index] = value;
        self.cpu.regfile[index] = value;
    }

    // Seed a control register before running the case.
    fn creg(&mut self, index: usize, value: u32) {
        self.exact.cregfile[index] = value;
        self.cpu.cregfile[index] = value;
    }

    // Install an initial mapping before the core could cache it.
    fn map(&mut self, pid: u32, va: u32, pa: u32, flags: u32) {
        self.exact
            .tlb
            .write(pid, va / PAGE_BYTES as u32, pa | flags);
        self.cpu.tlb.write(pid, va / PAGE_BYTES as u32, pa | flags);
    }

    // Write the same physical word to both machines, even on a cached page.
    fn write(&self, addr: u32, value: u32) {
        self.exact.memory.write_u32(addr, value);
        self.cpu.memory.write_u32(addr, value);
    }

    // Compare all architectural core state and the sequence of handler entries.
    fn burst(&mut self) -> u32 {
        let start = self.cpu.count;
        let pc = self.cpu.pc;
        self.fast.burst(&mut self.cpu);
        let ticks = self.cpu.count.wrapping_sub(start);
        assert!(
            (1..=BURST_TICKS).contains(&ticks),
            "burst at {pc:#010x} accounted for {ticks} ticks"
        );
        for _ in 0..ticks {
            self.exact.tick();
        }
        assert_eq!(
            self.cpu.pc, self.exact.pc,
            "next PC after burst at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.regfile, self.exact.regfile,
            "registers after burst at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.cregfile, self.exact.cregfile,
            "control registers after burst at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.tlb, self.exact.tlb,
            "resident entries and replacement order at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.handler_entries, self.exact.handler_entries,
            "fault and interrupt sequence at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.device_clock, self.exact.device_clock,
            "device countdowns at {pc:#010x}"
        );
        assert_eq!(
            self.cpu.pending_tlb_fault, self.exact.pending_tlb_fault,
            "deferred fault at {pc:#010x}"
        );
        assert_eq!(
            (self.cpu.asleep, self.cpu.sleep_armed, self.cpu.halted),
            (self.exact.asleep, self.exact.sleep_armed, self.exact.halted),
            "core mode at {pc:#010x}"
        );
        ticks
    }

    // Issue one instruction at a chosen PC. The privileged opcode after it
    // ends an ordinary burst even when executed from user mode.
    fn one(&mut self, va: u32, pa: u32, instr: u32) {
        self.pc(va);
        self.write(pa, instr);
        self.write(pa + 4, HALT);
        self.write(pa + 8, HALT);
        assert_eq!(
            self.burst(),
            1,
            "instruction {instr:#010x} at {va:#010x} must consume one tick"
        );
    }

    // Compare every word of an area the program could have modified.
    fn memory(&self, start: u32, bytes: usize) {
        for addr in (start..start + bytes as u32).step_by(4) {
            assert_eq!(
                self.cpu.memory.read_u32(addr),
                self.exact.memory.read_u32(addr),
                "physical word after differential execution at {addr:#010x}"
            );
        }
    }
}

// Deterministic operands with a reproducible mix of sign, carry and zero flags.
fn random(seed: &mut u32) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed
}

// Assemble a register-form ALU word directly from the documented fields.
fn alu_word(op: u32, dest: u32, lhs: u32, rhs: u32) -> u32 {
    (dest << 22) | (lhs << 17) | (op << 5) | rhs
}

// Encode absolute memory access. In the directed cases r2 holds the base and
// r3 holds the load destination or store source.
fn memory_word(opcode: u32, load: bool, indexing: u32, immediate: u32) -> u32 {
    (opcode << 27) | (3 << 22) | (2 << 17) | (u32::from(load) << 16) | (indexing << 14) | immediate
}

// Run long bursts in both modes with all register ALU ops, branches, cmov/set,
// plain-storage access and repeated overwrites of the same data.
#[test]
fn seeded_stream_matches_reference() {
    for psr in [0, 1] {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
        let mut pair = Pair::new(&memory);
        pair.creg(CREG_PSR, psr);
        pair.map(0, CODE, CODE, USER_RWX);
        pair.map(0, DATA, DATA, USER_RWX);
        let mut seed = 0xa238_140c;
        for reg in 1..32 {
            pair.reg(reg, random(&mut seed));
        }
        pair.reg(2, DATA);
        pair.reg(4, 0x8000_0000);
        pair.reg(5, u32::MAX);
        pair.creg(CREG_KSP, 0xabcd_9876);
        // Guaranteed signed overflow and zero-divisor cases, including writes
        // to r0 and to r31 in both modes.
        let mut code = vec![
            alu_word(OP_DIV, 31, 4, 5),
            alu_word(OP_MODU, 0, 5, 0),
            alu_word(OP_MUL, 31, 31, 31),
        ];
        for op in 0..32 {
            let bits = random(&mut seed);
            code.push(alu_word(
                op,
                8 + (bits & 15),
                8 + ((bits >> 4) & 15),
                (bits >> 8) & 31,
            ));
            code.push(
                (OPC_ALU_IMM << 27) | (3 << 22) | (31 << 17) | (OP_SUBB << 12) | (bits & 0xFFF),
            );
            let cond = op % 19;
            code.push((OPC_BRANCH_IMM << 27) | (cond << 22) | 1);
            code.push(alu_word(OP_ADD, 31, 31, 3));
            let cond = op % 18 + 1;
            let set = ((op & 1) != 0).then_some(COND_MOVE_SET_BIT).unwrap_or(0);
            code.push((OPC_COND_MOVE << 27) | (cond << 22) | set | (3 << 5) | 31);
            let opcode = OPC_MEM_WORD_ABS + (op % 3) * 3;
            let disp = bits & 0xFC;
            code.push(memory_word(opcode, false, 0, disp));
            code.push(memory_word(opcode, true, 0, disp));
        }
        code.push(HALT);
        for (i, instr) in code.into_iter().enumerate() {
            pair.write(CODE + i as u32 * 4, instr);
        }
        assert!(
            pair.burst() > 100,
            "the seeded stream must exercise a multi-instruction burst"
        );
        pair.burst();
        pair.memory(DATA, PAGE_BYTES);
        assert_eq!(
            pair.cpu.regfile[0], 0,
            "ALU and conditional writes to r0 are ignored"
        );
    }
}

// Cover every ALU encoding, including reserved immediate operations. The
// first result may feed carry to the next instruction or reach a handler.
#[test]
fn alu_encodings_and_flag_consumers_match_reference() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, CODE, CODE, USER_RWX);
    let mut seed = 0xe203_581d;
    for psr in [0, 1] {
        for flags in 0..=ALU_FLAGS {
            for op in 0..32 {
                let bits = random(&mut seed);
                let dest = if bits & 1 == 0 { 0 } else { 31 };
                let reg = alu_word(op, dest, 31, 3);
                let imm =
                    (OPC_ALU_IMM << 27) | (dest << 22) | (31 << 17) | (op << 12) | (bits & 0xfff);
                for word in [reg, imm] {
                    pair.creg(CREG_PSR, psr);
                    pair.creg(CREG_FLG, 0xface_0000 | flags);
                    pair.reg(31, random(&mut seed));
                    pair.creg(CREG_KSP, random(&mut seed));
                    pair.reg(3, random(&mut seed));
                    pair.one(CODE, CODE, word);
                }
                // Chain two register operations without a burst boundary.
                // Check the last result through both set and the saved FLG.
                pair.creg(CREG_PSR, psr);
                pair.creg(CREG_FLG, 0xface_0000 | flags);
                let next = random(&mut seed) & 31;
                let cond = random(&mut seed) % LAST_BRANCH_CONDITION + 1;
                pair.pc(CODE);
                pair.write(CODE, reg);
                pair.write(CODE + 4, alu_word(next, 3, 31, 3));
                pair.write(
                    CODE + 8,
                    (OPC_COND_MOVE << 27) | (cond << 22) | COND_MOVE_SET_BIT | (31 << 5),
                );
                pair.write(CODE + 12, HALT);
                assert_eq!(
                    pair.burst(),
                    3,
                    "both ALU results and set must issue together"
                );
            }
        }
    }
}

// Random user operands include reserved instructions and faults. Only the
// code page is mapped, without write permission, so random stores cannot
// overwrite the stop instructions. Keep taken branches on those stops too.
#[test]
fn every_major_opcode_matches_reference_in_user_mode() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX & !2);
    let mut seed = 0x371c_ae82;
    for flags in 0..=ALU_FLAGS {
        for opcode in 0..32 {
            pair.creg(CREG_PSR, 0);
            pair.creg(CREG_FLG, flags);
            for reg in 1..32 {
                pair.reg(reg, random(&mut seed));
            }
            let bits = random(&mut seed);
            let operands = match opcode {
                OPC_BRANCH_IMM => ((bits % 19) << 22) | 1,
                OPC_BRANCH_ABS_REG | OPC_BRANCH_REL_REG => {
                    let target = if opcode == OPC_BRANCH_ABS_REG {
                        VIRTUAL_CODE + 8
                    } else {
                        4
                    };
                    pair.reg(31, target);
                    ((bits % 19) << 22) | (31 << 5) | 31
                }
                _ => bits & 0x07ff_ffff,
            };
            pair.one(VIRTUAL_CODE, CODE, (opcode << 27) | operands);
        }
    }
}

// The immediate form has no base register. The other two use r31 so that
// confusing the user stack pointer with KSP changes the accessed page.
#[test]
fn all_addressing_modes_match_reference() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, CODE, CODE, USER_RWX);
    pair.map(0, DATA, DATA, USER_RWX);
    let mut seed = 0x813a_a141;
    for psr in [0, 1] {
        pair.creg(CREG_PSR, psr);
        for opcode in OPC_MEM_WORD_ABS..=OPC_MEM_BYTE_IMM {
            for y in 0..4 {
                for load in [0, 1] {
                    let offset = random(&mut seed) & 0xff;
                    let disp = DATA - (CODE + 4) + offset;
                    let (base, fields) = match (opcode - OPC_MEM_WORD_ABS) % 3 {
                        0 => (DATA, (31 << 17) | (load << 16) | (y << 14) | offset),
                        1 => (DATA - (CODE + 4), (31 << 17) | (load << 16) | offset),
                        _ => (0, (load << 21) | disp),
                    };
                    pair.reg(31, if psr == 0 { base } else { 0 });
                    pair.creg(CREG_KSP, if psr == 0 { 0 } else { base });
                    pair.reg(3, random(&mut seed));
                    pair.one(CODE, CODE, (opcode << 27) | (3 << 22) | fields);
                    pair.memory(DATA, 256);
                }
            }
        }
    }
}

// A negative offset with the largest shift, and the base register as the data:
// the store takes the old base, and only then is it incremented.
#[test]
fn shifted_offset_with_base_as_data() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
    pair.creg(CREG_PSR, 0);
    pair.reg(31, VIRTUAL_DATA + 8);
    let minus_one_shifted_by_three = (3 << 12) | 0xfff;
    pair.one(
        VIRTUAL_CODE,
        CODE,
        (OPC_MEM_WORD_ABS << 27) | (31 << 22) | (31 << 17) | (2 << 14) | minus_one_shifted_by_three,
    );
    assert_eq!(pair.cpu.regfile[31], VIRTUAL_DATA);
    assert_eq!(memory.read_u32(DATA + 8), VIRTUAL_DATA + 8);
}

// Directed accesses exercise both permission caches and check that a fault
// prevents base writeback, including a pre-increment across a page boundary.
#[test]
fn page_end_accesses_match_reference() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
    pair.reg(2, VIRTUAL_DATA + PAGE_BYTES as u32 - 4);
    pair.reg(3, 0x1234_5678);
    pair.one(CODE, CODE, memory_word(OPC_MEM_WORD_ABS, false, 2, 4));
    assert_eq!(
        pair.cpu.regfile[2],
        VIRTUAL_DATA + PAGE_BYTES as u32,
        "post-increment commits the old-page store"
    );
    pair.reg(2, VIRTUAL_DATA + PAGE_BYTES as u32 - 4);
    pair.one(CODE, CODE, memory_word(OPC_MEM_WORD_ABS, true, 1, 4));
    assert_eq!(
        pair.cpu.regfile[2],
        VIRTUAL_DATA + PAGE_BYTES as u32 - 4,
        "pre-increment rolls back on a TLB miss"
    );
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 0,
        "the next page has no entry"
    );
    pair.reg(2, VIRTUAL_DATA + PAGE_BYTES as u32 - 1);
    pair.one(CODE, CODE, memory_word(OPC_MEM_BYTE_ABS, false, 0, 0));
    pair.one(CODE, CODE, memory_word(OPC_MEM_HALF_ABS, true, 0, 0));
    pair.reg(2, VIRTUAL_DATA + PAGE_BYTES as u32 - 4);
    pair.one(
        CODE,
        CODE,
        (OPC_FETCH_ADD_ABS << 27) | (31 << 22) | (3 << 17) | (2 << 12),
    );
    pair.one(CODE, CODE, (OPC_SWAP_ABS << 27) | (3 << 17) | (2 << 12));
    pair.memory(DATA, PAGE_BYTES);
    assert_eq!(
        pair.cpu.regfile[0], 0,
        "atomic results addressed to r0 are discarded"
    );
}

// Warm each cached permission, then use guest TLB instructions to remove or
// replace the mapping. Insertion at capacity must evict the cached page.
#[test]
fn maintenance_drops_cached_translations() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    for vpn in 0..super::super::tlb::TLB_ENTRIES as u32 - 2 {
        pair.map(0, 0x9000_0000 + vpn * PAGE_BYTES as u32, DATA, USER_RWX);
    }
    pair.reg(2, VIRTUAL_DATA);
    pair.reg(3, 0x1234_5678);
    let store = memory_word(OPC_MEM_WORD_ABS, false, 0, 0);
    let load = memory_word(OPC_MEM_WORD_ABS, true, 0, 0);
    pair.one(VIRTUAL_CODE, CODE, store);
    pair.one(VIRTUAL_CODE, CODE, load);
    pair.reg(1, DATA | USER_RWX);
    pair.reg(2, 0x9001_0000);
    pair.one(CODE, CODE, TLB_WRITE);
    pair.reg(2, VIRTUAL_DATA);
    pair.one(VIRTUAL_CODE, CODE, load);
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 0,
        "eviction raises a true miss"
    );
    pair.reg(1, DATA | (USER_RWX & !2));
    pair.one(CODE, CODE, TLB_WRITE);
    pair.one(CODE, CODE, store);
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 2,
        "the replacement is read-only"
    );
    pair.one(CODE, CODE, load);
    pair.one(CODE, CODE, TLB_INVALIDATE);
    pair.one(CODE, CODE, load);
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 0,
        "tlbi removes the private mapping"
    );
    pair.reg(1, DATA | (USER_RWX & !1));
    pair.one(CODE, CODE, TLB_WRITE);
    pair.one(CODE, CODE, load);
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 1,
        "write permission does not imply read permission"
    );
    pair.reg(2, VIRTUAL_CODE);
    pair.reg(1, CODE | (USER_RWX & !4));
    pair.one(CODE, CODE, TLB_WRITE);
    pair.one(VIRTUAL_CODE, CODE, alu_word(OP_ADD, 0, 0, 0));
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 4,
        "a mapped code page still needs execute permission"
    );
    pair.reg(1, CODE | USER_RWX);
    pair.one(CODE, CODE, TLB_WRITE);
    pair.one(VIRTUAL_CODE, CODE, alu_word(OP_ADD, 0, 0, 0));
    pair.one(CODE, CODE, TLB_CLEAR);
    pair.one(VIRTUAL_CODE, CODE, alu_word(OP_ADD, 3, 3, 3));
    assert_eq!(
        pair.cpu.pc, HANDLER,
        "tlbc also removes a cached code translation"
    );
}

// Interrupt a user loop and install a private page over its global one.
// A private read can coexist with a global write to the same virtual word.
#[test]
fn refill_changes_permissions_in_the_suspended_mode() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    let other = DATA + PAGE_BYTES as u32;
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.map(0, VIRTUAL_DATA, DATA, USER_RWX | 0x10);
    pair.creg(CREG_PSR, 0);
    pair.reg(2, VIRTUAL_DATA);
    pair.write(DATA, 7);
    pair.write(other, 19);
    pair.write(CODE, memory_word(OPC_MEM_WORD_ABS, true, 0, 0));
    pair.write(CODE + 4, memory_word(OPC_MEM_WORD_ABS, false, 0, 0));
    pair.write(CODE + 8, (OPC_BRANCH_IMM << 27) | 0x3f_fffd);
    pair.pc(VIRTUAL_CODE);
    assert_eq!(pair.burst(), BURST_TICKS, "warm both data permissions");
    assert_eq!(pair.cpu.regfile[3], 7);
    pair.creg(CREG_IMR, IMR_GLOBAL_ENABLE | TIMER_INTERRUPT_BIT);
    pair.creg(CREG_ISR, TIMER_INTERRUPT_BIT);
    pair.reg(1, other | (USER_RWX & !2));
    pair.write(HANDLER, TLB_WRITE);
    pair.write(HANDLER + 4, RFE);
    pair.burst();
    pair.creg(CREG_ISR, 0);
    pair.burst();
    assert_eq!(pair.burst(), BURST_TICKS, "resume the interrupted loop");
    assert_eq!(pair.cpu.regfile[3], 19, "reads now use the private mapping");
    assert_eq!(memory.read_u32(DATA), 19, "writes still reach the global page");
    pair.memory(DATA, PAGE_BYTES * 2);
}

// A handler that takes a permission from the user it has interrupted must also
// reach what is cached for that mode: after rfe the same access faults.
#[test]
fn revoked_permissions_reach_the_suspended_user() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    let store = memory_word(OPC_MEM_WORD_ABS, false, 0, 0);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
    pair.creg(CREG_PSR, 0);
    pair.reg(2, VIRTUAL_DATA);
    pair.reg(3, 42);
    pair.one(VIRTUAL_CODE, CODE, store);
    pair.one(VIRTUAL_CODE, CODE, OPC_TRAP << 27);
    pair.reg(1, DATA | (USER_RWX & !2));
    pair.one(HANDLER, HANDLER, TLB_WRITE);
    pair.one(HANDLER, HANDLER, RFE);
    pair.reg(3, 73);
    // The burst runs on into the handler, and has to end there.
    pair.write(HANDLER, HALT);
    pair.one(VIRTUAL_CODE + 4, CODE + 4, store);
    assert_eq!(pair.cpu.cregfile[CREG_TLBF], 2, "the page is read-only now");
    assert_eq!(memory.read_u32(DATA), 42, "the faulting store wrote nothing");
    pair.reg(1, CODE | (USER_RWX & !4));
    pair.reg(2, VIRTUAL_CODE);
    pair.one(HANDLER, HANDLER, TLB_WRITE);
    pair.one(HANDLER, HANDLER, RFE);
    pair.write(HANDLER, HALT);
    pair.one(VIRTUAL_CODE + 4, CODE + 4, alu_word(OP_ADD, 0, 0, 0));
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 4,
        "the code page is no longer executable"
    );
}

// The same for an eviction and for another PID. The code page is global, or
// its own miss would hide the one of the data page.
#[test]
fn eviction_and_pid_reach_the_suspended_user() {
    for new_pid in [false, true] {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
        let mut pair = Pair::new(&memory);
        let load = memory_word(OPC_MEM_WORD_ABS, true, 0, 0);
        pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
        pair.map(0, VIRTUAL_CODE, CODE, USER_RWX | 0x10);
        for vpn in 0..super::super::tlb::TLB_ENTRIES as u32 - 2 {
            pair.map(0, 0x9000_0000 + vpn * PAGE_BYTES as u32, DATA, USER_RWX);
        }
        pair.creg(CREG_PSR, 0);
        pair.reg(2, VIRTUAL_DATA);
        pair.one(VIRTUAL_CODE, CODE, load);
        pair.one(VIRTUAL_CODE, CODE, OPC_TRAP << 27);
        if new_pid {
            pair.reg(1, 17);
            pair.one(HANDLER, HANDLER, PRIV | (1 << 12) | (1 << 22) | (1 << 17));
        } else {
            pair.reg(1, DATA | USER_RWX);
            pair.reg(2, 0xa000_0000);
            pair.one(HANDLER, HANDLER, TLB_WRITE);
        }
        pair.one(HANDLER, HANDLER, RFE);
        pair.reg(2, VIRTUAL_DATA);
        pair.write(HANDLER, HALT);
        pair.one(VIRTUAL_CODE + 4, CODE + 4, load);
        assert_eq!(
            (pair.cpu.cregfile[CREG_TLBF], pair.cpu.pc),
            (0, HANDLER),
            "the data page misses, new PID: {new_pid}"
        );
    }
}

// What is not touched stays: neither a trip through a handler nor a refill of
// another page may cost the user its translations. That is what the cache is
// for, and no comparison with the reference would notice its loss.
#[test]
fn unrelated_refill_keeps_translations() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.creg(CREG_PSR, 0);
    pair.one(VIRTUAL_CODE, CODE, OPC_TRAP << 27);
    pair.reg(1, DATA | USER_RWX);
    pair.reg(2, VIRTUAL_CODE + 0x10000);
    pair.one(HANDLER, HANDLER, TLB_WRITE);
    pair.one(HANDLER, HANDLER, RFE);
    assert!(
        pair.fast
            .user
            .code
            .iter()
            .flatten()
            .any(|page| page.base == VIRTUAL_CODE),
        "the user's code page is still cached"
    );
}

// Catch stale PID and mode permissions alongside synchronous fault ordering.
#[test]
fn privilege_and_fault_sequence_matches_reference() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.map(0, VIRTUAL_DATA, DATA, 0b00111);
    pair.reg(2, VIRTUAL_DATA);
    pair.one(
        VIRTUAL_CODE,
        CODE,
        memory_word(OPC_MEM_WORD_ABS, true, 0, 0),
    );
    pair.reg(1, 17);
    pair.one(CODE, CODE, PRIV | (1 << 12) | (1 << 22) | (1 << 17));
    pair.one(VIRTUAL_CODE, CODE, alu_word(OP_ADD, 0, 0, 0));
    pair.reg(1, 0);
    pair.one(CODE, CODE, PRIV | (1 << 12) | (1 << 22) | (1 << 17));
    pair.one(
        VIRTUAL_CODE,
        CODE,
        memory_word(OPC_MEM_WORD_ABS, true, 0, 0),
    );
    pair.creg(CREG_PSR, 1);
    pair.creg(CREG_EPC, VIRTUAL_CODE);
    pair.one(CODE, CODE, RFE);
    pair.one(
        VIRTUAL_CODE,
        CODE,
        memory_word(OPC_MEM_WORD_ABS, true, 0, 0),
    );
    assert_eq!(
        pair.cpu.cregfile[CREG_TLBF], 8,
        "kernel-only data is inaccessible in user mode"
    );
    pair.one(HANDLER, HANDLER, RFE);
    pair.one(VIRTUAL_CODE, CODE, HALT);
    pair.one(HANDLER, HANDLER, RFE);
    pair.one(VIRTUAL_CODE, CODE, 24 << 27);
    pair.one(HANDLER, HANDLER, RFE);
    pair.one(VIRTUAL_CODE, CODE, (OPC_ALU_IMM << 27) | (OP_DIV << 12));
    pair.one(HANDLER, HANDLER, RFE);
    pair.one(VIRTUAL_CODE, CODE, OPC_TRAP << 27);
    pair.one(HANDLER, HANDLER, RFE);
    pair.one(VIRTUAL_CODE + 5, CODE + 4, 0);
    let vectors: Vec<_> = pair
        .cpu
        .handler_entries
        .iter()
        .map(|&(vector, _)| vector)
        .collect();
    assert_eq!(
        vectors,
        [
            VEC_TLB_MISS,
            VEC_TLB_MISS,
            VEC_PRIVILEGE,
            VEC_INVALID_INSTR,
            VEC_INVALID_INSTR,
            VEC_TRAP,
            VEC_MISALIGNED_PC
        ]
    );
}

// Stores to executable RAM are visible to the very next fetch in a burst.
#[test]
fn self_modified_code_is_fetched_again() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.reg(2, CODE + 4);
    pair.reg(3, alu_word(OP_ADD, 3, 2, 2));
    pair.write(CODE, memory_word(OPC_MEM_WORD_ABS, false, 0, 0));
    pair.write(CODE + 4, alu_word(OP_ADD, 3, 0, 0));
    pair.write(CODE + 8, HALT);
    assert_eq!(
        pair.burst(),
        2,
        "the store and updated instruction run in one burst"
    );
    assert_eq!(
        pair.cpu.regfile[3],
        (CODE + 4) * 2,
        "the new instruction ran"
    );
    pair.memory(CODE, 12);
}

// Keep the reader's translation warm while another core patches the low
// byte of its instruction. Joining orders the SeqCst store before refetch.
// A DMA beat then replaces the whole word via the physical range API.
#[test]
fn code_changes_from_another_core_and_dma_are_visible() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    let add = (OPC_ALU_IMM << 27) | (1 << 22) | (OP_ADD << 12);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.creg(CREG_PSR, 0);
    pair.one(VIRTUAL_CODE, CODE, add | 1);
    thread::scope(|scope| {
        scope.spawn(|| {
            let mut writer =
                Emulator::from_shared(Arc::clone(&memory), InterruptController::new(2, false), 1);
            writer.asleep = false;
            writer.pc = DATA;
            writer.regfile[2] = CODE;
            writer.regfile[3] = 2;
            memory.write_u32(DATA, memory_word(OPC_MEM_BYTE_ABS, false, 0, 0));
            memory.write_u32(DATA + 4, HALT);
            FastCore::new(&memory).burst(&mut writer);
            assert_eq!(writer.pc, DATA + 4, "the other core issued the byte store");
        });
    });
    pair.exact.memory.write(CODE, 2);
    pair.pc(VIRTUAL_CODE);
    pair.burst();
    assert_eq!(
        pair.cpu.regfile[1], 2,
        "the user alias sees the kernel store"
    );
    memory.write_phys_range(CODE, &(add | 3).to_le_bytes());
    pair.exact.memory.write_u32(CODE, add | 3);
    pair.pc(VIRTUAL_CODE);
    pair.burst();
    assert_eq!(pair.cpu.regfile[1], 3, "fetch sees a completed DMA beat");
}

// A loop across two pages stays in one burst. Leaving for a page that cannot
// be executed leads into the handler of the fault, still in the same burst.
#[test]
fn burst_follows_jumps_between_pages() {
    const PAGE: u32 = PAGE_BYTES as u32;
    const BACK: u32 = 0x3F_FFFF;
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    let count = (OPC_ALU_IMM << 27) | (1 << 22) | (1 << 17) | (OP_ADD << 12) | 1;
    let jump = |words: u32| (OPC_BRANCH_IMM << 27) | (words & BACK);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.map(0, VIRTUAL_CODE + PAGE, CODE + PAGE, USER_RWX);
    pair.map(0, VIRTUAL_CODE + 2 * PAGE, CODE, USER_RWX & !4);
    pair.reg(1, 0);
    // Offsets count words from the instruction after the branch.
    pair.write(CODE, count);
    pair.write(CODE + 4, jump(PAGE / 4 - 2));
    pair.write(CODE + PAGE, count);
    pair.write(CODE + PAGE + 4, jump((PAGE / 4 + 2).wrapping_neg()));
    pair.pc(VIRTUAL_CODE);
    assert_eq!(
        pair.burst(),
        BURST_TICKS,
        "a jump to another mapped page does not end the burst"
    );
    assert_eq!(
        pair.cpu.regfile[1],
        BURST_TICKS / 2,
        "every other instruction counts"
    );
    for (pages, fault) in [(1, 4), (3, 0)] {
        // From the second page to one without execute permission, and to one
        // that is not mapped.
        pair.write(CODE + PAGE + 4, jump(pages * PAGE / 4 - 2));
        pair.pc(VIRTUAL_CODE);
        assert_eq!(pair.burst(), 5, "four instructions and the fault");
        assert_eq!(pair.cpu.pc, HANDLER, "the fetch from the next page faults");
        assert_eq!(pair.cpu.cregfile[CREG_TLBF], fault);
    }
}

// A user loop that touches a new page with every load, and a handler that maps
// whatever is missing. The code page is private like the data pages, so the
// refills push it out again and again. None of that may end a burst. (One that
// happens to begin at a privileged instruction is a single tick, as always.)
#[test]
fn refills_do_not_end_a_burst() {
    const TOP_BIT: u32 = 0x8000_0000;
    const PAGE: u32 = PAGE_BYTES as u32;
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    for (i, word) in [
        memory_word(OPC_MEM_WORD_ABS, true, 0, 0),
        memory_word(OPC_MEM_WORD_ABS, false, 0, 4),
        alu_word(OP_ADD, 2, 2, 5),
        (OPC_BRANCH_IMM << 27) | (0u32.wrapping_sub(4) & 0x3F_FFFF),
    ]
    .into_iter()
    .enumerate()
    {
        pair.write(CODE + 4 * i as u32, word);
    }
    // Virtual page = physical page with the top bit set; r1 becomes the entry.
    for (i, word) in [
        READ_TLBA,
        alu_word(OP_LSL, 6, 6, 7),
        alu_word(OP_XOR, 1, 6, 8),
        alu_word(OP_OR, 1, 1, 9),
        PRIV | (1 << 10) | (1 << 22) | (6 << 17),
        RFE,
    ]
    .into_iter()
    .enumerate()
    {
        pair.write(HANDLER + 4 * i as u32, word);
    }
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    pair.reg(2, VIRTUAL_DATA);
    pair.reg(5, PAGE);
    pair.reg(7, 12);
    pair.reg(8, TOP_BIT);
    pair.reg(9, USER_RWX);
    pair.creg(CREG_PSR, 0);
    pair.pc(VIRTUAL_CODE);
    // Few enough to be done before the first audio sample is due.
    let ticks: Vec<_> = (0..7).map(|_| pair.burst()).collect();
    assert!(
        ticks.iter().all(|&n| n == BURST_TICKS || n == 1),
        "neither miss, refill nor rfe ends a burst: {ticks:?}"
    );
    assert!(ticks.iter().sum::<u32>() > 4 * BURST_TICKS, "{ticks:?}");
    let loads = (pair.cpu.regfile[2] - VIRTUAL_DATA) / PAGE;
    let misses = pair.cpu.handler_entries.len() as u32;
    assert!(loads > 200, "a new page with every load: {loads}");
    assert!(misses > loads + 10, "the code page is pushed out, too: {misses} for {loads} loads");
    pair.memory(DATA, 128 * PAGE_BYTES);
}

// What was cached must be gone in the same burst: after an instruction that
// drops the mapping, one that clears all of them, and one that replaces it.
#[test]
fn maintenance_inside_a_burst_reaches_the_next_access() {
    for (change, ticks) in [(TLB_INVALIDATE, 4), (TLB_CLEAR, 4), (TLB_WRITE, 4)] {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
        let mut pair = Pair::new(&memory);
        let load = |to: u32| (memory_word(OPC_MEM_WORD_ABS, true, 0, 0) & !(3 << 22)) | (to << 22);
        pair.write(DATA, 0x1111);
        pair.write(DATA + PAGE_BYTES as u32, 0x2222);
        pair.map(0, VIRTUAL_DATA, DATA, USER_RWX);
        pair.reg(1, (DATA + PAGE_BYTES as u32) | USER_RWX);
        pair.reg(2, VIRTUAL_DATA);
        for (i, word) in [alu_word(OP_ADD, 0, 0, 0), load(3), change, load(4), HALT].into_iter().enumerate() {
            pair.write(CODE + 4 * i as u32, word);
        }
        assert_eq!(pair.burst(), ticks, "{change:#010x} does not end the burst");
        let (seen, missed) = (pair.cpu.regfile[4], pair.cpu.pc == HANDLER);
        assert_eq!(pair.cpu.regfile[3], 0x1111);
        if change == TLB_WRITE {
            assert_eq!((seen, missed), (0x2222, false), "the new page is read at once");
        } else {
            assert_eq!((seen, missed), (0, true), "the second load misses");
        }
    }
}

// An interrupt that was latched while the handler ran is due as soon as rfe
// enables interrupts: not one user instruction may come first.
#[test]
fn latched_interrupt_comes_right_after_rfe() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.map(0, VIRTUAL_CODE, CODE, USER_RWX);
    for word in 0..8 {
        pair.write(CODE + 4 * word, alu_word(OP_ADD, 4, 4, 5));
    }
    pair.write(HANDLER, alu_word(OP_ADD, 0, 0, 0));
    pair.write(HANDLER + 4, RFE);
    pair.write(VEC_INTERRUPT_BASE * 4, HANDLER + 0x100);
    pair.write(HANDLER + 0x100, HALT);
    pair.reg(5, 1);
    pair.creg(CREG_EPC, VIRTUAL_CODE);
    pair.creg(CREG_ISR, TIMER_INTERRUPT_BIT);
    pair.creg(CREG_IMR, TIMER_INTERRUPT_BIT);
    pair.pc(HANDLER);
    assert_eq!(pair.burst(), 2, "the burst ends with rfe");
    pair.burst();
    assert_eq!(pair.cpu.handler_entries, [(VEC_INTERRUPT_BASE, VIRTUAL_CODE)]);
    assert_eq!(pair.cpu.regfile[4], 0, "no user instruction ran before it");
}

// Reading a control register is an ordinary instruction to a burst. The other
// forms of crmv, an undefined register and a reserved form of rfe are not.
#[test]
fn control_register_reads_stay_in_the_burst() {
    let crmv = |sub: u32, a: u32, b: u32| PRIV | (1 << 12) | (sub << 10) | (a << 22) | (b << 17);
    let nop = alu_word(OP_ADD, 0, 0, 0);
    for (word, ticks) in [
        (crmv(1, 4, CREG_TLB as u32), 3),
        (crmv(1, 0, CREG_ISR as u32), 3),
        (crmv(1, 4, 10), 1),
        (crmv(0, CREG_EFG as u32, 4), 1),
        (RFE | (1 << 11), 2),
    ] {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
        let mut pair = Pair::new(&memory);
        pair.creg(CREG_TLB, 0x1234_5678);
        pair.creg(CREG_ISR, 0x80);
        for (i, word) in [nop, word, nop, HALT].into_iter().enumerate() {
            pair.write(CODE + 4 * i as u32, word);
        }
        assert_eq!(pair.burst(), ticks, "{word:#010x}");
        pair.burst();
    }
}

// The write must wait whichever core is in a burst, not only the writer's own.
#[test]
fn timing_write_waits_for_every_core() {
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    for core in 0..crate::emulator::MAX_CORES as u32 {
        let burst = memory.hold_timing_writes(core);
        let (done, written) = mpsc::channel();
        let writer = {
            let memory = Arc::clone(&memory);
            thread::spawn(move || {
                memory.write_u32(PIT_START, core + 1);
                done.send(()).unwrap();
            })
        };
        assert!(
            written.recv_timeout(Duration::from_millis(20)).is_err(),
            "a reload was written during a burst of core {core}"
        );
        assert_eq!(memory.pit_reload(), core, "the old reload is still in force");
        drop(burst);
        writer.join().unwrap();
        assert_eq!(memory.pit_reload(), core + 1);
    }
}

// Timer delivery and divider changes stay on the same tick as in the reference.
#[test]
fn tick_counted_pit_and_divider_match_reference() {
    const CLOCK_DIVIDER: u32 = 0x7FE_5B4C;
    let memory = Arc::new(Memory::new(HashMap::new(), false, 3));
    let mut pair = Pair::new(&memory);
    pair.write(
        CODE,
        (OPC_ALU_IMM << 27) | (1 << 22) | (1 << 17) | (OP_ADD << 12) | 1,
    );
    pair.write(CODE + 4, (OPC_BRANCH_IMM << 27) | 0x3F_FFFE);
    pair.write(HANDLER, PRIV | (5 << 12));
    pair.write(HANDLER + 4, RFE);
    pair.creg(CREG_IMR, IMR_GLOBAL_ENABLE | 1);
    pair.write(PIT_START, 11);
    for i in 0..40 {
        if i == 9 {
            pair.write(PIT_START, 7);
        }
        if i == 19 {
            pair.write(CLOCK_DIVIDER, 3);
        }
        if i == 30 {
            pair.write(CLOCK_DIVIDER, 0);
        }
        pair.burst();
    }
    assert!(
        pair.cpu.handler_entries.len() >= 5,
        "the PIT must expire repeatedly through the burst path"
    );
}

// Inject the clock readings so the test covers nanosecond periods, mid-period
// reloads and overruns without depending on the host scheduling a thread.
#[test]
fn realtime_pit_preserves_phase_and_drops_late_edges() {
    let start = Instant::now();
    let at = |ns| start + Duration::from_nanos(ns);
    let mut pit = RealTimePit::default();

    assert!(
        pit.advance(5, at(0)),
        "an idle PIT starts at the next check"
    );
    assert_eq!(pit.deadline, Some(at(50)), "five 100 MHz cycles take 50 ns");
    assert!(
        !pit.advance(9, at(20)),
        "a new reload cannot move an active deadline"
    );
    assert!(pit.advance(9, at(55)), "the active period expires at 50 ns");
    assert_eq!(
        pit.deadline,
        Some(at(140)),
        "a short delay preserves phase and uses the new reload"
    );
    assert!(
        pit.advance(9, at(500)),
        "a delayed poll still emits one interrupt"
    );
    assert_eq!(
        pit.deadline,
        Some(at(590)),
        "a missed period starts a new period from now"
    );
    assert!(
        !pit.advance(9, at(500)),
        "there is no backlog of interrupts"
    );
    assert!(
        !pit.advance(0, at(540)),
        "writing zero mid-period does not generate an edge"
    );
    assert!(
        !pit.advance(0, at(590)),
        "zero suppresses the next edge and stops the timer"
    );
    assert_eq!(pit.deadline, None);
    assert!(
        pit.advance(1, at(700)),
        "a nonzero reload restarts the timer"
    );
    assert_eq!(
        pit.deadline,
        Some(at(710)),
        "a period of one uses one clock cycle"
    );
}

// Start a guest in mode sleep before publishing its first wake event. The
// caller and the sleeping core deliberately race through the park boundary.
fn check_sleep_wake(
    interrupt: u32,
    sleeps: u32,
    publish: impl FnOnce(&Memory, &InterruptController),
) {
    let wakes = Arc::new(WakeCores::new(1));
    let mut memory = Memory::new(HashMap::new(), false, 3);
    memory.set_wakes(Some(Arc::clone(&wakes)));
    let memory = Arc::new(memory);
    let interrupts = InterruptController::with_wakes(1, false, Some(Arc::clone(&wakes)));
    let mut cpu = Emulator::from_shared(Arc::clone(&memory), Arc::clone(&interrupts), 0);
    let line = interrupt.trailing_zeros();
    let vector = VEC_INTERRUPT_BASE + line;
    memory.write_u32(vector * 4, HANDLER);
    memory.write_u32(HANDLER, PRIV | (5 << 12) | line);
    memory.write_u32(HANDLER + 4, RFE);
    for i in 0..sleeps {
        memory.write_u32(CODE + i * 4, SLEEP);
    }
    memory.write_u32(CODE + sleeps * 4, HALT);
    cpu.pc = CODE;
    cpu.cregfile[CREG_IMR] = IMR_GLOBAL_ENABLE | interrupt;

    let stop = Arc::new(AtomicBool::new(false));
    let (ready, started) = mpsc::channel();
    let (done, stopped) = mpsc::channel();
    let (worker_memory, worker_wakes, worker_stop) =
        (Arc::clone(&memory), Arc::clone(&wakes), Arc::clone(&stop));
    let worker = thread::spawn(move || {
        FastCore::new(&worker_memory).burst(&mut cpu);
        assert!(
            cpu.asleep,
            "the guest must enter mode sleep before the wakeup"
        );
        ready.send(()).unwrap();
        run(&mut cpu, &worker_stop, Some(&worker_wakes));
        done.send((cpu.halted, cpu.handler_entries)).unwrap();
    });
    let timeout = Duration::from_secs(5);
    let entered = started.recv_timeout(timeout);
    if entered.is_ok() {
        publish(&memory, &interrupts);
    }
    let result = stopped.recv_timeout(timeout);
    stop.store(true, SeqCst);
    wakes.notify_all();
    worker.join().unwrap();
    entered.expect("the core must enter guest sleep");
    let (halted, entries) = result.expect("the core must wake and halt");
    assert!(halted, "a missed wake would keep the guest asleep");
    for i in 1..=sleeps {
        assert!(
            entries.contains(&(vector, CODE + i * 4)),
            "interrupt must resume after sleep {i}"
        );
    }
}

// Interrupt publication wakes the target even if it is about to park.
#[test]
fn sleeping_core_wakes_for_ipi() {
    check_sleep_wake(IPI_INTERRUPT_BIT, 1, |_, controller| controller.send_ipi(0));
}

// Programming a stopped PIT wakes core 0 for the first edge. The second
// sleep wakes on the next PIT deadline without another device write.
#[test]
fn sleeping_core_wakes_for_pit_deadline() {
    check_sleep_wake(TIMER_INTERRUPT_BIT, 2, |memory, _| {
        memory.write_u32(PIT_START, 300_000)
    });
}

// Core 0 must leave room for every beat of an active DMA, even in a tight
// ordinary instruction loop that would otherwise take a full burst.
#[test]
fn sd_dma_beats_and_completion_match_reference() {
    const SD0_MEM_ADDR: u32 = 0x7FE_5810;
    const SD0_LEN: u32 = 0x7FE_5818;
    const SD0_CTRL: u32 = 0x7FE_581C;
    const SD0_STATUS: u32 = 0x7FE_5820;
    const BLOCK_BYTES: usize = 512;
    const TICKS_PER_BEAT: u32 = 3;
    let memory = Arc::new(Memory::new(HashMap::new(), false, TICKS_PER_BEAT));
    let mut pair = Pair::new(&memory);
    let image = [0x9b; BLOCK_BYTES];
    for cpu in [&pair.cpu, &pair.exact] {
        cpu.memory.load_sd_image(SdSlot::Sd0, &image);
    }
    pair.write(CODE, (OPC_BRANCH_IMM << 27) | 0x3F_FFFF);
    pair.write(SD0_CTRL, 8);
    for _ in 0..64 {
        if pair.cpu.memory.read_u32(SD0_STATUS) & 1 == 0 {
            break;
        }
        pair.burst();
    }
    assert_eq!(
        pair.cpu.memory.read_u32(SD0_STATUS),
        2,
        "initialization must finish before starting DMA"
    );
    pair.write(SD0_MEM_ADDR, DATA);
    pair.write(SD0_LEN, 1);
    pair.write(SD0_CTRL, 1 | 4);
    // The first beat runs on the first tick after START. The divisor spaces
    // each subsequent beat by three ticks, including the final beat.
    for _ in 0..((BLOCK_BYTES as u32 / 4 - 1) * TICKS_PER_BEAT) {
        assert_eq!(
            pair.burst(),
            1,
            "active DMA must advance one device tick at a time"
        );
        assert_eq!(
            pair.cpu.memory.read_u32(SD0_STATUS),
            1,
            "DONE must wait for the final beat"
        );
    }
    assert_eq!(
        pair.cpu.memory.read_u32(DATA + BLOCK_BYTES as u32 - 4),
        0,
        "the last word is still in flight"
    );
    pair.burst();
    assert_eq!(
        pair.cpu.memory.read_u32(SD0_STATUS),
        2,
        "the last beat publishes DONE"
    );
    assert_eq!(
        pair.cpu.memory.read_u32(DATA + BLOCK_BYTES as u32 - 4),
        0x9b9b_9b9b,
        "DONE publishes the last word"
    );
    pair.memory(DATA, BLOCK_BYTES);
    pair.burst();
    assert_eq!(
        pair.cpu.cregfile[CREG_ISR] & SD_INTERRUPT_BIT,
        SD_INTERRUPT_BIT,
        "the completion interrupt is collected on the next tick"
    );
}
