# In-game UI

Resource UI pages in HTML/CSS/JS, rendered by CEF off-screen and composited into the frame the game
is about to display. The decision is [ADR-0010](decisions/0010-in-game-ui.md); the hook that draws it
is [ADR-0019](decisions/0019-present-hook.md); the budgets are
[ADR-0015](decisions/0015-performance-budgets.md). This document does not restate them.

Terms used here, and nowhere else in the plan with another meaning:

- **UI page**: one resource's HTML/CSS/JS page (the glossary term; FiveM calls it NUI).
- **UI paint**: one frame handed over by CEF through a shared texture, produced only when the page's
  content changed.
- **Composite**: our own draw of the visible UI pages into the game's back buffer, once per displayed
  frame, in the present hook ([ADR-0019](decisions/0019-present-hook.md)).

## 1. Topology

```mermaid
flowchart LR
  subgraph Game["game process: sixm-client.dll, no CEF"]
    Host["sixm-host<br/>present hook + input hook<br/>D3D12 composite"]
    Core["sixm-client-core<br/>sixm-ui facade: pages, focus, bridge"]
    Backend["sixm-ui-cef<br/>the client's end of the channel"]
    Device["the layer's D3D12 device<br/>and command queue"]
    Host --> Device
    Backend -- "TextureToken (u64)" --> Host
    Core -- "UiCommand" --> Backend
    Backend -- "UiEvent" --> Core
    Host -- "UiInput" --> Core
  end
  subgraph Helper["sixm-ui-helper.exe"]
    Browser["CEF's browser process<br/>sixm-ui-helper.dll, libcef.dll"]
  end
  Backend <-- "two anonymous pipes" --> Browser
  Browser --> Sandboxed["CEF's renderer, GPU and utility processes<br/>in Chromium's sandbox"]
  Cache["resource package in the client cache<br/>(sixm-resources)"] -- "files" --> Backend
```

The browser runs in a program of its own, so that Chromium's sandbox can be on
([ADR-0010](decisions/0010-in-game-ui.md)). Three kinds of process exist while UI is live: the game
process, which holds only the client's end of the channel; the helper, which is CEF's browser process;
and CEF's subprocesses — one renderer per materialized page, one GPU process, utility processes — all
started from the same program. The helper is never colocated with `sixm-client.dll`: it lives in the
CEF folder (§8), because the layer loads every `.dll` in its mods folders
(`third_party/larp/apps/larp/src/mods.rs:391`, R7).

