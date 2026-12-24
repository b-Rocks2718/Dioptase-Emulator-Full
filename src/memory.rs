// Guest physical memory: RAM below IO_START plus the MMIO devices described
// in docs/mem_map.md (VGA, PS/2 and UART, PIT, SD DMA, audio, clock divider).
//
// Concurrency model (sequentially consistent, per AGENTS.md):
// - RAM is an array of SeqCst `AtomicU32` words; guest byte i of a word is
//   bits 8i..8i+7 regardless of host endianness. Aligned word accesses are
//   single loads/stores, narrower stores are a compare-and-swap on the
//   containing word, so no access tears and cores never contend on a lock.
//   CPU accesses are naturally aligned, so none spans two words.
// - The VGA buffers (pixel and tile framebuffers, tile map, sprite pixels)
//   are storage with no side effects, so they are kept and accessed exactly
//   like RAM (`WordBuffer`). A guest that draws from several cores stores to
//   them as fast as it stores to RAM, and never queues behind a device.
// - Every other guest-visible MMIO access holds `mmio_lock` for its whole
//   duration (`mmio_transaction`), so multi-byte register accesses are not
//   torn and device side effects (PS/2 pops, DMA command strobes) are
//   serialized.
// - Registers read every tick without `mmio_lock` (PIT reload, clock divider)
//   are atomics that each MMIO transaction updates with a single store, so
//   lock-free readers never see a partially written value.
// - The graphics thread reads `VgaState` concurrently. It copies a VGA buffer
//   word by word and draws the copy. Guest stores do not wait for it, so a
//   copy can hold part of an update the guest is in the middle of, as a
//   display scanning out a framebuffer would. It only writes the VGA
//   status/frame registers, which are read-only to the guest; every other VGA
//   register is written only by guest MMIO under `mmio_lock`.
// - The countdowns only the device-ticking core advances (PIT, audio sample
//   clock) belong to that core (`DeviceClock`), so its per-tick fast path
//   takes no locks and makes no atomic stores.
//   Each SD card's state is behind its own mutex, with an atomic flag
//   (`sd_active`) saying whether it has anything in progress, so that an
//   idle card costs a tick one load.
// All atomics use SeqCst.

use std::collections::{HashMap, VecDeque};
use std::convert::TryFrom;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use crate::emulator::{MAX_CORES, WakeCores};
use crate::isa::{PAGE_OFFSET, WORDS_PER_PAGE};
use crate::mouse::MouseQueue;

pub const PHYSMEM_MAX: u32 = 0x7FF_FFFF;

// ---- Device interrupt lines raised by memory-mapped devices -----------------
pub const SD_INTERRUPT_BIT: u32 = 1 << 3;
pub const VGA_INTERRUPT_BIT: u32 = 1 << 4;
pub const SD2_INTERRUPT_BIT: u32 = 1 << 6;
pub const AUDIO_INTERRUPT_BIT: u32 = 1 << 7;

// ---- VGA geometry ------------------------------------------------------------
pub const FRAME_WIDTH: u32 = 640;
pub const FRAME_HEIGHT: u32 = 480;
pub const TILE_WIDTH: u32 = 8;
pub const PIXEL_FRAME_WIDTH: u32 = FRAME_WIDTH / 2;
pub const PIXEL_FRAME_HEIGHT: u32 = FRAME_HEIGHT / 2;
// Bytes per 8x8 tile (16-bit pixels).
pub const TILE_SIZE: u32 = TILE_WIDTH * TILE_WIDTH * 2;
pub const SPRITE_WIDTH: u32 = 32;
// Bytes per 32x32 sprite (16-bit pixels).
pub const SPRITE_SIZE: u32 = SPRITE_WIDTH * SPRITE_WIDTH * 2;
pub const SPRITE_COUNT: usize = 16;
pub const TILE_FB_WIDTH_TILES: u32 = FRAME_WIDTH / TILE_WIDTH;
pub const TILE_FB_HEIGHT_TILES: u32 = FRAME_HEIGHT / TILE_WIDTH;

// ---- MMIO address map (docs/mem_map.md); END bounds are exclusive ------------
const AUDIO_RING_BUFFER_START: u32 = 0x7FB_8000;
const AUDIO_RING_BUFFER_SIZE: u32 = 0x4000;
const AUDIO_RING_BUFFER_END: u32 = AUDIO_RING_BUFFER_START + AUDIO_RING_BUFFER_SIZE;
// Everything at or above the audio ring is MMIO; RAM ends here.
const IO_START: u32 = AUDIO_RING_BUFFER_START;

const PIXEL_FRAME_BUFFER_START: u32 = 0x7FC_0000;
const PIXEL_FRAME_BUFFER_SIZE: u32 = PIXEL_FRAME_WIDTH * PIXEL_FRAME_HEIGHT * 2;
// Two bytes per tile entry (index + color) in an 80x60 grid.
const TILE_FRAME_BUFFER_SIZE: u32 = TILE_FB_WIDTH_TILES * TILE_FB_HEIGHT_TILES * 2;
// Aligned down to a 4 KiB page below the pixel framebuffer for TLB mappings.
const TILE_FRAME_BUFFER_START: u32 = (PIXEL_FRAME_BUFFER_START - TILE_FRAME_BUFFER_SIZE) & !0xFFF;

const PS2_STREAM: u32 = 0x7FE_5800;
// Reading the PS/2 high byte pops the event (software reads it as a halfword).
const PS2_STREAM_HIGH: u32 = PS2_STREAM + 1;
const UART_TX: u32 = 0x7FE_5802;
const UART_RX: u32 = 0x7FE_5803;
pub const PIT_START: u32 = 0x7FE_5804;
const PIT_END: u32 = PIT_START + 4;
// PS/2 mouse event word: byte 0 peeks, byte 3 pops (software reads a word).
const MOUSE_STREAM_START: u32 = 0x7FE_5808;
const MOUSE_STREAM_POP: u32 = MOUSE_STREAM_START + 3;
const MOUSE_STREAM_END: u32 = MOUSE_STREAM_START + 4;

const SD_DMA_START: u32 = 0x7FE_5810;
const SD2_DMA_START: u32 = 0x7FE_5828;
const SD_DMA_RANGE_SIZE: u32 = 0x18;
const SD_DMA_END: u32 = SD_DMA_START + SD_DMA_RANGE_SIZE;
const SD2_DMA_END: u32 = SD2_DMA_START + SD_DMA_RANGE_SIZE;

const AUDIO_REGS_START: u32 = 0x7FE_5840;
const AUDIO_REGS_END: u32 = AUDIO_REGS_START + 0x14;

// Sprite coordinate registers: per sprite, x then y as signed 16-bit LE values.
const SPRITE_REGISTERS_START: u32 = 0x7FE_5B00;
const SPRITE_REGISTERS_END: u32 = SPRITE_REGISTERS_START + 4 * SPRITE_COUNT as u32;
const TILE_H_SCROLL_START: u32 = 0x7FE_5B40;
const TILE_V_SCROLL_START: u32 = 0x7FE_5B42;
// Each tile pixel is repeated 2^n times.
const TILE_SCALE_REGISTER: u32 = 0x7FE_5B44;
const VGA_STATUS_REGISTER: u32 = 0x7FE_5B46;
const VGA_FRAME_REGISTER_START: u32 = 0x7FE_5B48;
const VGA_FRAME_REGISTER_END: u32 = VGA_FRAME_REGISTER_START + 4;
const CLK_REG_START: u32 = 0x7FE_5B4C;
const CLK_REG_END: u32 = CLK_REG_START + 4;
const PIXEL_H_SCROLL_START: u32 = 0x7FE_5B50;
const PIXEL_V_SCROLL_START: u32 = 0x7FE_5B52;
// Each pixel is repeated 2^(n+1) times.
const PIXEL_SCALE_REGISTER: u32 = 0x7FE_5B54;
const SPRITE_SCALE_START: u32 = 0x7FE_5B60;
const SPRITE_SCALE_END: u32 = SPRITE_SCALE_START + SPRITE_COUNT as u32;

const TILE_MAP_START: u32 = 0x7FE_8000;
const TILE_MAP_SIZE: u32 = 0x8000;
const SPRITE_MAP_START: u32 = 0x7FF_0000;
const SPRITE_MAP_SIZE: u32 = SPRITE_SIZE * SPRITE_COUNT as u32;

// ---- SD DMA engine (register offsets within one SD block) --------------------
const SD_BLOCK_SIZE: usize = 512;
const SD_DMA_BYTES_PER_TICK: u32 = 4;
const SD_DMA_OFFSET_MEM_ADDR: u32 = 0x0;
const SD_DMA_OFFSET_SD_BLOCK: u32 = 0x4;
const SD_DMA_OFFSET_LEN: u32 = 0x8;
const SD_DMA_OFFSET_CTRL: u32 = 0xC;
const SD_CTRL_START: u32 = SD_DMA_START + SD_DMA_OFFSET_CTRL;
const SD_CTRL_END: u32 = SD_CTRL_START + 4;
const SD2_CTRL_START: u32 = SD2_DMA_START + SD_DMA_OFFSET_CTRL;
const SD2_CTRL_END: u32 = SD2_CTRL_START + 4;
const SD_DMA_OFFSET_STATUS: u32 = 0x10;
const SD_DMA_CTRL_START: u32 = 1 << 0;
const SD_DMA_CTRL_DIR_RAM_TO_SD: u32 = 1 << 1;
const SD_DMA_CTRL_IRQ_ENABLE: u32 = 1 << 2;
const SD_DMA_CTRL_INIT: u32 = 1 << 3;
const SD_DMA_CTRL_MASK: u32 =
    SD_DMA_CTRL_START | SD_DMA_CTRL_DIR_RAM_TO_SD | SD_DMA_CTRL_IRQ_ENABLE | SD_DMA_CTRL_INIT;
const SD_DMA_STATUS_BUSY: u32 = 1 << 0;
const SD_DMA_STATUS_DONE: u32 = 1 << 1;
const SD_DMA_STATUS_ERR: u32 = 1 << 2;
const SD_DMA_ERR_NONE: u32 = 0;
const SD_DMA_ERR_BUSY: u32 = 1;
const SD_DMA_ERR_ZERO_LEN: u32 = 2;
const SD_DMA_ERR_NOT_INITIALIZED: u32 = 3;
const SD_INIT_TICKS: u32 = 32;

// ---- Audio device -------------------------------------------------------------
const AUDIO_OFFSET_CTRL: u32 = 0x0;
const AUDIO_CTRL_END: u32 = AUDIO_REGS_START + AUDIO_OFFSET_CTRL + 4;
const AUDIO_OFFSET_STATUS: u32 = 0x4;
const AUDIO_OFFSET_WRITE_IDX: u32 = 0x8;
const AUDIO_OFFSET_READ_IDX: u32 = 0xC;
const AUDIO_OFFSET_WATERMARK: u32 = 0x10;
const AUDIO_SAMPLE_BYTES: u32 = 2;
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 25_000;
// Device ticks model a 100 MHz clock.
const AUDIO_TICKS_PER_SAMPLE: u32 = 100_000_000 / AUDIO_SAMPLE_RATE_HZ;
const AUDIO_CTRL_ENABLE: u32 = 1 << 0;
const AUDIO_CTRL_IRQ_ENABLE: u32 = 1 << 1;
const AUDIO_STATUS_ENABLED: u32 = 1 << 0;
const AUDIO_STATUS_LOW_WATER: u32 = 1 << 1;
const AUDIO_STATUS_UNDERRUN: u32 = 1 << 2;
const AUDIO_STATUS_IRQ_PENDING: u32 = 1 << 3;

// Number of 32-bit RAM words below IO_START.
const RAM_WORDS: usize = (IO_START / 4) as usize;

// Byte `offset` (0..=3) of a little-endian register value.
fn byte_of(value: u32, offset: u32) -> u8 {
    (value >> (8 * offset)) as u8
}

// `value` with byte `offset` (0..=3) replaced by `byte`.
fn with_byte(value: u32, offset: u32, byte: u8) -> u32 {
    let shift = 8 * offset;
    (value & !(0xFF << shift)) | (u32::from(byte) << shift)
}

// Store guest bytes into `word` starting at its byte `offset`; they must fit
// in the word. A full word is a single store; narrower stores merge into the
// word with a compare-and-swap so a concurrent store to the word's other
// bytes is never lost.
fn store_word_bytes(word: &AtomicU32, offset: u32, data: &[u8]) {
    if data.len() == 4 {
        word.store(u32::from_le_bytes(data.try_into().unwrap()), Ordering::SeqCst);
        return;
    }
    let merge = |value: u32| {
        let merged = data
            .iter()
            .enumerate()
            .fold(value, |acc, (i, byte)| with_byte(acc, offset + i as u32, *byte));
        Some(merged)
    };
    let _ = word.try_update(Ordering::SeqCst, Ordering::SeqCst, merge);
}

// Replace one byte of a 16-bit register. Only called under `mmio_lock`, and
// no other thread writes these registers, so load+store cannot lose updates.
fn store_u16_byte(reg: &AtomicU16, offset: u32, byte: u8) {
    let value = with_byte(u32::from(reg.load(Ordering::SeqCst)), offset, byte);
    reg.store(value as u16, Ordering::SeqCst);
}

