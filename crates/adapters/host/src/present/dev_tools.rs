//! The developer overlay (ui.md §9): the numbers of the present hook over everything, laid out by
//! egui and drawn by a triangle pipeline at the end of the composite's own command list. It makes
//! no device and no window.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use sixm_telemetry::metrics::{Histogram, Registry, names};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_INDEX_BUFFER_VIEW,
    D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, D3D12_INPUT_ELEMENT_DESC,
    D3D12_MEMORY_POOL_UNKNOWN, D3D12_RANGE, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_VERTEX_BUFFER_VIEW, ID3D12DescriptorHeap, ID3D12Device, ID3D12GraphicsCommandList,
    ID3D12PipelineState, ID3D12Resource, ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::core::s;

use sixm_ui::AlphaMode;

use super::pipeline::{
    Builtin, TextureData, compile_shader, create_pipeline_state, create_root_signature,
};
use crate::error::Result as HostResult;
use crate::metrics::{self, WindowSummary};

const SHADER: &str = r"
cbuffer Screen : register(b0) { float2 size; };
Texture2D atlas : register(t0);
SamplerState linear_clamp : register(s0);
struct VsIn { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 color : COLOR0; };
VsOut VSMain(VsIn v) {
    VsOut o;
    o.pos = float4(v.pos.x / size.x * 2 - 1, 1 - v.pos.y / size.y * 2, 0, 1);
    o.uv = v.uv;
    o.color = v.color;
    return o;
}
float4 PSMain(VsOut i) : SV_Target { return i.color * atlas.Sample(linear_clamp, i.uv); }
";

const VERTEX: usize = size_of::<egui::epaint::Vertex>();
const INDEX: usize = size_of::<u32>();

/// Around the 100 µs the pass may take (observability.md §5.2).
const COST_BOUNDS_US: &[u64] = &[10, 20, 30, 50, 75, 100, 150, 250, 500, 1_000, 5_000];

static ENABLED: AtomicBool = AtomicBool::new(false);
static COST: OnceLock<Histogram> = OnceLock::new();
/// The last window of the present hook, as a line.
static PRESENT: Mutex<String> = Mutex::new(String::new());
/// The last metrics line of the client, as a table.
static METRICS: Mutex<String> = Mutex::new(String::new());

/// Switches the overlay on when `SIXM_OVERLAY` asks for it.
pub(crate) fn start(registry: &Registry) -> HostResult<()> {
    if crate::is_on("SIXM_OVERLAY") {
        let cost = registry.histogram(names::CLIENT_OVERLAY_COST_US, COST_BOUNDS_US)?;
        let _ = COST.set(cost);
        set_enabled(true);
    }
    Ok(())
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

pub(crate) fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Release);
}

/// What the composite cost in the last second (B2), and what became of the presents.
pub(crate) fn present_window(it: &WindowSummary) {
    let line = format!(
        "composite p50 {} p99 {} max {} us (budget {}), {} presents, {} composites, \
         {} failures, {} skips, {} textures refused, frame generation {}",
        it.composite_p50_us,
        it.composite_p99_us,
        it.composite_max_us,
        metrics::B2_BUDGET_US,
        it.present_calls,
        it.composite_runs,
        it.composite_failures,
        it.composite_skips,
        it.texture_refusals,
        metrics::backend_label(),
    );
    *PRESENT.lock().unwrap_or_else(PoisonError::into_inner) = line;
}

/// Every metric of the client, from the thread that writes the metrics line.
pub(crate) fn client_metrics(table: String) {
    *METRICS.lock().unwrap_or_else(PoisonError::into_inner) = table;
}

/// The present thread does not wait for whoever writes: it shows nothing of that part for a frame.
fn text() -> String {
    let mut text = String::from("sixm dev-tools\n");
    for part in [&PRESENT, &METRICS] {
        if let Ok(part) = part.try_lock() {
            text.push_str(&part);
            text.push('\n');
        }
    }
    text
}

/// The overlay of one pipeline, made at its first use.
pub(super) struct Pass {
    format: DXGI_FORMAT,
    /// `Some(None)`: it could not be made and is not tried again.
    overlay: Option<Option<Overlay>>,
}

impl Pass {
    pub(super) fn new(format: DXGI_FORMAT) -> Self {
        Self {
            format,
            overlay: None,
        }
    }

    /// Adds the overlay to the list while it is switched on. What fails is said once and draws
    /// nothing; the composite goes on.
    ///
    /// # Safety
    /// As [`Overlay::draw`].
    pub(super) unsafe fn record(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        size: (u32, u32),
        fences: (u64, u64),
    ) {
        static SAID: AtomicBool = AtomicBool::new(false);
        let say = |error: &str| {
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(%error, "the developer overlay is not drawn");
            }
        };
        if !enabled() {
            return;
        }
        let start = metrics::start_bracket();
        let overlay = self.overlay.get_or_insert_with(|| {
            Overlay::new(device, self.format)
                .inspect_err(|error| say(error))
                .ok()
        });
        let Some(overlay) = overlay else {
            return;
        };
        // SAFETY: the caller's.
        if let Err(error) = unsafe { overlay.draw(device, list, size, fences, &text()) } {
            say(&error);
        }
        if let Some(cost) = COST.get() {
            let ticks = metrics::qpc_now() - start;
            cost.record(metrics::ticks_to_us(ticks, metrics::qpc_frequency()));
        }
    }
}

