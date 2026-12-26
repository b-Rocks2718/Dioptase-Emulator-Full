// Run setup and per-core run loops for 1..=4 cores sharing one memory.
//
// Each core runs on its own host thread; the main thread runs the optional
// VGA window. Run termination:
// - any core executing `mode halt` stops every core, and the run result is
//   core 0's r1 (Dioptase-OS tests rely on this even when another core halts);
// - reaching the --max-cycles budget on any core stops every core with no
//   result ("did not terminate");
// - closing the VGA window stops every core with no result, once the guest
//   has left the SD cards alone for a moment.
//
// Scheduling (`--sched`):
// - free: cores run concurrently with no coordination (real host races);
// - rr / random: exactly one core ticks at a time, handing the turn to the
//   next core in order or to a random core after every tick.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::interrupts::InterruptController;
use super::profiler::{CoreProfile, ProfileWindow};
use super::{Emulator, WakeCores, build_memory, fast, load_program, tracing};
use crate::audio::{AudioMode, AudioPlayback};
use crate::graphics::Graphics;
use crate::headless::{HeadlessOptions, run_headless, spawn_audio_capture};
use crate::memory::Memory;

// Largest supported core count (CID is 2 bits wide in `ipi` targets).
pub const MAX_CORES: usize = 4;

// After the window is closed, the cores run on until neither SD card has had
// work for SD_QUIET_TIME, which spans the pauses between the blocks of one
// file, but no longer than SD_QUIET_LIMIT, for a guest that never stops
// reading or writing.
const SD_QUIET_TIME: Duration = Duration::from_millis(200);
const SD_QUIET_LIMIT: Duration = Duration::from_secs(2);

// Scheduler policy for multicore execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleMode {
    Free,
    RoundRobin,
    Random,
}

impl ScheduleMode {
    // Parse a scheduler-mode command-line token.
    pub fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "free" => Some(ScheduleMode::Free),
            "rr" | "round-robin" | "roundrobin" => Some(ScheduleMode::RoundRobin),
            "rand" | "random" => Some(ScheduleMode::Random),
            _ => None,
        }
    }
}

// Everything that configures one emulator run.
#[derive(Clone)]
pub struct RunConfig {
    pub cores: usize,
    pub sched: ScheduleMode,
    // Per-core tick budget; 0 means unlimited.
    pub max_cycles: u32,
    pub with_graphics: bool,
    // Capture the pointer as soon as the window has focus (`--capture-mouse`).
    pub capture_mouse: bool,
    pub audio_mode: AudioMode,
    pub use_uart_rx: bool,
    pub sd_dma_ticks_per_word: u32,
    // Shared measurement window when `--profile` is enabled.
    pub profile: Option<Arc<ProfileWindow>>,
    // Headless display and scripted input (`--headless`, see headless.rs).
    pub headless: Option<Arc<HeadlessOptions>>,
}

impl Default for RunConfig {
    fn default() -> Self {
        RunConfig {
            cores: 1,
            sched: ScheduleMode::Free,
            max_cycles: 0,
            with_graphics: false,
            capture_mouse: false,
            audio_mode: AudioMode::Disabled,
            use_uart_rx: false,
            sd_dma_ticks_per_word: 1,
            profile: None,
            headless: None,
        }
    }
}

// Outcome of a run. `memory` stays alive so SD images can be exported.
pub struct RunResult {
    // Core 0's r1 if a core halted, None if the run was stopped before that.
    pub result: Option<u32>,
    // The run was stopped by closing the VGA window.
    pub window_closed: bool,
    pub memory: Arc<Memory>,
    // One profile per core in core order when profiling, else empty.
    pub profiles: Vec<CoreProfile>,
}

// Turn-taking state for the rr/random schedulers.
struct SchedulerState {
    next_core: usize,
    done: bool,
    seed: u64,
}

// Hands a single execution turn between cores (not used in free mode).
// Each core waits on its own condition variable so passing the turn wakes
// only the next core instead of every waiting core.
struct Scheduler {
    mode: ScheduleMode,
    cores: usize,
    state: Mutex<SchedulerState>,
    turn: Vec<Condvar>,
}