The diagram is Windows. The helper for Linux has the same channel and processes; what differs is in
§8, [On Linux](#on-linux). The client that runs there does not start it yet.

The sandbox holds the renderers, and to a lesser degree the GPU process. The helper's browser process
is **not** sandboxed: it runs with the player's rights. "A page cannot reach the computer" holds for a
page that takes over its renderer; one that goes on to take over the browser process can do what any
program of that user can, which includes opening the game's process. What the channel keeps from it is
in §8.

Nothing in the game process creates a D3D12 device. The device, queue and swap chain always belong to
the layer ([ADR-0019](decisions/0019-present-hook.md)).

## 2. UI pages, origins and file serving

**One browser, one child frame per UI page.** The client owns a single `CefBrowser` showing a host
page (`https://app.sixm/…`, shipped with SixM, not part of any resource; the label `app` is reserved).
Each materialized UI page
is a full-viewport `<iframe>` inside that host page, created and positioned by the host script through
`postMessage`. Reason: D10 fixes one browser with one isolated frame per resource; a browser per page
would multiply the browser-side allocation and break the D15 headroom.

**Origin.** A UI page is loaded from `https://<resource>.sixm/`, where `<resource>` is the resource
name. The request handler intercepts every request whose host ends in `.sixm` and serves it from the
resource package in memory; no socket is ever opened (§10). Justification:

- A regular `https` origin gives a secure context, standard `localStorage`/`IndexedDB` partitioning
  and standard CORS semantics without registering a custom scheme, so a page behaves in CEF exactly
  as it does in the developer's browser.
- Chromium isolates distinct hosts itself, so a page cannot read another resource's storage or DOM
  (D10 "its own origin"); with site isolation it also gets its own renderer.
- FiveM already teaches this shape (`cfx-nui-<resource>` in the page address), so a resource author
  finds the pattern familiar (D17).

A resource name must be a DNS host label (`[a-z0-9-]{1,63}`, no leading or trailing `-`, not `app`)
for its page to have an origin. The packer in `sixm-resources` rejects any other name for a resource that declares
`ui_page`, so the rule fails at pack time, never at run time. This is a SixM difference to record in
the FiveM table of [scripting.md](scripting.md).

**Serving rules**, all in the request handler of `sixm-ui-cef`:

- Path is normalized; `..`, absolute paths, drive letters, backslashes and percent-encoded separators
  are rejected with 404.
- Only `ui_page` and the files listed in the manifest's `files` (D17) are reachable. Everything else
  in the package is 404, so a page cannot read a resource's scripts or data unless declared.
- `Content-Type` from an extension table (`.html`, `.css`, `.js`, `.mjs`, `.wasm`, `.json`, `.png`,
  `.jpg`, `.svg`, `.woff2`); unknown extensions are `application/octet-stream`.
- Every response carries `Cache-Control: no-store`. A URL does not name the version of its package,
  so nothing kept under it may outlive the answer: not over a restart of the resource, not on another
  server with a resource of the same name. The bytes are in memory anyway.
- A document loads from its own origin only, by the origin the browser process knows it by. The one
  other way is the host page, which loads the page of a resource into a frame. The host page is
  `https://app.sixm/host.html`, built into the helper, with a policy of its own that allows its script
  and frames of anything: Chromium replaces a page with an error page when a policy stops its
  navigation, so the helper decides instead (next point). Its frames are sandboxed: they cannot
  navigate the browser's top document, open windows or download.
- A frame stays in the origin of its resource and the browser's top frame on the host page: every
  other navigation is refused and the page stays as it is (M7-009). New windows, downloads and file
  dialogs are refused. What a page writes to its console goes to the client's log, ten lines a second.
- Every other scheme (`http`, `https` to a real host, `ftp`, …) is aborted before the socket layer.
  `data:`, `blob:` and `about:blank` are allowed. This is a default-deny policy (D7) and it is
  enforced by SixM, not by the layer: the layer's sandbox filters the *title's* imports only
  (`third_party/larp/crates/larp-loader/src/windows.rs:238-250`), and Chromium does not use them.
- Every served response carries the CSP header injected by the handler (M7-009):
  `default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'`.
  `connect-src 'self'` is the one widening that opens no socket: it admits only this origin's own
  `/__callback/` requests, which the handler above answers in-process. A page-supplied CSP is
  ignored; injection here is the policy ([security.md](security.md) §11 item 5 states the same `connect-src 'self'` rule).

**Materialization.** A UI page exists only while it is visible. The script side asks for it
(`SetNuiPageVisible`), the backend creates the iframe, and on hide the page stays loaded until
`idle_page_secs` pass, then the iframe is destroyed and its DOM state is gone; a resource that needs
state across hides keeps it in Lua. At most `max_pages` (initial 4) pages are loaded at once, least
recently shown evicted first. Derivation of the cap: the D15 CEF budget is 250 MB
([ADR-0015](decisions/0015-performance-budgets.md)) and each isolated page costs one renderer; with
the initial split in §8 four pages fit, and spike 8 replaces the split with a measurement.

## 3. Off-screen rendering

`CefSettings`, set once by each helper process (§8): `windowless_rendering_enabled = 1`,
`multi_threaded_message_loop = 1`, `no_sandbox = 0`, `command_line_args_disabled = 1` so that no
Chromium switch from outside counts, no `browser_subprocess_path` (with the sandbox the subprocesses
must be the same program), no remote debugging port in a release build, `log_severity` from the
client's log level, and a cache path under `%LOCALAPPDATA%\SixM\cache\cef\<version>\`. The page's window
has `shared_texture_enabled`.

`shared_texture_enabled` gives `OnAcceleratedPaint` with a shared texture handle per paint. That is
the only paint path SixM uses; D10 rejects a CPU copy for the composite. The render handler still
implements `OnPaint`, because CEF calls it for surfaces it cannot accelerate (some popup widgets); it
records a counter and logs once per second, and the pixels are dropped. If spike 8 shows a widget a
resource needs and only CPU paint provides it, the decision returns to
[ADR-0010](decisions/0010-in-game-ui.md) rather than a CPU path being added quietly.

On an adapter that draws on the CPU (DXGI's software flag, or Microsoft's vendor id) the helper asks
for no shared textures, so CEF paints into memory (`libcef/browser/osr/video_consumer_osr.cc`): the
pages run and nothing of them is shown. With them asked for, CI saw no backing for the capturer's
BGRA picture there, and CEF ended its GPU process until it gave up on the whole browser. On a
hardware adapter with ANGLE on Direct3D 11, Chromium's default on Windows,
`D3DImageBackingFactory::IsSupported` accepts that request: its usages, and BGRA behind a DXGI shared
handle (`gpu/command_buffer/service/shared_image/d3d_image_backing_factory.cc`). That is read from
the source; no run has had a real card yet (#553).

CEF's texture is valid only during the callback, so the helper copies it into textures of its own,
and the client reads those across the two processes:

- D3D11 textures with `MISC_SHARED_NTHANDLE | MISC_SHARED` and no keyed mutex, `B8G8R8A8_UNORM` or
  `R8G8B8A8_UNORM`, one mip, one sample, `BIND_SHADER_RESOURCE`.
- One browser paints one picture, with the frames of all pages in it. The client hands it on as the
  picture of the host page (`PageId::HOST`), not as one per page.
- Two for that picture. A texture keeps its number for its whole life; another size means new textures
  with new numbers, and the helper keeps the handle of each old one until the client has its own copy.
  The client duplicates each handle once, and is the only one that closes its copy. It ends a helper
  that has more than two textures, paints into one that the game has, or shares no handle.
- A paint carries how many changes of what is seen (`Show`, `Resize`) the host page had drawn, which
  it says two animation frames after each. The client gives back unshown a picture from before the
  first page was shown again or the size changed, and the helper paints once more after each change.
- A popup of a page (the list of a `<select>`) is not drawn yet.
- The copy happens inside `OnAcceleratedPaint`. The paint is announced only after the copy has finished
  on the GPU (`Flush` and `D3D11_QUERY_EVENT`, waited for in the helper with a time limit, never in the
  client).
- The helper never writes into a texture that the game may still read. The client says "released" with
  the number (`UiBackend::release_texture`), from its worker and never from the present thread, once
  its composite fence has passed and a newer paint replaced the texture, or at once for one that was
  never shown.
- Both textures busy: the helper drops the paint, keeps that the page is dirty, and calls
  `Invalidate(PET_VIEW)` at the next release, so the last state of a page always arrives and there is no
  third texture.
- The number in a release is not trusted: one the helper does not know, or that is free, is ignored.

CEF's GPU process has to draw on the game's adapter, or the game cannot open the textures: the client
starts the helper only once it knows that adapter, names its LUID in the first message, and the helper
adds `--use-adapter-luid=<high>,<low>` to the command line of CEF's processes (Chromium does not hand
the switch on by itself). Whether the GPU process took it shows at the first paint: the helper copies on a
device of that adapter, and a texture of another one does not open there, which the client's log says.

Neither side waits in the present hook. Opening, caching and fencing on the client's side are in §4.

## 4. Composite in the present hook

Per swap chain, `sixm-host` keeps one `PresentState` behind a mutex (uncontended while one thread
presents, [ADR-0019](decisions/0019-present-hook.md)): the device, the command queue recorded at
creation, the back-buffer views, and the UI pipeline objects. The composite runs before the original
`Present`:

1. Read the latest `CompositeFrame` from the lock-free single slot. If none, or no page is visible,
   call the original `Present` immediately — the hidden-UI path costs one atomic load.
2. For each quad whose `TextureToken` is not open, open it on the game's device
   (`ID3D12Device::OpenSharedHandle`) and check it. Its maker is another process that the game does
   not trust, so only a 2D texture of BGRA8 or RGBA8 passes, with one mip, one layer and one sample,
   at most 16384 a side and 7680 x 4320 pixels. What fails is counted, logged once with the adapter
   and the error, not drawn and not tried again. Open at once are two pictures of a page and eight in
   all; the one drawn longest ago makes room and is closed once the composite fence has passed its
   last list. All are let go when a page is unloaded and when the back buffers are resized. The
   browser must make its textures on the adapter of the game's device
   (`sixm_host::present::game_adapter`).
3. Nothing is locked and nothing is waited for; who may write a texture when is the release protocol
   of §3. A helper that writes into one anyway can show a half-new picture, nothing worse.
4. Build one command list: transition the back buffer `PRESENT → RENDER_TARGET`, draw the quads with
   a scissor each, optionally the cursor quad last (§7), and transition back to `PRESENT`. Execute on the recorded queue; the original `Present` is always
   called, and a failed composite only logs and bumps a counter.
5. If the caller used `Present1` with a non-empty dirty-rect list and we drew, pass an empty list, so
   nothing the UI drew is clipped away.

The browser's picture is one full-window quad while any page is seen (§3). A backend that paints page
by page, as the mock does, gets one quad per visible page, in z-order.

Costs, with what they buy: one textured quad plus two barriers — the per-present CPU
budget is ≤ 0.05 ms (initial, measured in spike 7 as
[ADR-0019](decisions/0019-present-hook.md) requires) and the GPU cost is one alpha blend over the
whole window, also when the visible pages cover little of it. With frame generation on, this runs once per displayed
frame, 2-4 times per game frame; that is the accepted price of never interpolating the UI
(ADR-0019). The layer's own overlays are already in the back buffer when `Present` runs
(`third_party/ReVictory-RDNA3/crates/larp-gpu/src/overlay.rs:1-15`), so the UI sits on top of them.

Blending: two pipeline states, premultiplied (`ONE, INV_SRC_ALPHA`) and straight
(`SRC_ALPHA, INV_SRC_ALPHA`). Which one CEF's shared texture needs is open question 3; the
`CompositeFrame` carries the mode so switching it is a one-line config change, not a redesign.

**DPI, resize, swap-chain re-creation.**

- Device scale factor = `GetDpiForWindow(hwnd) / 96.0`, pushed with `SetDeviceScaleFactor` and on
  `WM_DPICHANGED`. Every page rect travels in CSS pixels and is scaled at draw time, in exactly one
  place.
- On `ResizeBuffers`/`ResizeBuffers1`
  (`third_party/larp/crates/larp-gpu/src/host.rs:17046-17086`) the hook drops the back-buffer views
  and every cached texture handle (they belong to the old size), and once DXGI has resized, reports
  the new size through `FrameSource::resized`; the client's thread then calls `WasResized(px /
  scale)`, and the next present rebuilds. Nothing waits inside these calls, neither for the UI
  thread nor for the GPU: a pipeline still in use is parked until it is idle.
- A new swap chain from `CreateSwapChainForHwnd` gets a fresh `PresentState`, and the old one of its
  window is retired. One destroyed without another to take its place is noticed at the next present:
  it holds a fence of ours as private data, and lets go of it when it goes. We hold no reference to
  a swap chain, so the game can always make a new one.
- `SIXM_NO_PRESENT_HOOK=1` installs no detour of DXGI at all, to measure B2 against.
- A swap chain whose hwnd is not the game window is ignored
  ([ADR-0019](decisions/0019-present-hook.md)).

### Spike 7 result

**Recorded local Windows harness, 2026-12-20; in-game runs pending.** The game executable, the
layers and a GPU with the frame-generation backends are not available in this environment, so no
per-layer or per-backend row in the table below has been collected yet; the harness that produces
them is implemented and its local checks pass. No PresentMon numbers exist yet, so B2 remains the
initial <= 0.05 ms per present ([performance.md](performance.md#budgets)); PresentMon is the source
of truth for the frame-time delta and our `QueryPerformanceCounter` bracket is the source of truth
for our own cost.

Implemented in `sixm-host` behind the default `spike` feature (deleted at M1 exit):

- `present.rs`: the `IDXGIFactory2::CreateSwapChainForHwnd` detour on `dxgi.dll`'s code, installed
  by the worker after the build check and before any device exists. It creates only a
  DXGI factory, never a device or a swap chain. `Present`, `Present1`, `ResizeBuffers` and
  `ResizeBuffers1` detours are installed once from the first real swap chain's vtable code; every
  detour calls the original and a failed composite only logs and counts. A thread-local
  reentrancy guard forwards nested hook entries straight to the original without drawing or
  counting twice, and `DXGI_PRESENT_TEST` probes skip the composite and counters entirely. An
  auxiliary or unknown swap chain forwards to the original without drawing or touching the
  present counters, so only game-window presents enter the metrics window. Local
  test `present::tests::create_detour_installs_on_the_real_dxgi_factory_method` passes against
  the system `dxgi.dll` without creating a device or swap chain.
- `present/swap_chain.rs`: registry keyed by `(swap chain, command queue, hwnd)`, the game-window
  predicate (same process, visible, not `WS_EX_TOOLWINDOW`/`WS_EX_NOACTIVATE`/`WS_EX_TRANSPARENT`,
  client area at least 320x200), and `PresentState` with stale and retired states; a new swap
  chain for a window retires the old state. Only foreign processes and excluded extended styles
  are rejected at creation; a hidden or not-yet-sized same-process candidate is re-probed
  lazily on present until it passes. Required test
  `present::tests::window_predicate_ignores_aux_swap_chains` passes against the fake registry.
- `present/pipeline.rs`, `present/composite.rs`: one root signature (8 root constants, one SRV
  table, one static linear sampler), one quad pipeline state per alpha mode (premultiplied and
  straight), a descriptor heap, one file texture (`data/spike7/overlay.bmp`, overridable with
  `SIXM_SPIKE_TEXTURE`), a four-slot command list ring with `PRESENT -> RENDER_TARGET -> PRESENT`
  barriers, one quad per page and the cursor last; the frames come through the lock-free single slot
  of `sixm-ui` (`slot.rs`). `ResizeBuffers`/`ResizeBuffers1` drop the back-buffer views before the
  original call and wait for nothing, keeping the pipeline unless the format changes; a pipeline
  that is replaced or retired while the GPU still uses it is parked until it is idle. Quads map their unclipped
  destination to NDC and let the scissor crop them.
- `metrics.rs`: the QPC bracket around our draw, reported as p50/p99/max per 1 s window in the
  `event="present_metrics"` log line with `host_profile`, `backend` (`ngx`, `streamline`,
  `xess-fg-proxy`, `fsr-fg-proxy` or `off`), `composite_*`, `present_calls`, `composite_runs`,
  `composite_runs_per_present_permille`, `present1_calls`, `present1_dirty_nonempty` and
  `present1_dirty_rects`. `present_calls`, `composite_runs` and the `Present1` dirty-rect counters
  include only registered game-window swap chains; auxiliary swap chains are ignored by the
  predicate and do not dilute the composite ratio or dirty-rect readings. Backend labels parse
  `LARP_FG_BACKEND` (`ngx`/`streamline`), `LARP_XESS_FG` multipliers (2-6, optional `x`) and
  `LARP_FSR_FG_PROXY` (`1`/`on`/`true`), with XeSS taking precedence over `LARP_FG_BACKEND`
  because `xefg::on()` suppresses the Streamline factory upgrade in both larp and larp-amd.
- Measurement harness: `SIXM_SPIKE_OVERLAY=1`/`on`/`true`/`yes` shows our draw; without it the hook
  is one atomic check and the original present is untouched, and no `present_metrics` line is
  written. `present::set_overlay_visible` toggles it at runtime. 60 s PresentMon captures with and
  without the variable, on the same machine and scene, give the B2 delta, and
  `composite_runs / game_frame_count` from the run with it gives the composites-per-game-frame
  count.

Per layer and per backend (in-game readings pending):

| Layer / backend | Quad on real frames | Quad on generated frames | PresentMon delta p50/p99 (60 s, visible - hidden) | QPC bracket p50/p99/max | Composites per game frame | `Present1` dirty-rect use |
|---|---|---|---|---|---|---|
| larp, FG off | pending | n/a | pending | pending | pending (expected 1) | pending |
| larp, `LARP_FG_BACKEND=ngx` | pending | pending | pending | pending | pending (expected 2-4) | pending |
| larp, `LARP_FG_BACKEND=streamline` | pending | pending | pending | pending | pending (expected 2-4) | pending |
| larp-amd, FG off | pending | n/a | pending | pending | pending (expected 1) | pending |
| larp-amd, XeSS-FG proxy (`LARP_XESS_FG=2..4`) | pending | pending | pending | pending | pending (expected 2-4) | pending |
| larp-amd, `LARP_FSR_FG_PROXY=1` | pending | pending | pending | pending | pending (expected 2-4) | pending |
| ReVictory, FG off | pending | n/a | pending | pending | pending (expected 1) | pending |

No backend has needed the outermost fallback in a recorded run yet, because none has been run
in-game; if one does, it becomes that host profile's `present` value per ADR-0019, not a branch in
`present.rs`. Open question 12 is instrumented per layer/backend in the metrics line; the empty-list
rule of §4.5 is implemented (when we drew and `DirtyRectsCount > 0`, `Present1` receives an empty
list), but whether layers use dirty rects and what clearing them costs remain unmeasured until the
table is filled in. If the composites-per-game-frame reading is 4 rather than 2, the per-present
budget is restated in [performance.md](performance.md#budgets) from the same run.

## 5. Repaint policy and the frame cap

Two different rates, deliberately:

- **Composite**: every displayed frame (§4), independent of content changes.
- **UI paint**: only when Chromium's compositor has something new. Our cap is
  `CefBrowserHost::SetWindowlessFrameRate(max_fps)`, initial 60. Derivation of 60: it matches the
  common display refresh, and beyond it a menu or HUD gains nothing visible while the paint cost and
  the composite source rate both grow; a resource can ask for less (25 is enough for a map), never
  for more.

`max_fps` is per browser, not per page, because there is one browser (D10), so an animating page
consumes paint budget that the others do not get. The paint count is a profiler counter
(D18(5)), and the resource documentation recommends CSS transitions over per-paint JS.

## 6. The bridge: scripts and pages

FiveM's shape, typed (D10, D18):

| FiveM | SixM | Difference |
|---|---|---|
| `SendNUIMessage(table)` | `SendNUIMessage(value)` | `value` must match the page's message schema declared in the manifest and generated from WIT |
| `RegisterNUICallback(name, cb)` | `RegisterNUICallback(name, fn)` | `name` must be declared in the manifest's `ui_callbacks`; the return value is the HTTP response body |
| `SetNuiFocus(hasFocus, hasCursor)` | `SetNuiFocus(has_focus, has_cursor)` | the same two booleans; the lease, its renewal and its expiry are §7's |
| (none; the page is always loaded) | `SetNuiPageVisible(visible)` | SixM-only. A visible page costs one renderer, so a hidden page is destroyed after `idle_page_secs` (§2) |
| `window.addEventListener('message')` | `window.addEventListener('message')` | same, plus a generated `.d.ts` for `value` |
| `fetch('https://cfx-nui-<res>/<cb>')` | `fetch('https://<res>.sixm/__callback/<name>')` | nothing a resource author has to learn |

No function in this table takes a page argument: a resource declares one `ui_page`, so it has one page
and a script always means its own. The FiveM spelling stays wherever the shape is the same (D17); the
difference column is the whole list of what a FiveM author has to read.

Wire format is JSON in both directions: a resource author reads every message in CEF's devtools
network panel, and the codegen types it on the Lua side and in a `.d.ts` on the page side. Envelope,
shared by both directions:

| Field | Type | Bytes on the wire | Rule |
|---|---|---|---|
| `v` | `u16` | 6 (`"v":1,`) | envelope version, 1 in v1; a mismatch is dropped and logged |
| `seq` | `u32` | 9 (`"seq":41,`) | per resource, monotonic from 1, reset on resource restart; the reply echoes it |
| `resource` | string | 14 + name (`"resource":"hud",`) | must equal the receiving page's resource |
| `kind` | `"send"` \| `"callback"` | 14 / 18 | direction check: `send` only script to page, `callback` only page to script |
| `name` | string | 10 + name, callbacks only (`"name":"close",`) | `[A-Za-z0-9_.-]{1,64}`, must be a declared callback |
| `payload` | JSON value | 10 + bytes, plus the closing `}` = 1 | ≤ `max_message_bytes`, depth ≤ 32, no `NaN`/`Infinity` |

Framing overhead is therefore 54 bytes plus the resource name — 57 bytes for `hud`, plus 15 for a
callback called `close` — which is why the 64 KiB limit is a payload limit in practice, not a
framing one.

Limits, all enforced in `sixm-ui` before anything is parsed or copied:

| Limit | Initial value | Derivation |
|---|---|---|
| message bytes, both directions | 65,536 | ~1,000 short fields of state; a larger payload belongs in `files`, fetched over the `.sixm` origin. Lowered if the M7 bench shows a 64 KiB parse costs more than 0.2 ms of the tick budget: `serde_json` takes 0.6 ms for it on Apple silicon, so to be decided with whoever parses it; the check here takes 0.09 ms |
| script → page rate | 60/s, 512 KiB/s per resource | one message per paint period is the useful ceiling at `max_fps` 60; the byte bucket is separate and binding at 512 KiB/s, so at the full 60/s the average message is ≤ ~8.5 KiB, or eight maximum-size messages per second sustained |
| page → script rate | 30/s, 256 KiB/s per resource | user-driven callbacks; a fast typist is ~10/s; each callback costs a JSON parse plus a Lua call inside the D15 tick budget; the byte bucket binds the same way (four maximum-size messages per second sustained) |
| concurrent outstanding callbacks | 64 per resource | prevents a runaway page from pinning the callback queue; excess is refused with `busy` |

Over-limit behaviour: the message is dropped, a per-resource counter increments, one log line per
second, and after 60 drops in a second the resource's script receives `ui:bridge_overloaded` once, until
a second passes without a drop (so a developer sees it, D18(4)). The drops need not follow each other:
in a steady flood the bucket lets one message through every 17 ms. A message that is wrong, and not one
too many, does not count for this. The client never blocks on the bridge.

Direction and routing: the script side lives in the resource's Lua state, so a callback is delivered
to that state on the client's own thread during the tick, through the same event path as net events
([scripting.md](scripting.md)). The page's `fetch` is answered from the request handler; the response
is `{"v":1,"seq":N,"ok":true,"payload":…}` or `{"v":1,"seq":N,"ok":false,"error":{"code":"…","message":"…"}}`
with codes `unknown_callback`, `invalid_payload`, `busy`, `rate_limited`, `handler_error`,
`resource_stopped`. A request that is refused at once has the `seq` 0.

**Origin checks — the envelope is never trusted.** The `resource` and `seq` fields in the table
above are set by SixM, not by the page, and the receiving side derives both itself:

- Script → page: the host script dispatches `postMessage` with the exact target origin
  `https://<resource>.sixm`, and the page's listener drops any event whose `event.origin` is not
  `https://app.sixm` (the host page) or whose envelope `resource` is not its own. A page that
  listens without the origin check accepts messages forged by any other frame in the browser.
