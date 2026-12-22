// Free-running cores check for interrupts between bursts. Every instruction
// that can change interrupt eligibility or translation, every fault, and all
// side-effecting MMIO go through the reference issue path at a tick boundary.
// A burst holds timing writes back and skips only ticks with no device work.
//
// Caches hold successful translations of plain-storage pages, separately for
// each access permission. They are cleared before reference issue (including
// any TLB write that can evict an unrelated page) and on interrupt entry from
// user mode. Instructions and data are always loaded from SeqCst atomic
// storage. In particular, writing code never needs explicit cache maintenance.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};

use super::*;
use crate::isa::{PAGE_OFFSET, WORDS_PER_PAGE};

// Bound host stop and interrupt polling latency when nothing else ends a burst.
const BURST_TICKS: u32 = 512;
// Separate direct-mapped caches avoid conflicts between load and store streams.
const DATA_CACHE_PAGES: usize = 8;
const PC_PAGE_TAG: u32 = !PAGE_OFFSET | (INSTRUCTION_BYTES - 1);

// A virtual page with one checked access permission and fixed physical backing.
#[derive(Clone, Copy)]
struct Page<'memory> {
    base: u32,
    words: &'memory [AtomicU32; WORDS_PER_PAGE],
}

impl Page<'_> {
    // The caller has matched the virtual page tag. Narrow accesses share the
    // containing word with their neighbours.
    #[inline]
    fn word(&self, addr: u32) -> &AtomicU32 {
        &self.words[((addr & PAGE_OFFSET) / INSTRUCTION_BYTES) as usize]
    }
}

