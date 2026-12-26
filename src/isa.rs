// Instruction-encoding numbers from docs/ISA.md shared by the emulator core,
// its ALU, and the disassembler, so decoding and printing cannot disagree.

// The low 12 address bits pass through the TLB unchanged (4 KiB pages).
pub(crate) const PAGE_BYTES: usize = 4096;
pub(crate) const PAGE_OFFSET: u32 = PAGE_BYTES as u32 - 1;
pub(crate) const WORDS_PER_PAGE: usize = PAGE_BYTES / size_of::<u32>();

// Major opcodes: bits 31..27 of every instruction. The memory and atomic
// opcodes form contiguous blocks. Each memory opcode fixes both the width
// and the addressing mode for the burst decoder.
pub(crate) const OPC_ALU: u32 = 0;
pub(crate) const OPC_ALU_IMM: u32 = 1;
pub(crate) const OPC_LUI: u32 = 2;
// Loads/stores: word, double, then byte, each as absolute, PC-relative, and
// PC-relative immediate.
pub(crate) const OPC_MEM_WORD_ABS: u32 = 3;
pub(crate) const OPC_MEM_WORD_REL: u32 = 4;
pub(crate) const OPC_MEM_WORD_IMM: u32 = 5;
pub(crate) const OPC_MEM_HALF_ABS: u32 = 6;
pub(crate) const OPC_MEM_HALF_REL: u32 = 7;
pub(crate) const OPC_MEM_HALF_IMM: u32 = 8;
pub(crate) const OPC_MEM_BYTE_ABS: u32 = 9;
pub(crate) const OPC_MEM_BYTE_REL: u32 = 10;
pub(crate) const OPC_MEM_BYTE_IMM: u32 = 11;
pub(crate) const OPC_BRANCH_IMM: u32 = 12;
pub(crate) const OPC_BRANCH_ABS_REG: u32 = 13;
pub(crate) const OPC_BRANCH_REL_REG: u32 = 14;
pub(crate) const OPC_TRAP: u32 = 15;
// Atomics in absolute, PC-relative, and PC-relative immediate order.
pub(crate) const OPC_FETCH_ADD_ABS: u32 = 16;
pub(crate) const OPC_FETCH_ADD_IMM: u32 = 18;
pub(crate) const OPC_SWAP_ABS: u32 = 19;
pub(crate) const OPC_SWAP_IMM: u32 = 21;
pub(crate) const OPC_ADPC: u32 = 22;
// cmov<cc> and set<cc>, distinguished by `COND_MOVE_SET_BIT`.
pub(crate) const OPC_COND_MOVE: u32 = 23;
// All privileged instructions share this opcode.
pub(crate) const OPC_PRIVILEGED: u32 = 31;

// ALU op numbers: the 5-bit op field (bits 9..5 of the register form, bits
// 16..12 of the immediate form) as listed in docs/ISA.md "ALU instructions".
// Both forms share the numbering; only ops up to `OP_SUBB`, and `OP_MUL`,
// have an immediate form.
pub(crate) const OP_AND: u32 = 0;
pub(crate) const OP_NAND: u32 = 1;
pub(crate) const OP_OR: u32 = 2;
pub(crate) const OP_NOR: u32 = 3;
pub(crate) const OP_XOR: u32 = 4;
pub(crate) const OP_XNOR: u32 = 5;
pub(crate) const OP_NOT: u32 = 6;
pub(crate) const OP_LSL: u32 = 7;
pub(crate) const OP_LSR: u32 = 8;
pub(crate) const OP_ASR: u32 = 9;
pub(crate) const OP_ROTL: u32 = 10;
pub(crate) const OP_ROTR: u32 = 11;
pub(crate) const OP_LSLC: u32 = 12;
pub(crate) const OP_LSRC: u32 = 13;
pub(crate) const OP_ADD: u32 = 14;
pub(crate) const OP_ADDC: u32 = 15;
pub(crate) const OP_SUB: u32 = 16;
pub(crate) const OP_SUBB: u32 = 17;
pub(crate) const OP_SXTB: u32 = 18;
pub(crate) const OP_SXTD: u32 = 19;
pub(crate) const OP_TNCB: u32 = 20;
pub(crate) const OP_TNCD: u32 = 21;
pub(crate) const OP_MUL: u32 = 22;
pub(crate) const OP_MULH: u32 = 23;
pub(crate) const OP_MULHU: u32 = 24;
pub(crate) const OP_DIV: u32 = 25;
pub(crate) const OP_DIVU: u32 = 26;
pub(crate) const OP_MOD: u32 = 27;
pub(crate) const OP_MODU: u32 = 28;
pub(crate) const OP_CLZ: u32 = 29;
pub(crate) const OP_CTZ: u32 = 30;
pub(crate) const OP_POPC: u32 = 31;

// Bit 10 of an `OPC_COND_MOVE` instruction: set selects `set<cc> rA`, clear
// selects `cmov<cc> rA, rB` (docs/ISA.md "Conditional Move and Set").
pub(crate) const COND_MOVE_SET_BIT: u32 = 1 << 10;
