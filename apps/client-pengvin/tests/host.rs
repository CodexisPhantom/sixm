//! A PengVIn of our own, with a game that is not there: it offers the mod tables to the built
//! library, which is loaded as PengVIn loads it.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeSet;
use std::ffi::{CStr, OsStr, c_void};
use std::os::fd::{BorrowedFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use libloading::{Library, Symbol};
use sixm_game_api::Vec3;
use sixm_gta6::cell::{float, vector};
use sixm_gta6::{BuildData, BuildId, Image};
use sixm_host::pengvin::{
    ABI_VERSION, HELPER, HostApi, InputApi, LIBRARY, LOG_ERROR, MemoryApi, ModCallbacks,
    PROGRAM_NETWORK, ProgramRun, ProgramStarted, ProgramsApi, Utf8,
};
use sixm_layers::status::{self, Phase, ServerState, Status};
use sixm_layers::{Channel, ConnectOrigin, LaunchRequest, Ticket, handoff};

/// The committed build data, whose natives the game of the test has.
const BUILD: &str = concat!(
    include_str!("../../../data/builds/1794606036-7e4cf638cd8febe3.toml"),
    include_str!("../../../data/builds/1794606036-7e4cf638cd8febe3.models.toml"),
);
/// Names the scenario a process of its own is to play.
const SCENARIO: &str = "SIXM_TEST_SCENARIO";

const SIZE: usize = 0x8000;
const PE: usize = 0x80;
const TEXT: usize = 0x1000;
const RDATA: usize = 0x5000;
const DEBUG_DIRECTORY: usize = 0x5800;
const CODEVIEW: usize = 0x5900;
const FUNCTIONS: usize = 0x6000;

/// The programs the mod had started, and the flags of each.
static PROGRAMS: Mutex<Vec<(Child, u32)>> = Mutex::new(Vec::new());
/// Where the fake game is mapped.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// What the mod showed over the game.
static TOASTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// What the mod told the log of PengVIn.
static SAID: Mutex<Vec<(u8, String)>> = Mutex::new(Vec::new());

// The loader of the system, without a crate for two calls.
unsafe extern "C" {
    fn mmap(at: *mut c_void, len: usize, access: i32, flags: i32, fd: i32, at_file: i64)
    -> *mut u8;
}

#[repr(C)]
struct NativeContext {
    args: *mut u64,
    ret: *mut u64,
    argc: i32,
    retc: i32,
}

type Native = extern "win64" fn(*mut NativeContext);

/// Writes the return cells of a native.
fn give(context: *mut NativeContext, cells: &[u64]) {
    // SAFETY: the invoker gives a context with room for more return cells than any of these.
    unsafe { std::ptr::copy_nonoverlapping(cells.as_ptr(), (*context).ret, cells.len()) };
}

extern "win64" fn nothing(_: *mut NativeContext) {}

extern "win64" fn player_ped(context: *mut NativeContext) {
    give(context, &[0x11, 0x12]);
}

extern "win64" fn yes(context: *mut NativeContext) {
    give(context, &[1]);
}

extern "win64" fn coords(context: *mut NativeContext) {
    let at = Vec3 {
        x: 1.0,
        y: 2.0,
        z: 3.0,
    };
    give(context, &vector(at));
}

extern "win64" fn ahead(context: *mut NativeContext) {
    let to = Vec3 {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    };
    give(context, &vector(to));
}

extern "win64" fn some_number(context: *mut NativeContext) {
    give(context, &[float(2.0)]);
}

fn native(name: &str) -> Native {
    match name {
        "PLAYER_PED_ID" => player_ped,
        "DOES_ENTITY_EXIST" => yes,
        "GET_ENTITY_COORDS" => coords,
        "GET_ENTITY_FORWARD_VECTOR" => ahead,
        "GET_ENTITY_HEADING" | "GET_ENTITY_SPEED" | "GET_PED_DESIRED_MOVE_BLEND_RATIO" => {
            some_number
        }
        _ => nothing,
    }
}

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put_u32(image: &mut [u8], at: usize, value: usize) {
    put(
        image,
        at,
        &u32::try_from(value).expect("small").to_le_bytes(),
    );
}

/// Maps a game: a PE image with the natives of `data`, laid out as the scan knows them.
fn map_game(data: &BuildData) -> &'static mut [u8] {
    // SAFETY: a new private mapping, which is never unmapped. 7 is read, write and execute, 0x22
    // private and anonymous.
    let image = unsafe {
        let at = mmap(std::ptr::null_mut(), SIZE, 7, 0x22, -1, 0);
        assert_ne!(at as isize, -1, "no memory");
        std::slice::from_raw_parts_mut(at, SIZE)
    };
    put(image, 0, b"MZ");
    put_u32(image, 0x3c, PE);
    put(image, PE, b"PE\0\0");
    let header = PE + 4;
    put(image, header, &0x8664_u16.to_le_bytes());
    put(image, header + 2, &2_u16.to_le_bytes());
    put_u32(image, header + 4, 1_794_606_036);
    put(image, header + 16, &0xf0_u16.to_le_bytes());
    let optional = header + 20;
    put(image, optional, &0x20b_u16.to_le_bytes());
    put_u32(image, optional + 56, SIZE);
    put_u32(image, optional + 60, 0x400);
    put_u32(image, optional + 108, 16);
    let sections = optional + 0xf0;
    for (number, (name, at, len)) in [(".text", TEXT, 0x4000), (".rdata", RDATA, 0x3000)]
        .into_iter()
        .enumerate()
    {
        let section = sections + number * 40;
        put(image, section, name.as_bytes());
        put_u32(image, section + 8, len);
        put_u32(image, section + 12, at);
    }
    // The CodeView record that names the build.
    put_u32(image, optional + 112 + 6 * 8, DEBUG_DIRECTORY);
    put_u32(image, optional + 112 + 6 * 8 + 4, 28);
    let pdb = b"game_scarlett_master.pdb\0";
    put_u32(image, DEBUG_DIRECTORY + 12, 2);
    put_u32(image, DEBUG_DIRECTORY + 16, 24 + pdb.len());
    put_u32(image, DEBUG_DIRECTORY + 20, CODEVIEW);
    put(image, CODEVIEW, b"RSDS");
    put(image, CODEVIEW + 24, pdb);

    let natives: BTreeSet<_> = data
        .natives
        .iter()
        .map(|(name, it)| (name, it.id))
        .collect();
    for (number, (name, id)) in natives.iter().enumerate() {
        let at = TEXT + number * 0x40;
        assert!(
            at + 0x40 <= RDATA,
            "too many natives for the game of the test"
        );
        // cmp dword [rcx+10h], 0; js cold; mov rax, ours; jmp rax; cold: mov rax, id; ret
        put(image, at, &[0x83, 0x79, 0x10, 0x00, 0x78, 0x0c, 0x48, 0xb8]);
        put(image, at + 8, &(native(name) as usize as u64).to_le_bytes());
        put(image, at + 16, &[0xff, 0xe0, 0x48, 0xb8]);
        put(image, at + 20, &id.to_le_bytes());
        put(image, at + 28, &[0xc3]);
        let entry = FUNCTIONS + number * 12;
        put_u32(image, entry, at);
        put_u32(image, entry + 4, at + 0x40);
    }
    put_u32(image, optional + 112 + 3 * 8, FUNCTIONS);
    put_u32(image, optional + 112 + 3 * 8 + 4, natives.len() * 12);
    BASE.store(image.as_ptr() as usize, Ordering::Release);
    image
}

