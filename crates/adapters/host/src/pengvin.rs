//! SixM as a mod of PengVIn, the layer that runs the game natively on Linux (ADR-0042).
//!
//! PengVIn calls [`entry`] before the game starts, on its loader thread, and then the tick on the
//! script thread of the game, once per frame: there is no carrier to detour. All that can be refused
//! is refused in the entry. The tick never waits: what has to be written is left to a thread of ours.
//! Libraries of mods are never unloaded, so what is made here lives as long as the process.

mod abi;
mod helper;
mod input;
#[cfg(feature = "dev-tools")]
mod overlay;
mod process;

use std::fmt::Display;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::{addr_of, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use sixm_common::logging::{self, LoggingGuard};
use sixm_common::{Config, Role, paths};
use sixm_game_api::Input as _;
use sixm_gta6::{Gta6Game, Host, Image, Invoker, SpawnMetrics, Spawner};
use sixm_telemetry::SystemClock;

pub use abi::{
    ABI_VERSION, HostApi, InputApi, LOG_ERROR, LOG_INFO, MemoryApi, ModCallbacks, Overlay,
    PROGRAM_NETWORK, ProgramRun, ProgramStarted, ProgramsApi, Utf8,
};
pub use helper::HELPER;
use helper::{Connection, Toast};
use input::PengVinInput;
use process::PengVin;

use crate::error::Result;
use crate::game;
use crate::launch::{self, Launch, Report};
use crate::session;
use crate::status::{ClientError, ClientStatus, LoaderState, Phase, ServerState};
use crate::tick::{self, Batch, ElectionConfig, FrameCost, TickReader, TickSlot, Ticker};
use crate::work::GameWork;
pub use crate::work::{FrameHook, MakeFrameHook, set_frame_hook};

/// The file name of this library in the folder of the mod.
pub const LIBRARY: &str = "libsixm_client_pengvin.so";
/// Name of the host profile in the status file.
const HOST_PROFILE: &str = "pengvin";
/// Set to `panic`, the ticks panic: a developer's look at a fault of ours that stays ours.
const FAULT_ENV: &str = "SIXM_SPIKE_FAULT";

static CLIENT: OnceLock<Client> = OnceLock::new();

/// The client once it has started.
struct Client {
    slot: TickSlot,
    /// The frame of the tick under way, as PengVIn counts.
    frame: Arc<AtomicI64>,
    ticks: TickReader,
    log: ModLog,
    input: Arc<PengVinInput>,
    fault: bool,
    is_in_game: AtomicBool,
    /// After a fault of ours nothing more is done.
    is_stopped: AtomicBool,
    end: Mutex<Option<End>>,
}

/// What the shutdown ends.
struct End {
    reports: Sender<News>,
    /// Writes the status file.
    worker: JoinHandle<()>,
    log: Arc<LoggingGuard>,
}

/// What the tick has to tell.
enum News {
    InGame,
    Stopped(&'static str),
}

/// The log of this mod that PengVIn keeps. Ours has the details; this one gets what a player should
/// find there.
#[derive(Clone, Copy)]
struct ModLog {
    ctx: usize,
    log: unsafe extern "C" fn(usize, u8, Utf8),
}

impl ModLog {
    fn say(&self, level: u8, message: &str) {
        // SAFETY: PengVIn's own function with its own context, and a text that outlives the call.
        unsafe { (self.log)(self.ctx, level, Utf8::new(message)) };
    }
}

/// What `pengvin_mod_entry` does. `false` when SixM stays out of this game.
///
/// # Safety
/// `host` and `callbacks` must be what PengVIn gave the entry of the mod.
pub unsafe fn entry(host: *const HostApi, callbacks: *mut ModCallbacks) -> bool {
    // SAFETY: the caller's, passed on.
    catch_unwind(AssertUnwindSafe(|| unsafe { start(host, callbacks) })).unwrap_or(false)
}

/// # Safety
/// As for [`entry`].
unsafe fn start(host: *const HostApi, callbacks: *mut ModCallbacks) -> bool {
    if host.is_null() || callbacks.is_null() {
        return false;
    }
    // SAFETY: every version of the table begins with these two numbers.
    let (version, size) = unsafe {
        (
            addr_of!((*host).abi_version).read(),
            addr_of!((*host).size).read() as usize,
        )
    };
    if version != ABI_VERSION || size < std::mem::offset_of!(HostApi, toast) {
        eprintln!(
            "SixM does not start: it does not know the mod interface {version} of this PengVIn"
        );
        return false;
    }
    // SAFETY: the size says that both are in the table.
    let log = unsafe {
        ModLog {
            ctx: addr_of!((*host).ctx).read(),
            log: addr_of!((*host).log).read(),
        }
    };
    // SAFETY: PengVIn's table of callbacks, whose size says how long it is.
    let callbacks = unsafe { &mut *callbacks };
    if size < std::mem::size_of::<HostApi>()
        || (callbacks.size as usize) < std::mem::size_of::<ModCallbacks>()
    {
        log.say(
            LOG_ERROR,
            "SixM does not start: this PengVIn is too old for it. Update PengVIn.",
        );
        return false;
    }
    // SAFETY: the table is at least as long as ours, and PengVIn keeps it until after the shutdown.
    let host = unsafe { &*host };
    match start_client(host, log) {
        Ok(true) => {
            callbacks.tick = Some(on_tick);
            callbacks.on_key = Some(on_key);
            callbacks.on_mouse = Some(on_mouse);
            callbacks.shutdown = Some(on_shutdown);
            // A developer's build: no other has the overlay.
            #[cfg(feature = "dev-tools")]
            if crate::is_on("SIXM_OVERLAY") {
                callbacks.overlay = Some(overlay::draw);
            }
            true
        }
        Ok(false) => false,
        Err(error) => {
            log.say(LOG_ERROR, &format!("SixM does not start: {error}"));
            false
        }
    }
}

/// `Ok(false)` after a refusal that the player was told about.
fn start_client(host: &HostApi, mod_log: ModLog) -> Result<bool> {
    let config = Config::load(Config::default_path(Role::Client))
        .unwrap_or_else(|_| Config::default().with_env_overrides());
    let log = Arc::new(logging::init(Role::Client, &config.log)?);
    // The hook of this library only: every Rust mod has a standard library of its own.
    std::panic::set_hook(Box::new(|info| tracing::error!(%info, "SixM panicked")));
    // SAFETY: PengVIn's own text, which it keeps as long as the mod.
    let mod_dir = PathBuf::from(unsafe { host.mod_dir.text() });
    let mut status = status(&mod_dir, &config, log.log_file());
    tracing::info!(
        path = %status.dll_path,
        version = %status.dll_version,
        "sixm client for PengVIn started"
    );
    // Right away: the file is only good for a short time.
    let taken = launch::take(&launch::folder(), launch::now(), &mut status);
    // The launcher explains a late start of its own to the player: the mod came up too late.
    if let Some(error) = &mut status.last_error
        && error.code == launch::STALE
    {
        "launch-too-old".clone_into(&mut error.code);
    }
    status.write()?;

    set_frame_hook(session::client_frame);
    let Some(play) = set_up(host, &mut status, &log)? else {
        status.write()?;
        let reason = status.last_error.as_ref().map(|it| it.message.as_str());
        let reason = reason.unwrap_or("see the log of SixM");
        mod_log.say(LOG_ERROR, &format!("SixM does not start: {reason}"));
        return Ok(false);
    };
    status.set_phase(Phase::GameApiReady);
    status.write()?;

    let report = Report::new(status, sixm_telemetry::paths::status_dir());
    let server = taken.map(|taken| Launch::new(taken, play.build, report.clone()));
    let programs = host.programs;
    let toast = Toast {
        ctx: host.ctx,
        toast: host.toast,
    };
    #[cfg(feature = "dev-tools")]
    let metrics = Arc::clone(&log);
    let (reports, heard) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("sixm-worker".to_owned())
        .spawn(move || {
            let connect =
                || server.and_then(|it| Connection::open(it, programs, &mod_dir, mod_log, toast));
            let each_second = || {
                #[cfg(feature = "dev-tools")]
                overlay::refresh(&metrics);
            };
            work(&report, connect, each_second, &heard);
        })?;
    let client = Client {
        slot: TickSlot::new(),
        frame: play.frame,
        ticks: play.ticks,
        log: mod_log,
        input: play.input,
        fault: std::env::var(FAULT_ENV).is_ok_and(|value| value == "panic"),
        is_in_game: AtomicBool::new(false),
        is_stopped: AtomicBool::new(false),
        end: Mutex::new(Some(End {
            reports,
            worker,
            log,
        })),
    };
    // PengVIn enters a mod once, and the log above could not be started twice.
    let client = CLIENT.get_or_init(|| client);
    client.slot.start(play.ticker)?;
    mod_log.say(LOG_INFO, "SixM is ready");
    Ok(true)
}

fn status(mod_dir: &Path, config: &Config, log_file: Option<&Path>) -> ClientStatus {
    let log_dir = log_file
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| config.log.dir.clone())
        .unwrap_or_else(|| paths::log_dir(Role::Client));
    ClientStatus::new(
        mod_dir.join(LIBRARY).to_string_lossy().into_owned(),
        log_dir,
        paths::dump_dir(Role::Client),
        log_file
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned()),
        HOST_PROFILE,
    )
}