// Identify which SD card device should receive a host image.
#[derive(Clone, Copy)]
pub enum SdSlot {
    Sd0,
    Sd1,
}

// Allocate `count` zeroed words as atomics. Going through a zeroed `u32`
// allocation lets the host hand out lazily zeroed pages instead of touching
// all of guest RAM at startup.
fn zeroed_atomic_words(count: usize) -> Box<[AtomicU32]> {
    const _: () = assert!(
        std::mem::size_of::<AtomicU32>() == std::mem::size_of::<u32>()
            && std::mem::align_of::<AtomicU32>() == std::mem::align_of::<u32>()
    );
    let words: Box<[u32]> = vec![0u32; count].into_boxed_slice();
    // SAFETY: AtomicU32 has the same size and bit validity as u32 (std docs)
    // and the assertion above checks the alignment matches, so this
    // allocation is valid for, and is later freed as, [AtomicU32].
    unsafe { Box::from_raw(Box::into_raw(words) as *mut [AtomicU32]) }
}

// Extract `out.len()` guest bytes starting at byte `offset` of `word`.
fn word_bytes(word: u32, offset: u32, out: &mut [u8]) {
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = byte_of(word, offset + i as u32);
    }
}

// Countdowns of the devices that advance once per device tick. The core that
// ticks the devices (core 0) owns one and lends it to tick_pit and
// tick_audio. They are plain integers because nothing else reads them: as
// shared atomics they cost that core one or two locked stores on every tick,
// which no other core pays.
#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub struct DeviceClock {
    pit_countdown: u32,
    audio_sample_countdown: u32,
}

impl DeviceClock {
    // Account for ticks known to contain no expiry or sample. A stopped PIT
    // stays at zero, and a running countdown may reach zero on the last tick.
    pub(crate) fn skip_quiet_ticks(&mut self, ticks: u32, ticks_audio: bool) {
        self.pit_countdown = self.pit_countdown.saturating_sub(ticks);
        if ticks_audio {
            self.audio_sample_countdown -= ticks;
        }
    }
}

// A range of guest memory outside RAM that is plain storage: reads return
// what was last stored and nothing else happens. It is laid out like RAM, as
// SeqCst `AtomicU32` words with guest byte i of a word in bits 8i..8i+7, so
// cores and the graphics thread use it concurrently without a lock.
pub struct WordBuffer {
    // Guest address of the first byte; a multiple of 4, so an aligned guest
    // access lies in one word and `addr % 4` is its byte offset there.
    base: u32,
    words: Box<[AtomicU32]>,
}

impl WordBuffer {
    // `size` bytes at guest address `base`, every byte reset to `fill`.
    fn new(base: u32, size: u32, fill: u8) -> Self {
        assert!(
            base.is_multiple_of(4) && size.is_multiple_of(4),
            "WordBuffer: base 0x{:08X} and size 0x{:X} must both be multiples of 4",
            base,
            size
        );
        let mut words = zeroed_atomic_words((size / 4) as usize);
        if fill != 0 {
            for word in words.iter_mut() {
                *word.get_mut() = u32::from_le_bytes([fill; 4]);
            }
        }
        WordBuffer { base, words }
    }

    // Size in guest bytes.
    pub fn size_bytes(&self) -> usize {
        self.words.len() * 4
    }

    // Whether guest address `addr` is inside the buffer.
    fn contains(&self, addr: u32) -> bool {
        (addr.wrapping_sub(self.base) as usize) < self.size_bytes()
    }

    // The word holding guest address `addr`, which must be inside the buffer.
    fn word(&self, addr: u32) -> &AtomicU32 {
        &self.words[((addr - self.base) / 4) as usize]
    }

    // The buffer's guest bytes, each word read once. Stores made while this
    // runs may or may not be in the result.
    pub fn snapshot(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.size_bytes());
        for word in self.words.iter() {
            bytes.extend_from_slice(&word.load(Ordering::SeqCst).to_le_bytes());
        }
        bytes
    }
}

// VGA state shared between guest MMIO and the graphics thread.
pub struct VgaState {
    pub pixel_frame_buffer: WordBuffer,
    pub tile_frame_buffer: WordBuffer,
    pub tile_map: WordBuffer,
    pub sprite_pixels: WordBuffer,
    // Per sprite: x in bits 15:0, y in bits 31:16 (signed 16-bit each).
    pub sprite_coords: [AtomicU32; SPRITE_COUNT],
    pub sprite_scales: [AtomicU8; SPRITE_COUNT],
    pub tile_hscroll: AtomicU16,
    pub tile_vscroll: AtomicU16,
    pub pixel_hscroll: AtomicU16,
    pub pixel_vscroll: AtomicU16,
    pub tile_scale: AtomicU8,
    pub pixel_scale: AtomicU8,
    // Written by the graphics thread only; read-only to the guest.
    pub status: AtomicU8,
    pub frame: AtomicU32,
}

impl VgaState {
    fn new() -> Self {
        VgaState {
            pixel_frame_buffer: WordBuffer::new(PIXEL_FRAME_BUFFER_START, PIXEL_FRAME_BUFFER_SIZE, 0),
            tile_frame_buffer: WordBuffer::new(TILE_FRAME_BUFFER_START, TILE_FRAME_BUFFER_SIZE, 0),
            tile_map: WordBuffer::new(TILE_MAP_START, TILE_MAP_SIZE, 0),
            // Sprite pixels reset to 0xFFFF, which is transparent.
            sprite_pixels: WordBuffer::new(SPRITE_MAP_START, SPRITE_MAP_SIZE, 0xFF),
            sprite_coords: std::array::from_fn(|_| AtomicU32::new(0)),
            sprite_scales: std::array::from_fn(|_| AtomicU8::new(0)),
            tile_hscroll: AtomicU16::new(0),
            tile_vscroll: AtomicU16::new(0),
            pixel_hscroll: AtomicU16::new(0),
            pixel_vscroll: AtomicU16::new(0),
            tile_scale: AtomicU8::new(0),
            pixel_scale: AtomicU8::new(0),
            status: AtomicU8::new(0),
            frame: AtomicU32::new(0),
        }
    }
}

// SD card storage indexed by block, plus DMA register state.
// Invariants: dma_remaining > 0 while dma_active, except during the final
// word's copy (between tick() and complete_dma(), both on the device-ticking
// thread); BUSY status implies a DMA or init sequence is active; image_len is the exported image length and
// grows when writes land past it.
struct SdCard {
    storage: HashMap<u32, Vec<u8>>,
    image_len: u64,
    dma_mem_addr: u32,
    dma_sd_block: u32,
    dma_len: u32,
    dma_ctrl: u32,
    dma_status: u32,
    dma_err: u32,
    dma_active: bool,
    dma_mem_cursor: u32,
    dma_sd_byte_cursor: u64,
    dma_remaining: u32,
    dma_ticks_per_word: u32,
    dma_tick_countdown: u32,
    init_active: bool,
    init_ticks_remaining: u32,
    initialized: bool,
}

// What one SD engine tick asks the memory system to do.
enum SdTick {
    Idle,
    RaiseInterrupt,
    // Move `bytes` between RAM at `mem_addr` and the card at `sd_offset`.
    // If `last`, the caller must then call SdCard::complete_dma(), which
    // publishes DONE and says whether to raise the interrupt.
    Transfer {
        mem_addr: u32,
        sd_offset: u64,
        bytes: u32,
        to_sd: bool,
        last: bool,
    },
}

impl SdCard {
    // Create an empty SD device with reset DMA state.
    fn new(dma_ticks_per_word: u32) -> Self {
        SdCard {
            storage: HashMap::new(),
            image_len: 0,
            dma_mem_addr: 0,
            dma_sd_block: 0,
            dma_len: 0,
            dma_ctrl: 0,
            dma_status: 0,
            dma_err: SD_DMA_ERR_NONE,
            dma_active: false,
            dma_mem_cursor: 0,
            dma_sd_byte_cursor: 0,
            dma_remaining: 0,
            dma_ticks_per_word: dma_ticks_per_word.max(1),
            dma_tick_countdown: 0,
            init_active: false,
            init_ticks_remaining: 0,
            initialized: false,
        }
    }

    // Report a command issued while busy without disturbing the running one.
    fn reject_if_busy(&mut self) -> bool {
        if self.dma_status & SD_DMA_STATUS_BUSY != 0 {
            self.dma_err = SD_DMA_ERR_BUSY;
            self.dma_status |= SD_DMA_STATUS_ERR;
            true
        } else {
            false
        }
    }

    // Start the SD initialization sequence; completes after SD_INIT_TICKS.
    fn start_init(&mut self) -> bool {
        if self.reject_if_busy() {
            return false;
        }
        self.dma_active = false;
        self.dma_remaining = 0;
        self.dma_tick_countdown = 0;
        self.dma_err = SD_DMA_ERR_NONE;
        self.dma_status = SD_DMA_STATUS_BUSY;
        self.init_active = true;
        self.init_ticks_remaining = SD_INIT_TICKS;
        self.initialized = false;
        false
    }

    // Start a DMA transfer from the current registers. Returns true if the
    // command failed immediately and the interrupt should be raised now.
    fn start_dma(&mut self) -> bool {
        if self.reject_if_busy() {
            return false;
        }
        let irq_enable = self.dma_ctrl & SD_DMA_CTRL_IRQ_ENABLE != 0;
        // SD_DMA_LEN is in blocks; the engine counts bytes (32-bit truncation).
        let len_bytes = self.dma_len.wrapping_mul(SD_BLOCK_SIZE as u32);
        let error = if !self.initialized {
            Some(SD_DMA_ERR_NOT_INITIALIZED)
        } else if len_bytes == 0 {
            Some(SD_DMA_ERR_ZERO_LEN)
        } else {
            None
        };
        if let Some(err) = error {
            self.dma_err = err;
            self.dma_status = SD_DMA_STATUS_DONE | SD_DMA_STATUS_ERR;
            self.dma_active = false;
            return irq_enable;
        }
        self.dma_mem_cursor = self.dma_mem_addr & !0x3;
        self.dma_sd_byte_cursor = u64::from(self.dma_sd_block) * SD_BLOCK_SIZE as u64;
        self.dma_remaining = len_bytes;
        self.dma_err = SD_DMA_ERR_NONE;
        self.dma_status = SD_DMA_STATUS_BUSY;
        self.dma_active = true;
        self.dma_tick_countdown = 0;
        false
    }

    // Read one byte of the DMA register block. STATUS.ERR mirrors ERR != 0.
    fn read_reg_byte(&self, offset: u32) -> u8 {
        let value = match offset & !3 {
            SD_DMA_OFFSET_MEM_ADDR => self.dma_mem_addr,
            SD_DMA_OFFSET_SD_BLOCK => self.dma_sd_block,
            SD_DMA_OFFSET_LEN => self.dma_len,
            SD_DMA_OFFSET_CTRL => self.dma_ctrl,
            SD_DMA_OFFSET_STATUS => {
                if self.dma_err != SD_DMA_ERR_NONE {
                    self.dma_status | SD_DMA_STATUS_ERR
                } else {
                    self.dma_status & !SD_DMA_STATUS_ERR
                }
            }
            _ => self.dma_err,
        };
        byte_of(value, offset & 3)
    }

    // Write one byte of the DMA register block. CTRL.START/INIT are command
    // strobes that clear once observed; any write to STATUS clears DONE/ERR.
    // Returns true when the write requires an immediate interrupt.
    fn write_reg_byte(&mut self, offset: u32, value: u8) -> bool {
        let byte = offset & 3;
        match offset & !3 {
            SD_DMA_OFFSET_MEM_ADDR => self.dma_mem_addr = with_byte(self.dma_mem_addr, byte, value),
            SD_DMA_OFFSET_SD_BLOCK => self.dma_sd_block = with_byte(self.dma_sd_block, byte, value),
            SD_DMA_OFFSET_LEN => self.dma_len = with_byte(self.dma_len, byte, value),
            SD_DMA_OFFSET_CTRL => {
                let ctrl = with_byte(self.dma_ctrl, byte, value) & SD_DMA_CTRL_MASK;
                self.dma_ctrl = ctrl & !(SD_DMA_CTRL_START | SD_DMA_CTRL_INIT);
                if ctrl & SD_DMA_CTRL_INIT != 0 {
                    return self.start_init();
                }
                if ctrl & SD_DMA_CTRL_START != 0 {
                    return self.start_dma();
                }
            }
            SD_DMA_OFFSET_STATUS => {
                self.dma_status &= !(SD_DMA_STATUS_DONE | SD_DMA_STATUS_ERR);
                self.dma_err = SD_DMA_ERR_NONE;
            }
            // SD_DMA_ERR is read-only; writes are ignored.
            _ => {}
        }
        false
    }

    // Whether an init sequence or a DMA is in progress: the only states in
    // which a device tick does anything (see tick()).
    fn has_work(&self) -> bool {
        self.init_active || self.dma_active
    }