/// The committed build data, made to be about the game of the test.
fn write_build_data(folder: &Path, image: &[u8], data: &BuildData) {
    // SAFETY: the mapping lives as long as the process.
    let parsed = unsafe { Image::from_mapped(image.as_ptr(), image.len()) }.expect("an image");
    let id = BuildId::compute(&parsed).expect("an identity");
    let ours = [
        ("id", format!("\"{}\"", id.stem())),
        ("timestamp", id.timestamp.to_string()),
        ("headers_sha256", format!("\"{}\"", id.headers_hex())),
        ("codeview_guid", format!("\"{}\"", id.guid_hex())),
        ("codeview_age", id.age.to_string()),
        ("min_bound_natives", data.natives.len().to_string()),
    ];
    let line = |line: &str| {
        let key = line.split(' ').next().unwrap_or_default();
        match ours.iter().find(|(name, _)| *name == key) {
            Some((name, value)) => format!("{name} = {value}"),
            None => line.to_owned(),
        }
    };
    // The natives have ids of their own, which stay as they are.
    let (head, natives) = BUILD.split_at(BUILD.find("[natives.").expect("natives"));
    let head: String = head.lines().map(line).map(|it| it + "\n").collect();
    let file = folder.join(format!("{}.toml", id.stem()));
    std::fs::write(file, head + natives).expect("written");
}

