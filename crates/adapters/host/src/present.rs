//! Spike 7: DXGI present hook with the frame-generation backends.
//!
//! The creation detour is installed from the client worker before any device
//! exists (ADR-0019). The `Present`/`Present1`/`ResizeBuffers`/
//! `ResizeBuffers1` detours are installed once from the first real swap
//! chain's vtable code. Every detour calls the original; a failed composite
//! draws nothing and returns the original result unchanged.

pub(crate) mod composite;
#[cfg(feature = "dev-tools")]
pub(crate) mod dev_tools;
pub(crate) mod pipeline;
pub(crate) mod swap_chain;
mod texture;

use std::cell::Cell;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use sixm_telemetry::metrics::{Counter, names};
use sixm_ui::{
    AlphaMode, CacheCounts, CompositeFrame, FrameQuad, FrameSource, PageId, Paint, PixelRect,
    PixelSize, TextureToken, UvRect,
};
use windows::Win32::Foundation::{E_FAIL, HWND};
use windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT, DXGI_PRESENT_PARAMETERS,
    DXGI_PRESENT_TEST, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FULLSCREEN_DESC, IDXGIFactory2,
    IDXGIObject, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::core::{HRESULT, IUnknown, Interface};

use crate::detour;
use crate::error::{Error, Result};
use crate::is_on;
use crate::metrics;
use crate::tick::FrameCost;

use self::swap_chain::{PresentState, Registry, SwapChainKey, WindowFacts};

static REGISTRY: Registry = Registry::new();
/// The LUID of the adapter of the game's device; 0 is none yet.
static ADAPTER: AtomicU64 = AtomicU64::new(0);
static FRAME_SOURCE: OnceLock<Arc<dyn FrameSource>> = OnceLock::new();
/// Where what a present costs the game goes, once there is a tick to share a frame with.
static COST: OnceLock<Arc<FrameCost>> = OnceLock::new();
static OVERLAY_VISIBLE: AtomicBool = AtomicBool::new(false);
static CREATE_INSTALLED: AtomicBool = AtomicBool::new(false);
static PRESENT_INSTALLED: Mutex<bool> = Mutex::new(false);
static CREATE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static PRESENT_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static PRESENT1_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RESIZE_BUFFERS_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RESIZE_BUFFERS1_ORIGINAL: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Reentrancy guard for the present detours. A hook that re-enters on the
/// same thread (for example `Present` calling `Present1` internally, or a
/// layer recursing) forwards to its original without drawing or counting
/// twice.
struct HookGuard;

impl HookGuard {
    fn enter() -> Option<Self> {
        IN_HOOK.with(|in_hook| {
            if in_hook.replace(true) {
                None
            } else {
                Some(Self)
            }
        })
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        IN_HOOK.with(|in_hook| in_hook.set(false));
    }
}

fn is_present_test(flags: DXGI_PRESENT) -> bool {
    flags.0 & DXGI_PRESENT_TEST.0 != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentKind {
    Present,
    Present1(*const DXGI_PRESENT_PARAMETERS),
}

/// Gate one `Present`/`Present1` call and record its counters only when it is a game-window present
/// with something to draw.
fn gate_present(
    flags: DXGI_PRESENT,
    has_content: bool,
    registry: &Registry,
    window: &metrics::PresentWindow,
    swap_chain: usize,
    probe: impl FnOnce(HWND) -> WindowFacts,
    kind: PresentKind,
) -> Option<Arc<Mutex<PresentState>>> {
    if is_present_test(flags) || !has_content {
        return None;
    }
    registry.reap();
    let state = registry.state_for_present(swap_chain, probe)?;
    let (dirty_rect_count, present1) = match kind {
        PresentKind::Present => (0, false),
        PresentKind::Present1(parameters) => {
            let count = if parameters.is_null() {
                0
            } else {
                // SAFETY: non-null pointer passed by the caller to Present1.
                unsafe { (*parameters).DirtyRectsCount }
            };
            (count, true)
        }
    };
    window.record_present_call();
    if present1 {
        window.record_present1(dirty_rect_count);
    }
    Some(state)
}

type CreateSwapChainForHwndFn = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    *mut std::ffi::c_void,
    HWND,
    *const DXGI_SWAP_CHAIN_DESC1,
    *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    *mut std::ffi::c_void,
    *mut *mut std::ffi::c_void,
) -> HRESULT;
type PresentFn = unsafe extern "system" fn(*mut std::ffi::c_void, u32, DXGI_PRESENT) -> HRESULT;
type Present1Fn = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    u32,
    DXGI_PRESENT,
    *const DXGI_PRESENT_PARAMETERS,
) -> HRESULT;
type ResizeBuffersFn =
    unsafe extern "system" fn(*mut std::ffi::c_void, u32, u32, u32, DXGI_FORMAT, u32) -> HRESULT;
