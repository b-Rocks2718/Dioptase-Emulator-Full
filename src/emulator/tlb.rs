// Software model of the per-core TLB (docs/ISA.md "TLB").
//
// An entry is either private (keyed by PID and VPN) or global (keyed by VPN
// only, `G` flag set). At most one private entry exists per (PID, VPN) and at
// most one global entry per VPN. Lookups prefer the private entry and fall
// back to the global one.
//
// Replacement is implementation-defined by the ISA. This model evicts the
// oldest entry of the same class (private/global) as the incoming entry, or
// the oldest entry overall if that class is empty. It is deterministic across
// runs, unlike the earlier HashMap-based model whose eviction order depended
// on the process's random hash seed.

pub(super) const TLB_ENTRIES: usize = 16;

// Entry flag bits (`G U X W R`, R in bit 0).
const TLB_FLAG_READ: u32 = 1 << 0;
const TLB_FLAG_WRITE: u32 = 1 << 1;
const TLB_FLAG_EXEC: u32 = 1 << 2;
const TLB_FLAG_USER: u32 = 1 << 3;
const TLB_FLAG_GLOBAL: u32 = 1 << 4;
// TLBF value when no entry matched at all.
pub(super) const TLB_FAULT_ABSENT: u32 = 0;
const PAGE_MASK: u32 = 0xFFFF_F000;

// Kind of memory access being translated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Write,
    Execute,
}

impl Access {
    // Permission bit an entry must carry for this access.
    fn required_flag(self) -> u32 {
        match self {
            Access::Read => TLB_FLAG_READ,
            Access::Write => TLB_FLAG_WRITE,
            Access::Execute => TLB_FLAG_EXEC,
        }
    }
}

// Translation result: the physical page base on success, or the TLBF bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TlbAccess {
    Hit(u32),
    Fault(u32),
}

// One resident mapping. `value` is the raw tlbw operand (PPN and flags).
#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
struct TlbEntry {
    pid: u32,
    vpn: u32,
    value: u32,
    global: bool,
}

// Fixed-capacity TLB for one core.
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Tlb {
    // Insertion order, oldest first. Updating a mapping keeps its age.
    entries: Vec<TlbEntry>,
    // Changes on every TLB mutation. The fast core checks for changes after
    // at most one reference instruction, so wraparound cannot hide a write.
    revision: u32,
    // The written or invalidated VPN and any eviction. None means a full clear.
    changed: Option<(u32, Option<u32>)>,
    // Diagnostic only (the profiler's flush re-miss count); never affects
    // translation. Keys (global, pid, vpn) of a same-size TLB that receives
    // the same fills and `tlbi`s but ignores `tlbc`, oldest first: a real
    // miss that this shadow would have hit is put down to a flush. That is an
    // estimate, since the shadow does not evict by class as the TLB does.
    shadow: Vec<(bool, u32, u32)>,
}

impl Tlb {
    // Create an empty TLB.
    pub fn new() -> Tlb {
        Tlb {
            entries: Vec::with_capacity(TLB_ENTRIES),
            changed: None,
            revision: 0,
            shadow: Vec::with_capacity(TLB_ENTRIES),
        }
    }

    // Identifies the current set of mappings and permissions to the local core.
    pub(super) fn revision(&self) -> u32 {
        self.revision
    }

    // A refill can change two translations. If several changes intervened,
    // the last one alone cannot identify all the stale pages.
    pub(super) fn changed_since(&self, revision: u32) -> Option<(u32, Option<u32>)> {
        if self.revision == revision.wrapping_add(1) { self.changed } else { None }
    }

    // Indices of the private entry for (pid, vpn) and of the global one for
    // vpn, where resident. One pass, since most calls find neither.
    fn find(&self, pid: u32, vpn: u32) -> (Option<usize>, Option<usize>) {
        let mut found = (None, None);
        for (i, e) in self.entries.iter().enumerate() {
            if e.vpn == vpn {
                if e.global {
                    found.1 = Some(i);
                } else if e.pid == pid {
                    found.0 = Some(i);
                }
            }
        }
        found
    }