extern "C" fn is_readable(at: usize, len: usize) -> bool {
    let base = BASE.load(Ordering::Acquire);
    at >= base && at.checked_add(len).is_some_and(|end| end <= base + SIZE)
}

unsafe extern "C" fn read(at: usize, out: *mut u8, len: usize) -> bool {
    if !is_readable(at, len) {
        return false;
    }
    // SAFETY: the range is in the mapping, and the caller has room for it.
    unsafe { std::ptr::copy_nonoverlapping(at as *const u8, out, len) };
    true
}

unsafe extern "C" fn write(_: usize, _: *const u8, _: usize) -> bool {
    false
}

/// No thread of the test has the thread block of the game.
extern "C" fn title_tls_block() -> usize {
    0
}

extern "C" fn win32_tid() -> u32 {
    7
}

/// `programs.run` of PengVIn, as far as SixM goes: a program with `input` as its input, whose
/// errors the caller reads.
unsafe extern "C" fn run_program(
    _: usize,
    run: *const ProgramRun,
    started: *mut ProgramStarted,
) -> i32 {
    // SAFETY: the mod gives a `run` that lives for the call, and a `started` to write to.
    let (run, started) = unsafe { (&*run, &mut *started) };
    // SAFETY: `argv` has `argc` texts, the program first, and the input is open for the call.
    let (program, input) = unsafe {
        let program = CStr::from_ptr(*run.argv);
        (program, BorrowedFd::borrow_raw(run.input))
    };
    assert_eq!(run.argc, 1);
    // Under an emulator `spawn` does not say that there is no such program.
    if !Path::new(OsStr::from_bytes(program.to_bytes())).exists() {
        return 2; // ENOENT
    }
    let input = input.try_clone_to_owned().expect("an input");
    let spawned = Command::new(OsStr::from_bytes(program.to_bytes()))
        .stdin(Stdio::from(input))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return error.raw_os_error().expect("an errno"),
    };
    started.pid = child.id();
    started.output = child.stdout.take().expect("piped").into_raw_fd();
    started.errors = child.stderr.take().expect("piped").into_raw_fd();
    PROGRAMS
        .lock()
        .expect("not poisoned")
        .push((child, run.flags));
    0
}

/// What the mod showed the player over the game.
unsafe extern "C" fn toast(_: usize, message: Utf8, _: u32) {
    // SAFETY: the mod gives a text that lives for the call.
    let message = unsafe { message.text() };
    TOASTS.lock().expect("not poisoned").push(message);
}

/// The mod has no page yet, so it never asks for the input.
extern "C" fn focus(_: usize, _: bool) -> bool {
    false
}

extern "C" fn block_title(_: usize, _: u32) {}

extern "C" fn is_key_down(_: u8) -> bool {
    false
}

extern "C" fn set_cursor_visible(_: usize, _: bool) {}

extern "C" fn window_focused() -> bool {
    true
}

unsafe extern "C" fn say(_: usize, level: u8, message: Utf8) {
    // SAFETY: the mod gives a text that lives for the call.
    let message = unsafe { message.text() };
    SAID.lock().expect("not poisoned").push((level, message));
}

/// What a scenario has: the loaded mod, and the tables it was given.
struct Mod {
    callbacks: ModCallbacks,
    accepted: bool,
}