type ResizeBuffers1Fn = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    u32,
    u32,
    u32,
    DXGI_FORMAT,
    u32,
    *const u32,
    *const *mut std::ffi::c_void,
) -> HRESULT;

/// The spike's frame source: one quad of the test picture, `data/spike7/overlay.bmp` (or
/// `SIXM_SPIKE_TEXTURE`), while the overlay is switched on.
pub(crate) struct SpikeFrameSource;

impl FrameSource for SpikeFrameSource {
    fn has_content(&self) -> bool {
        overlay_visible()
    }

    fn take_latest(&self, out: &mut CompositeFrame) -> bool {
        *out = CompositeFrame::new(PixelSize::new(1920, 1080));
        out.epoch = 1;
        out.quads[0] = Some(FrameQuad {
            page: PageId::new(1),
            // Handle 0: the picture of the host itself.
            paint: Paint {
                texture: TextureToken::new(NonZeroU64::MIN),
                handle: 0,
                number: 0,
            },
            dst: PixelRect::new(32, 32, 256, 256),
            src: UvRect::new(0.0, 0.0, 1.0, 1.0),
            alpha: AlphaMode::Straight,
            z: 0,
        });
        true
    }
}

/// Read and cache the active frame-generation backend label for the metrics
/// line and load the spike file texture. Call from the worker thread.
pub(crate) fn init_spike_overlay() -> Result<()> {
    metrics::init_backend_label();
    pipeline::init_texture();
    OVERLAY_VISIBLE.store(is_on("SIXM_SPIKE_OVERLAY"), Ordering::Release);
    // Only when it is asked for: there is one place, and it is the UI's.
    if overlay_visible() && FRAME_SOURCE.get().is_none() {
        attach_frame_source(Arc::new(SpikeFrameSource))?;
    }
    Ok(())
}

/// `SIXM_NO_PRESENT_HOOK=1` leaves DXGI alone, to measure what the hook costs (B2).
pub(crate) fn is_switched_off() -> bool {
    is_on("SIXM_NO_PRESENT_HOOK")
}

/// The LUID of the adapter that the game draws with, `HighPart` in the upper half, once a swap
/// chain of its window was made. A texture of another process opens only if it was made on it.
pub fn game_adapter() -> Option<u64> {
    Some(ADAPTER.load(Ordering::Acquire)).filter(|&luid| luid != 0)
}

/// Toggle the spike's overlay without touching the hook (measurement harness: PresentMon runs with
/// and without our draw on the same machine and scene). It is there when `SIXM_SPIKE_OVERLAY` asked
/// for it at the start.
pub fn set_overlay_visible(visible: bool) {
    OVERLAY_VISIBLE.store(visible, Ordering::Release);
}

pub(crate) fn overlay_visible() -> bool {
    OVERLAY_VISIBLE.load(Ordering::Acquire)
}

/// Hand the present hook its frame source. A second attach fails rather than
/// silently replacing the first.
pub fn attach_frame_source(source: Arc<dyn FrameSource>) -> Result<()> {
    FRAME_SOURCE
        .set(source)
        .map_err(|_| Error::Unavailable("frame source already attached"))
}

fn frame_source() -> Option<&'static Arc<dyn FrameSource>> {
    FRAME_SOURCE.get()
}

#[cfg(feature = "dev-tools")]
use dev_tools::enabled as dev_overlay_on;

#[cfg(not(feature = "dev-tools"))]
fn dev_overlay_on() -> bool {
    false
}

/// Whether there is anything to draw: the whole cost of a present while there is not.
fn has_content() -> bool {
    dev_overlay_on() || frame_source().is_some_and(|source| source.has_content())
}