    // Advance the init sequence or DMA engine by one device tick.
    fn tick(&mut self) -> SdTick {
        let irq_enable = self.dma_ctrl & SD_DMA_CTRL_IRQ_ENABLE != 0;
        if self.init_active {
            self.init_ticks_remaining = self.init_ticks_remaining.saturating_sub(1);
            if self.init_ticks_remaining != 0 {
                return SdTick::Idle;
            }
            self.init_active = false;
            self.initialized = true;
            self.dma_status = (self.dma_status & !SD_DMA_STATUS_BUSY) | SD_DMA_STATUS_DONE;
            return if irq_enable { SdTick::RaiseInterrupt } else { SdTick::Idle };
        }
        if !self.dma_active {
            return SdTick::Idle;
        }
        if self.dma_tick_countdown > 0 {
            self.dma_tick_countdown -= 1;
            return SdTick::Idle;
        }
        self.dma_tick_countdown = self.dma_ticks_per_word - 1;
        let bytes = self.dma_remaining.min(SD_DMA_BYTES_PER_TICK);
        let (mem_addr, sd_offset) = (self.dma_mem_cursor, self.dma_sd_byte_cursor);
        self.dma_mem_cursor = self.dma_mem_cursor.wrapping_add(bytes);
        self.dma_sd_byte_cursor = self.dma_sd_byte_cursor.wrapping_add(u64::from(bytes));
        self.dma_remaining -= bytes;
        // The final word keeps BUSY set: the caller moves it without the card
        // lock and then calls complete_dma(), so no core can observe DONE
        // before the last byte has reached RAM (or been read from RAM).
        SdTick::Transfer {
            mem_addr,
            sd_offset,
            bytes,
            to_sd: self.dma_ctrl & SD_DMA_CTRL_DIR_RAM_TO_SD != 0,
            last: self.dma_remaining == 0,
        }
    }

    // Retire a DMA whose final word has been moved: clear BUSY, publish DONE
    // (and ERR if set), and return whether the completion interrupt fires.
    fn complete_dma(&mut self) -> bool {
        self.dma_active = false;
        self.dma_status = (self.dma_status & !SD_DMA_STATUS_BUSY) | SD_DMA_STATUS_DONE;
        if self.dma_err != SD_DMA_ERR_NONE {
            self.dma_status |= SD_DMA_STATUS_ERR;
        }
        self.dma_ctrl & SD_DMA_CTRL_IRQ_ENABLE != 0
    }

    // Read a byte from storage; unwritten blocks read as 0.
    fn read_storage_byte(&self, byte_offset: u64) -> u8 {
        let block = (byte_offset / SD_BLOCK_SIZE as u64) as u32;
        let offset = (byte_offset % SD_BLOCK_SIZE as u64) as usize;
        self.storage.get(&block).map_or(0, |b| b[offset])
    }

    // Write a byte to storage, allocating its block and growing the image.
    fn write_storage_byte(&mut self, byte_offset: u64, value: u8) {
        let block = (byte_offset / SD_BLOCK_SIZE as u64) as u32;
        let offset = (byte_offset % SD_BLOCK_SIZE as u64) as usize;
        self.storage
            .entry(block)
            .or_insert_with(|| vec![0; SD_BLOCK_SIZE])[offset] = value;
        self.image_len = self.image_len.max(byte_offset + 1);
    }

    // Replace storage with a raw image starting at block 0.
    fn load_image(&mut self, image: &[u8]) {
        self.storage.clear();
        self.image_len = image.len() as u64;
        for (index, chunk) in image.chunks(SD_BLOCK_SIZE).enumerate() {
            let mut block = vec![0u8; SD_BLOCK_SIZE];
            block[..chunk.len()].copy_from_slice(chunk);
            self.storage.insert(index as u32, block);
        }
    }

    // Serialize storage as a raw image covering [0, image_len), zero-filling gaps.
    fn dump_image(&self) -> Vec<u8> {
        let len =
            usize::try_from(self.image_len).expect("SD: image length exceeds host address space");
        let mut image = vec![0u8; len];
        for (&block_index, block) in &self.storage {
            let start = block_index as usize * SD_BLOCK_SIZE;
            if start < len {
                let end = (start + SD_BLOCK_SIZE).min(len);
                image[start..end].copy_from_slice(&block[..end - start]);
            }
        }
        image
    }
}

// Fixed-format PCM sink exposed through MMIO registers plus a byte ring.
// Software writes PCM bytes and advances WRITE_IDX; the device advances
// READ_IDX at the sample rate and raises an interrupt only when LOW_WATER
// goes from false to true while IRQ delivery is enabled.
// Invariants:
// - read_idx always stays normalized to the ring size
// - UNDERRUN clears when playback is disabled or software publishes at least
//   one full sample again
struct AudioDevice {
    ring: Vec<u8>,
    ctrl: u32,
    write_idx: u32,
    read_idx: u32,
    watermark: u32,
    underrun: bool,
}

impl AudioDevice {
    // Create an audio device with an empty ring.
    fn new() -> Self {
        AudioDevice {
            ring: vec![0; AUDIO_RING_BUFFER_SIZE as usize],
            ctrl: 0,
            write_idx: 0,
            read_idx: 0,
            watermark: 0,
            underrun: false,
        }
    }

    // Unread PCM bytes between producer and consumer.
    fn buffered_bytes(&self) -> u32 {
        let write = self.write_idx % AUDIO_RING_BUFFER_SIZE;
        if write >= self.read_idx {
            write - self.read_idx
        } else {
            AUDIO_RING_BUFFER_SIZE - (self.read_idx - write)
        }
    }

    // Whether unread data is at or below the watermark (this is also the
    // IRQ-pending condition).
    fn low_water(&self) -> bool {
        self.buffered_bytes() <= self.watermark
    }

    fn enabled(&self) -> bool {
        self.ctrl & AUDIO_CTRL_ENABLE != 0
    }

    // Whether this change crossed into low water with IRQs enabled.
    fn low_water_edge(&self, was_low_water: bool) -> bool {
        !was_low_water && self.low_water() && self.ctrl & AUDIO_CTRL_IRQ_ENABLE != 0
    }

    // Guest-visible status register.
    fn status(&self) -> u32 {
        let mut status = 0;
        if self.enabled() {
            status |= AUDIO_STATUS_ENABLED;
        }
        if self.low_water() {
            status |= AUDIO_STATUS_LOW_WATER | AUDIO_STATUS_IRQ_PENDING;
        }
        if self.underrun {
            status |= AUDIO_STATUS_UNDERRUN;
        }
        status
    }

    // Read one byte of the register window.
    fn read_reg_byte(&self, offset: u32) -> u8 {
        let value = match offset & !3 {
            AUDIO_OFFSET_CTRL => self.ctrl,
            AUDIO_OFFSET_STATUS => self.status(),
            AUDIO_OFFSET_WRITE_IDX => self.write_idx,
            AUDIO_OFFSET_READ_IDX => self.read_idx,
            _ => self.watermark,
        };
        byte_of(value, offset & 3)
    }

    // Write one byte of the register window. STATUS and READ_IDX are
    // read-only; writing them is a guest bug and stops the emulator.
    fn write_reg_byte(&mut self, offset: u32, value: u8) {
        let byte = offset & 3;
        match offset & !3 {
            AUDIO_OFFSET_CTRL => {
                self.ctrl = with_byte(self.ctrl, byte, value)
                    & (AUDIO_CTRL_ENABLE | AUDIO_CTRL_IRQ_ENABLE);
                if !self.enabled() {
                    self.underrun = false;
                }
            }
            AUDIO_OFFSET_WRITE_IDX => self.write_idx = with_byte(self.write_idx, byte, value),
            AUDIO_OFFSET_WATERMARK => self.watermark = with_byte(self.watermark, byte, value),
            reg => panic!(
                "MMIO: attempting to write read-only audio {} register (0x{:08X})",
                if reg == AUDIO_OFFSET_STATUS { "status" } else { "read index" },
                AUDIO_REGS_START + reg
            ),
        }
    }

    // Consume one sample now. Disabled playback outputs silence without
    // moving READ_IDX; enabled playback with an empty ring latches UNDERRUN
    // and outputs signed zero.
    fn consume_sample_now(&mut self) -> i16 {
        if !self.enabled() {
            return 0;
        }
        if self.buffered_bytes() < AUDIO_SAMPLE_BYTES {
            self.underrun = true;
            return 0;
        }
        let lo = self.ring[self.read_idx as usize];
        let hi = self.ring[((self.read_idx + 1) % AUDIO_RING_BUFFER_SIZE) as usize];
        self.read_idx = (self.read_idx + AUDIO_SAMPLE_BYTES) % AUDIO_RING_BUFFER_SIZE;
        i16::from_le_bytes([lo, hi])
    }
}

// An SD card locked for a change that may start or finish its work. Dropping
// the guard stores the card's `has_work()` into the flag the device-ticking
// core reads without the lock. The store happens in `drop`, which runs
// before the guard's fields are dropped, so the card is still locked.
struct SdCardGuard<'a> {
    card: std::sync::MutexGuard<'a, SdCard>,
    active: &'a AtomicBool,
}

impl std::ops::Deref for SdCardGuard<'_> {
    type Target = SdCard;
    fn deref(&self) -> &SdCard {
        &self.card
    }
}

impl std::ops::DerefMut for SdCardGuard<'_> {
    fn deref_mut(&mut self) -> &mut SdCard {
        &mut self.card
    }
}

impl Drop for SdCardGuard<'_> {
    fn drop(&mut self) {
        self.active.store(self.card.has_work(), Ordering::SeqCst);
    }
}

// One core's side of `Memory::timing_writes`. Every burst takes and releases
// it, so it has host cache lines to itself: cores that shared one would spend
// most of a short burst waiting for each other's (128 bytes, because adjacent
// 64-byte lines are fetched in pairs).
#[repr(align(128))]
#[derive(Default)]
struct TimingGuard(RwLock<()>);

// Guest RAM, MMIO devices, and their architecturally visible state.
pub struct Memory {
    ram: Box<[AtomicU32]>,
    mmio_lock: Mutex<()>,
    // A burst holds its own core's read guard while it assumes stable timing
    // registers. Timing writes hold the write guards of all cores before
    // publishing any new values; `mmio_lock` keeps them from taking those at
    // the same time as another write. Bursts never access MMIO while holding
    // a guard.
    timing_writes: [TimingGuard; MAX_CORES],
    wakes: Option<Arc<WakeCores>>,
    vga: VgaState,
    // Host key events waiting for the guest; `input_pending` mirrors
    // "non-empty" so every core can poll it each tick without locking.
    input: Mutex<VecDeque<u16>>,
    input_pending: AtomicBool,
    // Host mouse events waiting for the guest; `mouse_pending` mirrors
    // "non-empty" for lock-free per-tick polling like `input_pending`.
    mouse: Mutex<MouseQueue>,
    mouse_pending: AtomicBool,
    pit_reload: AtomicU32,
    clk_divider: AtomicU32,
    sd_cards: [Mutex<SdCard>; 2],
    // `sd_active[i]` mirrors `sd_cards[i].has_work()`. It is stored only
    // while that card's lock is held, after anything that can start or
    // finish work, so it never says "idle" about a card that has work once
    // the lock is released; the device-ticking core reads it without the
    // lock and skips an idle card. (It used to lock both cards on every
    // tick, which made core 0 run at a third of the other cores' speed.)
    sd_active: [AtomicBool; 2],
    // Counts the bytes the guest has stored to either card's registers. A
    // transfer takes microseconds, too short to be sure to see it in
    // `sd_active` from another thread; a count that has changed tells that
    // the guest used a card in the meantime.
    sd_stores: AtomicU32,
    audio: Mutex<AudioDevice>,
    // Mirrors AUDIO_CTRL.ENABLE while holding the audio lock, so an idle
    // core 0 can decide whether tick-driven audio still needs device ticks.
    audio_enabled: AtomicBool,
    // Device interrupt bits raised since core 0 last collected them.
    pending_interrupt: AtomicU32,
    use_uart_rx: bool,
}

impl Memory {
    // Create guest memory initialized from a sparse byte image (bytes at or
    // above IO_START are ignored) with every device reset.
    pub fn new(ram: HashMap<u32, u8>, use_uart_rx: bool, sd_dma_ticks_per_word: u32) -> Memory {
        let mut words = zeroed_atomic_words(RAM_WORDS);
        for (addr, value) in ram {
            if addr < IO_START {
                let word = words[(addr / 4) as usize].get_mut();
                *word = with_byte(*word, addr % 4, value);
            }
        }
        Memory {
            ram: words,
            mmio_lock: Mutex::new(()),
            timing_writes: Default::default(),
            wakes: None,
            vga: VgaState::new(),
            input: Mutex::new(VecDeque::new()),
            input_pending: AtomicBool::new(false),
            mouse: Mutex::new(MouseQueue::new()),
            mouse_pending: AtomicBool::new(false),
            pit_reload: AtomicU32::new(0),
            clk_divider: AtomicU32::new(0),
            sd_cards: [
                Mutex::new(SdCard::new(sd_dma_ticks_per_word)),
                Mutex::new(SdCard::new(sd_dma_ticks_per_word)),
            ],
            sd_active: [AtomicBool::new(false), AtomicBool::new(false)],
            sd_stores: AtomicU32::new(0),
            audio: Mutex::new(AudioDevice::new()),
            audio_enabled: AtomicBool::new(false),
            pending_interrupt: AtomicU32::new(0),
            use_uart_rx,
        }
    }