/// Loads the library and calls its entry, as PengVIn does before the game starts.
fn load(folder: &Path, abi_version: u32) -> Mod {
    static LOADED: OnceLock<Library> = OnceLock::new();
    static HOST: OnceLock<usize> = OnceLock::new();
    let exe = std::env::current_exe().expect("this test");
    let beside = exe.parent().expect("a folder").join(LIBRARY);
    // SAFETY: our own library, whose initialisers are those of the Rust standard library.
    let library = LOADED.get_or_init(|| unsafe { Library::new(&beside) }.expect("the library"));
    let mod_dir: &str = Box::leak(folder.display().to_string().into_boxed_str());
    let table = Box::leak(Box::new(HostApi {
        abi_version,
        size: u32::try_from(size_of::<HostApi>()).expect("small"),
        title_base: BASE.load(Ordering::Acquire),
        title_image_size: SIZE as u32,
        title_timestamp: 1_794_606_036,
        mod_id: Utf8::new("sixm"),
        data_dir: Utf8::new(mod_dir),
        ctx: 0,
        log: say,
        toast,
        unused_before_memory: [0; 21],
        memory: MemoryApi {
            read,
            write,
            is_readable,
            unused: [0; 2],
            title_tls_block,
            win32_tid,
        },
        unused_before_input: [0; 8],
        input: InputApi {
            ctx: 0,
            focus,
            block_title,
            is_key_down,
            unused: [0; 3],
            set_cursor_visible,
            window_focused,
        },
        unused_after_input: [0; 33],
        mod_dir: Utf8::new(mod_dir),
        unused_before_programs: [0; 60],
        programs: ProgramsApi {
            ctx: 0,
            run: run_program,
        },
    }));
    let _ = HOST.set(std::ptr::from_ref(table) as usize);
    let mut callbacks = ModCallbacks {
        size: u32::try_from(size_of::<ModCallbacks>()).expect("small"),
        user: 0,
        tick: None,
        overlay: None,
        on_key: None,
        on_mouse: None,
        on_gamepad: None,
        shutdown: None,
    };
    type Entry = unsafe extern "C" fn(*const HostApi, *mut ModCallbacks) -> bool;
    // SAFETY: the entry of a mod has this type.
    let entry: Symbol<Entry> = unsafe { library.get(b"pengvin_mod_entry\0") }.expect("the entry");
    // SAFETY: both tables are as PengVIn makes them.
    let accepted = unsafe { entry(table, &mut callbacks) };
    Mod {
        callbacks,
        accepted,
    }
}

/// Runs `scenario` in a process of its own, since a mod starts once in a process. It gets the
/// folder that SixM keeps its files in.
fn alone(name: &str, env: &[(&str, &str)], scenario: fn(&Path)) {
    if std::env::var(SCENARIO).is_ok_and(|it| it == name) {
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("set"));
        return scenario(&state.join("sixm"));
    }
    let folder = std::env::temp_dir().join(format!("sixm-pengvin-{name}-{}", std::process::id()));
    let ran = self::scenario(name, &folder, env)
        .status()
        .expect("this test runs again");
    assert!(ran.success(), "{name}: {ran}");
    let _ = std::fs::remove_dir_all(&folder);
}

/// This test once more, to play the scenario `name` with its files in `folder`.
fn scenario(name: &str, folder: &Path, env: &[(&str, &str)]) -> Command {
    let _ = std::fs::remove_dir_all(folder);
    std::fs::create_dir_all(folder.join("builds")).expect("a folder");
    let mut command = Command::new(std::env::current_exe().expect("this test"));
    command
        .args(["--exact", name, "--nocapture"])
        .env(SCENARIO, name)
        .env("XDG_STATE_HOME", folder)
        .env("SIXM_BUILD_DATA", folder.join("builds"))
        .env("SIXM_LOG", "debug")
        .env_remove("LOCALAPPDATA")
        .env_remove("SIXM_LOG_DIR")
        .env_remove("SIXM_LAUNCH")
        .envs(env.iter().copied());
    command
}

/// The game of the test, with build data for it if `is_known`.
fn game(root: &Path, is_known: bool) {
    let data = BuildData::parse(BUILD).expect("the committed file");
    let image = map_game(&data);
    if is_known {
        write_build_data(
            &root.parent().expect("a folder").join("builds"),
            image,
            &data,
        );
    }
}

fn status(root: &Path) -> Status {
    let read = status::read(&root.join("status").join("sixm-client.json"));
    read.expect("a file the launcher reads").expect("a file")
}