/// The parameters for a `Present1` of a frame that we drew on: more has changed than the caller
/// knows, so no list of dirty rectangles and no scroll holds. `None` keeps the caller's.
fn whole_frame(
    drew: bool,
    parameters: Option<&DXGI_PRESENT_PARAMETERS>,
) -> Option<DXGI_PRESENT_PARAMETERS> {
    let is_partial =
        |it: &&DXGI_PRESENT_PARAMETERS| it.DirtyRectsCount > 0 || !it.pScrollRect.is_null();
    parameters
        .filter(is_partial)
        .filter(|_| drew)
        .map(|_| DXGI_PRESENT_PARAMETERS::default())
}

/// The active state for `swap_chain`, when it is a registered game swap chain.
pub(crate) fn state_for(swap_chain: *mut std::ffi::c_void) -> Option<Arc<Mutex<PresentState>>> {
    REGISTRY.state_for(swap_chain as usize)
}

fn install_one(
    target: *const (),
    hook: *const (),
    original: &AtomicUsize,
    name: &'static str,
) -> Result<()> {
    // SAFETY: every caller passes a real function and a hook with its signature.
    unsafe { detour::install(target, hook, original) }
        .inspect_err(|error| tracing::warn!(%error, detour = name, "present detour failed"))?;
    Ok(())
}

/// Install the `CreateSwapChainForHwnd` detour from the worker before any
/// device exists. Never creates a device or a swap chain.
pub(crate) fn install_create_detour() -> Result<()> {
    if CREATE_INSTALLED.swap(true, Ordering::SeqCst) {
        return Err(Error::Unavailable(
            "present creation detour already installed",
        ));
    }
    let result = (|| -> Result<()> {
        // SAFETY: CreateDXGIFactory2 has no pointer preconditions and creates
        // only a DXGI factory, never a device or swap chain.
        let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
            .map_err(|error| {
                tracing::warn!(%error, "CreateDXGIFactory2 failed; no present hook");
                Error::Unavailable("CreateDXGIFactory2 failed")
            })?;
        let target = Interface::vtable(&factory).CreateSwapChainForHwnd as *const ();
        install_one(
            target,
            create_swap_chain_for_hwnd_hook as *const (),
            &CREATE_ORIGINAL,
            "CreateSwapChainForHwnd",
        )
    })();
    if result.is_err() {
        CREATE_ORIGINAL.store(0, Ordering::Release);
        CREATE_INSTALLED.store(false, Ordering::SeqCst);
    }
    result
}

fn install_present_detours(swap_chain_raw: *mut std::ffi::c_void) -> Result<()> {
    let mut installed_flag = PRESENT_INSTALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if *installed_flag {
        return Ok(());
    }
    let raw = swap_chain_raw;
    // SAFETY: DXGI just returned this live COM interface pointer; the borrow
    // does not release it.
    let Some(unknown) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
        return Err(Error::Unavailable("null swap chain from creation detour"));
    };
    let chain1: IDXGISwapChain1 = unknown
        .cast()
        .map_err(|_| Error::Unavailable("swap chain is not IDXGISwapChain1"))?;
    let vt1 = Interface::vtable(&chain1);
    let vt0 = &vt1.base__;
    let mut installed = 0_usize;
    let mut failures = 0_usize;

    let targets: [(&'static str, *const (), *const (), &AtomicUsize); 3] = [
        (
            "Present",
            vt0.Present as *const (),
            present_hook as *const (),
            &PRESENT_ORIGINAL,
        ),
        (
            "Present1",
            vt1.Present1 as *const (),
            present1_hook as *const (),
            &PRESENT1_ORIGINAL,
        ),
        (
            "ResizeBuffers",
            vt0.ResizeBuffers as *const (),
            resize_buffers_hook as *const (),
            &RESIZE_BUFFERS_ORIGINAL,
        ),
    ];
    for (name, target, hook, original) in targets {
        match install_one(target, hook, original, name) {
            Ok(()) => installed += 1,
            Err(_) => failures += 1,
        }
    }
    if let Ok(chain3) = unknown.cast::<IDXGISwapChain3>() {
        let vt3 = Interface::vtable(&chain3);
        match install_one(
            vt3.ResizeBuffers1 as *const (),
            resize_buffers1_hook as *const (),
            &RESIZE_BUFFERS1_ORIGINAL,
            "ResizeBuffers1",
        ) {
            Ok(()) => installed += 1,
            Err(_) => failures += 1,
        }
    } else {
        tracing::warn!("swap chain has no IDXGISwapChain3; ResizeBuffers1 not detoured");
        failures += 1;
    }
    tracing::info!(
        installed,
        failures,
        host_profile = crate::profile::active().name,
        "present detours installed from first real swap chain"
    );
    if installed == 0 {
        return Err(Error::Unavailable("no present detour could be installed"));
    }
    *installed_flag = true;
    Ok(())
}