/// The font atlas on the GPU, with the heap that has its view.
struct Atlas {
    texture: Builtin,
    heap: ID3D12DescriptorHeap,
}

/// Vertices and then indices, for one list.
struct Buffer {
    resource: ID3D12Resource,
    size: usize,
    /// The fence value of the list that reads it.
    fence: u64,
}

struct Overlay {
    ctx: egui::Context,
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
    /// The font atlas as egui has it; the GPU's copy follows.
    image: egui::ColorImage,
    atlas: Option<Atlas>,
    /// Replaced atlases, each until the list with this fence value has run.
    old: Vec<(u64, Atlas)>,
    buffers: Vec<Buffer>,
}

/// A font of the system, read from where Windows keeps them: none is shipped with the client.
fn system_font() -> Result<Vec<u8>, String> {
    let windows = std::env::var_os("WINDIR").ok_or("WINDIR is not set")?;
    let fonts = PathBuf::from(windows).join("Fonts");
    ["consola.ttf", "arial.ttf", "segoeui.ttf"]
        .iter()
        .find_map(|name| std::fs::read(fonts.join(name)).ok())
        .ok_or_else(|| "no font of the system can be read".to_owned())
}

impl Overlay {
    fn new(device: &ID3D12Device, format: DXGI_FORMAT) -> Result<Self, String> {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::empty();
        let font = Arc::new(egui::FontData::from_owned(system_font()?));
        fonts.font_data.insert("system".to_owned(), font);
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            let names = fonts.families.entry(family).or_default();
            names.push("system".to_owned());
        }
        ctx.set_fonts(fonts);