    // Missing permission bits for `access`; 0 means the access is allowed.
    fn fault_flags(value: u32, access: Access, kmode: bool) -> u32 {
        let mut flags = access.required_flag() & !value;
        if !kmode && value & TLB_FLAG_USER == 0 {
            flags |= TLB_FLAG_USER;
        }
        flags
    }

    // Check one entry's permissions for `access`.
    fn classify(value: u32, access: Access, kmode: bool) -> TlbAccess {
        match Self::fault_flags(value, access, kmode) {
            0 => TlbAccess::Hit(value & PAGE_MASK),
            flags => TlbAccess::Fault(flags),
        }
    }

    // Translate a virtual page for a read, write, or execute access. A private
    // entry that denies the access does not hide a permitting global entry;
    // if no global entry exists the private entry's fault flags are reported.
    pub(super) fn access(&self, pid: u32, vpn: u32, access: Access, kmode: bool) -> TlbAccess {
        let mut private_fault = None;
        let (private, global) = self.find(pid, vpn);
        if let Some(i) = private {
            match Self::classify(self.entries[i].value, access, kmode) {
                hit @ TlbAccess::Hit(_) => return hit,
                TlbAccess::Fault(flags) => private_fault = Some(flags),
            }
        }
        if let Some(i) = global {
            return Self::classify(self.entries[i].value, access, kmode);
        }
        TlbAccess::Fault(private_fault.unwrap_or(TLB_FAULT_ABSENT))
    }

    // Raw entry value for tlbr, preferring the private mapping.
    pub fn read(&self, pid: u32, vpn: u32) -> Option<u32> {
        let (private, global) = self.find(pid, vpn);
        private.or(global).map(|i| self.entries[i].value)
    }

    // Insert or replace a mapping (tlbw), evicting at capacity.
    pub fn write(&mut self, pid: u32, vpn: u32, value: u32) {
        self.revision = self.revision.wrapping_add(1);
        self.changed = Some((vpn, None));
        let global = value & TLB_FLAG_GLOBAL != 0;
        let found = self.find(pid, vpn);
        let existing = if global { found.1 } else { found.0 };
        let key = (global, if global { 0 } else { pid }, vpn);
        if !self.shadow.contains(&key) {
            if self.shadow.len() >= TLB_ENTRIES {
                self.shadow.remove(0);
            }
            self.shadow.push(key);
        }
        if let Some(i) = existing {
            self.entries[i].value = value;
            return;
        }
        if self.entries.len() >= TLB_ENTRIES {
            // Prefer the oldest entry of the incoming class, otherwise the
            // oldest overall. Shifting at most 15 entries preserves that order.
            let i = self.entries.iter().position(|e| e.global == global).unwrap_or(0);
            let evicted = self.entries.remove(i);
            self.changed = Some((vpn, Some(evicted.vpn)));
        }
        self.entries.push(TlbEntry { pid, vpn, value, global });
    }

    // Remove both the private (pid, vpn) and the global vpn mapping (tlbi).
    pub fn invalidate(&mut self, pid: u32, vpn: u32) {
        self.revision = self.revision.wrapping_add(1);
        self.changed = Some((vpn, None));
        self.entries
            .retain(|e| !(e.vpn == vpn && (e.global || e.pid == pid)));
        self.shadow
            .retain(|&(global, p, v)| !(v == vpn && (global || p == pid)));
    }

    // Remove every mapping (tlbc). The diagnostic shadow keeps its keys.
    pub fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.changed = None;
        self.entries.clear();
    }

    // Whether a miss on (pid, vpn) would have hit had no `tlbc` ever run: the
    // shadow TLB, which ignores clears but evicts at the same capacity, still
    // holds the key.
    pub(super) fn miss_caused_by_clear(&self, pid: u32, vpn: u32) -> bool {
        self.shadow
            .iter()
            .any(|&(global, p, v)| v == vpn && (global || p == pid))
    }

    // Print resident entries for the debugger, oldest first within each class.
    pub(super) fn debug_dump(&self) {
        for (title, global) in [("private", false), ("global", true)] {
            let class: Vec<&TlbEntry> = self.entries.iter().filter(|e| e.global == global).collect();
            println!("TLB {}: {} entries", title, class.len());
            if class.is_empty() {
                println!("  (empty)");
            }
            for e in class {
                if global {
                    println!("  vpn {:08X} -> {:08X}", e.vpn, e.value);
                } else {
                    println!("  pid {:08X} vpn {:08X} -> {:08X}", e.pid, e.vpn, e.value);
                }
            }
        }
        println!("TLB total: {}/{} entries", self.entries.len(), TLB_ENTRIES);
    }
}