unsafe extern "system" fn create_swap_chain_for_hwnd_hook(
    this: *mut std::ffi::c_void,
    device: *mut std::ffi::c_void,
    hwnd: HWND,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
    fullscreen_desc: *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    restrict_to_output: *mut std::ffi::c_void,
    swap_chain: *mut *mut std::ffi::c_void,
) -> HRESULT {
    let original_addr = CREATE_ORIGINAL.load(Ordering::Acquire);
    if original_addr == 0 {
        return E_FAIL;
    }
    // SAFETY: the trampoline was stored for this exact DXGI method signature.
    let original: CreateSwapChainForHwndFn = unsafe { std::mem::transmute(original_addr) };
    let Some(_guard) = HookGuard::enter() else {
        // SAFETY: forwarding the calling DXGI code's ABI arguments unchanged.
        return unsafe {
            original(
                this,
                device,
                hwnd,
                desc,
                fullscreen_desc,
                restrict_to_output,
                swap_chain,
            )
        };
    };
    // SAFETY: the calling DXGI code passed through the original ABI arguments.
    let hr = unsafe {
        original(
            this,
            device,
            hwnd,
            desc,
            fullscreen_desc,
            restrict_to_output,
            swap_chain,
        )
    };
    if hr.is_ok() && !swap_chain.is_null() {
        // SAFETY: the original wrote the new swap chain pointer on success.
        let chain = unsafe { *swap_chain };
        if !chain.is_null() {
            on_swap_chain_created(chain, device, hwnd, desc);
        }
    }
    hr
}

fn on_swap_chain_created(
    swap_chain: *mut std::ffi::c_void,
    device: *mut std::ffi::c_void,
    hwnd: HWND,
    desc: *const DXGI_SWAP_CHAIN_DESC1,
) {
    if let Err(error) = install_present_detours(swap_chain) {
        tracing::warn!(%error, "present detours could not be installed");
    }
    let window = swap_chain::probe_window(hwnd);
    if !swap_chain::is_candidate_window(window) {
        tracing::debug!(
            hwnd = hwnd.0 as usize,
            visible = window.visible,
            ex_style = window.ex_style,
            width = window.client_width,
            height = window.client_height,
            "ignored foreign or auxiliary swap chain"
        );
        return;
    }
    let raw_device = device;
    // SAFETY: DXGI passed the device/queue pointer it was given by the caller;
    // borrowing it lets us QueryInterface without taking ownership.
    let Some(unknown) = (unsafe { IUnknown::from_raw_borrowed(&raw_device) }) else {
        tracing::warn!("game swap chain has a null device pointer");
        return;
    };
    let Ok(queue) = unknown.cast::<ID3D12CommandQueue>() else {
        tracing::warn!("game swap chain device is not an ID3D12CommandQueue; not registering");
        return;
    };
    let (format, width, height) = if desc.is_null() {
        (DXGI_FORMAT_R8G8B8A8_UNORM, 0, 0)
    } else {
        // SAFETY: the caller passed a valid DXGI_SWAP_CHAIN_DESC1 for the call.
        let desc = unsafe { *desc };
        (desc.Format, desc.Width, desc.Height)
    };
    let key = SwapChainKey::new(
        swap_chain as usize,
        queue.as_raw() as usize,
        hwnd.0 as usize,
    );
    let mut state = PresentState::new(key, queue, format, width, height);
    // Here rather than at a present: one with nothing to draw calls no device, and no page is
    // drawn before the browser knows the adapter.
    match state.ensure_device() {
        Ok(device) => {
            // SAFETY: the device is live.
            let luid = unsafe { device.GetAdapterLuid() };
            let packed = (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart);
            ADAPTER.store(packed, Ordering::Release);
        }
        Err(error) => {
            tracing::warn!(%error, "the adapter of the game is unknown, so is every page")
        }
    }
    let chain_raw = swap_chain;
    // SAFETY: DXGI just returned this live COM interface pointer; the borrow does not release it.
    let object = unsafe { IUnknown::from_raw_borrowed(&chain_raw) }
        .and_then(|unknown| unknown.cast::<IDXGIObject>().ok());
    if let Some(object) = object
        && let Err(error) = state.watch(&object)
    {
        tracing::warn!(%error, "the end of this swap chain goes unseen until another takes its window");
    }
    let retired = REGISTRY.register(key, window, Arc::new(Mutex::new(state)));
    crate::input::set_game_window(key.hwnd);
    tracing::info!(
        swap_chain = key.swap_chain,
        command_queue = key.command_queue,
        hwnd = key.hwnd,
        width,
        height,
        retired = retired.len(),
        host_profile = crate::profile::active().name,
        "registered game swap chain"
    );
}

