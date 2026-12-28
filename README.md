# Full Dioptase Emulator

[![CI](https://github.com/b-Rocks2718/Dioptase-Emulator-Full/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/b-Rocks2718/Dioptase-Emulator-Full/actions/workflows/ci.yml)

Emulator of both the user mode and kernel mode part of the Dioptase ISA

Emulates the IO devices including the SD card DMA engine.  
I/O emulation was written by [Paul Bailey](https://github.com/PaulBailey-1) and [Jonathan Yang](https://github.com/Jzhyang1)
for the [JPEB project](https://github.com/PaulBailey-1/JPEB) and re-used here.

## Usage

Run the emulator with `cargo run -- --ram <file>.hex [--sd0 <sd0.bin>] [--sd1 <sd1.bin>] [--sd0-out <sd0-out.bin>] [--sd1-out <sd1-out.bin>]`

You can also pass positional files in order: `cargo run -- <ram.hex> [sd0.bin] [sd1.bin]`

Use the `--vga` flag to open a window with the VGA output. Closing the window, or pressing Esc in it, stops the guest wherever it is once it has left the SD cards alone for 200 ms (2 s at most). The emulator then writes the `--sd0-out`/`--sd1-out` images and exits with status 0, without a result to print. The images hold what the guest has sent to the cards by then, not what it still keeps in memory.

Use the `--audio` flag to pipe the emulated `25 kHz` mono `s16le` PCM audio stream to a host player. Outside WSL the player is `ffplay` (requires `ffplay` on `PATH`). Under WSL the emulator instead streams to a Windows `waveOut` player run through `powershell.exe` (`src/wsl_pcm_player.ps1`), because WSLg's PulseAudio sink falls progressively behind on long streams. Set `DIOPTASE_AUDIO_PLAYER` to `ffplay`, `windows`, or `auto` (default) to override the choice.

Use the `--audio-fast` flag to drive the MMIO audio device from wall-clock time instead of emulated device ticks so host playback remains intelligible when emulation is slow. This is a debugging convenience mode and intentionally changes guest-visible audio timing.

Use the `--uart` flag to route keyboard input to the `UART_RX` address instead of the `PS2_STREAM` address

With `--vga`, host mouse motion, left/right/middle buttons, and the scroll wheel are delivered to the guest through the PS/2 mouse stream at `0x7FE5808` (interrupt line 8, IVT `0xF8`); see `docs/mem_map.md`. The mouse is unaffected by `--uart`. Set `PS2_DEBUG=1` to trace host keyboard and mouse events.

Without capture, mouse motion is measured from the pointer's position in the window, so it stops at the window's edge. Press F10 in the window to capture the pointer, and F10 again to free it; `--capture-mouse` (with `--vga`) starts with it captured. While captured, the pointer is hidden and kept inside the window, the guest gets the mouse's motion in the same units without any edge, and the title reads "Dioptase (F10 frees the mouse)". Capture pauses while the window does not have focus and resumes, without a jump, when it gets focus back. F10 belongs to the emulator and never reaches the guest (`f10` in an `--input-script` still does). Capture works by moving the pointer back to the middle of the window. Where the host does not allow that (Wayland, which includes WSLg, and some remote desktops), the emulator says so once on stderr and the mouse stays as it is without capture. Under WSLg, `WINIT_UNIX_BACKEND=x11` opens the window through Xwayland instead, which may allow capture (untested).

Use the `--debug` flag to start an interactive debugger (label breakpoints require `.debug` files built with assembler `--debug`)

Use `--sched` to change the scheduling of when cores run. Options are `free`, `rr` (round robin), and `random`.

In unrestricted `free` runs, cores execute bursts of up to 512 instructions
between interrupt polls. Traps, atomics, privileged instructions, exceptions,
and every access to a device register end a burst; RAM and the VGA buffers are
accessed within one. What a TLB miss needs is the exception to that: the miss
itself, reads of control registers, TLB instructions and `rfe` stay inside the
burst, which then ends only if `rfe` uncovers a latched interrupt. Core 0
advances the device clocks and services SD DMA and tick-driven audio at their
tick boundaries.
Round-robin and random scheduling, a nonzero clock divider, cycle budgets,
interrupt tracing, profiling, and the debugger use single-tick execution.

Each core caches successful page translations separately for instruction
fetches, loads and stores. The user and kernel caches each track one PID.
A TLB refill invalidates the written page and any evicted page in both
modes. Every fetch still reads the shared atomic word, so code written by
a core or by SD DMA needs no explicit cache maintenance.

Use `--cores N` (1 to 4) to run N cores. If any core executes `mode halt`, every core stops and the emulator prints core 0's `r1`.

Use `--max-cycles N` to stop after N ticks per core. A run stopped this way prints no result and exits with `did not terminate`, for any core count.

Use the `--sd-dma-ticks <N>` flag to set the number of emulator ticks per 4-byte SD DMA transfer (default 1)

Use the `--sd0 <file>` and `--sd1 <file>` flags to load raw binary SD images into the two SD devices

Use the `--sd0-out <file>` and `--sd1-out <file>` flags to write the final raw SD images back to disk when the emulator exits

SD images are raw binary byte streams; byte 0 maps to SD block 0 byte 0

### Headless display (automated testing of graphical programs)

Use `--headless` to run the VGA device without opening a window. Frames still
advance at 60 Hz of wall-clock time, so the guest sees the same VGA status,
frame counter, and vblank interrupts as with `--vga`.

Unrestricted free runs with either display also drive the PIT from the host's
monotonic clock. A reload of `n` gives a period of `n * 10 ns`. A write during
a period supplies the reload for the next deadline, and zero stops the timer.
When a check misses a full period, the PIT raises one interrupt and starts a
new period from that check. Other runs count core-0 ticks for the PIT.
In these interactive runs, a core in `mode sleep` can block on the host
until an interrupt or shutdown wakes it. Core 0 also wakes for the PIT
deadline and device events, and keeps ticking while SD DMA or tick-driven
audio needs service.

- `--input-script <file>` injects keyboard and mouse events at fixed frame
  numbers, through the same paths the window uses. One event per line, `#`
  starts a comment: `<frame> key <name> [tap|down|up]`, `<frame> type <text>`,
  `<frame> mouse <dx> <dy> [wheel]`, `<frame> button <left|right|middle> <down|up>`,
  `<frame> shot [name]`, `<frame> exit`. Key names are single characters or
  `enter`, `space`, `esc`, `backspace`, `tab`, `delete`, arrow names, modifier
  names (`lshift`, `rctrl`, ...), `f1`..`f12`, or a `0x` keycode (see
  `src/headless.rs`).
- `--shot-dir <dir>` is where `shot` lines (and `--shot-every N`) save PNG
  screenshots of the composited 640x480 frame.
- `--exit-frame N` stops the run at frame N.
- `--audio-capture <file.raw>` records the audio device as raw s16le mono PCM
  at 25 kHz, consuming it on wall-clock time like `--audio-fast`.

Example: boot the OS, type a command at the shell, and grab a screenshot:

```
printf '150 type snake\n200 key enter\n400 shot snake\n420 exit\n' > script.txt
Dioptase-Emulator-Full build/bios.hex --sd0 build/kernel.bin --sd1 root.ext2 \
  --cores 4 --headless --input-script script.txt --shot-dir shots
```

### Profiling

Use `--profile <report.txt>` to count every instruction each core executes and write a report when the run ends (also when `--max-cycles` stops it). Counts are exact, not sampled, but they are instruction counts, not hardware cycles: the emulator does not model caches or pipeline stalls.

Use `--symbols <file.hex>` (repeatable) to name kernel functions and source lines.

Use `--user-symbols <file.hex>` (repeatable) to name user-mode code: pass a user program assembled with `basm -g`. Its labels then name user PCs of every PID in the hot-instruction and kernel-entry tables, and the report adds a per-PID table of user functions. Since every user program is linked at the same base address, profile one program at a time. Pass the kernel `.hex` built with `basm -g` (the OS build writes `build/<test>.hex` next to each `build/<test>.bin`). The `--ram` image is always loaded for symbols too.

The report has per-core tick counts (including ticks spent asleep), a table of all functions by instruction count, the hottest kernel source lines, and the hottest instructions with disassembly. User-mode code is reported per PID (the raw PID control register value, in hex) without symbols.

Labels containing `.` are treated as local labels and folded into the enclosing function.

Example: `Dioptase-Emulator-Full build/bios.hex --sd0 build/test.bin --cores 4 --profile prof.txt --symbols build/test.hex`

Use `--profile-start <trigger>` and `--profile-stop <trigger>` to count only part of the run. A trigger is a kernel label from the symbol files, a `0x`-prefixed kernel address, or (for start only) `user`, meaning the first user-mode instruction on any core. The window is system-wide: while it is open, every core is counted, including idle ones. It can open and close more than once. The report covers all open intervals and says how many times the window opened.

To measure while a user program runs, e.g. an OS test whose `/sbin/init` does the work: `--profile-start user --profile-stop stop`. `stop` is the kernel's thread-exit function. Any exiting thread closes the window, so if the report shows it opened more than once, a kernel thread exited while the program was running.

With more than one core, the report also lists each core's top functions, so busy-waiting on an idle core is visible.

Under the per-core table, the report counts TLB misses with no matching
entry and estimates how many came from clears. A 16-entry shadow TLB sees
every fill and `tlbi` but ignores `tlbc`. The profiler counts a miss as
caused by a clear if the shadow still holds the key. The shadow evicts
the oldest entry overall. The actual TLB prefers the oldest entry of the
incoming class (private or global), so the estimate can differ when both
classes are in use. An atomic whose read and write mappings lead to different
physical pages is counted as a miss as well.

The report ends with the user instructions that entered the kernel, per entry point: for a TLB miss, the load or store whose address missed (or the first instruction on a new code page); for a syscall, the `trap`. Mapping those PCs to the program's labels (assemble it with `basm -g` and look them up in its `#label` lines) shows which loop's access pattern overflows the 16-entry TLB.

Kernel time is split into two parts:

- **Kernel work entered from user mode.** Each kernel instruction is charged to the handler the core entered through when it last left user mode, until the core returns to user mode or sleeps. The report lists each entry point (timer interrupt, TLB miss, syscall, ...) with its total instructions, number of entries, and average cost per entry.
- **Background kernel work.** Everything else: boot, idle loops, and kernel threads.

Each part gets its own function table and a callers breakdown. Calls are detected when `r29` (the link register) equals the previous PC + 4, so call counts are exact. The "est." column splits a callee's self instructions across its callers by call count, which assumes a similar cost per call.

Plain assembly labels that are never called and extend the previous label's name with `_` (e.g. `smul_loop` after `smul`) are folded into that routine in the function tables. The hot instruction table still shows the exact label.

### Debug Commands

- `r` reset and run until break/watchpoint/halt
- `c` continue execution
- `n` step one instruction
- `break <label|addr>` set breakpoint
- `breaks` list breakpoints
- `delete <label|addr>` remove breakpoint
- `watch [r|w|rw] <addr>` stop on memory access
- `watchs` list watchpoints
- `unwatch <addr>` remove watchpoint
- `info regs` print all registers
- `info cregs` print control registers + kmode
- `info <reg>` print a single register
- `info tlb` dump TLB maps
- `info p <addr>` print word at physical address
- `info v <addr>` print word + resolved physical address
- `x [v|p] <addr> <len>` dump memory range
- `set reg <reg> <value>` write a register
- `q` quit

## Testing

Run all tests with `cargo test`

Test assume the file structure is the same as how things are orginized in the [Dioptase repo](https://github.com/b-Rocks2718/Dioptase/tree/main). This allows the tests to access the assembler.
