// Free-running cores check for interrupts between bursts. Every instruction
// that can change interrupt eligibility, every fault but a TLB miss, and all
// side-effecting MMIO go through the reference issue path at a tick boundary.
// A burst holds timing writes back and skips only ticks with no device work.
//
// A TLB miss, the handler's refill and its rfe are the exception, since user
// code that walks over much memory does little else: they change nothing
// outside this core, so a burst runs through them. It ends after an rfe that
// uncovers an interrupt already latched in ISR, which the core has to take
// before the next instruction.
//
// Caches hold successful translations of plain-storage pages, separately for
// each access permission and mode. A refill invalidates the affected virtual
// pages in both modes before either can use a cached translation.
// Instructions and data are always loaded from SeqCst atomic storage. In
// particular, writing code never needs explicit cache maintenance.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};

use super::*;
use crate::isa::{
    OPC_MEM_BYTE_ABS, OPC_MEM_BYTE_REL, OPC_MEM_HALF_ABS, OPC_MEM_HALF_IMM, OPC_MEM_HALF_REL,
    OPC_MEM_WORD_IMM, OPC_MEM_WORD_REL, PAGE_OFFSET, WORDS_PER_PAGE,
};

// Bound host stop and interrupt polling latency when nothing else ends a burst.
const BURST_TICKS: u32 = 512;
// Separate direct-mapped caches avoid conflicts between load and store streams.
const DATA_CACHE_PAGES: usize = 32;
// Direct-mapped as well: a loop that calls functions uses several pages.
const CODE_CACHE_PAGES: usize = 16;
const PC_PAGE_TAG: u32 = !PAGE_OFFSET | (INSTRUCTION_BYTES - 1);

// The PIT is driven by a 100 MHz clock (docs/mem_map.md).
const PIT_NANOS_PER_CYCLE: u64 = 10;
// Short bursts from MMIO, DMA or traps still amortize the host clock read.
const PIT_POLL_TICKS: u32 = 128;

// Core 0's PIT clock in interactive free runs. The programmed reload is
// sampled at expiry so it cannot move a deadline already in progress.
#[derive(Default)]
struct RealTimePit {
    deadline: Option<Instant>,
    last_check: Option<u32>,
}

impl RealTimePit {
    // Test the monotonic deadline at a burst boundary, throttling clock reads
    // when the guest keeps ending bursts early.
    fn poll(&mut self, memory: &Memory, ticks: u32) -> bool {
        if self
            .last_check
            .is_some_and(|last| ticks.wrapping_sub(last) < PIT_POLL_TICKS)
        {
            return false;
        }
        self.last_check = Some(ticks);
        let reload = memory.pit_reload();
        (reload != 0 || self.deadline.is_some()) && self.advance(reload, Instant::now())
    }

    // Emit at most one edge. A late check keeps the timer's phase as long as
    // the following deadline is still in the future.
    fn advance(&mut self, reload: u32, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now < deadline) {
            return false;
        }
        if reload == 0 {
            self.deadline = None;
            return false;
        }
        let period = Duration::from_nanos(u64::from(reload) * PIT_NANOS_PER_CYCLE);
        let next = self.deadline.unwrap_or(now) + period;
        self.deadline = Some(if next <= now { now + period } else { next });
        true
    }
}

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

// One PID's translations in one mode. A handler can use its own cache
// without disturbing the user pages it is about to return to.
#[derive(Default)]
struct Translations<'memory> {
    pid: u32,
    code: [Option<Page<'memory>>; CODE_CACHE_PAGES],
    reads: [Option<Page<'memory>>; DATA_CACHE_PAGES],
    writes: [Option<Page<'memory>>; DATA_CACHE_PAGES],
}

impl Translations<'_> {
    // A private mapping can override a global one for just one permission.
    // Recheck all three, even when the physical page itself did not change.
    fn invalidate(&mut self, vpn: u32) {
        let data = vpn as usize % DATA_CACHE_PAGES;
        let code = vpn as usize % CODE_CACHE_PAGES;
        for slot in [
            &mut self.code[code],
            &mut self.reads[data],
            &mut self.writes[data],
        ] {
            if slot.is_some_and(|page| page.base == vpn * crate::isa::PAGE_BYTES as u32) {
                *slot = None;
            }
        }
    }
}

// An access without a permitted translation: its address and the TLBF bits.
#[derive(Clone, Copy)]
struct Miss {
    addr: u32,
    flags: u32,
}

// Per-run caches borrow the shared Memory for the lifetime of the core loop.
struct FastCore<'memory> {
    memory: &'memory Memory,
    revision: u32,
    user: Translations<'memory>,
    kernel: Translations<'memory>,
    // Why the last run or jump could not go on, if it was for a TLB miss.
    miss: Option<Miss>,
    pit: Option<RealTimePit>,
}