    // The VGA buffer containing `addr`, if any. The pixel framebuffer comes
    // first: it takes nearly all of a drawing guest's stores.
    fn vga_buffer(&self, addr: u32) -> Option<&WordBuffer> {
        let vga = &self.vga;
        [&vga.pixel_frame_buffer, &vga.tile_frame_buffer, &vga.tile_map, &vga.sprite_pixels]
            .into_iter()
            .find(|buffer| buffer.contains(addr))
    }

    // The word of plain storage containing `addr`: RAM or a VGA buffer. None
    // for a device register, whose accesses go through `mmio_transaction`.
    // Guest byte `addr % 4` of the word is the byte at `addr`.
    fn storage_word(&self, addr: u32) -> Option<&AtomicU32> {
        if addr < IO_START {
            return Some(&self.ram[(addr / 4) as usize]);
        }
        self.vga_buffer(addr).map(|buffer| buffer.word(addr))
    }

    // Borrow a whole physical page of plain storage. Its words stay at
    // fixed addresses for this Memory's lifetime and still require SeqCst
    // accesses. Page zero goes through the usual null-address diagnostics.
    pub(crate) fn storage_page(&self, page: u32) -> Option<&[AtomicU32; WORDS_PER_PAGE]> {
        debug_assert_eq!(page & PAGE_OFFSET, 0);
        if page == 0 {
            return None;
        }
        let (words, offset) = if page < IO_START {
            (&self.ram, page)
        } else {
            let buffer = self.vga_buffer(page)?;
            (&buffer.words, page - buffer.base)
        };
        let start = (offset / 4) as usize;
        words.get(start..start + WORDS_PER_PAGE)?.try_into().ok()
    }