- Page → script: routing is by the request URL's host, which the handler reads (`<resource>.sixm`),
  never by a `resource` field in the request body. A body that carries a `resource` (or `seq`) the
  handler did not assign — or one that disagrees with the host — is `invalid_payload`. The body is
  the payload alone, as in FiveM, so a callback cannot have a field `seq`, nor a field `resource` with
  any value but its own name; a key of the outermost object is written without escapes. The `seq`
  in the reply echoes the handler-assigned sequence, so a page cannot ride another call's reply.
- Callback flooding is bounded three ways, all in `sixm-ui` before parsing: the 30/s and
  256 KiB/s buckets, the 64-outstanding cap (excess answers `busy` immediately, never queues
  unboundedly), and the 5 s timeout that frees the outstanding slot and answers `busy`. One
  resource's flood cannot starve another resource's callbacks: buckets and outstanding slots are
  per resource.

## 7. Focus and input

Focus is a lease held by one UI page at a time; `SetNuiFocus(has_focus, has_cursor)` is FiveM's own
function, taking the same two booleans.

- **Capture.** `sixm-ui` asks the input hook for capture. The hook detours the polling the game uses
  for keys and the mouse and, while captured, stops forwarding to the game and forwards
  `UiInput` events instead (M1 spike 9; the reference for the APIs to cover is ViceHook's
  `GetAsyncKeyState`/`XInputGetState` blocking, `third_party/vicehook/src/input.cpp:22-34`, `:109-115`,
  which SixM reimplements in Rust per [ADR-0003](decisions/0003-rust-only.md)). While captured, no
  game action fires: the player does not walk while typing in a page.
- **Delivery.** `UiInput` is translated in `sixm-ui-cef` to `CefKeyEvent`, `CefMouseEvent`,
  `SendMouseWheelEvent`. Mouse coordinates are window client pixels → CSS pixels of the focused page:
  divide by the device scale factor, subtract the page rect. The helper adds the page's place back,
  counts double clicks, keeps track of what is held, and turns a key into its letters with the layout
  of the window in front. Composed text (input methods) is not passed on yet: nothing of the game
  produces it. Every frame but the focused one is `inert`. The game sees one picture of all pages
  (§3); input still names the focused page.