/// The ticks, ready to begin.
struct Play {
    ticker: Ticker,
    frame: Arc<AtomicI64>,
    ticks: TickReader,
    input: Arc<PengVinInput>,
    /// The build of the game, as the name of its build data file.
    build: String,
}

fn refuse(status: &mut ClientStatus, error: &dyn Display) {
    tracing::error!(%error, "the game is not there; refusing to start");
    status.refuse(LoaderState::ImageNotFound, "image-not-found", error);
}

/// Looks at the game. `None` when it is refused: `status` says why.
fn set_up(host: &HostApi, status: &mut ClientStatus, log: &LoggingGuard) -> Result<Option<Play>> {
    let (base, size) = (host.title_base, host.title_image_size as usize);
    if base == 0 || !(host.memory.is_readable)(base, size) {
        refuse(status, &"the image of the game cannot be read");
        return Ok(None);
    }
    // SAFETY: every page of the range can be read, and the game stays mapped as long as the process.
    let image = match unsafe { Image::from_mapped(base as *const u8, size) } {
        Ok(image) => image,
        Err(error) => {
            refuse(status, &error);
            return Ok(None);
        }
    };
    status.set_loader_state(LoaderState::Initialised);
    let build_data_dir = std::env::var_os(game::BUILD_DATA_ENV).map(PathBuf::from);
    let found = game::recognise(&image, base, build_data_dir.as_deref(), status)?;
    let Some(game::Game {
        data,
        stem,
        natives,
    }) = found
    else {
        return Ok(None);
    };

    let registry = log.registry();
    let metrics = SpawnMetrics::register(registry)?;
    let cost = Arc::new(FrameCost::register(registry, Arc::new(SystemClock))?);
    let ticks = TickReader::default();
    let process = PengVin(host.memory);
    let frame = Arc::new(AtomicI64::new(0));
    let spawner = Spawner::new(&data, base..base + size, metrics, Arc::new(SystemClock));
    let input = Arc::new(PengVinInput::new(host.input));
    let host = Host {
        input: Arc::clone(&input) as _,
        tick: Arc::new(ticks.clone()),
        frame: cost.clone(),
    };
    let invoker = Invoker::new(process, natives, &data.invoker);
    // shortcut: nothing is detoured here yet, so the game saves as always; needed before PengVIn
    // is tried with strangers.
    tracing::warn!("the game's saves are not held on PengVIn");
    let game = Gta6Game::new(invoker, spawner, host);
    let work = GameWork::new(game, registry, &data);
    let budget = Duration::from_micros(data.invoker.call_budget_us);
    let ticker = Ticker::new(
        Box::new(Frames {
            frame: Arc::clone(&frame),
            process,
        }),
        // PengVIn calls on the script thread and once per frame: there is nothing to elect.
        ElectionConfig {
            elect_frames: 0,
            lost_frames: 0,
        },
        Box::new(Batch::new(work, budget, Arc::new(SystemClock))),
        Arc::new(SystemClock),
    );
    Ok(Some(Play {
        ticker: ticker.measured(cost).shown_by(&ticks),
        frame,
        ticks,
        input,
        build: stem,
    }))
}