/// What the composite did, for the metrics. Presents with something to draw are the count of the
/// present cost.
struct CompositeCounts {
    composites: Counter,
    opens: Counter,
    evictions: Counter,
}

static COUNTS: OnceLock<CompositeCounts> = OnceLock::new();

/// Counts what every present draws into `registry`.
pub(crate) fn count_composites(registry: &sixm_telemetry::metrics::Registry) -> Result<()> {
    let _ = COUNTS.set(CompositeCounts {
        composites: registry.counter(names::CLIENT_UI_COMPOSITES_TOTAL)?,
        opens: registry.counter(names::CLIENT_UI_TEXTURE_OPENS_TOTAL)?,
        evictions: registry.counter(names::CLIENT_UI_TEXTURE_EVICTIONS_TOTAL)?,
    });
    Ok(())
}

/// The pictures the composite opened and closed to make room.
pub(super) fn count_textures(before: CacheCounts, after: CacheCounts) {
    if let Some(counts) = COUNTS.get() {
        counts.opens.add(after.opens.saturating_sub(before.opens));
        counts
            .evictions
            .add(after.evictions.saturating_sub(before.evictions));
    }
}

/// Has every present that draws, or tries to, measured into `cost`. A present with nothing to
/// draw reads no clock.
pub(crate) fn measure_presents(cost: Arc<FrameCost>) {
    let _ = COST.set(cost);
}

fn attempt_overlay(swap_chain_raw: *mut std::ffi::c_void, state: Arc<Mutex<PresentState>>) -> bool {
    crate::input::watch_focus();
    let attempt = || attempt_composite(swap_chain_raw, state);
    match COST.get() {
        Some(cost) => cost.present(attempt),
        None => attempt(),
    }
}

fn attempt_composite(
    swap_chain_raw: *mut std::ffi::c_void,
    state: Arc<Mutex<PresentState>>,
) -> bool {
    let raw = swap_chain_raw;
    // SAFETY: the hook is called on a live swap chain interface pointer; the
    // borrow does not release it.
    let Some(unknown) = (unsafe { IUnknown::from_raw_borrowed(&raw) }) else {
        return false;
    };
    let Ok(swap_chain) = unknown.cast::<IDXGISwapChain1>() else {
        metrics::record_composite_failure();
        return false;
    };
    let mut frame = CompositeFrame::default();
    let start = metrics::start_bracket();
    match composite::attempt(&state, &swap_chain, frame_source(), &mut frame) {
        composite::CompositeOutcome::Drew => {
            metrics::finish_composite(start);
            if let Some(counts) = COUNTS.get() {
                counts.composites.add(1);
            }
            true
        }
        composite::CompositeOutcome::Nothing => {
            metrics::record_composite_skip();
            false
        }
        composite::CompositeOutcome::Failed => {
            metrics::record_composite_failure();
            false
        }
    }
}