#[cfg(test)]
/*
Summary:
- Private entries shadow global ones only when they permit the access.
- Capacity is enforced with deterministic oldest-first, same-class eviction.
*/
mod tests {
    use super::*;

    const RWX: u32 = TLB_FLAG_READ | TLB_FLAG_WRITE | TLB_FLAG_EXEC;

    #[test]
    fn private_fault_falls_back_to_global_entry() {
        let mut tlb = Tlb::new();
        tlb.write(1, 5, 0x1000 | TLB_FLAG_READ);
        tlb.write(1, 5, 0x2000 | RWX | TLB_FLAG_GLOBAL);
        assert_eq!(tlb.access(1, 5, Access::Read, true), TlbAccess::Hit(0x1000));
        assert_eq!(tlb.access(1, 5, Access::Write, true), TlbAccess::Hit(0x2000));
        tlb.invalidate(1, 5);
        assert_eq!(tlb.access(1, 5, Access::Read, true), TlbAccess::Fault(TLB_FAULT_ABSENT));
    }

    #[test]
    fn user_access_requires_user_flag() {
        let mut tlb = Tlb::new();
        tlb.write(0, 1, 0x3000 | RWX);
        assert_eq!(
            tlb.access(0, 1, Access::Write, false),
            TlbAccess::Fault(TLB_FLAG_USER)
        );
    }

    // The shadow survives clears (so A -> B -> A switches that clear twice
    // still count A's re-misses) but not tlbi or capacity eviction.
    #[test]
    fn shadow_attributes_misses_to_clears() {
        let mut tlb = Tlb::new();
        tlb.write(7, 1, RWX);
        tlb.write(0, 2, RWX | TLB_FLAG_GLOBAL);
        tlb.clear();
        tlb.write(8, 3, RWX);
        tlb.clear();
        assert!(tlb.miss_caused_by_clear(7, 1), "resident until the clears");
        assert!(tlb.miss_caused_by_clear(9, 2), "global entries match any PID");
        assert!(!tlb.miss_caused_by_clear(8, 1), "another PID's key is not a re-miss");
        tlb.invalidate(7, 1);
        assert!(!tlb.miss_caused_by_clear(7, 1), "tlbi removes the key for real");
        for vpn in 100..100 + TLB_ENTRIES as u32 {
            tlb.write(8, vpn, RWX);
        }
        assert!(!tlb.miss_caused_by_clear(8, 3), "evicted by capacity, not by a clear");
    }

    // An update leaves the oldest private entry first in its class. A
    // subsequent global fill must still evict the older global entry.
    #[test]
    fn eviction_preserves_age_and_prefers_the_incoming_class() {
        let mut tlb = Tlb::new();
        tlb.write(0, 0, RWX | TLB_FLAG_GLOBAL);
        for vpn in 1..TLB_ENTRIES as u32 {
            tlb.write(0, vpn, RWX);
        }
        tlb.write(0, 1, TLB_FLAG_READ);
        let revision = tlb.revision();
        tlb.write(0, 100, RWX);
        assert_eq!(tlb.changed_since(revision), Some((100, Some(1))));
        assert_eq!(tlb.read(0, 1), None, "rewriting an entry must not renew it");
        tlb.write(0, 101, RWX | TLB_FLAG_GLOBAL);
        assert_eq!(tlb.read(0, 0), None, "the global fill evicts the global entry");
        assert_eq!(tlb.changed_since(revision), None, "two fills need a full flush");
    }

    #[test]
    fn eviction_is_oldest_first_within_class() {
        let mut tlb = Tlb::new();
        for vpn in 0..TLB_ENTRIES as u32 {
            tlb.write(0, vpn, RWX);
        }
        tlb.write(0, 100, RWX);
        assert_eq!(tlb.read(0, 0), None, "the oldest private entry is evicted first");
        assert!(tlb.read(0, 1).is_some());
        assert_eq!(tlb.entries.len(), TLB_ENTRIES);
    }
}