// Advance a 64-bit LCG and return its high 32 bits.
fn next_rand_u32(seed: &mut u64) -> u32 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (*seed >> 32) as u32
}

impl Scheduler {
    // Create a scheduler, or None for free-running cores.
    fn new(mode: ScheduleMode, cores: usize) -> Option<Arc<Scheduler>> {
        if mode == ScheduleMode::Free {
            return None;
        }
        let mut seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let next_core = if mode == ScheduleMode::Random {
            next_rand_u32(&mut seed) as usize % cores
        } else {
            0
        };
        Some(Arc::new(Scheduler {
            mode,
            cores,
            state: Mutex::new(SchedulerState {
                next_core,
                done: false,
                seed,
            }),
            turn: (0..cores).map(|_| Condvar::new()).collect(),
        }))
    }

    // Block until it is `core`'s turn; false once the run is stopping.
    fn wait_turn(&self, core: usize) -> bool {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.done {
                return false;
            }
            if state.next_core == core {
                return true;
            }
            state = self.turn[core].wait(state).unwrap();
        }
    }

    // Pass the turn on after `core` finished its tick.
    fn finish_turn(&self, core: usize) {
        let mut state = self.state.lock().unwrap();
        if state.done {
            return;
        }
        state.next_core = match self.mode {
            ScheduleMode::Random => next_rand_u32(&mut state.seed) as usize % self.cores,
            _ => (core + 1) % self.cores,
        };
        self.turn[state.next_core].notify_one();
    }

    // Stop scheduling and wake every waiting core.
    fn stop(&self) {
        self.state.lock().unwrap().done = true;
        for turn in &self.turn {
            turn.notify_all();
        }
    }
}

// Stop and halt flags shared by all core threads and the graphics window.
struct RunShared {
    // Set when any core halts or exhausts its budget; every loop exits.
    stop: Arc<AtomicBool>,
    // Set when a core executed `mode halt` (vs. running out of cycles).
    halted: AtomicBool,
    wakes: Option<Arc<WakeCores>>,
}

impl RunShared {
    // Publish stop before waking any cores parked in mode sleep.
    fn stop_all(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(wakes) = &self.wakes {
            wakes.notify_all();
        }
    }
}

// Wait until the guest has left both SD cards alone for `quiet`, at most for
// `limit`, so that stopping its cores does not cut off a file it is writing.
// Ends early when the cores stop by themselves. A card may finish its work
// between two looks at it, so the guest's stores to the cards count as well.
fn wait_for_quiet_sd(memory: &Memory, stop: &AtomicBool, quiet: Duration, limit: Duration) {
    let start = Instant::now();
    let mut last_work = start;
    let mut stores = memory.sd_stores();
    while !stop.load(Ordering::SeqCst) && last_work.elapsed() < quiet && start.elapsed() < limit {
        thread::sleep(Duration::from_millis(1));
        let stores_now = memory.sd_stores();
        if stores_now != stores || memory.sd_needs_ticks() {
            last_work = Instant::now();
            stores = stores_now;
        }
    }
}

// What one core thread reports when it exits.
struct CoreExit {
    r1: u32,
    profile: Option<CoreProfile>,
}

// Whether a core that has run `ticks` ticks has used up a budget of
// `max_cycles` ticks (0 means no limit). Checked after each tick, so the core
// stops after exactly `max_cycles` of them; `>` here let one more tick run
// and could never be true for a budget of u32::MAX.
fn budget_spent(ticks: u32, max_cycles: u32) -> bool {
    max_cycles != 0 && ticks >= max_cycles
}