// Per-run caches borrow the shared Memory for the lifetime of the core loop.
struct FastCore<'memory> {
    memory: &'memory Memory,
    code: Option<Page<'memory>>,
    reads: [Option<Page<'memory>>; DATA_CACHE_PAGES],
    writes: [Option<Page<'memory>>; DATA_CACHE_PAGES],
}

impl<'memory> FastCore<'memory> {
    // Start with no cached translations, including for a secondary core's boot.
    fn new(memory: &'memory Memory) -> Self {
        Self {
            memory,
            code: None,
            reads: [None; DATA_CACHE_PAGES],
            writes: [None; DATA_CACHE_PAGES],
        }
    }

    // Forget every permission after the reference path may have changed the
    // TLB or PID, or when interrupts move execution from user to kernel mode.
    fn clear(&mut self) {
        self.code = None;
        self.reads.fill(None);
        self.writes.fill(None);
    }

    // Use the architectural lookup on a cache miss. Whole storage pages can
    // be cached without a per-access MMIO check. Page zero can issue the usual
    // virtual-address warnings, so it stays on the reference path.
    #[cold]
    fn lookup(
        memory: &'memory Memory,
        cpu: &Emulator,
        base: u32,
        access: Access,
    ) -> Option<Page<'memory>> {
        if base == 0 {
            return None;
        }
        let TlbAccess::Hit(physical) = cpu.translate_page(base, access) else {
            return None;
        };
        Some(Page {
            base,
            words: memory.storage_page(physical)?,
        })
    }

    // Reuse a translation only for the same virtual page and access kind.
    #[inline]
    fn data_page(&mut self, cpu: &Emulator, addr: u32, is_load: bool) -> Option<Page<'memory>> {
        let base = addr & !PAGE_OFFSET;
        let slot = (addr as usize / crate::isa::PAGE_BYTES) % DATA_CACHE_PAGES;
        let cache = if is_load {
            &mut self.reads
        } else {
            &mut self.writes
        };
        if let Some(page) = cache[slot]
            && page.base == base
        {
            return Some(page);
        }
        let access = if is_load { Access::Read } else { Access::Write };
        let page = Self::lookup(self.memory, cpu, base, access)?;
        cache[slot] = Some(page);
        Some(page)
    }

    // Execute an aligned plain-storage load or store. The reference issues
    // unaligned accesses with their diagnostics, and handles MMIO and faults.
    #[inline]
    fn try_memory(
        &mut self,
        cpu: &mut Emulator,
        instr: u32,
        width: Width,
        mode: AddrMode,
    ) -> Option<()> {
        let (addr, is_load, writeback) = cpu.memory_operands(instr, mode);
        let size = width.bytes();
        if addr & (size - 1) != 0 {
            return None;
        }
        let page = self.data_page(cpu, addr, is_load)?;
        let word = page.word(addr);
        let reg = field_a(instr);
        let shift = (addr % INSTRUCTION_BYTES) * u8::BITS;
        let mask = match width {
            Width::Byte => u32::from(u8::MAX),
            Width::Half => u32::from(u16::MAX),
            Width::Word => u32::MAX,
        };
        if is_load {
            cpu.write_reg(reg, (word.load(SeqCst) >> shift) & mask);
        } else if width == Width::Word {
            word.store(cpu.get_reg(reg), SeqCst);
        } else {
            let value = (cpu.get_reg(reg) & mask) << shift;
            let mask = mask << shift;
            // Merge with the latest word so a concurrent narrow store to an
            // adjacent byte or halfword cannot be lost.
            let _ = word.try_update(SeqCst, SeqCst, |old| Some((old & !mask) | value));
        }
        if let Some((reg, value)) = writeback {
            cpu.write_reg(reg, value);
        }
        cpu.advance();
        Some(())
    }

    // Issue ordinary instructions from one translated code page. None of the
    // cases that end the burst have made any architectural changes yet.
    fn run_page<const USER: bool>(
        &mut self,
        cpu: &mut Emulator,
        page: Page<'memory>,
        limit: u32,
    ) -> u32 {
        const WIDTHS: [Width; 3] = [Width::Word, Width::Half, Width::Byte];
        const MODES: [AddrMode; 3] = [AddrMode::Absolute, AddrMode::Relative, AddrMode::Immediate];
        for issued in 0..limit {
            let pc = cpu.pc;
            if pc & PC_PAGE_TAG != page.base {
                return issued;
            }
            let instr = page.word(pc).load(SeqCst);
            let opcode = instr >> 27;
            let done = match opcode {
                OPC_ALU => cpu.try_alu_instr::<false, USER>(instr),
                OPC_ALU_IMM => cpu.try_alu_instr::<true, USER>(instr),
                OPC_LUI => {
                    cpu.write_reg(field_a(instr), instr << 10);
                    cpu.advance();
                    Some(())
                }
                OPC_MEM_WORD_ABS..=OPC_MEM_BYTE_IMM => {
                    let group = (opcode - OPC_MEM_WORD_ABS) as usize;
                    self.try_memory(cpu, instr, WIDTHS[group / 3], MODES[group % 3])
                }
                OPC_BRANCH_IMM => cpu.try_branch_imm(instr),
                OPC_BRANCH_ABS_REG => cpu.try_branch_reg::<false>(instr),
                OPC_BRANCH_REL_REG => cpu.try_branch_reg::<true>(instr),
                OPC_ADPC => {
                    let offset = alu::sign_extend(instr, 22);
                    cpu.write_reg(
                        field_a(instr),
                        pc.wrapping_add(INSTRUCTION_BYTES).wrapping_add(offset),
                    );
                    cpu.advance();
                    Some(())
                }
                OPC_COND_MOVE => cpu.try_cond_move(instr),
                _ => None,
            };
            if done.is_none() {
                return issued;
            }
        }
        limit
    }

    // Advance by one serviced tick and as many following quiet ticks as the
    // instruction stream, device clocks and burst limit allow.
    fn burst(&mut self, cpu: &mut Emulator) {
        if self.memory.clock_divider() != 0 {
            self.clear();
            cpu.tick();
            return;
        }
        let was_kernel = cpu.get_kmode();
        cpu.service_interrupts();
        if was_kernel != cpu.get_kmode() {
            self.clear();
        }
        if cpu.asleep {
            cpu.count = cpu.count.wrapping_add(1);
            return;
        }

        let timing = self.memory.hold_timing_writes();
        let issued = if self.memory.clock_divider() != 0 {
            // Another core published a divider while we serviced the tick.
            0
        } else {
            let mut limit = BURST_TICKS;
            if cpu.core_id == 0 {
                let quiet = self
                    .memory
                    .quiet_device_ticks(&cpu.device_clock, cpu.ticks_audio);
                limit = limit.min(quiet.saturating_add(1));
            }
            let base = cpu.pc & !PAGE_OFFSET;
            if self.code.is_none_or(|page| page.base != base) {
                self.code = Self::lookup(self.memory, cpu, base, Access::Execute);
            }
            self.code.map_or(0, |page| {
                if cpu.get_kmode() {
                    self.run_page::<false>(cpu, page, limit)
                } else {
                    self.run_page::<true>(cpu, page, limit)
                }
            })
        };
        if issued != 0 {
            if cpu.core_id == 0 {
                cpu.device_clock
                    .skip_quiet_ticks(issued - 1, cpu.ticks_audio);
            }
            cpu.count = cpu.count.wrapping_add(issued);
        } else {
            drop(timing);
            self.clear();
            cpu.finish_tick();
        }
    }
}

// Run an unrestricted core until the guest halts or another thread stops it.
pub(super) fn run(cpu: &mut Emulator, stop: &AtomicBool) {
    let memory = Arc::clone(&cpu.memory);
    let mut fast = FastCore::new(&memory);
    while !cpu.halted && !stop.load(SeqCst) {
        fast.burst(cpu);
    }
}

#[cfg(test)]
mod tests;