unsafe extern "system" fn present_hook(
    this: *mut std::ffi::c_void,
    sync_interval: u32,
    flags: DXGI_PRESENT,
) -> HRESULT {
    let original_addr = PRESENT_ORIGINAL.load(Ordering::Acquire);
    if original_addr == 0 {
        return E_FAIL;
    }
    // SAFETY: the trampoline was stored for the original `Present` signature.
    let original: PresentFn = unsafe { std::mem::transmute(original_addr) };
    let Some(_guard) = HookGuard::enter() else {
        // SAFETY: forwarding the original ABI arguments unchanged.
        return unsafe { original(this, sync_interval, flags) };
    };
    let Some(state) = gate_present(
        flags,
        has_content(),
        &REGISTRY,
        metrics::window(),
        this as usize,
        swap_chain::probe_window,
        PresentKind::Present,
    ) else {
        // SAFETY: forwarding the original ABI arguments unchanged; a probe,
        // hidden overlay, auxiliary or unknown swap chain draws nothing and
        // is not counted.
        return unsafe { original(this, sync_interval, flags) };
    };
    metrics::schedule_flush();
    let _ = attempt_overlay(this, state);
    // SAFETY: forwarding the original ABI arguments unchanged.
    unsafe { original(this, sync_interval, flags) }
}

unsafe extern "system" fn present1_hook(
    this: *mut std::ffi::c_void,
    sync_interval: u32,
    flags: DXGI_PRESENT,
    parameters: *const DXGI_PRESENT_PARAMETERS,
) -> HRESULT {
    let original_addr = PRESENT1_ORIGINAL.load(Ordering::Acquire);
    if original_addr == 0 {
        return E_FAIL;
    }
    // SAFETY: the trampoline was stored for the original `Present1` signature.
    let original: Present1Fn = unsafe { std::mem::transmute(original_addr) };
    let Some(_guard) = HookGuard::enter() else {
        // SAFETY: forwarding the original ABI arguments unchanged.
        return unsafe { original(this, sync_interval, flags, parameters) };
    };
    let Some(state) = gate_present(
        flags,
        has_content(),
        &REGISTRY,
        metrics::window(),
        this as usize,
        swap_chain::probe_window,
        PresentKind::Present1(parameters),
    ) else {
        // SAFETY: forwarding the original ABI arguments unchanged; a probe,
        // hidden overlay, auxiliary or unknown swap chain draws nothing and
        // is not counted.
        return unsafe { original(this, sync_interval, flags, parameters) };
    };
    metrics::schedule_flush();
    let drew = attempt_overlay(this, state);
    // SAFETY: the caller of Present1 passes null or its own parameters.
    let own = whole_frame(drew, unsafe { parameters.as_ref() });
    let parameters = own.as_ref().map_or(parameters, std::ptr::from_ref);
    // SAFETY: the caller's arguments, or parameters that live until the call returns.
    unsafe { original(this, sync_interval, flags, parameters) }
}

fn buffer_size(swap_chain: *mut std::ffi::c_void) -> Option<PixelSize> {
    // SAFETY: the hook is called on a live swap chain; the borrow does not release it.
    let unknown = unsafe { IUnknown::from_raw_borrowed(&swap_chain) }?;
    let chain: IDXGISwapChain1 = unknown.cast().ok()?;
    // SAFETY: `chain` is live.
    let desc = unsafe { chain.GetDesc1() }.ok()?;
    Some(PixelSize::new(desc.Width, desc.Height))
}

/// Runs a resize of a swap chain: our views of its back buffers go before, and the frame source
/// hears the new size after. Nothing is waited for: the game has to flush its queue before the
/// call, and our work went to that queue earlier.
fn resize_through(swap_chain: *mut std::ffi::c_void, resize: impl FnOnce() -> HRESULT) -> HRESULT {
    // DXGI may implement one of the two with the other.
    let Some(_guard) = HookGuard::enter() else {
        return resize();
    };
    let Some(state) = state_for(swap_chain) else {
        return resize();
    };
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .mark_stale();
    let result = resize();
    if result.is_ok()
        && let Some(source) = frame_source()
        && let Some(size) = buffer_size(swap_chain)
    {
        source.resized(size);
    }
    result
}

unsafe extern "system" fn resize_buffers_hook(
    this: *mut std::ffi::c_void,
    buffer_count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
) -> HRESULT {
    let original_addr = RESIZE_BUFFERS_ORIGINAL.load(Ordering::Acquire);
    if original_addr == 0 {
        return E_FAIL;
    }
    // SAFETY: the trampoline was stored for the original `ResizeBuffers` signature.
    let original: ResizeBuffersFn = unsafe { std::mem::transmute(original_addr) };
    resize_through(this, || {
        // SAFETY: forwarding the original ABI arguments unchanged.
        unsafe { original(this, buffer_count, width, height, format, flags) }
    })
}