impl<'memory> FastCore<'memory> {
    // Start with no cached translations, including for a secondary core's boot.
    fn new(memory: &'memory Memory) -> Self {
        Self {
            memory,
            revision: 0,
            user: Translations::default(),
            kernel: Translations::default(),
            miss: None,
            pit: None,
        }
    }

    // Check both banks after at most one reference instruction, including
    // while the clock is divided. Even a wrapping revision then differs.
    fn refresh_context(&mut self, cpu: &Emulator) {
        if self.revision != cpu.tlb.revision() {
            if let Some((vpn, evicted)) = cpu.tlb.changed_since(self.revision) {
                for cache in [&mut self.user, &mut self.kernel] {
                    cache.invalidate(vpn);
                    if let Some(old) = evicted {
                        cache.invalidate(old);
                    }
                }
            } else {
                self.user = Translations::default();
                self.kernel = Translations::default();
            }
            self.revision = cpu.tlb.revision();
        }
        let cache = if cpu.get_kmode() {
            &mut self.kernel
        } else {
            &mut self.user
        };
        let pid = cpu.cregfile[CREG_PID];
        if cache.pid != pid {
            *cache = Translations {
                pid,
                ..Translations::default()
            };
        }
    }

    // Use the architectural lookup on a cache miss, and note a TLB miss for
    // whoever ends the run. Whole storage pages can be cached without a
    // per-access MMIO check. Page zero can issue the usual virtual-address
    // warnings, so it stays on the reference path.
    #[cold]
    fn lookup(&mut self, cpu: &Emulator, addr: u32, access: Access) -> Option<Page<'memory>> {
        let base = addr & !PAGE_OFFSET;
        if base == 0 {
            return None;
        }
        match cpu.translate_page(base, access) {
            TlbAccess::Hit(physical) => Some(Page {
                base,
                words: self.memory.storage_page(physical)?,
            }),
            TlbAccess::Fault(flags) => {
                self.miss = Some(Miss { addr, flags });
                None
            }
        }
    }

    // The translations of one mode.
    #[inline]
    fn bank(&mut self, kernel: bool) -> &mut Translations<'memory> {
        if kernel { &mut self.kernel } else { &mut self.user }
    }

    // The page to execute from at the current PC. None if it is not a mapped
    // page of plain storage or the PC is misaligned: the reference path then
    // raises whatever that calls for.
    #[inline]
    fn code_page(&mut self, cpu: &Emulator) -> Option<Page<'memory>> {
        let base = cpu.pc & !PAGE_OFFSET;
        if cpu.pc & PC_PAGE_TAG != base {
            return None;
        }
        let slot = (base as usize / crate::isa::PAGE_BYTES) % CODE_CACHE_PAGES;
        let kernel = cpu.get_kmode();
        if let Some(page) = self.bank(kernel).code[slot]
            && page.base == base
        {
            return Some(page);
        }
        let page = self.lookup(cpu, base, Access::Execute)?;
        self.bank(kernel).code[slot] = Some(page);
        Some(page)
    }

    // Reuse a translation only for the same virtual page and access kind.
    #[inline]
    fn data_page<const USER: bool>(
        &mut self,
        cpu: &Emulator,
        addr: u32,
        is_load: bool,
    ) -> Option<Page<'memory>> {
        let base = addr & !PAGE_OFFSET;
        let slot = (addr as usize / crate::isa::PAGE_BYTES) % DATA_CACHE_PAGES;
        let bank = self.bank(!USER);
        let cached = if is_load { bank.reads[slot] } else { bank.writes[slot] };
        if let Some(page) = cached
            && page.base == base
        {
            return Some(page);
        }
        let access = if is_load { Access::Read } else { Access::Write };
        let page = self.lookup(cpu, addr, access)?;
        let bank = self.bank(!USER);
        let cache = if is_load { &mut bank.reads } else { &mut bank.writes };
        cache[slot] = Some(page);
        Some(page)
    }

    // Execute an aligned plain-storage load or store. The reference issues
    // unaligned accesses with their diagnostics, and handles MMIO and faults.
    #[inline(always)]
    fn try_memory<const USER: bool>(
        &mut self,
        cpu: &mut Emulator,
        instr: u32,
        width: Width,
        mode: AddrMode,
    ) -> Option<()> {
        let (addr, is_load, writeback) = cpu.memory_operands::<USER>(instr, mode);
        let size = width.bytes();
        if addr & (size - 1) != 0 {
            return None;
        }
        let page = self.data_page::<USER>(cpu, addr, is_load)?;
        let word = page.word(addr);
        let reg = field_a(instr);
        let shift = (addr % INSTRUCTION_BYTES) * u8::BITS;
        let mask = match width {
            Width::Byte => u32::from(u8::MAX),
            Width::Half => u32::from(u16::MAX),
            Width::Word => u32::MAX,
        };
        if is_load {
            cpu.write_reg_mode::<USER>(reg, (word.load(SeqCst) >> shift) & mask);
        } else if width == Width::Word {
            word.store(cpu.get_reg_mode::<USER>(reg), SeqCst);
        } else {
            let value = (cpu.get_reg_mode::<USER>(reg) & mask) << shift;
            let mask = mask << shift;
            // Merge with the latest word so a concurrent narrow store to an
            // adjacent byte or halfword cannot be lost.
            let _ = word.try_update(SeqCst, SeqCst, |old| Some((old & !mask) | value));
        }
        if let Some((reg, value)) = writeback {
            cpu.write_reg_mode::<USER>(reg, value);
        }
        cpu.advance();
        Some(())
    }

    // Issue ordinary instructions from one translated code page. None of the
    // cases that end the burst have made any architectural changes yet.
    // PSR cannot change here. USER selects both the translation bank and
    // the register rules (ordinary r31 in user mode, KSP in kernel mode).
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
                    cpu.write_reg_mode::<USER>(field_a(instr), instr << 10);
                    cpu.advance();
                    Some(())
                }
                // Specialize the frequent absolute accesses by width. Share
                // one decoder for the less frequent PC-relative forms.
                OPC_MEM_WORD_ABS => {
                    self.try_memory::<USER>(cpu, instr, Width::Word, AddrMode::Absolute)
                }
                OPC_MEM_HALF_ABS => {
                    self.try_memory::<USER>(cpu, instr, Width::Half, AddrMode::Absolute)
                }
                OPC_MEM_BYTE_ABS => {
                    self.try_memory::<USER>(cpu, instr, Width::Byte, AddrMode::Absolute)
                }
                OPC_MEM_WORD_REL | OPC_MEM_WORD_IMM | OPC_MEM_HALF_REL | OPC_MEM_HALF_IMM
                | OPC_MEM_BYTE_REL | OPC_MEM_BYTE_IMM => {
                    let group = (opcode - OPC_MEM_WORD_ABS) as usize;
                    self.try_memory::<USER>(cpu, instr, WIDTHS[group / 3], MODES[group % 3])
                }
                OPC_BRANCH_IMM => cpu.try_branch_imm(instr),
                OPC_BRANCH_ABS_REG => cpu.try_branch_reg::<false>(instr),
                OPC_BRANCH_REL_REG => cpu.try_branch_reg::<true>(instr),
                OPC_ADPC => {
                    let offset = alu::sign_extend(instr, 22);
                    cpu.write_reg_mode::<USER>(
                        field_a(instr),
                        pc.wrapping_add(INSTRUCTION_BYTES).wrapping_add(offset),
                    );
                    cpu.advance();
                    Some(())
                }
                OPC_COND_MOVE => cpu.try_cond_move(instr),
                OPC_PRIVILEGED if !USER => cpu.try_crmv_read(instr),
                _ => None,
            };
            if done.is_none() {
                return issued;
            }
        }
        limit
    }

    // Issue the instruction at which a run or a jump has stopped if it is one
    // that a burst runs through: a TLB miss, a TLB instruction or rfe. None of
    // them reaches MMIO, so the timing guard may stay held. Returns false for
    // the rest, which the reference path has to issue at a tick boundary.
    fn issue_translation(&mut self, cpu: &mut Emulator, page: Page<'memory>) -> bool {
        if let Some(miss) = self.miss.take() {
            cpu.pending_tlb_fault = Some(miss.flags);
            cpu.raise_pending_tlb_miss(miss.addr);
        } else if cpu.pc & PC_PAGE_TAG != page.base
            || !cpu.try_refill_or_return(page.word(cpu.pc).load(SeqCst))
        {
            return false;
        }
        self.refresh_context(cpu);
        true
    }

    // Advance by one serviced tick and as many following quiet ticks as the
    // instruction stream, device clocks and burst limit allow.
    fn burst(&mut self, cpu: &mut Emulator) {
        let divided = self.memory.clock_divider() != 0;
        if divided && self.pit.is_none() {
            self.refresh_context(cpu);
            cpu.tick();
            return;
        }
        if let Some(pit) = &mut self.pit {
            let ticks = cpu.count;
            cpu.service_interrupts_with(|memory, _| pit.poll(memory, ticks));
        } else {
            cpu.service_interrupts();
        }
        if cpu.asleep {
            cpu.count = cpu.count.wrapping_add(1);
            return;
        }
        self.refresh_context(cpu);
        if divided {
            cpu.finish_tick();
            return;
        }

        let kernel = cpu.get_kmode();
        let Some(mut page) = self.code_page(cpu) else {
            cpu.finish_tick();
            return;
        };
        if kernel && self.memory.clock_divider() == 0 {
            let instr = page.word(cpu.pc).load(SeqCst);
            if matches!(
                instr >> 27,
                OPC_PRIVILEGED | OPC_TRAP | OPC_FETCH_ADD_ABS..=OPC_SWAP_IMM
            ) {
                // Common kernel boundaries issue one already serviced tick.
                // This decoder can access MMIO, so take the timing guard only
                // for the ordinary instructions that can run in a burst.
                debug_assert!(cpu.pending_tlb_fault.is_none());
                cpu.execute(instr);
                cpu.count = cpu.count.wrapping_add(1);
                return;
            }
        }

        let timing = self.memory.hold_timing_writes(cpu.core_id);
        let issued = if self.memory.clock_divider() != 0 {
            // Another core published a divider while we serviced the tick.
            0
        } else {
            let mut limit = BURST_TICKS;
            if cpu.core_id == 0 {
                let quiet = self.memory.quiet_device_ticks(
                    &cpu.device_clock,
                    cpu.ticks_audio,
                    self.pit.is_none(),
                );
                limit = limit.min(quiet.saturating_add(1));
            }
            let mut issued = 0;
            let mut next = Some(page);
            while issued < limit {
                if let Some(entered) = next {
                    page = entered;
                    self.miss = None;
                    issued += if cpu.get_kmode() {
                        self.run_page::<false>(cpu, page, limit - issued)
                    } else {
                        self.run_page::<true>(cpu, page, limit - issued)
                    };
                    if issued == limit {
                        break;
                    }
                    // Follow a jump to another page. A run that ended for any
                    // other reason still has its PC in this one, at an
                    // instruction that it could not issue.
                    if cpu.pc & !PAGE_OFFSET != page.base {
                        next = self.code_page(cpu);
                        if next.is_some() {
                            continue;
                        }
                    }
                }
                if !self.issue_translation(cpu, page) {
                    break;
                }
                issued += 1;
                if cpu.active_interrupts() != 0 {
                    break;
                }
                next = self.code_page(cpu);
            }
            issued
        };
        if issued != 0 {
            if cpu.core_id == 0 {
                cpu.device_clock
                    .skip_quiet_ticks(issued - 1, cpu.ticks_audio);
            }
            cpu.count = cpu.count.wrapping_add(issued);
        } else {
            drop(timing);
            cpu.finish_tick();
        }
    }
}

// Run an unrestricted core until the guest halts or another thread stops it.
// With a display, sleeping cores can park because wake publishers are wired up.
pub(super) fn run(cpu: &mut Emulator, stop: &AtomicBool, wakes: Option<&WakeCores>) {
    let memory = Arc::clone(&cpu.memory);
    let mut fast = FastCore::new(&memory);
    if wakes.is_some() && cpu.core_id == 0 {
        fast.pit = Some(RealTimePit::default());
    }
    while !cpu.halted && !stop.load(SeqCst) {
        fast.burst(cpu);
        if let Some(wakes) = wakes
            && cpu.asleep
            && memory.clock_divider() == 0
            && (cpu.core_id != 0 || !memory.devices_need_ticks(cpu.ticks_audio))
        {
            // The wake mutex is independent of device locks. A notification
            // from the moment before wait remains latched until we repoll.
            let deadline = fast.pit.as_ref().and_then(|pit| pit.deadline);
            wakes.wait(cpu.core_id as usize, deadline);
            if let Some(pit) = &mut fast.pit {
                // Host time may have advanced while the tick count stood still.
                pit.last_check = None;
            }
        }
    }
}

#[cfg(test)]
mod tests;