fn log(root: &Path) -> String {
    let files = std::fs::read_dir(root.join("logs").join("client")).expect("logs");
    files
        .filter_map(|it| std::fs::read_to_string(it.ok()?.path()).ok())
        .collect()
}

fn said(level: u8) -> Vec<String> {
    let said = SAID.lock().expect("not poisoned");
    let of_level = said.iter().filter(|(it, _)| *it == level);
    of_level.map(|(_, message)| message.clone()).collect()
}

/// The names of the threads of this process.
fn threads() -> Vec<String> {
    let tasks = std::fs::read_dir("/proc/self/task").expect("the threads");
    let name = |task: PathBuf| std::fs::read_to_string(task.join("comm")).ok();
    tasks.filter_map(|it| name(it.ok()?.path())).collect()
}

/// Calls the tick as PengVIn does, once for each frame.
fn ticks(callbacks: &ModCallbacks, frames: std::ops::RangeInclusive<u32>, is_ready: bool) {
    let tick = callbacks.tick.expect("a tick");
    for frame in frames {
        // SAFETY: the callback of the mod, on one thread, as on the script thread.
        unsafe { tick(callbacks.user, frame, 0.016, is_ready) };
    }
}

fn shut_down(callbacks: &ModCallbacks) {
    let shutdown = callbacks.shutdown.expect("a shutdown");
    // SAFETY: the callback of the mod, once.
    unsafe { shutdown(callbacks.user) };
}

#[test]
fn it_loads_ticks_and_stops_its_threads() {
    alone("it_loads_ticks_and_stops_its_threads", &[], |root| {
        game(root, true);
        let before = threads().len();
        let client = load(root, ABI_VERSION);
        assert!(client.accepted, "{:?}", said(LOG_ERROR));
        let on_key = client.callbacks.on_key.expect("on_key");
        let on_mouse = client.callbacks.on_mouse.expect("on_mouse");
        // SAFETY: the callbacks of the mod.
        let is_taken = unsafe {
            on_key(client.callbacks.user, 0x41, true, 0, 0)
                || on_mouse(client.callbacks.user, 1, 2, 3, 0)
        };
        assert!(!is_taken, "no page has the input");
        // In a menu there is no player, and nothing is asked of the game.
        ticks(&client.callbacks, 1..=10, false);
        ticks(&client.callbacks, 11..=1010, true);
        shut_down(&client.callbacks);
        // A thread that ended stays listed for a moment.
        let end = Instant::now() + Duration::from_secs(5);
        while threads().len() > before && Instant::now() < end {
            sleep(Duration::from_millis(10));
        }
        let after = threads();
        assert_eq!(after.len(), before, "a thread goes on: {after:?}");
        let status = status(root);
        assert_eq!(status.phase, Phase::ShuttingDown);
        assert_eq!(status.host_profile, "pengvin");
        assert!(status.dll_path.ends_with(LIBRARY));
        assert_eq!(status.last_error, None);
        let log = log(root);
        assert!(log.contains("client reached in_game phase"), "{log}");
        assert!(log.contains("local player"), "{log}");
        assert!(!log.contains("no local player"), "{log}");
        assert_eq!(said(LOG_ERROR), [""; 0]);
    });
}

#[test]
fn a_build_of_the_game_it_does_not_know_is_refused() {
    alone(
        "a_build_of_the_game_it_does_not_know_is_refused",
        &[],
        |root| {
            game(root, false);
            let client = load(root, ABI_VERSION);
            assert!(!client.accepted);
            assert!(client.callbacks.tick.is_none() && client.callbacks.shutdown.is_none());
            let errors = said(LOG_ERROR);
            let [line] = &errors[..] else {
                panic!("{errors:?}");
            };
            assert!(line.starts_with("SixM does not start:"), "{line}");
            let status = status(root);
            assert_eq!(status.last_error.expect("why").code, "unknown-build");
        },
    );
}

#[test]
fn another_mod_interface_is_refused() {
    alone("another_mod_interface_is_refused", &[], |root| {
        game(root, true);
        let client = load(root, ABI_VERSION + 1);
        assert!(!client.accepted && client.callbacks.tick.is_none());
    });
}