// Tick one core until a halt, the cycle budget, or another core's stop.
fn run_core(
    mut cpu: Emulator,
    max_cycles: u32,
    scheduler: Option<Arc<Scheduler>>,
    shared: Arc<RunShared>,
    fast_enabled: bool,
) -> CoreExit {
    let core = cpu.core_id as usize;
    cpu.count = 0;
    if fast_enabled && cpu.watchpoints.is_empty() {
        fast::run(&mut cpu, &shared.stop, shared.wakes.as_deref());
        if cpu.halted {
            shared.halted.store(true, Ordering::SeqCst);
            shared.stop_all();
        }
        return CoreExit { r1: cpu.regfile[1], profile: None };
    }
    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        if let Some(sched) = &scheduler {
            // Re-check stop after waiting: the run may have ended meanwhile.
            if !sched.wait_turn(core) || shared.stop.load(Ordering::SeqCst) {
                break;
            }
        }
        cpu.tick();
        if cpu.halted {
            shared.halted.store(true, Ordering::SeqCst);
            shared.stop_all();
            break;
        }
        if budget_spent(cpu.count, max_cycles) {
            shared.stop_all();
            break;
        }
        if let Some(sched) = &scheduler {
            sched.finish_turn(core);
        }
    }
    if let Some(sched) = &scheduler {
        sched.stop();
    }
    CoreExit {
        r1: cpu.regfile[1],
        profile: cpu.profile.take(),
    }
}

// Load `path`, run it to completion on `config.cores` cores, and return the
// result with the final memory state.
pub fn run_program(
    path: &str,
    config: &RunConfig,
    sd0_image: Option<&[u8]>,
    sd1_image: Option<&[u8]>,
) -> Result<RunResult, String> {
    if !(1..=MAX_CORES).contains(&config.cores) {
        return Err(format!(
            "Run: --cores must be in 1..={}, got {}",
            MAX_CORES, config.cores
        ));
    }
    let image = load_program(path)?;
    let headless = config.headless.as_ref().filter(|options| options.enabled);
    let with_display = config.with_graphics || headless.is_some();
    let fast_enabled = config.sched == ScheduleMode::Free && config.max_cycles == 0
        && config.profile.is_none() && !tracing();
    let wakes = (fast_enabled && with_display).then(|| Arc::new(WakeCores::new(config.cores)));
    let memory = build_memory(
        image.bytes,
        config.use_uart_rx,
        config.sd_dma_ticks_per_word,
        sd0_image,
        sd1_image,
        wakes.clone(),
    );
    let interrupts = InterruptController::with_wakes(config.cores, config.use_uart_rx, wakes.clone());
    let shared = Arc::new(RunShared {
        stop: Arc::new(AtomicBool::new(false)),
        halted: AtomicBool::new(false),
        wakes,
    });
    let scheduler = Scheduler::new(config.sched, config.cores);

    // The window must be created on the main thread before cores start.
    let graphics = (config.with_graphics && headless.is_none())
        .then(|| Graphics::new(Arc::clone(&memory), config.capture_mouse));
    let (audio_mode, audio_output) = AudioPlayback::start(config.audio_mode, Arc::clone(&memory));
    // Audio capture consumes the device on wall-clock time, so core 0 must not
    // also consume it on emulated ticks.
    let capture_stop = Arc::new(AtomicBool::new(false));
    let capture_thread = match headless.and_then(|options| options.audio_capture.as_deref()) {
        Some(path) => Some(spawn_audio_capture(Arc::clone(&memory), path, Arc::clone(&capture_stop))?),
        None => None,
    };

    let mut handles = Vec::with_capacity(config.cores);
    for core_id in 0..config.cores {
        let mut cpu = Emulator::from_shared(
            Arc::clone(&memory),
            Arc::clone(&interrupts),
            core_id as u32,
        );
        if core_id == 0 {
            // Wall-clock audio mode drives the device from its own thread.
            cpu.ticks_audio = audio_mode != AudioMode::Fast && capture_thread.is_none();
            cpu.audio_sink = audio_output.as_ref().and_then(|out| out.emulated_sink());
        }
        if let Some(window) = &config.profile {
            cpu.profile = Some(CoreProfile::new(core_id as u32, Arc::clone(window)));
        }
        let shared = Arc::clone(&shared);
        let scheduler = scheduler.clone();
        let max_cycles = config.max_cycles;
        handles.push(thread::spawn(move || {
            run_core(cpu, max_cycles, scheduler, shared, fast_enabled)
        }));
    }

    if let Some(mut graphics) = graphics {
        // Returns when the cores have stopped or the window was closed. Without
        // the window nobody can shut the guest down, so closing it ends the run.
        graphics.start(Arc::clone(&shared.stop));
        wait_for_quiet_sd(&memory, &shared.stop, SD_QUIET_TIME, SD_QUIET_LIMIT);
    }
    let window_closed = config.with_graphics && headless.is_none()
        && !shared.stop.load(Ordering::SeqCst);
    if window_closed {
        shared.stop_all();
    }
    if let Some(options) = headless {
        // Headless errors (bad script, unwritable screenshot) stop the run.
        if let Err(err) = run_headless(Arc::clone(&memory), Arc::clone(&shared.stop), options) {
            eprintln!("{}", err);
        }
        shared.stop_all();
    }

    let exits: Vec<CoreExit> = handles
        .into_iter()
        .map(|handle| handle.join().expect("Run: a core thread panicked"))
        .collect();
    drop(audio_output);
    capture_stop.store(true, Ordering::SeqCst);
    if let Some(handle) = capture_thread {
        let _ = handle.join();
    }

    let result = shared
        .halted
        .load(Ordering::SeqCst)
        .then(|| exits[0].r1);
    let profiles = exits.into_iter().filter_map(|exit| exit.profile).collect();
    Ok(RunResult {
        result,
        window_closed,
        memory,
        profiles,
    })
}