/// PengVIn's tick in the place of the carrier native: it says which frame it is.
struct Frames {
    frame: Arc<AtomicI64>,
    process: PengVin,
}

impl tick::Carrier for Frames {
    unsafe fn is_id_probe(&self, _: *mut ()) -> bool {
        false
    }

    unsafe fn frame(&self) -> i64 {
        self.frame.load(Ordering::Relaxed)
    }

    unsafe fn thread(&self) -> i64 {
        i64::from((self.process.0.win32_tid)())
    }
}

/// Writes the status file when there is news, and once more when the client ends. The server is
/// joined when the game is: `connect` starts that.
fn work(
    report: &Report,
    connect: impl FnOnce() -> Option<Connection>,
    each_second: impl Fn(),
    heard: &Receiver<News>,
) {
    let mut connect = Some(connect);
    let mut connection = None;
    loop {
        let news = match heard.recv_timeout(Duration::from_secs(1)) {
            Ok(news) => news,
            Err(RecvTimeoutError::Timeout) => {
                each_second();
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match news {
            News::InGame => {
                report.update(|status| status.set_phase(Phase::InGame));
                tracing::info!("client reached in_game phase");
                connection = connect.take().and_then(|connect| connect());
            }
            News::Stopped(reason) => {
                // After a fault of ours nothing more is done, on the server neither.
                if let Some(connection) = connection.take() {
                    connection.close();
                }
                report.update(|status| {
                    leave(status);
                    status.last_error = Some(ClientError::new("client-fault", &reason));
                });
            }
        }
    }
    if let Some(connection) = connection {
        connection.close();
    }
    report.update(|status| {
        leave(status);
        status.set_phase(Phase::ShuttingDown);
    });
}

/// We are on no server any more. A refusal stays as it is: the launcher explains it.
fn leave(status: &mut ClientStatus) {
    if status.server_state != ServerState::Refused {
        status.server_state = ServerState::None;
    }
}

impl Client {
    fn report(&self, news: News) {
        // Only the shutdown holds it besides, and then there is nobody to tell.
        if let Ok(end) = self.end.try_lock()
            && let Some(end) = end.as_ref()
        {
            let _ = end.reports.send(news);
        }
    }

    /// Nothing more is done in this game. Said once.
    fn stop(&self, reason: &'static str) {
        if !self.is_stopped.swap(true, Ordering::Relaxed) {
            tracing::error!(reason, "SixM stops");
            // Nothing releases the input any more.
            let _ = self.input.release();
            self.log.say(LOG_ERROR, &format!("SixM stops: {reason}"));
            self.report(News::Stopped(reason));
        }
    }

    fn tick(&self, frame: u32) {
        let ran = catch_unwind(AssertUnwindSafe(|| {
            assert!(!self.fault, "{FAULT_ENV}=panic");
            self.frame.store(i64::from(frame), Ordering::Relaxed);
            // SAFETY: PengVIn calls the tick on the script thread of the game, where the visit of a
            // carrier has to be. The context is not looked at.
            unsafe { self.slot.visit(null_mut()) };
            self.ticks.stats().frame == i64::from(frame)
        }));
        match ran {
            Ok(true) => {
                if !self.is_in_game.swap(true, Ordering::Relaxed) {
                    self.report(News::InGame);
                }
            }
            // A tick that PengVIn cut off, after a fault, holds its lock for ever.
            Ok(false) => self.stop("a tick did not come to its end"),
            Err(_) => self.stop("an internal error; see the log of SixM"),
        }
    }
}

unsafe extern "C" fn on_tick(_: usize, frame: u32, _: f64, player_ready: bool) {
    let Some(client) = CLIENT.get() else {
        return;
    };
    if client.is_stopped.load(Ordering::Relaxed) {
        return;
    }
    // Also without a player: a page keeps the input in a menu too.
    client.input.frame();
    // In a menu or a loading screen there is no player, and natives have no business.
    if player_ready {
        client.tick(frame);
    }
}

unsafe extern "C" fn on_key(_: usize, vk: u8, down: bool, _: u16, _: u8) -> bool {
    CLIENT
        .get()
        .is_some_and(|client| client.input.key(vk, down))
}

unsafe extern "C" fn on_mouse(_: usize, buttons: u8, dx: i32, dy: i32, wheel: i32) -> bool {
    CLIENT
        .get()
        .is_some_and(|client| client.input.mouse(buttons, dx, dy, wheel))
}

unsafe extern "C" fn on_shutdown(_: usize) {
    let Some(client) = CLIENT.get() else {
        return;
    };
    client.is_stopped.store(true, Ordering::Relaxed);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _ = client.input.release();
        let end = client
            .end
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(End {
            reports,
            worker,
            log,
        }) = end
        {
            tracing::info!("sixm client shuts down");
            drop(reports);
            let _ = worker.join();
            // Ends the thread that writes the log.
            drop(log);
        }
    }));
}