#[test]
fn a_panic_stays_ours_and_stops_the_client() {
    let panic = [("SIXM_SPIKE_FAULT", "panic")];
    alone("a_panic_stays_ours_and_stops_the_client", &panic, |root| {
        game(root, true);
        let client = load(root, ABI_VERSION);
        assert!(client.accepted, "{:?}", said(LOG_ERROR));
        ticks(&client.callbacks, 1..=100, true);
        let errors = said(LOG_ERROR);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("SixM stops:"), "{errors:?}");
        shut_down(&client.callbacks);
        let status = status(root);
        assert_eq!(status.last_error.expect("why").code, "client-fault");
    });
}

/// Puts the built helper beside the library, as the launcher does.
fn install_helper(folder: &Path) {
    let exe = std::env::current_exe().expect("this test");
    let built = exe
        .parent()
        .and_then(Path::parent)
        .expect("the target folder");
    let built = built.join(HELPER);
    assert!(built.is_file(), "build sixm-net-helper first: {built:?}");
    std::fs::create_dir_all(folder).expect("a folder");
    std::fs::copy(built, folder.join(HELPER)).expect("copied");
}

/// The launch of a server, written `age` ago. Its ticket is too old after a minute, so that the
/// helper waits for another one, and nothing goes on the network.
fn launch(age: Duration) -> LaunchRequest {
    let target = "127.0.0.1:9".parse().expect("address");
    let version = semver::Version::new(0, 1, 0);
    let written = SystemTime::now() - age;
    let mut request = LaunchRequest::new(
        target,
        ConnectOrigin::Field,
        Channel::Stable,
        version,
        written,
    );
    request.ticket = Some(Ticket([1; _]));
    let dir = sixm_telemetry::paths::launch_dir();
    handoff::write_pending(&request, &dir).expect("launch file");
    request
}

const OLD_TICKET: Duration = Duration::from_secs(60);

fn waits_for(what: &str, mut is_done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !is_done() {
        assert!(Instant::now() < end, "{what} takes too long");
        sleep(Duration::from_millis(10));
    }
}

fn code(root: &Path) -> Option<String> {
    status(root).last_error.map(|it| it.code)
}

/// Loads the mod with a launch whose server it is waiting for, through its helper.
fn joining(root: &Path) -> Mod {
    game(root, true);
    install_helper(root);
    let request = launch(OLD_TICKET);
    let client = load(root, ABI_VERSION);
    assert!(client.accepted, "{:?}", said(LOG_ERROR));
    status(root)
        .check_launch(request.nonce)
        .expect("this launch");
    assert!(PROGRAMS.lock().expect("not poisoned").is_empty());
    // The game is there: the server is joined.
    ticks(&client.callbacks, 1..=2, true);
    waits_for("the helper", || {
        code(root).as_deref() == Some("ticket_expired")
    });
    client
}

#[test]
fn the_server_is_joined_through_a_helper_that_ends_with_the_client() {
    let name = "the_server_is_joined_through_a_helper_that_ends_with_the_client";
    alone(name, &[], |root| {
        let client = joining(root);
        let mut programs = PROGRAMS.lock().expect("not poisoned");
        let [(helper, flags)] = &mut programs[..] else {
            panic!("{} programs", programs.len());
        };
        assert_eq!(*flags, PROGRAM_NETWORK);
        assert_eq!(helper.try_wait().expect("a child"), None);
        shut_down(&client.callbacks);
        waits_for("the end of the helper", || {
            helper.try_wait().expect("a child").is_some()
        });
        assert_eq!(said(LOG_ERROR), [""; 0]);
        let status = status(root);
        assert_eq!(status.phase, Phase::ShuttingDown);
        assert_eq!(status.last_error.expect("why").code, "ticket_expired");
    });
}