#[cfg(test)]
// The tick budget's boundaries, including the largest budget, which a run
// cannot reach in a test, and the wait between closing the window and stopping
// the cores.
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{budget_spent, wait_for_quiet_sd};
    use crate::memory::Memory;

    // How long the wait takes for `memory`'s cards, which nothing ticks.
    fn wait_time(memory: &Memory, stopped: bool, quiet: Duration, limit: Duration) -> Duration {
        let start = Instant::now();
        wait_for_quiet_sd(memory, &AtomicBool::new(stopped), quiet, limit);
        start.elapsed()
    }

    #[test]
    fn closing_waits_for_the_sd_cards() {
        const QUIET: Duration = Duration::from_millis(50);
        const LIMIT: Duration = Duration::from_millis(150);
        let memory = Memory::new(HashMap::new(), false, 1);
        assert!(wait_time(&memory, false, QUIET, LIMIT) >= QUIET, "idle cards must stay idle for the quiet time");

        // Start an init sequence on SD0; without device ticks it never ends.
        const SD0_CTRL: u32 = 0x7FE_581C;
        const CTRL_INIT: u32 = 1 << 3;
        memory.write_u32(SD0_CTRL, CTRL_INIT);
        assert!(memory.sd_needs_ticks());
        assert!(wait_time(&memory, false, QUIET, LIMIT) >= LIMIT, "a busy card is waited for up to the limit");

        // A guest that writes on and on in transfers too short to be seen.
        let memory = Memory::new(HashMap::new(), false, 1);
        let writing = AtomicBool::new(true);
        let waited = thread::scope(|scope| {
            scope.spawn(|| {
                while writing.load(Ordering::SeqCst) {
                    memory.write_u32(SD0_CTRL, CTRL_INIT);
                    while memory.sd_needs_ticks() {
                        memory.tick_sd_dma();
                    }
                    thread::sleep(QUIET / 10);
                }
            });
            let waited = wait_time(&memory, false, QUIET, LIMIT);
            writing.store(false, Ordering::SeqCst);
            waited
        });
        assert!(waited >= LIMIT, "short transfers must not pass for quiet");

        // Long enough that only an immediate return can stay below it.
        const LONG: Duration = Duration::from_secs(10);
        assert!(wait_time(&memory, true, LONG, LONG) < LONG, "stopped cores write nothing more");
    }

    #[test]
    fn budget_is_spent_after_exactly_that_many_ticks() {
        assert!(!budget_spent(0, 1));
        assert!(budget_spent(1, 1));
        assert!(!budget_spent(9_999, 10_000));
        assert!(budget_spent(10_000, 10_000));
        assert!(!budget_spent(u32::MAX - 1, u32::MAX));
        assert!(budget_spent(u32::MAX, u32::MAX));
    }

    #[test]
    fn zero_budget_is_unlimited() {
        assert!(!budget_spent(0, 0));
        assert!(!budget_spent(u32::MAX, 0));
    }
}