unsafe extern "system" fn resize_buffers1_hook(
    this: *mut std::ffi::c_void,
    buffer_count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
    node_mask: *const u32,
    present_queue: *const *mut std::ffi::c_void,
) -> HRESULT {
    let original_addr = RESIZE_BUFFERS1_ORIGINAL.load(Ordering::Acquire);
    if original_addr == 0 {
        return E_FAIL;
    }
    // SAFETY: the trampoline was stored for the original `ResizeBuffers1` signature.
    let original: ResizeBuffers1Fn = unsafe { std::mem::transmute(original_addr) };
    resize_through(this, || {
        // SAFETY: forwarding the original ABI arguments unchanged.
        unsafe {
            original(
                this,
                buffer_count,
                width,
                height,
                format,
                flags,
                node_mask,
                present_queue,
            )
        }
    })
}

#[cfg(test)]
mod tests {
    mod detours;
    mod maker;

    use super::swap_chain::{Registry, SwapChainKey, WindowFacts};
    use super::{SpikeFrameSource, whole_frame};
    use crate::parse_switch;
    use sixm_ui::FrameSource;
    use windows::Win32::UI::WindowsAndMessaging::{
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    #[test]
    fn window_predicate_ignores_aux_swap_chains() {
        let registry = Registry::new();
        let game = WindowFacts::game_for_test(1920, 1080);
        let aux_tool = WindowFacts {
            ex_style: WS_EX_TOOLWINDOW.0,
            ..game
        };
        let aux_tiny = WindowFacts {
            client_width: 64,
            client_height: 64,
            ..game
        };
        let aux_transparent = WindowFacts {
            ex_style: WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0,
            ..game
        };
        let foreign = WindowFacts {
            belongs_to_process: false,
            ..game
        };
        let hidden = WindowFacts {
            visible: false,
            ..game
        };
        let game_key = SwapChainKey::new(10, 1, 100);
        registry.register_fake(game_key, game);
        registry.register_fake(SwapChainKey::new(11, 1, 101), aux_tool);
        registry.register_fake(SwapChainKey::new(12, 1, 102), aux_tiny);
        registry.register_fake(SwapChainKey::new(13, 1, 103), aux_transparent);
        registry.register_fake(SwapChainKey::new(14, 1, 104), foreign);
        registry.register_fake(SwapChainKey::new(15, 1, 105), hidden);
        assert_eq!(registry.game_swap_chains(), vec![game_key]);
        assert!(registry.acts_on(10));
        for ignored in 11..=15 {
            assert!(!registry.acts_on(ignored), "swap chain {ignored}");
        }
    }

    #[test]
    fn present_gate_ignores_excluded_calls_and_keeps_composite_counters_zero() {
        use super::{PresentKind, gate_present};
        use crate::metrics::PresentWindow;
        use windows::Win32::Graphics::Dxgi::{
            DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_PRESENT_TEST,
        };

        let registry = Registry::new();
        let game = WindowFacts::game_for_test(1920, 1080);
        let aux = WindowFacts {
            ex_style: WS_EX_TOOLWINDOW.0,
            ..game
        };
        registry.register_fake(SwapChainKey::new(10, 1, 100), game);
        registry.register_fake(SwapChainKey::new(11, 1, 101), aux);
        let window = PresentWindow::new();
        let parameters = DXGI_PRESENT_PARAMETERS {
            DirtyRectsCount: 3,
            ..Default::default()
        };
        let parameters_ptr = &parameters as *const _;

        assert!(
            gate_present(
                DXGI_PRESENT(0),
                true,
                &registry,
                &window,
                11,
                |_| aux,
                PresentKind::Present
            )
            .is_none()
        );
        assert!(
            gate_present(
                DXGI_PRESENT(0),
                true,
                &registry,
                &window,
                99,
                |_| game,
                PresentKind::Present1(parameters_ptr)
            )
            .is_none()
        );
        assert!(
            gate_present(
                DXGI_PRESENT_TEST,
                true,
                &registry,
                &window,
                10,
                |_| game,
                PresentKind::Present1(parameters_ptr)
            )
            .is_none()
        );
        assert!(
            gate_present(
                DXGI_PRESENT(0),
                false,
                &registry,
                &window,
                10,
                |_| game,
                PresentKind::Present1(parameters_ptr)
            )
            .is_none()
        );

        let counters = window.counters_snapshot();
        assert_eq!(counters.present_calls, 0);
        assert_eq!(counters.present1_calls, 0);
        assert_eq!(counters.present1_dirty_nonempty, 0);
        assert_eq!(counters.dirty_rects, 0);
        assert_eq!(counters.composite_runs, 0);
        assert_eq!(counters.composite_skips, 0);

        assert!(
            gate_present(
                DXGI_PRESENT(0),
                true,
                &registry,
                &window,
                10,
                |_| game,
                PresentKind::Present
            )
            .is_some()
        );
        assert!(
            gate_present(
                DXGI_PRESENT(0),
                true,
                &registry,
                &window,
                10,
                |_| game,
                PresentKind::Present1(parameters_ptr)
            )
            .is_some()
        );
        let counters = window.counters_snapshot();
        assert_eq!(counters.present_calls, 2);
        assert_eq!(counters.present1_calls, 1);
        assert_eq!(counters.present1_dirty_nonempty, 1);
        assert_eq!(counters.dirty_rects, 3);
        assert_eq!(counters.composite_runs, 0);
        assert_eq!(counters.composite_skips, 0);
    }

    #[test]
    fn aux_swap_chains_have_no_present_state_and_are_not_counted() {
        let registry = Registry::new();
        let game = WindowFacts::game_for_test(1920, 1080);
        let aux = WindowFacts {
            ex_style: WS_EX_TOOLWINDOW.0,
            ..game
        };
        registry.register_fake(SwapChainKey::new(10, 1, 100), game);
        registry.register_fake(SwapChainKey::new(11, 1, 101), aux);
        assert!(registry.state_for_present(10, |_| game).is_some());
        assert!(registry.state_for_present(11, |_| aux).is_none());
    }

    #[test]
    fn spike_source_publishes_one_visible_quad() {
        let mut frame = sixm_ui::CompositeFrame::default();
        assert!(SpikeFrameSource.take_latest(&mut frame));
        assert_eq!(frame.quad_count(), 1);
        let quad = frame.visible_quads().next().expect("quad");
        assert_eq!(quad.dst.width, 256);
        assert_eq!(quad.dst.height, 256);
        assert_eq!(quad.alpha, sixm_ui::AlphaMode::Straight);
    }

    #[test]
    fn a_frame_we_drew_on_is_presented_whole_and_any_other_as_the_caller_said() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Dxgi::DXGI_PRESENT_PARAMETERS;

        let mut rect = RECT::default();
        let dirty = DXGI_PRESENT_PARAMETERS {
            DirtyRectsCount: 1,
            pDirtyRects: &mut rect,
            ..Default::default()
        };
        let whole = whole_frame(true, Some(&dirty)).expect("changed");
        assert_eq!(whole.DirtyRectsCount, 0);
        assert!(whole.pDirtyRects.is_null() && whole.pScrollRect.is_null());
        assert!(whole_frame(false, Some(&dirty)).is_none(), "nothing drawn");
        assert!(whole_frame(true, None).is_none());
        assert!(whole_frame(true, Some(&DXGI_PRESENT_PARAMETERS::default())).is_none());
    }

    #[test]
    fn overlay_toggle_parses_documented_values() {
        assert!(!parse_switch(Some("0")));
        assert!(!parse_switch(Some("off")));
        assert!(!parse_switch(Some("FALSE")));
        assert!(parse_switch(Some("1")));
        assert!(parse_switch(Some("on")));
        assert!(!parse_switch(Some("")));
        assert!(!parse_switch(None));
    }

    #[test]
    fn present_test_flag_skips_composite_and_counting() {
        use windows::Win32::Graphics::Dxgi::{DXGI_PRESENT, DXGI_PRESENT_TEST};
        assert!(super::is_present_test(DXGI_PRESENT_TEST));
        assert!(super::is_present_test(DXGI_PRESENT(0x41)));
        assert!(!super::is_present_test(DXGI_PRESENT(0)));
        assert!(!super::is_present_test(DXGI_PRESENT(0x40)));
    }

    #[test]
    fn hook_reentrancy_guard_rejects_nested_entry_until_drop() {
        let guard = super::HookGuard::enter().expect("first hook entry");
        assert!(super::HookGuard::enter().is_none());
        drop(guard);
        assert!(super::HookGuard::enter().is_some());
    }
}