- **Release.** Release happens on: the page calling `SetNuiFocus(false, false)`, the resource stopping,
  disconnection, the dev console opening, focus moving to another page, the page being hidden or
  unloaded, and the player leaving the game's window. `ui:focus_lost` tells a resource of each that its script did not ask for.
- **The input is taken only for a page that is there.** `SetNuiFocus` before the page is shown and
  loaded leaves the game its input until it is.
- **Anti-lockout.** A page can hang, and a captured keyboard would then trap the player. Only the
  focused page itself renews the lease, every 1 s, from its own main thread; the host page does not
  renew for it. So a page that hangs stops renewing while the host page and the browser run on, and a
  dead browser renews nothing either. The helper asks the focused frame twice a second with a CEF
  process message, which the frame's renderer answers on its main thread: script of a page can neither
  see it nor answer it, and no script of the resource is needed. The lease expires after 3 missed renewals: force release, log,
  and `ui:focus_lost` to the resource. The backend raises `UiEvent::FocusRenewed` for what the page
  sends, and never in its place. Three seconds is three renewal periods, about 180 frame intervals at
  60 fps, so no slow frame can trip it.
- **Escape.** A page that renews without end, or a helper that renews for it, would still keep the
  keyboard. So holding Escape for 2 s always gives keyboard and mouse back to the game: force
  release, log, `ui:focus_lost` with reason `escape`, and every focus request is refused (with the
  same event) until 5 s have passed without the key being held that long, so the player can open the
  game's menu and leave. The client decides this itself, before anything a page or the backend says:
  it reads the key's state from the input hook at each frame, not the queued events (a release drops
  the queue, and the key-up with it), and not key repeat. The page gets Escape like any key, so a
  short press keeps its meaning. No setting and no script turns this off.
- **Cursor.** With `ui.cursor = "drawn"` (initial) the composite draws a built-in cursor texture as
  the last quad, so the cursor is never behind the game's own and never flickers with the layer's
  menu handling. `"os"` hands the window cursor to the normal OS path for people who prefer it, at the
  cost of one more thing the layer can interfere with. Either way the game's cursor is suppressed
  while captured.
- A page never receives input it did not ask for: unfocused pages get no key events, and only the
  focused page receives mouse events.