    // Prevent another core from publishing a divider, PIT reload, or SD
    // command until these instructions and their elapsed ticks are accounted for.
    pub(crate) fn hold_timing_writes(&self, core: u32) -> RwLockReadGuard<'_, ()> {
        self.timing_writes[core as usize].0.read().unwrap()
    }

    // Share wake slots before handing memory to the cores and display.
    pub(crate) fn set_wakes(&mut self, wakes: Option<Arc<WakeCores>>) {
        self.wakes = wakes;
    }

    // Input, new DMA work, and device edges all need core 0 to poll devices.
    // Callers publish the relevant state before sending this notification.
    fn wake_device_core(&self) {
        if let Some(wakes) = &self.wakes {
            wakes.notify(0);
        }
    }

    // Warn when guest code reads the null physical address.
    fn warn_null_read(addr: u32) {
        if addr == 0 {
            println!("Warning: reading from physical address 0x00000000");
        }
    }

    // Warn when guest code writes the null physical address.
    fn warn_null_write(addr: u32, data: u8) {
        if addr == 0 {
            println!("Warning: writing to physical address 0x00000000: 0x{:08X}", data);
        }
    }

    // ---- Shared state accessors ------------------------------------------

    // VGA state for the graphics thread.
    pub fn vga(&self) -> &VgaState {
        &self.vga
    }

    // Queue a host key event for the guest (PS/2 stream or UART RX). The
    // flag is published while the queue is still locked, as `pop_input` does:
    // published after the lock was released, a pop that emptied the queue in
    // between cleared the flag first, and this store then left it set over an
    // empty queue (an interrupt with no key behind it).
    pub fn push_input(&self, event: u16) {
        let mut queue = self.input.lock().unwrap();
        queue.push_back(event);
        self.input_pending.store(true, Ordering::SeqCst);
        drop(queue);
        self.wake_device_core();
    }

    // Pop the next queued input event (0 if none).
    fn pop_input(&self) -> u16 {
        let mut queue = self.input.lock().unwrap();
        let value = queue.pop_front().unwrap_or(0);
        self.input_pending.store(!queue.is_empty(), Ordering::SeqCst);
        value
    }

    // Whether input is waiting in the PS/2/UART queue.
    pub fn has_pending_input(&self) -> bool {
        self.input_pending.load(Ordering::SeqCst)
    }

    // Queue host mouse state for the guest (docs/mem_map.md "PS/2 mouse").
    // `buttons` uses the event-word button bits; motion is in guest screen
    // pixels with +dy = down and +wheel = scroll toward the user.
    pub fn push_mouse(&self, buttons: u8, dx: i32, dy: i32, wheel: i32) {
        let mut queue = self.mouse.lock().unwrap();
        queue.push(buttons, dx, dy, wheel);
        self.mouse_pending.store(!queue.is_empty(), Ordering::SeqCst);
        drop(queue);
        self.wake_device_core();
    }

    // Pop the oldest mouse event word (0 if none).
    fn pop_mouse(&self) -> u32 {
        let mut queue = self.mouse.lock().unwrap();
        let value = queue.pop();
        self.mouse_pending.store(!queue.is_empty(), Ordering::SeqCst);
        value
    }

    // Whether a mouse event is waiting for the guest.
    pub fn has_pending_mouse(&self) -> bool {
        self.mouse_pending.load(Ordering::SeqCst)
    }

    // Current clock-divider register value (read every tick by every core).
    pub fn clock_divider(&self) -> u32 {
        self.clk_divider.load(Ordering::SeqCst)
    }

    // The programmed reload applies when the core-0 timer reaches its deadline.
    pub(crate) fn pit_reload(&self) -> u32 {
        self.pit_reload.load(Ordering::SeqCst)
    }

    // Publish a device interrupt without discarding concurrently raised ones.
    pub fn raise_pending_interrupt(&self, interrupt_bit: u32) {
        self.pending_interrupt.fetch_or(interrupt_bit, Ordering::SeqCst);
        self.wake_device_core();
    }

    // Take (and clear) the device interrupts raised since the last call.
    pub fn check_interrupts(&self) -> u32 {
        // Core 0 calls this every tick; avoid a read-modify-write when idle.
        if self.pending_interrupt.load(Ordering::SeqCst) == 0 {
            return 0;
        }
        self.pending_interrupt.swap(0, Ordering::SeqCst)
    }

    // ---- CPU-facing accesses (naturally aligned) ---------------------------

    // Read one byte from RAM or MMIO.
    pub fn read(&self, addr: u32) -> u8 {
        let Some(word) = self.storage_word(addr) else {
            return self.mmio_transaction(|m| m.read_mmio_byte(addr));
        };
        Self::warn_null_read(addr);
        byte_of(word.load(Ordering::SeqCst), addr % 4)
    }

    // Read an aligned little-endian halfword (the address is aligned down).
    pub fn read_u16(&self, addr: u32) -> u16 {
        let addr = addr & !1;
        if let Some(word) = self.storage_word(addr) {
            Self::warn_null_read(addr);
            return (word.load(Ordering::SeqCst) >> (8 * (addr % 4))) as u16;
        }
        let mut bytes = [0; 2];
        self.mmio_transaction(|m| m.read_mmio_bytes(addr, &mut bytes));
        u16::from_le_bytes(bytes)
    }

    // Read an aligned little-endian word (the address is aligned down).
    pub fn read_u32(&self, addr: u32) -> u32 {
        let addr = addr & !3;
        if let Some(word) = self.storage_word(addr) {
            Self::warn_null_read(addr);
            return word.load(Ordering::SeqCst);
        }
        let mut bytes = [0; 4];
        self.mmio_transaction(|m| m.read_mmio_bytes(addr, &mut bytes));
        u32::from_le_bytes(bytes)
    }

    // Write one byte to RAM or MMIO.
    pub fn write(&self, addr: u32, data: u8) {
        self.write_aligned(addr, &[data]);
    }

    // Write an aligned little-endian halfword (the address is aligned down).
    pub fn write_u16(&self, addr: u32, data: u16) {
        self.write_aligned(addr & !1, &data.to_le_bytes());
    }

    // Write an aligned little-endian word (the address is aligned down).
    pub fn write_u32(&self, addr: u32, data: u32) {
        self.write_aligned(addr & !3, &data.to_le_bytes());
    }

    // Write an aligned value that is either inside one word of storage or
    // all device registers.
    fn write_aligned(&self, addr: u32, data: &[u8]) {
        let Some(word) = self.storage_word(addr) else {
            self.mmio_transaction(|m| m.write_mmio_bytes(addr, data));
            return;
        };
        Self::warn_null_write(addr, data[0]);
        store_word_bytes(word, addr % 4, data);
    }

    // Atomically replace the aligned word at `addr` with `update(old)` and
    // return the old value. Storage uses a compare-and-swap loop (so `update`
    // may run more than once); a device register holds `mmio_lock` across the
    // read and write.
    pub fn atomic_update_u32(&self, addr: u32, update: impl Fn(u32) -> u32) -> u32 {
        let addr = addr & !3;
        let Some(word) = self.storage_word(addr) else {
            return self.mmio_transaction(|m| {
                let mut prev = [0; 4];
                m.read_mmio_bytes(addr, &mut prev);
                let prev = u32::from_le_bytes(prev);
                m.write_mmio_bytes(addr, &update(prev).to_le_bytes());
                prev
            });
        };
        word.try_update(Ordering::SeqCst, Ordering::SeqCst, |prev| Some(update(prev)))
            .unwrap()
    }

    // ---- Byte ranges (SD DMA and tests) -------------------------------------

    // Read a contiguous physical range byte by byte (an aligned RAM word is
    // read with one load). Used by SD DMA, which moves aligned words.
    //
    // Only RAM takes the one-load path. A beat to or from a VGA buffer moves
    // a byte at a time, as it did while those buffers were device memory: a
    // core that looks at the word in the middle of a beat can see it half
    // moved, and docs/mem_map.md does not say that a beat is atomic.
    pub fn read_phys_range(&self, addr: u32, out: &mut [u8]) {
        if out.len() == 4 && addr.is_multiple_of(4) && addr < IO_START {
            word_bytes(self.ram[(addr / 4) as usize].load(Ordering::SeqCst), 0, out);
            return;
        }
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.read(addr + i as u32);
        }
    }

    // Write a contiguous physical range; see `read_phys_range`.
    pub fn write_phys_range(&self, addr: u32, data: &[u8]) {
        if data.len() == 4 && addr.is_multiple_of(4) && addr < IO_START {
            store_word_bytes(&self.ram[(addr / 4) as usize], 0, data);
            return;
        }
        for (i, byte) in data.iter().enumerate() {
            self.write(addr + i as u32, *byte);
        }
    }

    // ---- MMIO --------------------------------------------------------------

    // Run one guest-visible device-register access under `mmio_lock`.
    // Afterwards the audio device recovers from underrun if refilled and
    // raises its interrupt if the access crossed into low water, so multi-byte
    // writes are judged on their final value, never an intermediate byte.
    // (The VGA buffers never get here: see `storage_word`. A store to one
    // cannot change what the audio device holds, so skipping this for them
    // changes nothing the guest can see.)
    fn mmio_transaction<R>(&self, access: impl FnOnce(&Self) -> R) -> R {
        let _guard = self.mmio_lock.lock().unwrap();
        let was_low_water = self.audio.lock().unwrap().low_water();
        let result = access(self);
        let mut audio = self.audio.lock().unwrap();
        if audio.buffered_bytes() >= AUDIO_SAMPLE_BYTES {
            audio.underrun = false;
        }
        if audio.low_water_edge(was_low_water) {
            self.raise_pending_interrupt(AUDIO_INTERRUPT_BIT);
        }
        result
    }

    // Lock-free register (and its base) containing `addr`, if any.
    fn lockfree_register(&self, addr: u32) -> Option<(&AtomicU32, u32)> {
        match addr {
            PIT_START..PIT_END => Some((&self.pit_reload, PIT_START)),
            CLK_REG_START..CLK_REG_END => Some((&self.clk_divider, CLK_REG_START)),
            _ => None,
        }
    }

    // Read contiguous MMIO bytes. Caller holds `mmio_lock`.
    fn read_mmio_bytes(&self, addr: u32, out: &mut [u8]) {
        // The frame counter is advanced by the display thread, which does
        // not take `mmio_lock`. Load it once for the whole access: read a
        // byte at a time, a carry between two loads gives the guest a value
        // the counter never held (0x01FF on the way from 0x00FF to 0x0100).
        if addr >= VGA_FRAME_REGISTER_START && addr + out.len() as u32 <= VGA_FRAME_REGISTER_END {
            let frame = self.vga.frame.load(Ordering::SeqCst);
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = byte_of(frame, addr - VGA_FRAME_REGISTER_START + i as u32);
            }
            return;
        }
        // A full-width read of an input stream takes its event with one
        // queue operation. Read a byte at a time, the low bytes peek and the
        // last byte pops, each under its own queue lock, and the host thread
        // that queues events does not take `mmio_lock`. An event that
        // arrived between the peek of an empty stream and the pop was then
        // consumed while the guest saw only its top byte.
        if addr == PS2_STREAM && out.len() == 2 && !self.use_uart_rx {
            out.copy_from_slice(&self.pop_input().to_le_bytes());
            return;
        }
        if addr == MOUSE_STREAM_START && out.len() == 4 {
            out.copy_from_slice(&self.pop_mouse().to_le_bytes());
            return;
        }
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.read_mmio_byte(addr + i as u32);
        }
    }

    // Write contiguous MMIO bytes. Caller holds `mmio_lock`. Writes that fall
    // inside one lock-free register are applied with a single store.
    fn write_mmio_bytes(&self, addr: u32, data: &[u8]) {
        // These are naturally aligned register words. A store starting in one
        // cannot cross into another. Only this slow path takes write guards.
        let changes_timing = matches!(
            addr,
            PIT_START..PIT_END | CLK_REG_START..CLK_REG_END
                | SD_CTRL_START..SD_CTRL_END | SD2_CTRL_START..SD2_CTRL_END
        );
        let _timing = changes_timing
            .then(|| self.timing_writes.each_ref().map(|guard| guard.0.write().unwrap()));
        if let Some((reg, base)) = self.lockfree_register(addr)
            && addr + data.len() as u32 <= base + 4 {
                let mut value = reg.load(Ordering::SeqCst);
                for (i, byte) in data.iter().enumerate() {
                    value = with_byte(value, addr - base + i as u32, *byte);
                }
                reg.store(value, Ordering::SeqCst);
                if base == CLK_REG_START {
                    if let Some(wakes) = &self.wakes {
                        wakes.notify_all();
                    }
                } else {
                    self.wake_device_core();
                }
                return;
            }
        for (i, byte) in data.iter().enumerate() {
            self.write_mmio_byte(addr + i as u32, *byte);
        }
        if changes_timing || (AUDIO_REGS_START..AUDIO_CTRL_END).contains(&addr) {
            self.wake_device_core();
        }
    }

    // Decode one device-register byte read (the VGA buffers are storage and
    // are read through `storage_word`). Unmapped addresses stop the emulator
    // because they indicate a guest bug that real hardware would not report.
    fn read_mmio_byte(&self, addr: u32) -> u8 {
        let vga = &self.vga;
        match addr {
            AUDIO_RING_BUFFER_START..AUDIO_RING_BUFFER_END => {
                self.audio.lock().unwrap().ring[(addr - AUDIO_RING_BUFFER_START) as usize]
            }
            AUDIO_REGS_START..AUDIO_REGS_END => {
                self.audio.lock().unwrap().read_reg_byte(addr - AUDIO_REGS_START)
            }
            SPRITE_REGISTERS_START..SPRITE_REGISTERS_END => {
                let offset = addr - SPRITE_REGISTERS_START;
                byte_of(vga.sprite_coords[(offset / 4) as usize].load(Ordering::SeqCst), offset % 4)
            }
            SD_DMA_START..SD_DMA_END => {
                self.sd_cards[0].lock().unwrap().read_reg_byte(addr - SD_DMA_START)
            }
            SD2_DMA_START..SD2_DMA_END => {
                self.sd_cards[1].lock().unwrap().read_reg_byte(addr - SD2_DMA_START)
            }
            // Byte loads of the PS/2 stream: the low byte peeks and the
            // high byte pops the event. A halfword load, which is how
            // software reads the stream, pops once in `read_mmio_bytes`.
            PS2_STREAM if !self.use_uart_rx => {
                self.input.lock().unwrap().front().copied().unwrap_or(0) as u8
            }
            PS2_STREAM_HIGH if !self.use_uart_rx => (self.pop_input() >> 8) as u8,
            PS2_STREAM | PS2_STREAM_HIGH => 0,
            // Byte loads of the mouse stream: byte 3 pops and the others
            // peek. An aligned word load pops once in `read_mmio_bytes`.
            MOUSE_STREAM_POP => (self.pop_mouse() >> 24) as u8,
            MOUSE_STREAM_START..MOUSE_STREAM_POP => {
                self.mouse.lock().unwrap().peek_byte(addr - MOUSE_STREAM_START)
            }
            UART_TX => panic!("MMIO: attempting to read output port (address {:X})", UART_TX),
            UART_RX if self.use_uart_rx => {
                let value = self.pop_input();
                // Key releases are not delivered over UART.
                if value & 0xFF00 != 0 { 0 } else { value as u8 }
            }
            UART_RX => 0,
            PIT_START..PIT_END | CLK_REG_START..CLK_REG_END => {
                let (reg, base) = self.lockfree_register(addr).unwrap();
                byte_of(reg.load(Ordering::SeqCst), addr - base)
            }
            TILE_H_SCROLL_START..TILE_SCALE_REGISTER => {
                let (reg, base) = if addr < TILE_V_SCROLL_START {
                    (&vga.tile_hscroll, TILE_H_SCROLL_START)
                } else {
                    (&vga.tile_vscroll, TILE_V_SCROLL_START)
                };
                byte_of(u32::from(reg.load(Ordering::SeqCst)), addr - base)
            }
            PIXEL_H_SCROLL_START..PIXEL_SCALE_REGISTER => {
                let (reg, base) = if addr < PIXEL_V_SCROLL_START {
                    (&vga.pixel_hscroll, PIXEL_H_SCROLL_START)
                } else {
                    (&vga.pixel_vscroll, PIXEL_V_SCROLL_START)
                };
                byte_of(u32::from(reg.load(Ordering::SeqCst)), addr - base)
            }
            TILE_SCALE_REGISTER => vga.tile_scale.load(Ordering::SeqCst),
            PIXEL_SCALE_REGISTER => vga.pixel_scale.load(Ordering::SeqCst),
            SPRITE_SCALE_START..SPRITE_SCALE_END => {
                vga.sprite_scales[(addr - SPRITE_SCALE_START) as usize].load(Ordering::SeqCst)
            }
            VGA_STATUS_REGISTER => vga.status.load(Ordering::SeqCst),
            VGA_FRAME_REGISTER_START..VGA_FRAME_REGISTER_END => {
                byte_of(vga.frame.load(Ordering::SeqCst), addr - VGA_FRAME_REGISTER_START)
            }
            _ => panic!("MMIO: read from unmapped IO address 0x{:08X}", addr),
        }
    }

    // Apply one device-register byte write (see `read_mmio_byte`). Writes to
    // read-only or unmapped registers stop the emulator because they indicate
    // a guest bug.
    fn write_mmio_byte(&self, addr: u32, data: u8) {
        let vga = &self.vga;
        match addr {
            AUDIO_RING_BUFFER_START..AUDIO_RING_BUFFER_END => {
                self.audio.lock().unwrap().ring[(addr - AUDIO_RING_BUFFER_START) as usize] = data
            }
            AUDIO_REGS_START..AUDIO_REGS_END => {
                let mut audio = self.audio.lock().unwrap();
                audio.write_reg_byte(addr - AUDIO_REGS_START, data);
                if addr == AUDIO_REGS_START + AUDIO_OFFSET_CTRL {
                    self.audio_enabled.store(audio.enabled(), Ordering::SeqCst);
                }
            }
            SPRITE_REGISTERS_START..SPRITE_REGISTERS_END => {
                let offset = addr - SPRITE_REGISTERS_START;
                let reg = &vga.sprite_coords[(offset / 4) as usize];
                reg.store(with_byte(reg.load(Ordering::SeqCst), offset % 4, data), Ordering::SeqCst);
            }
            SD_DMA_START..SD_DMA_END => {
                self.write_sd_reg_byte(0, addr - SD_DMA_START, data, SD_INTERRUPT_BIT)
            }
            SD2_DMA_START..SD2_DMA_END => {
                self.write_sd_reg_byte(1, addr - SD2_DMA_START, data, SD2_INTERRUPT_BIT)
            }
            PS2_STREAM | PS2_STREAM_HIGH => panic!(
                "MMIO: attempting to write read-only PS/2 keyboard stream (address 0x{:08X}, data 0x{:02X})",
                addr, data
            ),
            UART_TX => {
                print!("{}", data as char);
                io::stdout().flush().unwrap();
            }
            UART_RX => panic!("MMIO: attempting to write input port (address {:X})", UART_RX),
            MOUSE_STREAM_START..MOUSE_STREAM_END => panic!(
                "MMIO: attempting to write read-only PS/2 mouse stream (address 0x{:08X}, data 0x{:02X})",
                addr, data
            ),
            PIT_START..PIT_END | CLK_REG_START..CLK_REG_END => self.write_mmio_bytes(addr, &[data]),
            TILE_H_SCROLL_START..TILE_V_SCROLL_START => {
                store_u16_byte(&vga.tile_hscroll, addr - TILE_H_SCROLL_START, data)
            }
            TILE_V_SCROLL_START..TILE_SCALE_REGISTER => {
                store_u16_byte(&vga.tile_vscroll, addr - TILE_V_SCROLL_START, data)
            }
            PIXEL_H_SCROLL_START..PIXEL_V_SCROLL_START => {
                store_u16_byte(&vga.pixel_hscroll, addr - PIXEL_H_SCROLL_START, data)
            }
            PIXEL_V_SCROLL_START..PIXEL_SCALE_REGISTER => {
                store_u16_byte(&vga.pixel_vscroll, addr - PIXEL_V_SCROLL_START, data)
            }
            TILE_SCALE_REGISTER => vga.tile_scale.store(data, Ordering::SeqCst),
            PIXEL_SCALE_REGISTER => vga.pixel_scale.store(data, Ordering::SeqCst),
            SPRITE_SCALE_START..SPRITE_SCALE_END => {
                vga.sprite_scales[(addr - SPRITE_SCALE_START) as usize].store(data, Ordering::SeqCst)
            }
            VGA_STATUS_REGISTER => panic!(
                "MMIO: attempting to write read-only VGA status register (0x{:08X})",
                VGA_STATUS_REGISTER
            ),
            VGA_FRAME_REGISTER_START..VGA_FRAME_REGISTER_END => panic!(
                "MMIO: attempting to write read-only VGA frame register (0x{:08X})",
                VGA_FRAME_REGISTER_START
            ),
            _ => panic!("MMIO: write to unmapped IO address 0x{:08X}", addr),
        }
    }

    // ---- SD images -----------------------------------------------------------

    fn sd_card(&self, slot: SdSlot) -> &Mutex<SdCard> {
        match slot {
            SdSlot::Sd0 => &self.sd_cards[0],
            SdSlot::Sd1 => &self.sd_cards[1],
        }
    }

    // Load a raw SD image into the selected device.
    pub fn load_sd_image(&self, slot: SdSlot, image: &[u8]) {
        self.sd_card(slot).lock().unwrap().load_image(image);
    }

    // Export the selected device as a raw host image.
    pub fn dump_sd_image(&self, slot: SdSlot) -> Vec<u8> {
        self.sd_card(slot).lock().unwrap().dump_image()
    }

    // ---- Device ticks (core 0 only) --------------------------------------------

    // Lock SD card `index` to change it. When the guard is dropped,
    // `sd_active` is brought up to date while the lock is still held; every
    // change to a card that can start or finish work goes through here.
    fn sd_card_mut(&self, index: usize) -> SdCardGuard<'_> {
        SdCardGuard {
            card: self.sd_cards[index].lock().unwrap(),
            active: &self.sd_active[index],
        }
    }

    // Apply one byte of a guest store to SD card `index`'s registers, which
    // may start an init sequence or a DMA, and raise the card's interrupt if
    // the store calls for it.
    fn write_sd_reg_byte(&self, index: usize, offset: u32, data: u8, interrupt_bit: u32) {
        self.sd_stores.fetch_add(1, Ordering::SeqCst);
        let raise = self.sd_card_mut(index).write_reg_byte(offset, data);
        if raise {
            self.raise_pending_interrupt(interrupt_bit);
        }
    }

    // Advance both SD engines by one device tick.
    pub fn tick_sd_dma(&self) {
        if self.sd_active[0].load(Ordering::SeqCst) {
            self.tick_sd_card(0, SD_INTERRUPT_BIT);
        }
        if self.sd_active[1].load(Ordering::SeqCst) {
            self.tick_sd_card(1, SD2_INTERRUPT_BIT);
        }
    }

    // Maximum extra ticks after the serviced tick of a burst. Keep DMA beats
    // interleaved with instructions while either card is active, and stop
    // before an audio sample or PIT expiry. Caller holds the timing read guard.
    pub(crate) fn quiet_device_ticks(&self, clock: &DeviceClock, ticks_audio: bool, ticks_pit: bool) -> u32 {
        if self.pending_interrupt.load(Ordering::SeqCst) != 0 || self.sd_needs_ticks() {
            return 0;
        }
        let pit = if !ticks_pit || (clock.pit_countdown == 0 && self.pit_reload() == 0) {
            u32::MAX
        } else {
            clock.pit_countdown
        };
        if ticks_audio { pit.min(clock.audio_sample_countdown) } else { pit }
    }

    // Whether either DMA engine has active work whose rate is counted in ticks.
    pub(crate) fn sd_needs_ticks(&self) -> bool {
        self.sd_active.iter().any(|active| active.load(Ordering::SeqCst))
    }

    // How many bytes the guest has stored to the SD cards' registers so far
    // (wrapping); it cannot start a transfer without changing this.
    pub(crate) fn sd_stores(&self) -> u32 {
        self.sd_stores.load(Ordering::SeqCst)
    }

    // Core 0 keeps ticking while active DMA or emulated PCM needs service.
    pub(crate) fn devices_need_ticks(&self, ticks_audio: bool) -> bool {
        self.sd_needs_ticks() || (ticks_audio && self.audio_enabled.load(Ordering::SeqCst))
    }

    // Advance an active SD engine, transferring at most one DMA word. The
    // card lock is released across guest-memory access, which can reach MMIO.
    fn tick_sd_card(&self, index: usize, interrupt_bit: u32) {
        let action = self.sd_card_mut(index).tick();
        let SdTick::Transfer {
            mem_addr,
            sd_offset,
            bytes,
            to_sd,
            last,
        } = action
        else {
            if matches!(action, SdTick::RaiseInterrupt) {
                self.raise_pending_interrupt(interrupt_bit);
            }
            return;
        };
        let mut buf = [0u8; SD_DMA_BYTES_PER_TICK as usize];
        let buf = &mut buf[..bytes as usize];
        if to_sd {
            self.read_phys_range(mem_addr, buf);
            let mut sd = self.sd_cards[index].lock().unwrap();
            for (i, byte) in buf.iter().enumerate() {
                sd.write_storage_byte(sd_offset + i as u64, *byte);
            }
        } else {
            {
                let sd = self.sd_cards[index].lock().unwrap();
                for (i, slot) in buf.iter_mut().enumerate() {
                    *slot = sd.read_storage_byte(sd_offset + i as u64);
                }
            }
            self.write_phys_range(mem_addr, buf);
        }
        // Publish completion only after the final word has moved; see
        // SdCard::tick.
        if last && self.sd_card_mut(index).complete_dma() {
            self.raise_pending_interrupt(interrupt_bit);
        }
    }

    // Advance the PIT by one tick; returns true when the timer interrupt
    // fires. docs/mem_map.md: a reload of `n` gives an interrupt every `n`
    // clock cycles. The tick that fires is the first of the next period, so
    // `n - 1` more ticks pass before the countdown is 0 again (a reload of 1
    // fires on every tick). A reload of 0 leaves the timer stopped.
    //
    // Not specified by the document, and left as they were: a stopped timer
    // fires on the first tick after a nonzero reload is written, and a reload
    // written while a period is running applies from the next period.
    pub fn tick_pit(&self, clock: &mut DeviceClock) -> bool {
        if clock.pit_countdown != 0 {
            clock.pit_countdown -= 1;
            return false;
        }
        let reload = self.pit_reload();
        if reload == 0 {
            return false;
        }
        clock.pit_countdown = reload - 1;
        true
    }

    // Advance the audio sample clock by one 100 MHz device tick. Every
    // AUDIO_TICKS_PER_SAMPLE ticks, enabled playback consumes one sample
    // (returned for the host backend) and may raise the low-water interrupt.
    // Only the expiring tick takes `mmio_lock`.
    pub fn tick_audio(&self, clock: &mut DeviceClock) -> Option<i16> {
        if clock.audio_sample_countdown > 0 {
            clock.audio_sample_countdown -= 1;
            return None;
        }
        clock.audio_sample_countdown = AUDIO_TICKS_PER_SAMPLE - 1;
        let _guard = self.mmio_lock.lock().unwrap();
        let mut audio = self.audio.lock().unwrap();
        if !audio.enabled() {
            return None;
        }
        let was_low_water = audio.low_water();
        let sample = audio.consume_sample_now();
        if audio.low_water_edge(was_low_water) {
            self.raise_pending_interrupt(AUDIO_INTERRUPT_BIT);
        }
        Some(sample)
    }

    // Consume `sample_count` samples immediately for wall-clock audio mode,
    // filling `out` (reused across calls) and updating READ_IDX/UNDERRUN.
    // While playback is disabled `out` is left empty, matching `tick_audio`:
    // the host player receives nothing, so no silence backlog builds up in
    // its pipe to delay the next playback.
    pub fn consume_audio_wallclock_samples(&self, sample_count: usize, out: &mut Vec<i16>) {
        let _guard = self.mmio_lock.lock().unwrap();
        let mut audio = self.audio.lock().unwrap();
        out.clear();
        if !audio.enabled() {
            return;
        }
        let was_low_water = audio.low_water();
        out.extend((0..sample_count).map(|_| audio.consume_sample_now()));
        if audio.low_water_edge(was_low_water) {
            self.raise_pending_interrupt(AUDIO_INTERRUPT_BIT);
        }
    }
}