        let vs = compile_shader(SHADER, s!("VSMain"), s!("vs_5_0"))?;
        let ps = compile_shader(SHADER, s!("PSMain"), s!("ps_5_0"))?;
        let flags = D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        let root = create_root_signature(device, flags)?;
        let element = |name, format, offset| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: name,
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        };
        // As `epaint::Vertex` lies in memory.
        let layout = [
            element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
            element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
            element(s!("COLOR"), DXGI_FORMAT_R8G8B8A8_UNORM, 16),
        ];
        let alpha = AlphaMode::Premultiplied;
        let pipeline = create_pipeline_state(device, &root, &vs, &ps, format, alpha, &layout)?;
        Ok(Self {
            ctx,
            root,
            pipeline,
            image: egui::ColorImage::default(),
            atlas: None,
            old: Vec::new(),
            buffers: Vec::new(),
        })
    }

    /// Records `text` at the top left of the target.
    ///
    /// # Safety
    /// `list` is open with the back buffer as its render target and a viewport of `size`, its fence
    /// value is `fence`, lists up to `completed` have run, and `self` is kept until this one has.
    unsafe fn draw(
        &mut self,
        device: &ID3D12Device,
        list: &ID3D12GraphicsCommandList,
        (width, height): (u32, u32),
        (completed, fence): (u64, u64),
        text: &str,
    ) -> Result<(), String> {
        self.old.retain(|&(last, _)| last > completed);
        let size = egui::vec2(width as f32, height as f32);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| ui.monospace(text));
        });

        // The only texture is the font atlas.
        let mut has_new_glyphs = false;
        for (_, deltas) in output.textures_delta.set.drain() {
            for delta in deltas {
                let egui::ImageData::Color(patch) = delta.image;
                match delta.pos {
                    None => self.image = (*patch).clone(),
                    Some([x, y]) => {
                        for row in 0..patch.height() {
                            let to = (y + row) * self.image.width() + x;
                            let from = row * patch.width();
                            let pixels = &patch.pixels()[from..from + patch.width()];
                            self.image.pixels_mut()[to..to + patch.width()].copy_from_slice(pixels);
                        }
                    }
                }
                has_new_glyphs = true;
            }
        }
        output.textures_delta.clear();
        if has_new_glyphs {
            let atlas = self.upload_atlas(device)?;
            // SAFETY: the list is open and the atlas is kept until it has run.
            unsafe { atlas.texture.upload(list) };
            if let Some(last) = self.atlas.replace(atlas) {
                self.old.push((fence, last));
            }
        }
        let Some(atlas) = &self.atlas else {
            return Err("egui made no font atlas".to_owned());
        };
        let heap = atlas.heap.clone();

        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let meshes: Vec<_> = primitives
            .iter()
            .filter_map(|it| match &it.primitive {
                egui::epaint::Primitive::Mesh(mesh) if !mesh.indices.is_empty() => {
                    Some((it.clip_rect, mesh))
                }
                _ => None,
            })
            .collect();
        let vertices: usize = meshes.iter().map(|(_, it)| it.vertices.len()).sum();
        let indices: usize = meshes.iter().map(|(_, it)| it.indices.len()).sum();
        if indices == 0 {
            return Ok(());
        }
        let buffer = self.buffer(
            device,
            vertices * VERTEX + indices * INDEX,
            completed,
            fence,
        )?;

        let mut data: *mut c_void = std::ptr::null_mut();
        let nothing_read = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: an upload buffer, mapped to be written only.
        unsafe { buffer.Map(0, Some(&nothing_read), Some(&mut data)) }
            .map_err(|error| format!("Map of the overlay failed: {error}"))?;
        let mut vertex_at = data.cast::<u8>();
        // SAFETY: the buffer holds all vertices and then all indices.
        let mut index_at = unsafe { vertex_at.add(vertices * VERTEX) };
        for (_, mesh) in &meshes {
            let bytes = mesh.vertices.len() * VERTEX;
            // SAFETY: as above; `Vertex` is `repr(C)` without padding.
            unsafe {
                std::ptr::copy_nonoverlapping(mesh.vertices.as_ptr().cast(), vertex_at, bytes);
                vertex_at = vertex_at.add(bytes);
            }
            let bytes = mesh.indices.len() * INDEX;
            // SAFETY: as above.
            unsafe {
                std::ptr::copy_nonoverlapping(mesh.indices.as_ptr().cast(), index_at, bytes);
                index_at = index_at.add(bytes);
            }
        }
        // SAFETY: mapped above.
        unsafe { buffer.Unmap(0, None) };

        // SAFETY: the buffer is live.
        let start = unsafe { buffer.GetGPUVirtualAddress() };
        let vertex_view = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: start,
            SizeInBytes: (vertices * VERTEX) as u32,
            StrideInBytes: VERTEX as u32,
        };
        let index_view = D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: start + (vertices * VERTEX) as u64,
            SizeInBytes: (indices * INDEX) as u32,
            Format: DXGI_FORMAT_R32_UINT,
        };
        let screen = [width as f32, height as f32];
        // SAFETY: the list is open, the heap, the views and the pipeline are live, and the two
        // constants are the first two of the root signature.
        unsafe {
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetPipelineState(&self.pipeline);
            list.SetGraphicsRoot32BitConstants(0, 2, screen.as_ptr().cast(), 0);
            list.SetGraphicsRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.IASetVertexBuffers(0, Some(&[vertex_view]));
            list.IASetIndexBuffer(Some(&index_view));
        }
        let (mut first_index, mut first_vertex) = (0, 0);
        for (clip, mesh) in &meshes {
            let scissor = RECT {
                left: clip.min.x.max(0.0) as i32,
                top: clip.min.y.max(0.0) as i32,
                right: clip.max.x.min(screen[0]) as i32,
                bottom: clip.max.y.min(screen[1]) as i32,
            };
            let count = mesh.indices.len() as u32;
            // SAFETY: the indices and vertices of this mesh are in the buffers set above.
            unsafe {
                list.RSSetScissorRects(&[scissor]);
                list.DrawIndexedInstanced(count, 1, first_index, first_vertex, 0);
            }
            first_index += count;
            first_vertex += mesh.vertices.len() as i32;
        }
        Ok(())
    }

    fn upload_atlas(&self, device: &ID3D12Device) -> Result<Atlas, String> {
        let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        };
        // SAFETY: the device is live and the description is valid.
        let heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&heap_desc) }
            .map_err(|error| format!("CreateDescriptorHeap of the overlay failed: {error}"))?;
        let data = TextureData {
            width: self.image.width() as u32,
            height: self.image.height() as u32,
            rgba: self
                .image
                .pixels()
                .iter()
                .flat_map(egui::Color32::to_array)
                .collect(),
        };
        // SAFETY: the heap is live.
        let view = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let texture = Builtin::new(device, &data, view)?;
        Ok(Atlas { texture, heap })
    }

    /// A buffer of at least `size` bytes that no list in flight reads.
    fn buffer(
        &mut self,
        device: &ID3D12Device,
        size: usize,
        completed: u64,
        fence: u64,
    ) -> Result<ID3D12Resource, String> {
        let free = self.buffers.iter().position(|it| it.fence <= completed);
        if let Some(index) = free {
            if self.buffers[index].size >= size {
                self.buffers[index].fence = fence;
                return Ok(self.buffers[index].resource.clone());
            }
            self.buffers.swap_remove(index);
        }
        let size = size.next_power_of_two();
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 0,
            VisibleNodeMask: 0,
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: size as u64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: the device is live and the descriptions are valid.
        unsafe {
            device.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut resource,
            )
        }
        .map_err(|error| format!("a buffer of the overlay failed: {error}"))?;
        let resource = resource.ok_or("no buffer of the overlay")?;
        self.buffers.push(Buffer {
            resource: resource.clone(),
            size,
            fence,
        });
        Ok(resource)
    }
}