**Spike 9 result (local Windows harness, 2026-12-20; in-game run pending):** capture list:
`GetAsyncKeyState`, `GetKeyState`, `GetKeyboardState`, `XInputGetState` (and `XInputGetStateEx`, added
for Kelvaroq, #504). Raw-input verdict:
by their sources the three current layers read the mouse from raw input and window messages (#504), which
are now held back too, with the system's pointer
([game-adapter.md §15](game-adapter.md#15-input-hook)). No low-level hook: it would act on the whole
computer, and Windows drops one that answers too slowly. Release triggers: `ui_close` (including a
dropped UI `Subscription` / killed UI side), `resource_stop`, `connection_loss`, `focus_lost`,
`process_shutdown`; `release(trigger)` is idempotent and logs the trigger name. The local fault-path
check releases within one game poll and logs `ui_close`; the in-game forced-kill check is pending.

## 8. Lifecycle, process model and install layout

State machine, per client process:

```mermaid
stateDiagram-v2
  Dormant --> Starting: a resource uses its page for the first time
  Starting --> Running: helper started, host page loaded
  Starting --> Failed: install missing, sandbox cannot start, helper ends
  Starting --> Failed: host page not loaded after 10 s
  Running --> Running: page shown, hidden, created, destroyed
  Running --> Starting: host page crashed or helper ended, first time in the crash window
  Running --> Failed: and again
  Running --> Draining: disconnect, or last page gone for idle_shutdown_secs
  Draining --> Starting: a page is needed again, the host page loads anew
  Failed --> Failed: logged once, UI unavailable for the session
```

- **Dormant** is the normal state: no helper process, no memory. A client that never connects, and a
  server with no UI, pay nothing (D10).
- **Starting** starts the helper, which initializes CEF and loads the host page. The call returns at
  once; checking and starting happen on a thread of their own. `sixm-ui` allows 10 s for it (initial;
  two orders of magnitude above the expected cold start, which spike 8 measures) and then reports
  **Failed**: the client keeps running, resources with `ui_page` still start, and `SendNUIMessage`
  becomes a logged no-op.
- **Draining** ends the helper process and tells scripting `ui:unavailable`. All the browser's memory
  goes with the process, and the next page starts a new one.
- **Page cap and eviction**: §2.

Process model and the D15 budget:

| Process | Exists | Initial memory share of the 250 MB envelope |
|---|---|---|
| helper (CEF's browser process) | while the helper runs | ≤ 50 MB |
| CEF GPU process | while the helper runs | ≤ 100 MB |
| one renderer per materialized page | per page, at most `max_pages` = 4 | ≤ 40 MB each |
| CEF utility process | while the helper runs | ≤ 10 MB |

The shares are a split of the D15 total (250 MB, [ADR-0015](decisions/0015-performance-budgets.md)),
not measurements; spike 8 measures each and replaces the table. If four pages need more than 250 MB, the
budget is raised to what was measured and the page cap stays. The client reports every CEF process's
working set in its in-game counters, so the budget is observable in a normal session, not only in a
bench.

A crashed CEF subprocess is not fatal: CEF reports the child exit, the affected page is
reloaded once, a second crash within `page_crash_window_secs` (60, initial) marks that page **Failed**
until its resource restarts and logs, and other pages keep working. The host page follows the same rule,
and when it fails there is no UI for the session. A helper that ends, hangs or talks nonsense counts
as a crash of the host page. The game process is never restarted for a UI fault.

What scripts hear of all this, each event for the resource whose page it is:

| Event | When | `reason` |
|---|---|---|
| `ui:page_crashed` | the page is loaded again and has lost its state | – |
| `ui:page_failed` | the page is gone until its resource restarts | `crashed`, `not_found`, `capability_denied`, `load_error`, `unavailable` |
| `ui:unavailable` | no page of any resource is loaded | `idle`: showing one brings them back; `failed`: nothing does; `sandbox_not_enforced`: the browser's sandbox restricts nothing on this system (§9) or cannot be set up (§8, On Linux), so nothing does |
| `ui:focus_lost` | the keyboard went back to the game without the script asking (§7) | `escape`, `unresponsive`, `revoked` |
| `ui:bridge_overloaded` | §6 | – |

**What a page stores lasts while the player is on the server.** The browser's profile is in memory
(`cache_path` is empty), and every end of a session, a lost connection and going straight to another
server included, stops the server's scripts and ends the helper. So `localStorage`, `IndexedDB` and
cookies of a page are gone afterwards, and no server reads what a page of another one kept, whatever
the two resources are called. What has to last goes through the resource's script to the server,
which keeps it in its KVP ([scripting.md](scripting.md) §10.7).

A message for a page that is shown but not loaded yet waits for it, at most 64 of them. After **Failed**
a message is dropped without an error, so a script need not check first.

### The helper and its channel

The client starts `sixm-ui-helper.exe` from the bundle. It is CEF's `bootstrap.exe` under that name;
it loads `sixm-ui-helper.dll` next to it and calls `RunWinMain`, which is how CEF's sandbox has to be
set up. The two are both unsigned or both signed with the same certificate (CEF refuses a mix). The
start is in one place (`Launch` in `sixm-ui-cef`): whether a layer lets the client start a program is
something only the game shows, and if it does not, the launcher starts the helper.

- **What the helper inherits:** exactly the two pipe ends, named in a handle list
  (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), which it makes non-inheritable at once. It gets an
  environment block the client builds, not the game's, because Chromium reads variables.
- **Its life:** started suspended into a job with `KILL_ON_JOB_CLOSE` and no other limit (Chromium
  puts its own processes into jobs nested in it). The handle of the job is not inheritable and is
  closed only with the backend, so the helper ends with the game, also after a crash.
- **Frames:** the length of the header, the length of the body, a JSON header of at most 16 KiB, a
  body of at most 1 MiB. Both lengths are checked before anything is allocated. A header of an unknown
  kind ends the connection. Both sides name their protocol number first; they can differ, since the
  helper comes with the CEF bundle.
- **Time:** the helper says each second that it works. It is ended after 5 s of silence, or if the
  host page is not there after 10 s.
- **The game never waits.** Both directions go through bounded queues and threads of their own. A
  helper that does not read is ended.
- **Nothing it says is believed.** A frame that does not fit ends the helper; what a page chose (a
  callback's name, its length, how many are open) is refused to the page. Only a question of a page
  has a body, and no more of it is kept than the message limit.
- **Files:** the helper asks by page and path. The client serves only what that page's manifest
  declares, and sends bytes: the helper gets no path into the client's cache.
- **Pictures:** the client duplicates the texture handle out of the helper (it holds the helper's
  process handle). The helper never gets a handle to the game.
- **No fallback.** Without a working sandbox there are no pages, and the log and `ui:unavailable`
  say why. There is no switch that turns it off. Working means tried, not what a call answers: before
  CEF starts, the helper opens a file that it made under a restricted token whose only restricting SID
  is the Null SID, as Chromium's sandbox uses it, and pages need that open to be refused with
  `ERROR_ACCESS_DENIED`. It does not look for Wine by name or version.

Install layout, outside every mods folder (R7):

```text
%LOCALAPPDATA%\SixM\
  config.toml
  cache\cef\<cef-version>\          Chromium's files of the installation; nothing of a page
  cef\<bundle-version>\
    version.txt                     cef-version, sha256 of each file, SixM build id
    libcef.dll
    chrome_elf.dll, the other libraries of CEF, v8_context_snapshot.bin
    icudtl.dat
    vk_swiftshader.dll, vk_swiftshader_icd.json
    resources\*.pak
    locales\en-US.pak
    sixm-ui-helper.exe              CEF's bootstrap.exe under this name
    sixm-ui-helper.dll              ours, which that program loads
  dumps\
  logs\
```

- `cargo xtask cef-bundle` makes `sixm-cef-<bundle-version>.zip` from the CEF distribution that
  `data/cef.toml` names and our library, each file in it packed with xz. CI installs that zip for its test,
  and a release ships it.
- `<bundle-version>` names the bundle: `<cef-version>+<protocol>`, such as `158.0.7+3`, the second number
  being `PROTOCOL` of `sixm-ui-cef`'s `wire.rs`, which the client and the helper speak. So a player gets a
  new bundle when CEF or the conversation changes, and not with every release. A changed helper that has to
  reach players with the same CEF, such as a security fix, raises that number too. `data/cef.toml` has the
  oldest CEF the client runs with, and the client takes the newest folder that is at least that: CEF keeps
  the API of an older version in its newer libraries, so a newer CEF reaches players without a new client.
  The folder is per version so an update never breaks a process that already loaded the old files, and so a
  rollback is deleting one.
- The helper loads `libcef.dll` by full path (`LoadLibraryExW` with
  `LOAD_WITH_ALTERED_SEARCH_PATH`), never through the default search order. Nothing is written into `%LOCALAPPDATA%\larp\mods` except `sixm-client.dll` itself,
  because the layer loads every `.dll` it finds there
  (`third_party/larp/apps/larp/src/mods.rs:391`).
- `version.txt` is the install receipt, written last by whoever installed the bundle and checked
  first by the client: one line `cef-version <version>`, one line `sha256:<hex> <path>` per file with
  `/` between folders, and at the end one line `sixm-build <version>`. A bundle whose `version.txt` is missing or names another version than its
  folder, that is older than the client's, that lacks the library or the helper in its receipt, that has
  an `installer.json` (CEF's own updater), or of which any file hash differs is not used. `version.txt` is
  *evidence*, not a trust anchor: the anchor is the signed update manifest's CEF entry (digest and
  per-file sizes), verified by the launcher before install (M5-005/M5-012, launcher side).
- **Repair handshake (decided).** On a failed check the client writes `cef-status.toml` atomically
  (temporary file + rename) in the install root beside `config.toml`:
  `state = "missing" | "mismatch" | "corrupt"`, `expected`, `found`, and for `corrupt` the one
  `bad_file` whose hash differed. The launcher reads that file at startup, before Play is enabled
  for a session that needs UI; it downloads the bundle to a staging directory, verifies it against
  the signed manifest, renames it into `cef\<bundle-version>\`, and writes `version.txt` last. The
  client re-checks on the next UI start — there is no polling and no in-process IPC; a session
  already running keeps UI **Failed** until rejoin. The client DLL itself never downloads CEF
  (D11); M7 owns this layout and the `version.txt`/`cef-status.toml` contracts, the launcher
  (M5) owns the download, verification and repair trigger. What the launcher does with a pending
  status file — read at startup and before Play, Play gated with the reason named, one explicit
  warned override — is decided in [launcher.md §8](launcher.md#8-cef-bundle); this section is the
  one contract both sides implement. Without a status file too, the launcher gets a bundle that is not
  there before a join, unless the server says it has no pages (launcher.md §8).

Config (TOML, read from the install root; the client's config section):

```toml
[ui]
enabled = true
max_fps = 60
max_pages = 4
cursor = "drawn"            # "drawn" | "os"
idle_page_secs = 30         # a hidden page is destroyed after this
idle_shutdown_secs = 30     # Draining after the last page has been gone this long
max_message_bytes = 65536
max_send_per_sec = 60
max_callback_per_sec = 30
page_crash_window_secs = 60
dev_tools = false           # egui overlay, developer builds only
```

Every interval above is an initial value to tune in M7; the derivation of each is in §5, §6 and §8.

### On Linux

The helper is `sixm-ui-helper`, a program of ours: there is no `bootstrap.exe`, and Chromium sets up
its sandbox itself, with user namespaces and seccomp. Nothing in the bundle is a setuid program, and
`chrome-sandbox` of CEF is left out of it.

- **Channel:** one socket, which is the helper's input. It carries the same frames as the two pipes.
  The first one takes the memory for the pictures with it as a file descriptor. Nothing in the protocol
  is a handle of Windows.
- **What the helper inherits:** that socket, and an environment that the client builds. It sends its
  own output to `/dev/null`.
- **Its life:** it makes a process group of its own, watches the socket, and kills the group when the
  other end is closed, so it ends with the client also after the client is killed.
- **No window system:** Chromium runs on its headless platform, without a graphics card. Neither X11
  nor Wayland is needed; the libraries of both that `libcef.so` is linked against still are.
- **Pictures** go through memory, not shared textures: the overlay of PengVIn takes RGBA bytes. The
  client makes a `memfd` for three pictures of 7680x4320 and seals its size. The helper turns what CEF
  painted into RGBA, copies only what changed into a picture that the client does not read, and hands
  it over with one atomic word. Neither side waits for the other, and the client checks every number
  that comes with a picture. Popup widgets are not painted yet.
- **Keyboard:** a key of the client is typed as on a US layout.
- **No sandbox, no pages.** Before CEF starts, a child of the helper makes a user namespace, in it
  namespaces of processes and of the network, and a filter of system calls, and tries the filter. Where
  the namespaces are refused, as Ubuntu 24.04 does through AppArmor for a program without a profile,
  the helper says `user_namespaces_forbidden`; where the filter is not obeyed, `sandbox_not_enforced`.
  There is no switch that turns the sandbox off.
- **Outside the sandbox**, as Chromium ships it on Linux: the browser process and its network
  service, which run with the player's rights. The renderers have their own namespaces and a filter;
  the GPU process has a filter.
- **The bundle** holds `libcef.so` without its symbols. `libcef.so` also needs libraries of the system
  (GLib, NSS, ATK, CUPS, D-Bus, GBM, Pango, Cairo, ALSA, udev and those of X11); a desktop has them, a
  bare system may not. `cargo xtask cef-bundle` needs `strip` of binutils to make it.

## 9. Developer tools and Proton

**egui** is allowed for developer tools only (D10) and is a cargo feature (`dev-tools`) of
`sixm-host`: a dev console and profiler view (D18(4), D18(5)) over the same composite path. egui's
mesh is uploaded into our own upload heap and drawn by a triangle pipeline next to the quad
pipeline; it creates no device and no window, because
[ADR-0019](decisions/0019-present-hook.md) forbids a device created before the layer's.

In a build with the feature, `SIXM_OVERLAY=1` shows a panel at the top left, over the pages and the
pointer: the composite cost of the last second with its counters (B2), and every metric of the client
as its metrics line last had it. Its own pass is `sixm_client_overlay_cost_us`. The font is one of
Windows (Consolas, else Arial or Segoe UI), read when the overlay is made: none is shipped, so no font
licence comes with the client. Nothing in it takes input.

With PengVIn the same switch shows the metrics of the client, a new table each second, as text on PengVIn's
own overlay: no egui and no font of ours.

**Proton** (Q6, R6): the loader, quinn and the present hook are expected to work. **In v1 there are
no pages under Wine and Proton**, because Chromium's sandbox starts there and restricts nothing.
Measured with Wine 9.0 on x86-64 Linux (#476): `CreateRestrictedToken` succeeds and the token is not
restricted; a thread and a child process under it write the user's files and read `/etc/passwd`
through `Z:`; a job limited to one process takes a second one; and every process of the browser runs
unrestricted at high integrity. A page of any server would run with all that the player can do.
GE-Proton11-19 logs `TokenRestrictedSids` as unhandled; the rest was not shown to the end there. The
helper tries the restriction at start and refuses (§8), so a Proton that enforces it gets pages
without a change to SixM. Without pages `ui.available = false`: none is loaded, `SendNUIMessage` is a
logged no-op, and the client otherwise behaves identically. Whether CEF's shared textures can be
opened on vkd3d-proton's device is still not known (M1 spike 12 repeats spike 8's checks under the
larp Proton release), and no CPU-copy fallback is added for it (D10).

## 10. Security properties this design keeps

- Default-deny network: nothing leaves a page except a `.sixm` request served from the package
  (§2). The layer's sandbox does not cover Chromium's sockets, so this is enforced here (D7).
- A second wall behind the request handler, which WebRTC, DNS prefetch, preconnect and Chromium's own
  services do not ask: the browser process adds switches that resolve no name
  (`host-resolver-rules`), send everything to a proxy that is none, allow no UDP past it
  (`webrtc-ip-handling-policy`) and turn off background requests and component updates.
- Capability check: rendering a UI page needs the `ui.page` capability ([scripting.md](scripting.md) §5 —
  the name is `ui.page` everywhere; an earlier draft of this section said `ui`), and reading a
  declared callback needs the same; a resource without it gets **Failed** with `ui:capability_denied` (D7).
- The signed package is the only source of page bytes; the cache is content-addressed by
  `sixm-resources`, so a modified file fails the hash and the page fails to load. Pages are served
  only from a promoted, verified package ([scripting.md](scripting.md) §4.6): a file still in
  staging, or failed verification, is a 404, never a half-loaded page.
- CSP is injected by the request handler on every response (§2); a page cannot widen it, and the
  handler derives the callback's resource from the URL host and checks origins itself (§6). File
  serving rejects `..`, absolute paths, drive letters, backslashes and percent-encoded separators
  before the allowlist check (§2), so traversal never reaches the package store.
- No page gets a handle to the game, a native, or another resource's origin. The bridge is the only
  channel, and it is typed, sized and rate-limited (§6).
- The browser runs outside the game, with Chromium's sandbox on, and the client checks everything that
  comes from it (§1, §8).

## 11. Internationalisation and accessibility

The boundary is the same one as §2: the platform owns the browser, the host owns nothing about the
page's content. Neither side translates the other's strings.

**What the platform provides**

- **Locale.** `[ui] locale` in config (§8), a BCP 47 tag defaulting to the OS UI language and
  falling back to `en-US`. It sets CEF's locale, the host page's `lang`, and the `Accept-Language`
  the request handler itself never reads (no request leaves the process). The v1 install layout
  ships `locales\en-US.pak` only, so a non-English locale falls back to English UI strings inside
  Chromium chrome; page content is unaffected, because translation of page text is the resource's
  job (below). Additional locale packs ride with the CEF bundle when the launcher installs them.
- **Text input.** IME composition and commit (§7), keyboard delivery (§7), and device-scale/DPI
  handling (§4) so text renders at the right size on every display. `postMessage` and callbacks
  carry UTF-8 JSON; no encoding conversion is applied to page strings.
- **Focus basics (§7).** One page holds focus and the cursor at a time; key events go only to the
  focused page; focus release is forced by the 3 s lease expiry or by holding Escape for 2 s, and
  announced as `ui:focus_lost`.
  The platform guarantees the focused page *receives* Tab, Shift+Tab, arrows, Enter and Esc — it
  does not decide what they *do* inside the page.

**What resources own**

- **Strings and plurals.** A resource ships its own string tables (in its `files`, §2) and picks
  the locale via `document.documentElement.lang` / the message payloads it is sent. Pluralisation,
  gender and date/number formatting are the page's problem; Chromium's `Intl` APIs are available
  in CEF, and a Lua-side formatted string must be formatted by the resource, not the host.
- **Fonts.** A page that needs a specific script (CJK, Arabic, Devanagari) ships the font file in
  `files` and declares `@font-face`; the platform guarantees no particular system font, because CEF
  under the layer cannot promise the player's desktop fonts.
- **Direction.** Right-to-left layouts are CSS (`dir="rtl"`, logical properties) in the page. The
  host page has no chrome to mirror, so the platform does not flip page layout.
- **Keyboard navigation.** Tab order is DOM order; the resource owns it, owns `:focus-visible`
  styling (a keyboard user must be able to see where focus is — the platform draws no focus ring
  of its own), owns arrow-key behaviour inside lists and menus, and owns an Esc/close affordance.
  A page must never require the mouse: every control reachable by pointer must be reachable and
  operable by keyboard, because capture (§7) gives the page the keyboard and takes the game away —
  a mouse-only page traps a keyboard-only player until the lease expires.
- **Contrast and motion.** Text/background contrast and reduced-motion handling are the page's CSS
  (respect `prefers-reduced-motion`). The platform's one contribution is honest paint: a page that
  animates only when its content changes costs no extra composites (§5), so a reduced-motion page
  is also a cheaper page.

## Implementation plan

### 1. Crates and modules

`crates/core/ui` — package `sixm-ui`, core layer, `#![forbid(unsafe_code)]`:

```text
crates/core/ui/
  Cargo.toml
  src/
    lib.rs          crate doc, mod lines, pub use; the only place the API is visible
    error.rs        Error (thiserror) and Result<T>
    config.rs       UiConfig, serde, documented defaults (§8)
    page.rs         UiPage, PageId, PageDescriptor, Origin, visibility and materialization state
    frame.rs        CompositeFrame, FrameQuad, AlphaMode, TextureToken, PixelRect, UvRect
    backend.rs      the UiBackend trait and the UiEvent types a backend raises
    lifecycle.rs    the Dormant/Starting/Running/Draining/Failed machine, timeouts, page cap
    focus.rs        focus lease, renewal, expiry, force release
    input.rs        UiInput, key/mouse/wheel/IME events, CSS-pixel mapping
    bridge.rs       envelope types, direction and schema checks, per-resource counters
    bridge/json.rs      looks at a payload without parsing it: grammar, depth, what it claims
    bridge/limits.rs    rate and byte limits, who is told of a drop
    bridge/route.rs     the callbacks that wait, their timeout, and reply construction
    surface.rs      UiService: the facade sixm-client-core talks to
    slot.rs         the lock-free single slot between UiService and the present thread
    texture_cache.rs  which pictures of pages are open: two of a page, eight in all
  tests/
    lifecycle.rs    state machine against a mock backend
    bridge.rs       envelope and limit behaviour
  benches/
    bridge.rs       envelope validation and framing cost
    composite_frame.rs  building a CompositeFrame from page state
    texture_cache.rs    bookkeeping of one picture, at most 5 us
```

`crates/adapters/ui-cef` — package `sixm-ui-cef`, adapter layer, unsafe allowed with `// SAFETY:`:

```text
crates/adapters/ui-cef/
  Cargo.toml
  src/
    lib.rs          crate doc, mod lines, pub use
    error.rs        Error and Result<T>
    install.rs      the §8 layout, version.txt check, cef-status.toml
    wire.rs         the frames between the client and the helper, their limits
    client.rs       CefBackend: the client's end of the channel, plain Rust
    config.rs       what of UiConfig and the log level goes to the helper
    launch.rs       starts the helper on Windows: handle list, environment, job
    helper/         the helper's side: CEF's loader, settings, browser, host page, one iframe per
                    page, the request handler, render handler, shared textures, input
  tests/
    install.rs      what a bundle has to be
    helper.rs       CefBackend against a helper that works, dies, hangs or talks nonsense
    request.rs      path normalization and file allowlist against a fake package
    origin.rs       resource name → host label, and the pack-time rejection rule
  fuzz/             the frames a helper may send
```

`apps/ui-helper` — package `sixm-ui-helper`, no logic:

```text
apps/ui-helper/
  Cargo.toml
  src/lib.rs        #![cfg(windows)]; exports RunWinMain, calls into sixm_ui_cef
```

`crates/adapters/host` — the present and input parts this document owns (the rest of the crate is
[game-adapter.md](game-adapter.md)):

```text
crates/adapters/host/src/
  present.rs            detour install for CreateSwapChainForHwnd/Present/Present1/
                        ResizeBuffers/ResizeBuffers1, per-swap-chain registry, call-through
  present/swap_chain.rs PresentState: device, queue, hwnd, back buffers, retirement
  present/pipeline.rs   root signature, quad and cursor PSOs, sampler, descriptor heap
  present/texture.rs    opens and checks what a page shares
  present/composite.rs  command list: barriers, the quads, cursor
  present/dev_tools.rs  egui mesh upload and triangle pipeline (feature `dev-tools`)
  input.rs              detours on the game's key/mouse polling, capture switch
  input/capture.rs      forwarding decision: game, UI sink, or nobody
  ../benches/input_route.rs  cost of that decision, at most 100 ns an event (Windows)
```

`apps/client/src/lib.rs` wires them: `sixm_host::worker` installs the hooks, builds
`sixm_ui_cef::CefBackend` with the launcher of the helper and the verified packages, and hands `sixm_ui::UiService` to `sixm_client_core`.

### 2. Public interfaces

```rust
// crates/core/ui/src/backend.rs
pub trait UiBackend: Send {
    fn start(&mut self, cfg: &UiConfig, install: Option<&CefInstallInfo>) -> Result<()>;
    fn create_page(&mut self, page: PageId, descriptor: &PageDescriptor) -> Result<()>;
    fn destroy_page(&mut self, page: PageId) -> Result<()>;
    fn set_visible(&mut self, page: PageId, visible: bool, rect: CssRect, z: u8) -> Result<()>;
    fn send_message(&mut self, page: PageId, payload: &[u8]) -> Result<u32>;
    fn reply(&mut self, page: PageId, seq: u32, body: &[u8]) -> Result<()>;
    fn set_focus(&mut self, page: Option<PageId>) -> Result<()>; // default: nothing
    fn send_input(&mut self, page: PageId, input: UiInput) -> Result<()>; // default: nothing
    fn release_texture(&mut self, token: TextureToken) -> Result<()>; // default: nothing
    fn set_frame_rate(&mut self, fps: u32) -> Result<()>;
    fn resize(&mut self, viewport: CssSize, scale: f32) -> Result<()>;
    fn drain_events(&mut self, out: &mut Vec<UiEvent>) -> Result<usize>;
    fn drain(&mut self) -> Result<()>; // everything but the library; `start` may follow
    fn shutdown(&mut self) -> Result<()>;
}

// crates/core/ui/src/backend.rs
pub enum UiEvent {
    PageLoaded { page: PageId },
    PageFailed { page: PageId, reason: PageFailure },
    Callback { page: PageId, seq: u32, name: CallbackName, payload: Payload },
    Crashed { page: PageId },
    FocusRenewed { page: PageId },
    CpuPaintDropped { page: PageId },
    Painted { page: PageId, paint: Paint },
}
// A shared texture: cached by `texture`, never by `handle`, whose value Windows uses again. The
// backend closes the handle; the host keeps at most the current and the previous one of a page open.
// The backend writes into a texture again only after `release_texture`: every paint that a newer one
// replaces comes back, at once if no frame had it, else when the GPU is done with the last that did.
pub struct Paint { pub texture: TextureToken, pub handle: u32, pub number: u32 }

// crates/core/ui/src/frame.rs
#[repr(transparent)] pub struct TextureToken(NonZeroU64);
pub struct FrameQuad { pub page: PageId, pub paint: Paint, pub dst: PixelRect, pub src: UvRect, pub alpha: AlphaMode, pub z: u8 }
pub struct CompositeFrame { pub viewport: PixelSize, pub quads: [Option<FrameQuad>; MAX_QUADS], pub cursor: Option<(i32, i32)>, pub epoch: u64 }

// crates/core/ui/src/surface.rs
impl UiService {
    pub fn new(backend: Box<dyn UiBackend>, cfg: UiConfig, install: Option<CefInstallInfo>, area: CssRect) -> Self;
    // One resource at a time: a set of descriptors cannot say that one of them restarted.
    pub fn resource_started(&mut self, page: PageDescriptor, now: MonotonicUs) -> Result<PageId>;
    pub fn resource_stopped(&mut self, page: PageId);
    pub fn disconnected(&mut self);
    pub fn set_visible(&mut self, page: PageId, visible: bool, now: MonotonicUs);
    pub fn set_input_router(&mut self, router: Box<dyn InputRouter>);
    pub fn set_focus(&mut self, page: PageId, has_focus: bool, has_cursor: bool, now: MonotonicUs);
    pub fn revoke_focus(&mut self);
    pub fn input(&mut self, input: UiInput); // places in window pixels
    pub fn move_pointer(&mut self, dx: i32, dy: i32) -> Point;
    pub fn cursor(&self) -> Option<Point>; // where to draw one
    pub fn send_message(&mut self, page: PageId, payload: &[u8], now: MonotonicUs) -> Result<(), CallbackError>;
    pub fn request(&mut self, host: &str, name: &str, body: &[u8], now: MonotonicUs) -> Result<UiEvent, CallbackError>;
    pub fn complete_callback(&mut self, page: PageId, seq: u32, answer: Result<&[u8], CallbackError>);
    pub fn tick(&mut self, now: MonotonicUs, notices: &mut Vec<UiNotice>);
    pub fn shutdown(&mut self) -> Result<()>;
    pub fn frame_source(&self) -> Arc<dyn FrameSource>;
}

// crates/core/ui/src/frame.rs — implemented by UiService, consumed by sixm-host
pub trait FrameSource: Send + Sync {
    fn take_latest(&self, out: &mut CompositeFrame) -> bool;
    fn has_content(&self) -> bool { true } // asked first: without content nothing else is done
    fn resized(&self, size: PixelSize) {} // present thread, once a resize, must not wait
    fn drawn(&self, epoch: u64) {} // present thread: the GPU has run a list with that frame
}

// crates/core/ui/src/focus.rs — implemented by sixm-client-core over `Game::input()`
pub trait InputRouter: Send {
    fn set_capture(&mut self, captured: bool) -> Result<()>;
    fn escape_down(&mut self) -> bool; // the key's state, also while captured
}

// crates/adapters/ui-cef/src/lib.rs
pub fn run_helper_process() -> i32;
pub fn load_install(root: &Path) -> Result<CefInstall>;
pub struct CefBackend { /* app, browser, request context, pages */ }
impl UiBackend for CefBackend { /* the trait above */ }

// crates/adapters/host/src/present.rs
pub(crate) fn install_create_detour() -> Result<()>;
// Once: the client attaches what `ClientScripts::show_pages_with` returns.
pub fn attach_frame_source(source: Arc<dyn FrameSource>) -> Result<()>;
pub(crate) fn state_for(swap_chain: *mut c_void) -> Option<Arc<PresentState>>;
// The adapter (LUID, high part above) of the game's device, once a swap chain of its window was
// made. The client hands it to the browser, whose textures open only if made on that adapter.
pub fn game_adapter() -> Option<u64>;

// crates/adapters/host/src/present/texture.rs
// Opens a picture, checks it and writes its view; which are open is `sixm_ui::TextureCache`.
pub(super) fn open(device: &ID3D12Device, handle: u32, view: D3D12_CPU_DESCRIPTOR_HANDLE) -> Result<ID3D12Resource, String>;

// crates/adapters/host/src/input/capture.rs
pub(crate) fn set_capture(captured: bool) -> Result<()>;
pub(crate) fn route(&self, key: &KeyEvent) -> Route;  // Route::{Game, Ui, Drop}
```

The scripting side (`SendNUIMessage`, `RegisterNUICallback`, `SetNuiFocus`, `SetNuiPageVisible`) is
declared once in `wit/` and appears in Lua through the generated glue; its signatures and the
`resource.toml` fields (`ui_page`, `files`, `ui_callbacks`) belong to
[scripting.md](scripting.md).

### 3. Data

Bridge envelope: §6, one table, both directions, 54 + `len(resource)` bytes of framing (57 for `hud`).

`PageDescriptor` (what the client learns from a resource's manifest):

| Field | Type | Note |
|---|---|---|
| `resource` | `String` | DNS label, ≤ 63 bytes (§2) |
| `page` | `String` | path inside the package, e.g. `html/index.html` |
| `files` | `Vec<String>` | the allowlist the request handler will serve |
| `callbacks` | `Vec<CallbackName>` | declared callback names; anything else is `unknown_callback` |
| `dev` | `bool` | developer mode: `no-store` caching, reload on change |

Install layout and config: §8. Two facts the client asserts before starting: the bundle is whole and
new enough (§8), and the helper is next to `libcef.dll`. The channel to the helper: §8.

In the game process, the memory the UI adds is: one `CompositeFrame` (under 1 KiB: a header plus
`MAX_QUADS` = 8 quads of 64 B each; the browser fills one of them, and the cap is 2 × `max_pages`
for a backend that paints page by page, so its double-buffered handoff never overflows), the texture cache (≤ 8 entries × ~64 B of bookkeeping), the pipeline objects (one root
signature, two PSOs, one 64-descriptor heap, a fence: well under 1 MB), and CEF's own allocations
counted in §8.

### 4. Flows

**Lazy start on connect.**

1. Server advertises its resources with digests ([scripting.md](scripting.md) §4.6); the client
   fetches, verifies and promotes any missing package, *then* client scripts start; a resource
   with `ui_page` calls nothing yet.
2. The client tells `UiService` of a resource when its script first uses the page. As long as none
   does: **Dormant**, no library loaded.
3. `UiService` → `Starting`: check install, start the helper. It loads `libcef.dll` by full path,
   initializes CEF, creates the request context with the default-deny handler and the host page.
4. Host page `PageLoaded` → **Running**. The resource's page is not materialized until the script
   asks (§2).
5. First `SetNuiPageVisible(true)`: create the iframe at `https://<resource>.sixm/<page>`, request the
   file through the handler, size it, mark the page visible.
6. Failure: install missing → `Starting → Failed`, `ui:unavailable` to scripting, one log line; a
   missing file → that page `Failed` with 404 detail while the helper stays **Running**.

**A UI message round trip.**

1. Client script calls `SendNUIMessage(value)` during its tick. `sixm-scripting` serializes the
   Lua value to JSON against the manifest schema.
2. `UiService` checks direction, size (§6), rate. Over limit: drop, count, maybe overload event, done.
3. `Bridge` wraps it in the envelope with the next `seq`, `CefBackend` sends it to the helper, and
   the host script dispatches `postMessage` with the target origin `https://<resource>.sixm`.
4. The page's listener runs; it may answer with
   `fetch('https://<resource>.sixm/__callback/<name>', {method:'POST', body: json})`.
5. The request handler validates direction, `name` against `callbacks`, size, depth, rate; enqueues
   `UiEvent::Callback` and holds the response open, bounded by the 64-outstanding limit.
6. On the client's next tick, `sixm-client-core` drains the event, runs the resource's callback in
   its Lua state (inside the D15 tick budget), and calls `complete_callback(seq, reply)`.
7. The reply becomes the HTTP response body; a `handler_error` or a timeout (5 s, initial) answers
   `ok: false` and the page's `fetch` rejects, which a resource can catch.
8. Failure cases: page not materialized → `resource_stopped`; resource restarted mid-flight → the
   open callbacks are answered `resource_stopped` and `seq` restarts at 1.

**Focus capture and release.**

1. Script calls `SetNuiFocus(true, true)`. `UiService` grants the lease and records the page; as
   soon as that page is shown and loaded it calls `InputRouter::set_capture(true)` and
   `UiBackend::set_focus`.
2. The input hook stops forwarding keys and mouse buttons to the game and forwards `UiInput` to
   `CefBackend` → `SendKeyEvent`/`SendMouseClickEvent`/`SendMouseMoveEvent`; the composite draws the
   cursor quad last.
3. The focused page renews the lease every 1 s; three missed renewals (3 s) force release.
4. Release: `SetNuiFocus(false, false)` → capture off, the hook passes everything to the game again, cursor
   quad stops being drawn, and one `blur` goes to the page.
5. Failure cases: capture while the game is in one of the layer's menus → those menu keys are
   swallowed while captured and come back on release, and every focus change is logged with its
   owner; the resource stops while focused → forced release before its Lua state is torn down, so no
   key is lost to a dead page.

**Helper process crash.**

1. CEF reports a subprocess exit for page P. `UiEvent::Crashed`.
2. `UiService` records the time and has P's iframe made again once (state is gone; the resource is told
   `ui:page_crashed` so it can resend state).
3. A second crash of the same page within 60 s (initial) marks it `Failed` until its resource restarts: its
   iframe is replaced by nothing, `ui:page_failed` fires, the log carries the exit code.
4. The composite keeps working for other pages; the game process is untouched. If the helper itself
   ended, the client says the host page crashed and starts another one. If the exit was the
   GPU process, the composite stops drawing until a paint arrives again and logs once.

**Swap-chain re-creation.**

1. The layer calls `ResizeBuffers` or creates a new swap chain
   (`third_party/larp/crates/larp-gpu/src/host.rs:17046-17086`).
2. The detour drops the `PresentState` back buffers and every cached texture handle, marks the state
   `stale`, and returns to the original.
3. Next present: rebuild views and the descriptor heap, `WasResized(px / scale)` on the UI thread,
   resume drawing. No present blocks on the UI thread; while stale, the original `Present` runs
   unchanged.
4. Failure case: the old state never retired (swap chain destroyed without a detour call) → the
   registry retires entries whose COM refcount reached zero on the next present, and a leak counter
   asserts zero in tests.

**Resource restart reloading its frame.**

1. `restart hud` (D17). The client destroys the page record: close its open callbacks
   (`resource_stopped`), release focus if it held it, and destroy the iframe.
2. The new manifest arrives; the descriptor is recreated; `seq` starts at 1.
3. The page is materialized again on the next `SetNuiPageVisible(true)`; because the package hash may
   have changed, the request handler serves from the new package version and `no-store` in developer
   mode makes the reload deterministic.
4. Failure case: the restarted resource never asks for its page → no iframe, no cost, which is the
   intended lazy behaviour.

### 5. Work order

| # | Step | Milestone | Size |
|---|---|---|---|
| 1 | Spike 7 harness: detour `dxgi.dll` functions, draw one quad from a file texture, measure with PresentMon | M1 spike 7 | M |
| 2 | Spike 8: install layout, full-path `libcef.dll`, the helper started from the game, one test page via `OnAcceleratedPaint`, open the handle on the game's device, composite it | M1 spike 8 | M |
| 3 | Spike 8 measurements: per-present cost, per-process memory, paint rate, idle retention after `Draining`, keyed-mutex or fence behaviour | M1 spike 8 | S |
| 4 | Spike 9: input hook capture/release; enumerate the polling APIs the game uses | M1 spike 9 | M |
| 5 | `sixm-ui`: `error.rs`, `config.rs`, `page.rs`, `frame.rs`, the `UiBackend` trait, and a mock backend; unit tests | M7 | S |
| 6 | `sixm-ui-cef`: `install.rs` (layout, `version.txt` check, `cef-status.toml` write on failure, §8), `wire.rs`, `client.rs`, `launch.rs`, `helper/`, `apps/ui-helper`; the helper starts with the sandbox and ends cleanly | M7 | M |
| 7 | `sixm-ui-cef`: the request handler with path rules, allowlist, content types, `/__callback`, default deny; unit tests against a fake package | M7 | M |
| 8 | `sixm-ui-cef`: browser and frames, origin per resource, iframe lifecycle, visibility, rects | M7 | M |
| 9 | `sixm-ui-cef`: render handler and shared textures, verified against spike 8's findings | M7 | M |
| 10 | `sixm-host/present/pipeline.rs` + `composite.rs`: quad, alpha states, scissor, cursor; in-game check | M7 | M |
| 11 | `sixm-host/present/texture.rs`: open/cache/fence/LRU; bench and leak assertions | M7 | M |
| 12 | `sixm-ui/bridge.rs` + `bridge/limits.rs` + `bridge/route.rs`; envelope tests, limit tests, bench | M7 | M |
| 13 | WIT declarations for `SendNUIMessage`/`RegisterNUICallback`/`SetNuiFocus`/`SetNuiPageVisible` and the generated Lua stubs plus `.d.ts` (with [scripting.md](scripting.md)) | M7 (after M6 codegen) | M |
| 14 | `sixm-ui/focus.rs` + `input.rs`, `sixm-host/input/capture.rs`, input in `sixm-ui-cef`; in-game capture and release | M7 | M |
| 15 | `sixm-ui/lifecycle.rs`: the state machine, timeouts, page cap and eviction, `Draining` on disconnect | M7 | M |
| 16 | `sixm-host/present/dev_tools.rs`: egui overlay behind `dev-tools` | M7 (dev only) | S |
| 17 | Counters and profiler integration: paint rate per page, composite cost, CEF working sets, dropped CPU paints | M7 | S |
| 18 | D15 regression gate: benchmarks and the in-game check wired into CI-on-Windows and the review checklist | M7 | S |
| 19 | Spike 12 extension: spike 8's checks under the larp Proton release; record the outcome in §9 | M1 spike 12 / M10 | M |

### 6. Tests

| Kind | Test | Budget or assertion |
|---|---|---|
| Unit | envelope direction, version, seq, name pattern, depth, size | reject before parse; 0 allocations on rejection |
| Unit | rate and outstanding-callback limits, per-resource isolation | counters exact; one resource cannot starve another |
| Unit | resource name → host label; pack-time rejection | `[a-z0-9-]{1,63}` accepted, everything else refused |
| Unit | request path normalization and allowlist | `..`, absolute, encoded separators, undeclared file all 404 |
| Unit | lifecycle machine: every transition, timeouts, page cap eviction | no state reached that the diagram lacks |
| Unit | focus lease renewal and expiry | expiry at 3 missed renewals, never earlier |
| Integration | `UiService` + mock backend: connect, page show/hide, restart, disconnect | `Draining` reached, callbacks answered `resource_stopped` |
| Integration | helper crash injection (mock backend raises `Crashed`) | one reload, then `Failed` inside the window |
| Integration | serving a 64 KiB page file over the request handler (no game) | ≤ 2 ms, initial, tune in M7 |
| `sixm-spec` | a resource with `ui_page` runs headless: descriptors, callbacks and limit errors checked with no CEF | a test gets the same errors a live page does |
| In-game | one page visible over the game, correct place, correct alpha, on larp with and without frame generation | matches a reference screenshot; no smearing on generated frames |
| In-game | composite CPU cost over 60 s, compared with the no-UI baseline | ≤ 0.05 ms per present, and PresentMon p50/p99 within noise (spike 7 method) |
| In-game | CEF working sets (browser, GPU, per renderer) at 1 and 4 pages | ≤ 250 MB total (D15), or the measured value becomes the budget |
| In-game | capture and release: no game action while typing, no lost keys after release | scripted sequence, 100 iterations |
| In-game | `ResizeBuffers`, alt-tab, resolution change with a page visible | no crash, no black frame lasting more than one present, texture re-opened once |
| Bench | `bridge/envelope_validate` | ≤ 2 µs for a message of 1 KiB, initial; the check reads every byte, so it grows with the size |
| Bench | `composite_frame` build from 4 visible pages | ≤ 10 µs, initial (feeds the 0.05 ms present budget) |
| Bench | texture cache open/close bookkeeping | ≤ 5 µs per entry, initial |

### 7. Spike dependencies

| Spike | Question this document cannot answer | If the answer is X | What changes |
|---|---|---|---|
| 7 | Does the innermost present hook coexist with each frame-generation backend, and what is the composite cost? | Regression with a backend | That host profile draws at the outermost swap chain ([ADR-0019](decisions/0019-present-hook.md) consequence); §4 unchanged otherwise |
| 8 | Can CEF's shared texture handle be opened on the game's D3D12 device (adapter, keyed mutex, fence)? | No | No UI on that configuration; if it is only Proton, §9's Linux-without-UI applies. If it fails on Windows too, D10 needs a new ADR |
| 8 | Is `OnAcceleratedPaint` the only paint path the pages need? | Common widgets arrive as CPU paint | Return to [ADR-0010](decisions/0010-in-game-ui.md); do not add a CPU path silently |
| 8 | Do cross-origin iframes in one browser with OSR give one renderer per resource? | No | One browser per resource behind the same `UiBackend`; §2's one-browser statement becomes a spike result to fold into D10 |
| 8 | Does the layer let the client start a program? | No | The launcher starts the helper; only `Launch` changes (§8) |
| 9 | Which polling does the game read keys and mouse through, and can it be captured cleanly? | Raw input (`WM_INPUT`) must be handled too | Item 14 grows by the extra detour; §7's capture list follows the spike |
| 12 | Do the sandbox and shared textures work under Proton (Q6)? The sandbox does not with Wine 9.0 (§9); the textures are open | No | Linux client ships without in-game UI in v1 (§9), M10 note only |

## Open questions

1. Does a texture of the helper open on the game's D3D12 device with a real driver and on
   vkd3d-proton? The helper shares its own textures (`SHARED_NTHANDLE | SHARED`, no keyed mutex), made
   on the game's adapter. Microsoft does not say that D3D12 opens these. On WARP (Windows Server
   2025), with D3D11 in one process and D3D12 in another, it does, and reads what was drawn; with a
   keyed mutex it did too. WARP on both sides settles nothing for a real GPU: the first run in the
   game does.
2. Answered by the helper (#476): the textures are its own, so their handles live as long as it says,
   and it writes into one again only after `release_texture` (§4).
3. Is CEF's OSR shared texture premultiplied or straight alpha, and does it depend on the page's
   `background-color`? Spike 8; both blend states exist, so this only picks a default.
4. Does one browser with cross-origin iframes under `--site-per-process` give one renderer per
   resource on the pinned CEF version, which is what D10's isolation needs inside one browser? Spike
   8.
5. Does a layer let the client start a program? Only the game shows it. If not, the launcher starts
   the helper (§8).
6. Which APIs does the game poll for keyboard and mouse, and does it also read raw input
   (`WM_INPUT`), which would bypass a `GetAsyncKeyState` detour? Partially resolved by M1 spike 9:
   the capture list is `GetAsyncKeyState`, `GetKeyState`, `GetKeyboardState` and `XInputGetState`
   (§7, [game-adapter.md §15](game-adapter.md#15-input-hook)); `SIXM_SPIKE_INPUT_DIAG=1` logs the
   in-game enumeration and raw-input API use, which remains `to measure` (no game run in this
   environment).
7. Does `CefInitialize` with `multi_threaded_message_loop = 1` work under Wine/Proton, or is an
   external message loop pumped from a SixM thread required? With Wine 9.0 it works: the host page
   loaded (#476). The GPU process then died on a computer without a GPU. Spike 12 (extension of spike
   8) for Proton.
8. Answered for Wine 9.0 (#476): Chromium's sandbox starts and restricts nothing, so there are no
   pages (§9). For the Wine of another Proton release the helper's own check gives the answer.
9. Does the layer or the game already set process DPI awareness (per-monitor v2), and is
   `GetDpiForWindow` therefore the right scale factor source for CEF? Spike 8.
10. Does a hidden-but-loaded page keep its renderer alive in a way that breaks the 250 MB budget at
    four pages, so that `idle_page_secs` must be zero (destroy on hide) instead of 30 s? Spike 8 and
    the M7 measurement.
11. Do resources need `ui_page` inside an iframe at all, or do FiveM-authored pages assume they own
    the viewport (fixed positioning, `body` size) in a way the host page must compensate for? M7,
    answered by porting one real FiveM NUI page as a test fixture.
12. Is `Present1`'s dirty-rect list used by any supported layer, so that clearing it (presenting the
    full frame whenever the UI drew) costs measurable bandwidth? Spike 7 (dirty-rect counters are
    implemented in the `present_metrics` line per layer/backend; in-game reading pending).