#[cfg(test)]
/*
Summary:
- Verifies SD image serialization preserves sparse/block-backed state.
- Verifies RAM is zero-filled, byte stores merge into words, and range helpers
  cross word and page boundaries.
- Verifies PIT reload and pending interrupt atomics preserve MMIO behavior.
- Verifies audio interrupt edges are detected for every MMIO write width.
- Verifies the sprite map holds exactly the 16 sprites from docs/mem_map.md.
- Verifies a full-width read of the keyboard or mouse stream takes one whole
  event, also when the event arrives while the read is under way, and that
  the keyboard's pending flag is clear whenever its queue is empty.
- Verifies the VGA buffers behave as storage: they round-trip like RAM, a
  store does not wait for the device lock, and concurrent narrow stores to
  one word are not lost.
*/
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::Duration;

    // Preserve the original image length when no later writes extend it.
    #[test]
    fn sd_dump_preserves_loaded_image_length() {
        let mut sd = SdCard::new(1);
        let image = [0x12, 0x34, 0x56];
        sd.load_image(&image);
        assert_eq!(sd.dump_image(), image);
    }

    // Extend an exported SD image far enough to include newly written bytes.
    #[test]
    fn sd_dump_grows_to_cover_written_bytes() {
        let mut sd = SdCard::new(1);
        sd.load_image(&[0xAA]);
        sd.write_storage_byte(511, 0xCC);

        let image = sd.dump_image();
        assert_eq!(image.len(), 512);
        assert_eq!(image[0], 0xAA);
        assert_eq!(image[511], 0xCC);
    }

    // Fill unwritten gaps with zeros when exporting sparse SD storage.
    #[test]
    fn sd_dump_zero_fills_sparse_gaps() {
        let mut sd = SdCard::new(1);
        sd.write_storage_byte(600, 0x5A);

        let image = sd.dump_image();
        assert_eq!(image.len(), 601);
        assert_eq!(image[0], 0);
        assert_eq!(image[599], 0);
        assert_eq!(image[600], 0x5A);
    }

    // The final DMA word is handed out with BUSY still set, so software that
    // polls STATUS cannot see DONE until the caller has moved that word and
    // called complete_dma(). Publishing DONE earlier let a guest consume a
    // read buffer, or reuse a write buffer, before the last word moved.
    #[test]
    fn sd_dma_publishes_done_only_after_final_word() {
        let mut sd = SdCard::new(1);
        sd.initialized = true;
        sd.write_reg_byte(SD_DMA_OFFSET_LEN, 1);
        sd.write_reg_byte(SD_DMA_OFFSET_CTRL, (SD_DMA_CTRL_START | SD_DMA_CTRL_IRQ_ENABLE) as u8);

        let words = SD_BLOCK_SIZE as u32 / SD_DMA_BYTES_PER_TICK;
        for word in 1..=words {
            let SdTick::Transfer { last, .. } = sd.tick() else {
                panic!("SD DMA: expected a transfer on word {word} of {words}");
            };
            assert_eq!(last, word == words, "only the final word may be marked last");
            assert_eq!(
                sd.read_reg_byte(SD_DMA_OFFSET_STATUS) as u32,
                SD_DMA_STATUS_BUSY,
                "STATUS must stay BUSY (not DONE) until complete_dma() on word {word}"
            );
        }

        assert!(sd.complete_dma(), "IRQ_EN was set, so completion must request the interrupt");
        assert_eq!(sd.read_reg_byte(SD_DMA_OFFSET_STATUS) as u32, SD_DMA_STATUS_DONE);
        assert!(matches!(sd.tick(), SdTick::Idle), "a retired DMA must not move more data");
    }

    // A full DMA read lands every byte in RAM before DONE and the interrupt.
    #[test]
    fn sd_dma_read_completes_with_data_and_interrupt() {
        let image: Vec<u8> = (0..SD_BLOCK_SIZE).map(|i| i as u8).collect();
        let memory = Memory::new(HashMap::new(), false, 1);
        {
            let mut sd = memory.sd_cards[0].lock().unwrap();
            sd.load_image(&image);
            sd.initialized = true;
        }
        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_MEM_ADDR, 0x2000);
        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_LEN, 1);
        memory.write_u32(
            SD_DMA_START + SD_DMA_OFFSET_CTRL,
            SD_DMA_CTRL_START | SD_DMA_CTRL_IRQ_ENABLE,
        );

        for _ in 0..SD_BLOCK_SIZE as u32 / SD_DMA_BYTES_PER_TICK {
            assert_eq!(memory.check_interrupts() & SD_INTERRUPT_BIT, 0,
                "SD interrupt raised before the transfer finished");
            memory.tick_sd_dma();
        }

        assert_eq!(memory.check_interrupts() & SD_INTERRUPT_BIT, SD_INTERRUPT_BIT);
        assert_eq!(memory.read_u32(SD_DMA_START + SD_DMA_OFFSET_STATUS), SD_DMA_STATUS_DONE);
        let mut ram = vec![0u8; SD_BLOCK_SIZE];
        memory.read_phys_range(0x2000, &mut ram);
        assert_eq!(ram, image, "DMA read must deliver the whole block, including the final word");
    }

    // Return zero when guest RAM reads a page that has never been written.
    #[test]
    fn ram_reads_zero_from_untouched_memory() {
        let memory = Memory::new(HashMap::new(), false, 1);

        assert_eq!(memory.read(0x0000_1234), 0);
        assert_eq!(memory.read_u32(0x0000_1FFC), 0);
    }

    // Distribute a loaded RAM image correctly across page boundaries.
    #[test]
    fn ram_image_initializes_multiple_pages() {
        let mut image = HashMap::new();
        image.insert(0x0000_0010, 0x12);
        image.insert(0x0000_1001, 0x34);

        let memory = Memory::new(image, false, 1);

        assert_eq!(memory.read(0x0000_0010), 0x12);
        assert_eq!(memory.read(0x0000_1001), 0x34);
        assert_eq!(memory.read(0x0000_1002), 0);
    }

    // Range helpers cross word and page boundaries and take the word fast path.
    #[test]
    fn ram_phys_range_helpers_span_page_boundaries() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let expected = [0xAA, 0xBB, 0xCC, 0xDD];

        memory.write_phys_range(0x0000_0FFE, &expected);
        memory.write_phys_range(0x0000_2000, &expected);
        assert_eq!(memory.read_u32(0x0000_2000), 0xDDCC_BBAA);

        let mut actual = [0u8; 4];
        memory.read_phys_range(0x0000_0FFE, &mut actual);
        assert_eq!(actual, expected);
        assert_eq!(memory.read_u16(0x0000_1000), 0xDDCC);
    }

    // Device ticks, counted from 1, on which the PIT fires during `ticks`.
    fn pit_fire_ticks(memory: &Memory, clock: &mut DeviceClock, ticks: u32) -> Vec<u32> {
        (1..=ticks).filter(|_| memory.tick_pit(clock)).collect()
    }

    // A reload written while a period is running applies from the next
    // period: the one under way still ends at its own length.
    #[test]
    fn pit_tick_uses_latest_written_reload() {
        let memory = Memory::new(HashMap::new(), false, 1);

        let mut clock = DeviceClock::default();
        memory.write_u32(PIT_START, 3);

        assert!(memory.tick_pit(&mut clock), "an idle timer starts on the next tick");
        assert_eq!(memory.read_u32(PIT_START), 3);

        memory.write_u32(PIT_START, 5);
        assert_eq!(memory.read_u32(PIT_START), 5);
        assert_eq!(pit_fire_ticks(&memory, &mut clock, 13), [3, 8, 13]);
    }

    // docs/mem_map.md: a reload of n gives an interrupt every n clock cycles,
    // so a reload of 1 fires on every tick.
    #[test]
    fn pit_fires_every_reload_ticks() {
        for reload in [1, 2, 3, 7, 1000] {
            let memory = Memory::new(HashMap::new(), false, 1);
            let mut clock = DeviceClock::default();
            memory.write_u32(PIT_START, reload);

            let fired = pit_fire_ticks(&memory, &mut clock, 5 * reload);
            assert_eq!(fired.len(), 5, "reload {reload}: fired on ticks {fired:?}");
            for pair in fired.windows(2) {
                assert_eq!(
                    pair[1] - pair[0],
                    reload,
                    "reload {reload}: fired on ticks {fired:?}"
                );
            }
        }
    }

    // A reload of 0 stops the timer.
    #[test]
    fn pit_reload_zero_never_fires() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut clock = DeviceClock::default();
        assert_eq!(pit_fire_ticks(&memory, &mut clock, 100), [0u32; 0]);

        memory.write_u32(PIT_START, 2);
        assert_eq!(pit_fire_ticks(&memory, &mut clock, 4), [1, 3]);
        memory.write_u32(PIT_START, 0);
        assert_eq!(pit_fire_ticks(&memory, &mut clock, 100), [0u32; 0]);
    }

    // Narrow stores must merge into their word without disturbing neighbors.
    #[test]
    fn narrow_ram_stores_merge_into_word() {
        let memory = Memory::new(HashMap::new(), false, 1);
        memory.write_u32(0x100, 0x1122_3344);
        memory.write(0x101, 0xAB);
        memory.write_u16(0x102, 0xCDEF);
        assert_eq!(memory.read_u32(0x100), 0xCDEF_AB44);
        assert_eq!(memory.read(0x103), 0xCD);
        assert_eq!(memory.atomic_update_u32(0x100, |v| v.wrapping_add(1)), 0xCDEF_AB44);
        assert_eq!(memory.read_u16(0x100), 0xAB45);
    }

    // The clock divider is read lock-free every tick, so MMIO writes must
    // reach the atomic the CPU reads.
    #[test]
    fn clock_divider_mmio_round_trips() {
        let memory = Memory::new(HashMap::new(), false, 1);
        memory.write_u32(CLK_REG_START, 0x0102_0304);
        assert_eq!(memory.clock_divider(), 0x0102_0304);
        memory.write(CLK_REG_START + 3, 0xFF);
        assert_eq!(memory.read_u32(CLK_REG_START), 0xFF02_0304);
    }

    // Atomically take all pending interrupts and clear the published set.
    #[test]
    fn pending_interrupts_swap_and_clear() {
        let memory = Memory::new(HashMap::new(), false, 1);

        memory.raise_pending_interrupt(SD_INTERRUPT_BIT | VGA_INTERRUPT_BIT);

        assert_eq!(memory.check_interrupts(), SD_INTERRUPT_BIT | VGA_INTERRUPT_BIT);
        assert_eq!(memory.check_interrupts(), 0);
    }

    // Only 16 sprites exist; the map used to allocate 32768 of them.
    #[test]
    fn sprite_map_matches_mem_map() {
        let memory = Memory::new(HashMap::new(), false, 1);
        assert_eq!(memory.vga().sprite_pixels.size_bytes(), 16 * 32 * 32 * 2);
        let last = SPRITE_MAP_START + SPRITE_MAP_SIZE - 1;
        memory.write(last, 0x12);
        assert_eq!(memory.read(last), 0x12);
    }

    // An idle card must cost a device tick no lock: core 0 ticks the devices
    // on every tick, and locking both cards each time made it three times
    // slower than the other cores. The tick runs on another thread so that a
    // regression fails this test instead of deadlocking it.
    #[test]
    fn idle_sd_cards_tick_without_their_locks() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let card0 = memory.sd_cards[0].lock().unwrap();
        let card1 = memory.sd_cards[1].lock().unwrap();
        let (done, finished) = mpsc::channel();
        let ticker = {
            let memory = Arc::clone(&memory);
            thread::spawn(move || {
                memory.tick_sd_dma();
                let _ = done.send(());
            })
        };
        let ticked = finished.recv_timeout(Duration::from_secs(10));
        drop(card0);
        drop(card1);
        ticker.join().unwrap();
        assert_eq!(ticked, Ok(()), "a device tick waited for an idle SD card's lock");
    }

    // The flag that lets a tick skip an idle card must be set for as long as
    // the card has work, or an init sequence or DMA would never finish.
    #[test]
    fn sd_active_flag_follows_init_and_dma() {
        let memory = Memory::new(HashMap::new(), false, 1);
        assert!(!memory.sd_active[0].load(Ordering::SeqCst), "a card starts idle");

        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_CTRL, SD_DMA_CTRL_INIT);
        assert!(memory.sd_active[0].load(Ordering::SeqCst), "an init sequence is work");
        assert!(!memory.sd_active[1].load(Ordering::SeqCst), "the other card is untouched");
        let mut ticks = 0;
        while memory.sd_active[0].load(Ordering::SeqCst) {
            memory.tick_sd_dma();
            ticks += 1;
            assert!(ticks <= SD_INIT_TICKS + 1, "the init sequence did not finish");
        }
        assert_eq!(
            memory.read_u32(SD_DMA_START + SD_DMA_OFFSET_STATUS) & (SD_DMA_STATUS_BUSY | SD_DMA_STATUS_DONE),
            SD_DMA_STATUS_DONE
        );

        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_STATUS, 0);
        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_MEM_ADDR, 0x2000);
        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_LEN, 1);
        memory.write_u32(SD_DMA_START + SD_DMA_OFFSET_CTRL, SD_DMA_CTRL_START);
        assert!(memory.sd_active[0].load(Ordering::SeqCst), "a DMA is work");
        for _ in 0..SD_BLOCK_SIZE as u32 / SD_DMA_BYTES_PER_TICK {
            assert!(memory.sd_active[0].load(Ordering::SeqCst), "the DMA went idle before its last word");
            memory.tick_sd_dma();
        }
        assert!(!memory.sd_active[0].load(Ordering::SeqCst), "a finished DMA leaves the card idle");
    }

    // The VGA buffers are storage: every access width round-trips, narrow
    // stores merge into their word, and the atomic update works on them.
    #[test]
    fn vga_buffers_store_like_ram() {
        let memory = Memory::new(HashMap::new(), false, 1);
        for base in [PIXEL_FRAME_BUFFER_START, TILE_FRAME_BUFFER_START, TILE_MAP_START] {
            let addr = base + 0x40;
            assert_eq!(memory.read_u32(addr), 0, "buffer at 0x{:08X} must reset to zero", base);
            memory.write_u32(addr, 0x1122_3344);
            memory.write(addr + 1, 0xAB);
            memory.write_u16(addr + 2, 0xCDEF);
            assert_eq!(memory.read_u32(addr), 0xCDEF_AB44);
            assert_eq!(memory.read(addr + 3), 0xCD);
            assert_eq!(memory.atomic_update_u32(addr, |v| v.wrapping_add(1)), 0xCDEF_AB44);
            assert_eq!(memory.read_u16(addr), 0xAB45);
            assert_eq!(memory.read_u32(addr + 4), 0, "a store must not touch the next word");
        }
        // The graphics thread's copy sees the same bytes at the same offsets.
        let copy = memory.vga().pixel_frame_buffer.snapshot();
        assert_eq!(copy.len(), (PIXEL_FRAME_WIDTH * PIXEL_FRAME_HEIGHT * 2) as usize);
        assert_eq!(copy[0x40..0x44], [0x45, 0xAB, 0xEF, 0xCD]);
        // An SD DMA beat reaches the buffers through the range helpers.
        let beat = PIXEL_FRAME_BUFFER_START + 0x80;
        memory.write_phys_range(beat, &[0x10, 0x20, 0x30, 0x40]);
        assert_eq!(memory.read_u32(beat), 0x4030_2010);
        let mut back = [0; 4];
        memory.read_phys_range(beat, &mut back);
        assert_eq!(back, [0x10, 0x20, 0x30, 0x40]);
    }

    // A guest that reads the frame counter as a word must get a value the
    // counter held. The display thread advances it without `mmio_lock`, and
    // four separate byte loads could straddle a carry: the reader below would
    // then see the counter go backwards.
    #[test]
    fn frame_counter_word_read_is_one_load() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let display = {
            let memory = Arc::clone(&memory);
            thread::spawn(move || {
                for _ in 0..2_000_000 {
                    memory.vga().frame.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        let mut last = 0;
        while !display.is_finished() {
            let now = memory.read_u32(VGA_FRAME_REGISTER_START);
            assert!(now >= last, "frame counter read 0x{:08X} after 0x{:08X}", now, last);
            last = now;
        }
        display.join().unwrap();
        assert_eq!(memory.read_u32(VGA_FRAME_REGISTER_START), 2_000_000);
    }

    // docs/mem_map.md: sprite pixels reset to 0xFFFF (transparent).
    #[test]
    fn sprite_pixels_reset_to_transparent() {
        let memory = Memory::new(HashMap::new(), false, 1);
        assert_eq!(memory.read_u16(SPRITE_MAP_START), 0xFFFF);
        assert_eq!(memory.read_u32(SPRITE_MAP_START + SPRITE_MAP_SIZE - 4), 0xFFFF_FFFF);
        assert!(memory.vga().sprite_pixels.snapshot().iter().all(|byte| *byte == 0xFF));
    }

    // A framebuffer store must not queue behind device registers: a guest
    // that draws from several cores would otherwise run them one at a time.
    // The store runs on another thread so that a regression fails this test
    // instead of deadlocking it.
    #[test]
    fn framebuffer_store_does_not_wait_for_mmio_lock() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let guard = memory.mmio_lock.lock().unwrap();
        let (done, finished) = mpsc::channel();
        let writer = {
            let memory = Arc::clone(&memory);
            thread::spawn(move || {
                memory.write_u16(PIXEL_FRAME_BUFFER_START + 2, 0x0ABC);
                let _ = done.send(memory.read_u16(PIXEL_FRAME_BUFFER_START + 2));
            })
        };
        let seen = finished.recv_timeout(Duration::from_secs(10));
        drop(guard);
        writer.join().unwrap();
        assert_eq!(seen, Ok(0x0ABC), "the store did not finish while mmio_lock was held");
    }

    // Two cores storing the two pixels of one framebuffer word must never
    // undo each other's store (a narrow store is a merge into the word).
    #[test]
    fn concurrent_pixel_stores_in_one_word_do_not_lose_updates() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let writers: Vec<_> = [0u32, 2]
            .into_iter()
            .map(|offset| {
                let memory = Arc::clone(&memory);
                thread::spawn(move || {
                    let addr = PIXEL_FRAME_BUFFER_START + 0x100 + offset;
                    let mut lost = 0;
                    for value in 0..50_000u16 {
                        memory.write_u16(addr, value);
                        // Only this thread stores to this pixel.
                        if memory.read_u16(addr) != value {
                            lost += 1;
                        }
                    }
                    lost
                })
            })
            .collect();
        for writer in writers {
            assert_eq!(writer.join().unwrap(), 0, "a pixel store was overwritten by its neighbor's");
        }
        assert_eq!(memory.read_u32(PIXEL_FRAME_BUFFER_START + 0x100), 0xC34F_C34F);
    }

    // Map the audio ring immediately below its control-register window.
    #[test]
    fn audio_ring_extends_mmio_downward() {
        let mut image = HashMap::new();
        image.insert(AUDIO_RING_BUFFER_START - 1, 0x11);
        image.insert(AUDIO_RING_BUFFER_START, 0x22);

        let memory = Memory::new(image, false, 1);

        assert_eq!(memory.read(AUDIO_RING_BUFFER_START - 1), 0x11);
        assert_eq!(
            memory.read(AUDIO_RING_BUFFER_START),
            0,
            "MMIO-backed audio ring bytes must not be initialized from the RAM image",
        );

        memory.write(AUDIO_RING_BUFFER_START, 0x33);
        assert_eq!(memory.read(AUDIO_RING_BUFFER_START), 0x33);
    }

    // Advance the audio consumer index and resume playback after an underrun refill.
    #[test]
    fn audio_tick_advances_read_idx_and_recovers_underrun_after_refill() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut clock = DeviceClock::default();
        let status = AUDIO_REGS_START + AUDIO_OFFSET_STATUS;

        memory.write(AUDIO_RING_BUFFER_START, 0x34);
        memory.write(AUDIO_RING_BUFFER_START + 1, 0x12);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_CTRL, AUDIO_CTRL_ENABLE);

        assert_eq!(
            memory.tick_audio(&mut clock),
            Some(i16::from_le_bytes([0x34, 0x12])),
            "audio tick must return the PCM sample consumed from the MMIO ring",
        );
        assert_eq!(memory.read_u32(AUDIO_REGS_START + AUDIO_OFFSET_READ_IDX), 2);
        assert_eq!(memory.read_u32(status) & AUDIO_STATUS_UNDERRUN, 0);

        let mut underrun_sample = None;
        for _ in 0..AUDIO_TICKS_PER_SAMPLE {
            underrun_sample = memory.tick_audio(&mut clock);
        }

        assert_eq!(underrun_sample, Some(0), "audio underrun must output signed-zero samples");
        assert_ne!(
            memory.read_u32(status) & AUDIO_STATUS_UNDERRUN,
            0,
            "enabled playback must latch UNDERRUN after the ring becomes empty",
        );
        assert_eq!(
            memory.read_u32(AUDIO_REGS_START + AUDIO_OFFSET_READ_IDX),
            2,
            "the device must not advance READ_IDX while outputting underrun silence",
        );

        memory.write(AUDIO_RING_BUFFER_START + 2, 0x78);
        memory.write(AUDIO_RING_BUFFER_START + 3, 0x56);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 4);
        assert_eq!(
            memory.read_u32(status) & AUDIO_STATUS_UNDERRUN,
            0,
            "publishing another sample must clear UNDERRUN automatically",
        );
    }

    // Raise one audio interrupt when buffered data first crosses below the watermark.
    #[test]
    fn audio_irq_fires_once_on_low_water_rising_edge() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut clock = DeviceClock::default();

        memory.write(AUDIO_RING_BUFFER_START, 0x34);
        memory.write(AUDIO_RING_BUFFER_START + 1, 0x12);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WATERMARK, 0);
        memory.write_u32(
            AUDIO_REGS_START + AUDIO_OFFSET_CTRL,
            AUDIO_CTRL_ENABLE | AUDIO_CTRL_IRQ_ENABLE,
        );

        assert_eq!(
            memory.check_interrupts(),
            0,
            "enabling IRQ while LOW_WATER is false must not synthesize an interrupt",
        );

        assert_eq!(memory.tick_audio(&mut clock), Some(i16::from_le_bytes([0x34, 0x12])));

        assert_eq!(memory.check_interrupts(), AUDIO_INTERRUPT_BIT);
        assert_eq!(
            memory.check_interrupts(),
            0,
            "audio IRQ must be edge-triggered rather than level-triggered",
        );
    }

    // A byte-wide store that drops the buffered level to the watermark must
    // raise the interrupt too; only halfword/word stores used to.
    #[test]
    fn audio_irq_edge_detected_for_byte_writes() {
        let memory = Memory::new(HashMap::new(), false, 1);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 8);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WATERMARK, 4);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_CTRL, AUDIO_CTRL_IRQ_ENABLE);
        assert_eq!(memory.check_interrupts(), 0);

        memory.write(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);

        assert_eq!(memory.check_interrupts(), AUDIO_INTERRUPT_BIT);
    }

    // Do not synthesize a past low-water edge when interrupts are enabled late.
    #[test]
    fn audio_enabling_irq_while_low_water_is_already_true_does_not_backfill_interrupt() {
        let memory = Memory::new(HashMap::new(), false, 1);

        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WATERMARK, 0);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_CTRL, AUDIO_CTRL_IRQ_ENABLE);

        assert_eq!(
            memory.check_interrupts(),
            0,
            "enabling IRQ after LOW_WATER asserted must not backfill an interrupt",
        );
    }

    // Treat underrun as playback state rather than a second interrupt source.
    #[test]
    fn audio_underrun_does_not_raise_a_separate_interrupt() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut clock = DeviceClock::default();

        memory.write(AUDIO_RING_BUFFER_START, 0x34);
        memory.write(AUDIO_RING_BUFFER_START + 1, 0x12);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WATERMARK, 0);
        memory.write_u32(
            AUDIO_REGS_START + AUDIO_OFFSET_CTRL,
            AUDIO_CTRL_ENABLE | AUDIO_CTRL_IRQ_ENABLE,
        );

        assert_eq!(memory.tick_audio(&mut clock), Some(i16::from_le_bytes([0x34, 0x12])));
        assert_eq!(memory.check_interrupts(), AUDIO_INTERRUPT_BIT);

        for _ in 0..AUDIO_TICKS_PER_SAMPLE {
            let _ = memory.tick_audio(&mut clock);
        }

        assert_eq!(
            memory.check_interrupts(),
            0,
            "UNDERRUN must not raise a second audio interrupt once LOW_WATER is already active",
        );
    }

    // Let wall-clock audio consumption progress independently of device ticks.
    #[test]
    fn wallclock_audio_consumption_advances_without_waiting_for_device_ticks() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut samples = Vec::new();

        memory.write(AUDIO_RING_BUFFER_START, 0x34);
        memory.write(AUDIO_RING_BUFFER_START + 1, 0x12);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_CTRL, AUDIO_CTRL_ENABLE);

        memory.consume_audio_wallclock_samples(1, &mut samples);

        assert_eq!(
            samples,
            vec![i16::from_le_bytes([0x34, 0x12])],
            "wall-clock audio mode must emit the queued sample immediately",
        );
        assert_eq!(
            memory.read_u32(AUDIO_REGS_START + AUDIO_OFFSET_READ_IDX),
            2,
            "wall-clock audio mode must advance READ_IDX by one sample",
        );
    }

    // Disabled playback must hand the host nothing; streaming silence would
    // build a backlog in the player pipe that delays the next playback.
    #[test]
    fn wallclock_audio_consumption_emits_nothing_while_disabled() {
        let memory = Memory::new(HashMap::new(), false, 1);
        let mut samples = vec![7];

        memory.write(AUDIO_RING_BUFFER_START, 0x34);
        memory.write(AUDIO_RING_BUFFER_START + 1, 0x12);
        memory.write_u32(AUDIO_REGS_START + AUDIO_OFFSET_WRITE_IDX, 2);

        memory.consume_audio_wallclock_samples(250, &mut samples);

        assert!(samples.is_empty(), "disabled playback must not produce host samples");
        assert_eq!(
            memory.read_u32(AUDIO_REGS_START + AUDIO_OFFSET_READ_IDX),
            0,
            "disabled playback must not advance READ_IDX",
        );
    }

    // A guest word load at the mouse stream returns one whole event and
    // consumes it; an empty stream reads 0 and keeps the pending flag clear.
    #[test]
    fn mouse_stream_word_read_pops_one_event() {
        let memory = Memory::new(HashMap::new(), false, 1);
        assert_eq!(memory.read_u32(MOUSE_STREAM_START), 0);
        assert!(!memory.has_pending_mouse());

        memory.push_mouse(crate::mouse::MOUSE_BUTTON_LEFT, -3, 5, 1);
        memory.push_mouse(0, 0, 0, 0);
        assert!(memory.has_pending_mouse());

        assert_eq!(memory.read_u32(MOUSE_STREAM_START), 0x0105_FD09);
        assert_eq!(memory.read(MOUSE_STREAM_START), 0x08);
        assert!(memory.has_pending_mouse());
        assert_eq!(memory.read_u32(MOUSE_STREAM_START), 0x0000_0008);
        assert!(!memory.has_pending_mouse());
        assert_eq!(memory.read_u32(MOUSE_STREAM_START), 0);
    }

    // A guest halfword load at the keyboard stream returns one whole event
    // and consumes it. Byte loads keep their meaning: the low byte peeks and
    // the high byte pops.
    #[test]
    fn ps2_stream_halfword_read_pops_one_event() {
        let memory = Memory::new(HashMap::new(), false, 1);
        assert_eq!(memory.read_u16(PS2_STREAM), 0);
        assert!(!memory.has_pending_input());

        memory.push_input(0x0161);
        memory.push_input(0x0062);
        assert_eq!(memory.read_u16(PS2_STREAM), 0x0161);
        assert!(memory.has_pending_input());

        assert_eq!(memory.read(PS2_STREAM), 0x62);
        assert!(memory.has_pending_input(), "the low byte only peeks");
        assert_eq!(memory.read(PS2_STREAM_HIGH), 0x00);
        assert!(!memory.has_pending_input(), "the high byte pops");
        assert_eq!(memory.read_u16(PS2_STREAM), 0);
    }

    // How long the stream tests below wait for one event before giving up.
    const STREAM_EVENT_TIMEOUT: Duration = Duration::from_secs(20);

    // Events each stream test sends. The reader polls an empty stream nearly
    // all the time, so most of them arrive in the middle of a guest read.
    const STREAM_EVENTS: u32 = 200_000;

    // An event that reaches an empty keyboard stream while the guest is in
    // the middle of a halfword read must be seen whole by that read or by a
    // later one. Read a byte at a time under separate queue locks, the low
    // byte saw the stream empty and the high byte then popped the new event,
    // so the guest got 0x__00 and the key was gone.
    #[test]
    fn ps2_stream_halfword_read_never_tears_an_arriving_event() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let host = Arc::clone(&memory);
        // Every event has a nonzero high byte, so a torn read is not 0.
        let event = |i: u32| 0x0100 | (i % 255 + 1) as u16;
        let pusher = thread::spawn(move || {
            for i in 0..STREAM_EVENTS {
                host.push_input(event(i));
                let sent = std::time::Instant::now();
                while host.has_pending_input() && sent.elapsed() < STREAM_EVENT_TIMEOUT {
                    std::hint::spin_loop();
                }
            }
        });
        let mut next = 0;
        let mut last = std::time::Instant::now();
        while next < STREAM_EVENTS && last.elapsed() < STREAM_EVENT_TIMEOUT {
            let value = memory.read_u16(PS2_STREAM);
            if value != 0 {
                assert_eq!(
                    value,
                    event(next),
                    "event {next} of {STREAM_EVENTS} reached the guest torn or out of order"
                );
                next += 1;
                last = std::time::Instant::now();
            }
        }
        pusher.join().unwrap();
        assert_eq!(next, STREAM_EVENTS, "an event was consumed without reaching the guest");
    }

    // The same for the mouse stream, whose word load peeks bytes 0..2 and
    // pops on byte 3: a torn read gave the guest only the wheel byte.
    #[test]
    fn mouse_stream_word_read_never_tears_an_arriving_event() {
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let host = Arc::clone(&memory);
        // Nonzero motion on every axis, so a torn read is not 0. The queue
        // is empty at every push, so no two events are merged.
        let motion = |i: u32| ((i % 100) as i32 + 1, -((i % 50) as i32) - 1, (i % 7) as i32 + 1);
        let pusher = thread::spawn(move || {
            for i in 0..STREAM_EVENTS {
                let (dx, dy, wheel) = motion(i);
                host.push_mouse(0, dx, dy, wheel);
                let sent = std::time::Instant::now();
                while host.has_pending_mouse() && sent.elapsed() < STREAM_EVENT_TIMEOUT {
                    std::hint::spin_loop();
                }
            }
        });
        let mut next = 0;
        let mut last = std::time::Instant::now();
        while next < STREAM_EVENTS && last.elapsed() < STREAM_EVENT_TIMEOUT {
            let value = memory.read_u32(MOUSE_STREAM_START);
            if value != 0 {
                let (dx, dy, wheel) = motion(next);
                assert_eq!(
                    value,
                    crate::mouse::encode_mouse_event(0, dx as i8, dy as i8, wheel as i8),
                    "event {next} of {STREAM_EVENTS} reached the guest torn or out of order"
                );
                next += 1;
                last = std::time::Instant::now();
            }
        }
        pusher.join().unwrap();
        assert_eq!(next, STREAM_EVENTS, "an event was consumed without reaching the guest");
    }

    // The keyboard's pending flag is what raises its interrupt, so it must
    // not stay set over an empty queue. Both sides publish it while they hold
    // the queue lock. When the push published it after letting go of the
    // lock, a pop that emptied the queue in between cleared the flag first
    // and the push then set it for an event that was already gone.
    //
    // Each round the reader polls until it has the event and then stops, so
    // nothing clears a wrong flag before the check.
    #[test]
    fn input_pending_flag_never_outlives_its_event() {
        const ROUNDS: u32 = 1_000_000;
        let memory = Arc::new(Memory::new(HashMap::new(), false, 1));
        let host = Arc::clone(&memory);
        // Round the reader may poll for, and the last round it finished.
        let polling = Arc::new(AtomicU32::new(0));
        let taken = Arc::new(AtomicU32::new(0));
        let (reader_polling, reader_taken) = (Arc::clone(&polling), Arc::clone(&taken));
        let reader = thread::spawn(move || {
            for round in 1..=ROUNDS {
                while reader_polling.load(Ordering::SeqCst) != round {
                    std::hint::spin_loop();
                }
                let started = std::time::Instant::now();
                while memory.read_u16(PS2_STREAM) == 0 {
                    assert!(started.elapsed() < STREAM_EVENT_TIMEOUT, "round {round}: no event");
                }
                reader_taken.store(round, Ordering::SeqCst);
            }
        });
        for round in 1..=ROUNDS {
            polling.store(round, Ordering::SeqCst);
            host.push_input(0x0161);
            let sent = std::time::Instant::now();
            while taken.load(Ordering::SeqCst) != round {
                assert!(sent.elapsed() < STREAM_EVENT_TIMEOUT, "round {round}: event not taken");
                std::hint::spin_loop();
            }
            assert!(
                !host.has_pending_input(),
                "round {round}: the queue is empty but the pending flag is set"
            );
        }
        reader.join().unwrap();
    }

    // Both bytes of the keyboard stream are input-only; the high byte used
    // to fall through to the generic "unmapped IO" panic.
    #[test]
    #[should_panic(expected = "read-only PS/2 keyboard stream (address 0x07FE5801")]
    fn ps2_stream_high_byte_rejects_writes() {
        let memory = Memory::new(HashMap::new(), false, 1);
        memory.write(PS2_STREAM_HIGH, 0);
    }

    // The mouse stream is input-only; a store is a guest bug.
    #[test]
    #[should_panic(expected = "read-only PS/2 mouse stream")]
    fn mouse_stream_rejects_writes() {
        let memory = Memory::new(HashMap::new(), false, 1);
        memory.write_u32(MOUSE_STREAM_START, 0);
    }
}