#[test]
fn the_game_goes_on_when_the_helper_dies() {
    alone("the_game_goes_on_when_the_helper_dies", &[], |root| {
        let client = joining(root);
        let mut programs = PROGRAMS.lock().expect("not poisoned");
        programs[0].0.kill().expect("killed");
        programs[0].0.wait().expect("gone");
        waits_for("the news", || {
            code(root).as_deref() == Some("not-connected")
        });
        // The log gets its line just after the status file.
        waits_for("the line in the log", || !said(LOG_ERROR).is_empty());
        let status = status(root);
        assert_eq!(status.server_state, ServerState::Refused);
        let why = status.last_error.expect("why").message;
        assert!(why.contains("network helper"), "{why}");
        let toasts = TOASTS.lock().expect("not poisoned").clone();
        let last = toasts.last().expect("the player is told");
        assert!(last.contains("network helper"), "{toasts:?}");
        ticks(&client.callbacks, 3..=100, true);
        let errors = said(LOG_ERROR);
        let [line] = &errors[..] else {
            panic!("{errors:?}");
        };
        assert!(line.starts_with("SixM leaves the server:"), "{line}");
        shut_down(&client.callbacks);
        assert_eq!(code(root).as_deref(), Some("not-connected"));
    });
}

#[test]
fn a_helper_that_cannot_be_started_is_said() {
    alone("a_helper_that_cannot_be_started_is_said", &[], |root| {
        game(root, true);
        launch(OLD_TICKET);
        let client = load(root, ABI_VERSION);
        assert!(client.accepted, "{:?}", said(LOG_ERROR));
        ticks(&client.callbacks, 1..=2, true);
        waits_for("the news", || {
            code(root).as_deref() == Some("not-connected")
        });
        ticks(&client.callbacks, 3..=100, true);
        let errors = said(LOG_ERROR);
        let [line] = &errors[..] else {
            panic!("{errors:?}");
        };
        assert!(line.contains(HELPER), "{line}");
        shut_down(&client.callbacks);
    });
}

#[test]
fn a_launch_that_is_too_old_is_named() {
    alone("a_launch_that_is_too_old_is_named", &[], |root| {
        game(root, true);
        let request = launch(Duration::from_secs(150));
        let client = load(root, ABI_VERSION);
        // The game is played without a server.
        assert!(client.accepted, "{:?}", said(LOG_ERROR));
        ticks(&client.callbacks, 1..=10, true);
        shut_down(&client.callbacks);
        status(root)
            .check_launch(request.nonce)
            .expect("this launch");
        assert_eq!(code(root).as_deref(), Some("launch-too-old"));
        assert!(PROGRAMS.lock().expect("not poisoned").is_empty());
    });
}

/// Whether no program runs as `pid`. One that ended and that nobody has waited for yet is gone too.
fn is_gone(pid: &str) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
    stat.map_or(true, |it| {
        it.rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
    })
}

#[test]
fn the_helper_ends_when_the_game_is_killed() {
    const NAME: &str = "the_helper_ends_when_the_game_is_killed";
    if std::env::var(SCENARIO).is_ok_and(|it| it == NAME) {
        let folder = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("set"));
        let _client = joining(&folder.join("sixm"));
        let pid = PROGRAMS.lock().expect("not poisoned")[0].0.id();
        std::fs::write(folder.join("helper.tmp"), pid.to_string()).expect("written");
        std::fs::rename(folder.join("helper.tmp"), folder.join("helper")).expect("renamed");
        // Until the other test kills this game.
        sleep(Duration::from_secs(60));
        return;
    }
    let folder = std::env::temp_dir().join(format!("sixm-pengvin-{NAME}-{}", std::process::id()));
    let mut game = scenario(NAME, &folder, &[]).spawn().expect("a game");
    let file = folder.join("helper");
    waits_for("the helper", || {
        let ended = game.try_wait().expect("a child");
        assert!(ended.is_none(), "the game ended by itself: {ended:?}");
        file.is_file()
    });
    let pid = std::fs::read_to_string(file).expect("the pid");
    assert!(!is_gone(&pid));
    game.kill().expect("killed");
    game.wait().expect("gone");
    waits_for("the end of the helper", || is_gone(&pid));
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn the_manifest_names_the_library() {
    let manifest = include_str!("../mod.toml");
    let version = env!("CARGO_PKG_VERSION");
    for line in [
        format!("library = \"{LIBRARY}\""),
        format!("version = \"{version}\""),
        "abi = \"1.4\"".to_owned(),
        "network = true".to_owned(),
    ] {
        assert!(manifest.lines().any(|it| it == line), "{line}: {manifest}");
    }
}
