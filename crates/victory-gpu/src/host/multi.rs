//! Multiple-frame presentation on the normal DXGI chain.

use super::*;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::core::s;

mod amd;
mod display;

use display::Display;

const SOURCE: &str = include_str!("multi.hlsl");
const SLOTS: usize = 4;
pub(super) const BUFFERS: u32 = 4;
/// The images a packet holds: one rendered and up to three interpolated, which
/// is what `4` asks for.
pub(super) const IMAGES: usize = 4;
const SRVS: u32 = 7;

/// How many images the run wants shown for every frame the title rendered.
/// The original presenter supplies 3x, the analytical AMD batch supplies 4x,
/// and the AMD swapchain supplies 2x.
fn multiplier() -> u32 {
    static ASKED: OnceLock<u32> = OnceLock::new();
    *ASKED.get_or_init(|| {
        let asked = std::env::var("VICTORY_FRAMEGEN_MULTIPLIER").unwrap_or_default();
        match asked.as_str() {
            "3" => 3,
            "4" => 4,
            _ => 2,
        }
    })
}

/// The images of ours between two rendered frames: one fewer than the multiplier.
fn intermediates() -> usize {
    (multiplier().saturating_sub(1) as usize).min(IMAGES - 1)
}

pub(super) fn requested() -> bool {
    multiplier() >= 3
}

/// One refresh of the panel, in microseconds. Every present waits for one, and
/// the next present discards what is still queued (`FLIP_DISCARD`), so an image
/// the schedule gives less than a refresh to is a frame nobody ever sees.
fn retrace_us() -> u64 {
    static RETRACE: OnceLock<u64> = OnceLock::new();
    *RETRACE.get_or_init(|| 1_000_000 / u64::from(crate::dxgi::display_refresh().clamp(24, 480)))
}

/// How many of the wanted images fit between two rendered frames, and the
/// refresh of the panel each one waits for: `offset` is in whole refreshes from
/// the start of the packet, the rendered frame being the last of them.
///
/// Two images aimed at one refresh lose the earlier one to `FLIP_DISCARD`, and
/// images bunched at the start of the interval leave the panel holding the
/// rendered frame for the rest of it. Both look like a burst of quick images
/// and then a frame that will not move. So the interval is measured in whole
/// refreshes and those are handed out across all the images, which is what
/// `round(i * span / images)` does: the leftover refreshes fall between the
/// images instead of all after them.
pub(super) fn cadence(period: Duration, wanted: usize, retrace_us: u64) -> (usize, [u32; IMAGES]) {
    let retrace_us = retrace_us.max(1);
    let span = (period.as_micros() as u64 / retrace_us) as usize;
    let count = wanted.min(span.saturating_sub(1));
    if count == 0 {
        return (0, [0; IMAGES]);
    }
    let images = (count + 1) as u64;
    let mut offsets = [0; IMAGES];
    for (i, offset) in offsets.iter_mut().enumerate().take(count + 1) {
        *offset = ((2 * i as u64 * span as u64 + images) / (2 * images)) as u32;
    }
    (count, offsets)
}

/// Reconstruct a pixel at the phase that will actually be shown. The real
/// frame of the previous packet occupies the unused refreshes at the start.
fn interpolation_phase(index: usize, count: usize, offsets: &[u32; IMAGES], period: Duration, retrace_us: u64) -> f32 {
    let span = (period.as_micros() / u128::from(retrace_us.max(1))) as u32;
    let first = span.saturating_sub(offsets[count]);
    (first + offsets[index]) as f32 / span.max(1) as f32
}

/// Whether to read the title's motion vectors the other way around. FidelityFX
/// is told which convention the game uses; this interpolator was written for one
/// of them, and `VICTORY_FG_MV=1` asks for the other.
fn reversed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_FG_MV").is_ok_and(|value| value == "1"))
}

/// How far the interpolator may search the two pictures for a shift the title's
/// motion vectors do not explain, in output pixels: particles, foliage and
/// translucent surfaces carry no vectors, and a pixel they moved is otherwise
/// held still and then jumped. `VICTORY_FG_FLOW=0` leaves the vectors as the
/// only source of motion, which is what the search costs nothing.
fn flow_radius() -> f32 {
    static PX: OnceLock<f32> = OnceLock::new();
    *PX.get_or_init(|| {
        std::env::var("VICTORY_FG_FLOW")
            .ok()
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|pixels| pixels.is_finite() && (0.0..=8.0).contains(pixels))
            .unwrap_or(2.0)
    })
}

type Plane<'a> = (&'a ID3D12Resource, D3D12_RESOURCE_STATES, DXGI_FORMAT);

pub(super) struct Scene<'a> {
    pub(super) color: &'a ID3D12Resource,
    pub(super) state: D3D12_RESOURCE_STATES,
    pub(super) overlay: Option<Plane<'a>>,
}

struct Slot {
    list: HostList,
    heap: ID3D12DescriptorHeap,
    submitted: u64,
}

struct History {
    color: ID3D12Resource,
    motion: ID3D12Resource,
    depth: ID3D12Resource,
    motion_view: InputView,
    depth_view: InputView,
    frame: Option<(u64, crate::framegen::FrameInputs)>,
    motion_jitter: Option<[f32; 2]>,
}

#[derive(Clone, Copy)]
struct InputView {
    desc: D3D12_RESOURCE_DESC,
    format: DXGI_FORMAT,
    rect: [f32; 2],
}

#[repr(C)]
struct Settings {
    motion_scale: [f32; 2],
    motion_rect: [f32; 2],
    previous_motion_scale: [f32; 2],
    previous_motion_rect: [f32; 2],
    depth_rect: [f32; 2],
    previous_depth_rect: [f32; 2],
    jitter: [f32; 2],
    previous_jitter: [f32; 2],
    output_size: [f32; 2],
    fraction: f32,
    separate_ui: f32,
    inverted_depth: f32,
    history_velocity_valid: f32,
    frame_time_ratio: f32,
    /// How far [`flow`] may reach for a shift the vectors do not explain.
    flow_radius: f32,
}

const SETTINGS_WORDS: u32 = 24;
const _: () = assert!(std::mem::size_of::<Settings>() == SETTINGS_WORDS as usize * 4);

pub(super) struct Interpolator {
    legacy_pipeline: Option<(ID3D12RootSignature, ID3D12PipelineState)>,
    amd: Option<amd::Presenter>,
    slots: Vec<Slot>,
    increment: usize,
    history: Option<History>,
    format: DXGI_FORMAT,
    display: Option<Display>,
    last: Option<Instant>,
    period: Option<Duration>,
}

// SAFETY: D3D12 objects are free-threaded. The presenter serializes access,
// and a slot's descriptors and list are reused after its submission lands.
unsafe impl Send for Interpolator {}

impl Interpolator {
    pub(super) fn new(host: &Host, format: DXGI_FORMAT) -> windows::core::Result<Self> {
        Self::with_multiplier(host, format, multiplier())
    }

    fn with_multiplier(host: &Host, format: DXGI_FORMAT, multiplier: u32) -> windows::core::Result<Self> {
        let legacy_pipeline = if multiplier == 4 {
            if format != DXGI_FORMAT_R8G8B8A8_UNORM || !crate::framegen::batch::available() {
                return Err(windows::core::Error::empty());
            }
            None
        } else {
            Some(crate::compose::pipeline(host, format, SOURCE, s!("ps"))?)
        };
        let slots = (0..if legacy_pipeline.is_some() { SLOTS } else { 0 }).map(|_| {
            let list = host.new_list()?;
            list.close();
            // SAFETY: allocating a dedicated shader-visible heap on a live device.
            let heap = unsafe { host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: SRVS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })? };
            Ok(Slot { list, heap, submitted: 0 })
        }).collect::<windows::core::Result<Vec<_>>>()?;
        // SAFETY: querying a live device.
        let increment = unsafe { host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
        tracing::info!(multiplier, "paced frame generation presenter ready");
        Ok(Self {
            legacy_pipeline, amd: None, slots, increment: increment as usize, history: None, format,
            display: None, last: None, period: None,
        })
    }

    pub(super) fn attach(
        &mut self, host: &Host, queue: &ID3D12CommandQueue, chain: &IDXGISwapChain3,
        size: [u32; 2], format: DXGI_FORMAT,
    ) -> windows::core::Result<()> {
        if self.format != format {
            *self = Self::new(host, format)?;
        }
        if self.display.is_none() {
            self.display = Some(Display::start(host, queue, chain, size, format)?);
            tracing::info!(?size, multiplier = multiplier(), "paced presentation worker ready");
        }
        Ok(())
    }

    pub(super) fn detach(&mut self) {
        self.display = None;
        self.amd = None;
        self.invalidate();
    }

    pub(super) fn output(&self) -> Option<display::Output> {
        self.display.as_ref()?.output()
    }

    pub(super) fn invalidate(&mut self) {
        if let Some(history) = &mut self.history {
            history.frame = None;
            history.motion_jitter = None;
        }
        if let Some(amd) = &mut self.amd { amd.invalidate(); }
        self.last = None;
        self.period = None;
    }

    /// Preserve contents, since the title may reuse its depth and velocity
    /// surfaces in the next frame. The graphics queue orders the history
    /// writes after the generated images have finished reading the old data.
    pub(super) fn remember(
        &mut self,
        host: &Host,
        list: &HostList,
        scene: &Scene<'_>,
        frame: u64,
        input: Option<&crate::framegen::Inputs>,
    ) -> windows::core::Result<()> {
        let Some(input) = input else { self.invalidate(); return Ok(()) };
        if self.legacy_pipeline.is_none() { return Ok(()) }
        let Some((color, motion, depth)) = input_views(scene, input) else {
            self.invalidate();
            return Ok(());
        };
        if !crate::memory_budget::current().staging_can_grow() {
            self.invalidate();
            return Ok(());
        }
        let previous = self.history.as_ref().and_then(|history| history.frame);
        if self.history.as_ref().is_none_or(|history| {
            // SAFETY: live texture owned by this history.
            let previous_color = unsafe { history.color.GetDesc() };
            !copy_compatible(&previous_color, &color)
                || !copy_compatible(&history.motion_view.desc, &motion.desc)
                || !copy_compatible(&history.depth_view.desc, &depth.desc)
        }) {
            self.history = Some(History {
                color: snapshot(host, color)?,
                motion: snapshot(host, motion.desc)?,
                depth: snapshot(host, depth.desc)?,
                motion_view: motion,
                depth_view: depth,
                frame: None,
                motion_jitter: None,
            });
        }
        let history = self.history.as_mut().unwrap();
        let sample = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let src = D3D12_RESOURCE_STATE_COPY_SOURCE;
        list.keep(scene.color);
        list.settle(&input.motion, src.0 as u32);
        list.settle(&input.depth, src.0 as u32);
        if scene.state != src {
            // SAFETY: an open list and a retained presentation source.
            unsafe { list.list.ResourceBarrier(&[transition(scene.color, scene.state, src)]) };
        }
        for (destination, source) in [
            (&history.color, scene.color),
            (&history.motion, &input.motion.texture),
            (&history.depth, &input.depth.texture),
        ] {
            let dst = D3D12_RESOURCE_STATE_COPY_DEST;
            list.keep(destination);
            // SAFETY: matching non-multisampled textures with independent
            // storage and state transitions on the graphics queue.
            unsafe {
                list.list.ResourceBarrier(&[transition(destination, sample, dst)]);
                list.list.CopyResource(destination, source);
                list.list.ResourceBarrier(&[transition(destination, dst, sample)]);
            }
        }
        if scene.state != src {
            // SAFETY: restore the state expected by the native presentation.
            unsafe { list.list.ResourceBarrier(&[transition(scene.color, src, scene.state)]) };
        }
        list.settle(&input.motion, sample.0 as u32);
        list.settle(&input.depth, sample.0 as u32);
        history.motion_view = motion;
        history.depth_view = depth;
        history.motion_jitter = previous
            .filter(|(last, older)| continuous(*last, older, frame, &input.frame))
            .and_then(|(_, older)| jitter_delta(older, input.frame));
        history.frame = Some((frame, input.frame));
        Ok(())
    }

    /// Prepares the intermediate images on the render queue. Only the display
    /// worker waits for time and calls DXGI.
    pub(super) fn interpolate(
        &mut self,
        host: &Host,
        output: &mut display::Output,
        scene: &Scene<'_>,
        input: &crate::framegen::Inputs,
        frame: u64,
    ) {
        let now = Instant::now();
        let elapsed = self.last.replace(now).map_or(Duration::ZERO, |at| at.elapsed());
        let discontinuity = elapsed.is_zero() || elapsed > Duration::from_millis(180);
        if discontinuity {
            self.period = None;
            if let Some(amd) = &mut self.amd { amd.invalidate(); }
            if self.legacy_pipeline.is_some() { return }
        }
        let retrace = retrace_us();
        let expected = self.period;
        let period = expected.map_or(elapsed, |previous| previous.mul_f64(0.75) + elapsed.mul_f64(0.25));
        self.period = (!discontinuity).then_some(period);
        let wanted = interpolation_budget(intermediates(), elapsed, expected, Duration::from_micros(retrace));
        let (generated, offsets) = cadence(period, wanted, retrace);
        let Some((root, pipeline)) = &self.legacy_pipeline else {
            // The paced 4x path replaces the in-house interpolator entirely.
            let desc = unsafe { output.native().GetDesc() };
            let size = [desc.Width as u32, desc.Height];
            if !self.amd.as_ref().is_some_and(|amd| amd.matches(size, input)) {
                if !crate::memory_budget::current().staging_can_grow() { return }
                self.amd = amd::Presenter::new(host, size, input).ok();
            }
            let Some(amd) = &mut self.amd else { return };
            match amd.record(host, output, scene, input, frame, if discontinuity { 0 } else { generated }) {
                Ok(0) => {}
                Ok(actual) => {
                    output.period = period;
                    output.offsets = offsets;
                    output.retrace = Duration::from_micros(retrace);
                    output.generated = actual;
                }
                Err(error) => {
                    tracing::warn!(%error, "FidelityFX 4x invalidated; presenting the real frame");
                    self.amd = None;
                }
            }
            return;
        };
        let Some(history) = &self.history else { return };
        let Some((last, previous)) = history.frame else { return };
        if !continuous(last, &previous, frame, &input.frame) || !crate::memory_budget::current().staging_can_grow() {
            return;
        }
        let Some((views, settings)) = views(scene, history, input, previous) else {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| tracing::warn!("interpolated frame generation: incompatible presentation input format or size"));
            return;
        };
        let finished = FINISHED.load(Ordering::Acquire);
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.submitted <= finished) else { return };
        if generated == 0 {
            return;
        }
        let images: [_; IMAGES - 1] = std::array::from_fn(|i| {
            (output.image(i), interpolation_phase(i, generated, &offsets, period, retrace))
        });
        slot.list.reset();
        let shader = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0 as u32;
        slot.list.settle(&input.depth, shader);
        slot.list.settle(&input.motion, shader);
        slot.record(host, root, pipeline, self.increment, scene, &views, settings, &images[..generated]);
        slot.list.close();
        slot.submitted = host.execute_own(&slot.list);
        output.period = period;
        output.offsets = offsets;
        output.retrace = Duration::from_micros(retrace);
        output.generated = generated;
    }
}

fn interpolation_budget(wanted: usize, elapsed: Duration, expected: Option<Duration>, retrace: Duration) -> usize {
    if elapsed > Duration::from_millis(160)
        || expected.is_some_and(|period| elapsed > period.mul_f64(1.5) + retrace)
    {
        wanted.min(1)
    } else {
        wanted
    }
}

fn continuous(last: u64, previous: &crate::framegen::FrameInputs, frame: u64, current: &crate::framegen::FrameInputs) -> bool {
    frame == last.wrapping_add(1)
        && !current.reset
        && current.flags == previous.flags
        && current.render == previous.render
}

fn copy_compatible(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> bool {
    a.Format == b.Format && a.Width == b.Width && a.Height == b.Height && a.MipLevels == b.MipLevels
}

fn snapshot(host: &Host, mut desc: D3D12_RESOURCE_DESC) -> windows::core::Result<ID3D12Resource> {
    desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut texture = None;
    // SAFETY: validated 2D resource description and live D3D12 device.
    unsafe {
        host.device.CreateCommittedResource(
            &heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, None, &mut texture,
        )?;
    }
    texture.ok_or_else(windows::core::Error::empty)
}

fn input_views(
    scene: &Scene<'_>,
    input: &crate::framegen::Inputs,
) -> Option<(D3D12_RESOURCE_DESC, InputView, InputView)> {
    // SAFETY: live resources held by this present and by Inputs.
    let (color, motion, depth) = unsafe { (scene.color.GetDesc(), input.motion.texture.GetDesc(), input.depth.texture.GetDesc()) };
    crate::compose::view(&color)?;
    if color.MipLevels != 1 {
        return None;
    }
    let motion_format = match motion.Format.0 {
        15 | 16 => DXGI_FORMAT_R32G32_FLOAT,
        33 | 34 => DXGI_FORMAT_R16G16_FLOAT,
        35 | 37 => motion.Format,
        _ => return None,
    };
    let depth_format = match depth.Format.0 {
        19 | 21 => DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS,
        39 | 41 => DXGI_FORMAT_R32_FLOAT,
        44 | 46 => DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
        53 | 56 => DXGI_FORMAT_R16_UNORM,
        _ => return None,
    };
    let render = input.frame.render;
    let motion_size = if input.frame.flags & 2 != 0 { [color.Width as u32, color.Height] } else { render };
    let view = |desc: D3D12_RESOURCE_DESC, size: [u32; 2], format| {
        (desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && desc.DepthOrArraySize == 1 && desc.SampleDesc.Count == 1
            && !desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
            && size[0] > 0 && size[1] > 0 && u64::from(size[0]) <= desc.Width && size[1] <= desc.Height)
            .then(|| InputView { desc, format, rect: [size[0] as f32 / desc.Width as f32, size[1] as f32 / desc.Height as f32] })
    };
    Some((color, view(motion, motion_size, motion_format)?, view(depth, render, depth_format)?))
}

fn jitter_delta(older: crate::framegen::FrameInputs, newer: crate::framegen::FrameInputs) -> Option<[f32; 2]> {
    let sign = if reversed() { -1.0 } else { 1.0 };
    let result = if newer.flags & 4 != 0 {
        std::array::from_fn(|i| sign * (older.jitter[i] - newer.jitter[i]) / newer.render[i] as f32)
    } else {
        [0.0; 2]
    };
    result.iter().all(|value| value.is_finite()).then_some(result)
}

type View<'a> = (Option<&'a ID3D12Resource>, DXGI_FORMAT);

fn views<'a>(
    scene: &Scene<'a>,
    history: &'a History,
    input: &'a crate::framegen::Inputs,
    previous: crate::framegen::FrameInputs,
) -> Option<([View<'a>; SRVS as usize], Settings)> {
    let (color, motion, depth) = input_views(scene, input)?;
    // SAFETY: live texture owned by the interpolator.
    let old_color = unsafe { history.color.GetDesc() };
    if !copy_compatible(&old_color, &color) {
        return None;
    }
    let color_fmt = crate::compose::view(&color)?;
    let size = [color.Width as u32, color.Height];
    let sign = if reversed() { -1.0 } else { 1.0 };
    let scale = |frame: crate::framegen::FrameInputs| {
        let motion_size = if frame.flags & 2 != 0 { size } else { frame.render };
        std::array::from_fn(|i| sign * frame.motion_scale[i] / motion_size[i] as f32)
    };
    let motion_scale: [f32; 2] = scale(input.frame);
    let previous_motion_scale: [f32; 2] = scale(previous);
    if motion_scale.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let jitter = jitter_delta(previous, input.frame)?;
    let ratio = input.frame.frame_time_ms / previous.frame_time_ms;
    let use_prediction = history.motion_jitter.is_some() && previous_motion_scale.iter().all(|value| value.is_finite())
        && (0.5..=1.5).contains(&ratio);
    let ui = scene.overlay.map_or((None, DXGI_FORMAT_R8G8B8A8_UNORM), |(texture, _, format)| (Some(texture), format));
    Some(([
        (Some(&history.color), color_fmt), (Some(scene.color), color_fmt),
        (Some(&input.motion.texture), motion.format), (Some(&input.depth.texture), depth.format),
        (Some(&history.motion), history.motion_view.format), (Some(&history.depth), history.depth_view.format), ui,
    ], Settings {
        motion_scale,
        motion_rect: motion.rect,
        previous_motion_scale: if use_prediction { previous_motion_scale } else { [0.0; 2] },
        previous_motion_rect: history.motion_view.rect,
        depth_rect: depth.rect,
        previous_depth_rect: history.depth_view.rect,
        jitter,
        previous_jitter: history.motion_jitter.unwrap_or_default(),
        output_size: [size[0] as f32, size[1] as f32],
        fraction: 0.0,
        separate_ui: f32::from(scene.overlay.is_some()),
        inverted_depth: f32::from(input.frame.flags & 8 != 0),
        history_velocity_valid: f32::from(use_prediction),
        frame_time_ratio: if use_prediction { ratio } else { 1.0 },
        flow_radius: flow_radius(),
    }))
}

impl Slot {
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        host: &Host,
        root: &ID3D12RootSignature,
        pipeline: &ID3D12PipelineState,
        increment: usize,
        scene: &Scene<'_>,
        views: &[View<'_>; SRVS as usize],
        mut settings: Settings,
        images: &[(&ID3D12Resource, f32)],
    ) {
        let [width, height] = settings.output_size;
        let shader = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let present = D3D12_RESOURCE_STATE_PRESENT;
        let list = &self.list.list;
        let mut changes = Vec::with_capacity(2);
        if scene.state != shader {
            changes.push((scene.color, scene.state));
        }
        if let Some((over, state, _)) = scene.overlay && state != shader {
            changes.push((over, state));
        }
        // SAFETY: the private list and descriptor heap are available after
        // their previous fence. All sources are retained by this submission.
        unsafe {
            let cpu = self.heap.GetCPUDescriptorHandleForHeapStart();
            for (i, &(source, format)) in views.iter().enumerate() {
                if let Some(texture) = source {
                    self.list.keep(texture);
                }
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV {
                            MipLevels: 1,
                            ..Default::default()
                        },
                    },
                };
                host.device.CreateShaderResourceView(source, Some(&desc), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu.ptr + i * increment });
            }
            let pre = changes.iter().map(|&(texture, state)| transition(texture, state, shader)).collect::<Vec<_>>();
            if !pre.is_empty() {
                list.ResourceBarrier(&pre);
            }
            list.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            list.SetGraphicsRootSignature(root);
            list.SetGraphicsRootDescriptorTable(0, self.heap.GetGPUDescriptorHandleForHeapStart());
            list.SetPipelineState(pipeline);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: width, Height: height, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 }]);
            for &(back, fraction) in images {
                self.list.keep(back);
                settings.fraction = fraction;
                list.SetGraphicsRoot32BitConstants(1, SETTINGS_WORDS, (&raw const settings).cast(), 0);
                list.ResourceBarrier(&[transition(back, present, target)]);
                list.OMSetRenderTargets(1, Some(&host.rtv(Some(back), None)), false, None);
                list.DrawInstanced(3, 1, 0, 0);
                list.ResourceBarrier(&[transition(back, target, present)]);
            }
            let post = changes.iter().map(|&(texture, state)| transition(texture, shader, state)).collect::<Vec<_>>();
            if !post.is_empty() {
                list.ResourceBarrier(&post);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_times_motion_tracks_the_displayed_refreshes() {
        for (period, expected) in [(67, [0.25, 0.5, 0.75]), (85, [0.2, 0.4, 0.8])] {
            let period = Duration::from_millis(period);
            let (count, offsets) = cadence(period, 3, 16_666);
            assert_eq!(count, 3);
            for (i, t) in expected.into_iter().enumerate() {
                assert_eq!(interpolation_phase(i, count, &offsets, period, 16_666), t);
            }
        }
    }

    #[test]
    fn every_image_needs_a_refresh_of_its_own() {
        let sixty = 16_666;
        // A tenth of a second between rendered frames is six refreshes, and a
        // 4x run takes four images: they go at 0, 2, 3 and 5 of them, so each
        // one is held for a refresh and none is dropped by the next present.
        assert_eq!(cadence(Duration::from_millis(100), 3, sixty).1, [0, 2, 3, 5]);
        assert_eq!(cadence(Duration::from_millis(100), 3, sixty).0, 3);
        // Forty milliseconds fits one image at 60 Hz: two would need three
        // refreshes and the interval has two, so the second image would be
        // shown at the same time as the rendered frame and dropped.
        let (count, at) = cadence(Duration::from_millis(40), 3, sixty);
        assert_eq!(count, 1);
        assert_eq!(&at[..2], &[0, 1]);
        // Frames faster than the panel are the panel's own business.
        assert_eq!(cadence(Duration::from_millis(8), 3, sixty).0, 0);
    }

    #[test]
    fn the_interval_is_spread_over_the_images_instead_of_bunched() {
        // 85 ms between rendered frames is five refreshes, and a 3x run takes
        // three images plus the rendered one: 0, 2 and 3 refreshes, leaving two
        // for the next packet. Bunched at 0 and 1 the rendered frame would sit
        // alone for the last three refreshes, which is the hold people see.
        let (count, at) = cadence(Duration::from_millis(85), 2, 16_666);
        assert_eq!(count, 2);
        assert_eq!(&at[..3], &[0, 2, 3]);
        // Never two images in the same refresh, however the interval falls out.
        for ms in 17..400 {
            let (count, at) = cadence(Duration::from_millis(ms), 3, 16_666);
            assert!(at[..count + 1].windows(2).all(|pair| pair[1] > pair[0]), "{ms} ms: {at:?}");
        }
        // A 200 Hz panel has a refresh for everything the multiplier asks for.
        assert_eq!(cadence(Duration::from_millis(80), 3, 5_000).1, [0, 4, 8, 12]);
    }

    #[test]
    fn the_packet_only_holds_as_many_images_as_it_counts() {
        // `image(i)` is a surface of the packet, and the rendered frame is the
        // last of them: four images is the most a 4x run can ask for.
        assert_eq!(IMAGES, 4);
        assert!(intermediates() < IMAGES);
    }

    #[test]
    fn a_streaming_stall_reduces_generated_images() {
        let expected = Some(Duration::from_millis(80));
        let refresh = Duration::from_millis(16);
        assert_eq!(interpolation_budget(2, Duration::from_millis(90), expected, refresh), 2);
        assert_eq!(interpolation_budget(2, Duration::from_millis(145), expected, refresh), 1);
    }

    #[test]
    fn a_reset_or_render_size_change_breaks_the_pair() {
        let mut input = crate::framegen::FrameInputs {
            render: [1280, 720], jitter: [0.0; 2], motion_scale: [1.0; 2], frame_time_ms: 80.0,
            reset: false, camera: [0.0; 4], flags: 0, depth_desc: [0; 8], motion_desc: [0; 8],
        };
        let older = input;
        assert!(continuous(12, &older, 13, &input));
        assert!(!continuous(12, &older, 14, &input));
        input.reset = true;
        assert!(!continuous(12, &older, 13, &input));
        input.reset = false;
        input.render = [1600, 900];
        assert!(!continuous(12, &older, 13, &input));
    }

    /// One pair of rendered frames and everything the present that carried them
    /// offered: colour, vectors, depth and the interface, as filled surfaces.
    #[cfg(feature = "diagnostics")]
    #[derive(Clone)]
    struct Frames {
        size: [u32; 2],
        /// What the two pictures are drawn at. Wider than `size` lets a test put
        /// a part of a texel between them, which is what the camera's dither
        /// really does: the title renders every frame at its own sub-pixel phase,
        /// and at the size of the output a phase cannot be drawn at all. A test
        /// that leaves the two pictures identical and moves the phase in the
        /// settings alone is asking about a pair of frames no camera can make.
        source_size: [u32; 2],
        /// What each frame is before its regions are cleared over it.
        older_fill: [f32; 4],
        newer_fill: [f32; 4],
        older: Vec<(RECT, [f32; 4])>,
        newer: Vec<(RECT, [f32; 4])>,
        older_motion: Vec<(RECT, [f32; 4])>,
        newer_motion: Vec<(RECT, [f32; 4])>,
        older_depth: Vec<(RECT, [f32; 4])>,
        newer_depth: Vec<(RECT, [f32; 4])>,
        hud: Vec<(RECT, [f32; 4])>,
        depth_fill: f32,
        /// One rendered texel, in the uv the interpolator reads motion in.
        motion_scale: [f32; 2],
        jitter: [f32; 2],
        /// What the pair before this one was dithered by. The title's camera
        /// alternates its sub-pixel phase, so a run holds two phases at once and
        /// the interpolator sees the difference between them change sign.
        previous_jitter: [f32; 2],
        /// Whether the older frame's vectors may seed a search of the newer one.
        predicted: bool,
        /// How far the interpolator may look for a shift of its own, in pixels.
        flow_radius: f32,
    }

    #[cfg(feature = "diagnostics")]
    impl Default for Frames {
        fn default() -> Self {
            let size = [12, 2];
            let black = [0.0, 0.0, 0.0, 1.0];
            Self {
                size,
                source_size: size,
                older_fill: black,
                newer_fill: black,
                older: Vec::new(),
                newer: Vec::new(),
                older_motion: Vec::new(),
                newer_motion: Vec::new(),
                older_depth: Vec::new(),
                newer_depth: Vec::new(),
                hud: Vec::new(),
                depth_fill: 0.8,
                motion_scale: [1.0 / size[0] as f32, 1.0 / size[1] as f32],
                jitter: [0.0; 2],
                previous_jitter: [0.0; 2],
                predicted: true,
                flow_radius: 2.0,
            }
        }
    }

    #[cfg(feature = "diagnostics")]
    fn area(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    /// A level of grey, which is how these tests name a surface that only
    /// dither, or only a change, can tell apart.
    #[cfg(feature = "diagnostics")]
    fn grey(value: u32) -> [f32; 4] {
        let level = value as f32 / 255.0;
        [level, level, level, 1.0]
    }

    /// `[image][row][column]` of the images a 3x run puts between two frames.
    #[cfg(feature = "diagnostics")]
    type Pics = Vec<Vec<Vec<[u8; 4]>>>;

    /// Draws both intermediates of a 3x run over `frames` on the real device and
    /// reads them back. `None` when the machine has no D3D12 device to ask.
    #[cfg(feature = "diagnostics")]
    fn interpolated(frames: &Frames) -> Option<Pics> {
        interpolated_at(frames, &[1.0 / 3.0, 2.0 / 3.0])
    }

    #[cfg(feature = "diagnostics")]
    fn interpolated_at(frames: &Frames, phases: &[f32]) -> Option<Pics> {
        let host = super::super::host()?;
        let [width, height] = frames.size;
        let (rgba, mv, z) = (
            DXGI_FORMAT_R8G8B8A8_UNORM,
            DXGI_FORMAT_R32G32_FLOAT,
            DXGI_FORMAT_R32_FLOAT,
        );
        let shader = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        let target = D3D12_RESOURCE_STATE_RENDER_TARGET;
        let mut interpolator = Interpolator::with_multiplier(host, rgba, 3).ok()?;
        let setup = host.new_list().ok()?;
        let surface = |format: DXGI_FORMAT, state, size: [u32; 2]| {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut resource = None;
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            // SAFETY: a small render target, valid on the test device.
            unsafe {
                host.device
                    .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut resource)
                    .ok()?;
            }
            resource
        };
        let source = |format: DXGI_FORMAT, size: [u32; 2], fill: [f32; 4], regions: &[(RECT, [f32; 4])]| {
            let tex = surface(format, target, size)?;
            let view = host.rtv(Some(&tex), None);
            // SAFETY: commands on the open test list, whose sources the caller keeps.
            unsafe {
                setup.list.ClearRenderTargetView(view, &fill, None);
                for (rect, colour) in regions {
                    setup.list.ClearRenderTargetView(view, colour, Some(std::slice::from_ref(rect)));
                }
                setup.list.ResourceBarrier(&[transition(&tex, target, shader)]);
            }
            Some(tex)
        };
        let a = source(rgba, frames.source_size, frames.older_fill, &frames.older)?;
        let b = source(rgba, frames.source_size, frames.newer_fill, &frames.newer)?;
        let av = source(mv, frames.size, [0.0; 4], &frames.older_motion)?;
        let bv = source(mv, frames.size, [0.0; 4], &frames.newer_motion)?;
        let az = source(z, frames.size, [frames.depth_fill; 4], &frames.older_depth)?;
        let bz = source(z, frames.size, [frames.depth_fill; 4], &frames.newer_depth)?;
        let ui = source(rgba, frames.size, [0.0; 4], &frames.hud)?;
        setup.close();
        host.execute(&[&setup]);

        let outputs: Vec<_> = phases.iter()
            .map(|_| surface(rgba, D3D12_RESOURCE_STATE_PRESENT, frames.size))
            .collect::<Option<_>>()?;
        let images: Vec<_> = outputs.iter().zip(phases.iter().copied()).collect();
        let views = [
            (Some(&a), rgba), (Some(&b), rgba), (Some(&bv), mv), (Some(&bz), z),
            (Some(&av), mv), (Some(&az), z), (Some(&ui), rgba),
        ];
        let settings = Settings {
            motion_scale: frames.motion_scale, motion_rect: [1.0; 2],
            previous_motion_scale: frames.motion_scale, previous_motion_rect: [1.0; 2],
            depth_rect: [1.0; 2], previous_depth_rect: [1.0; 2],
            jitter: frames.jitter, previous_jitter: frames.previous_jitter,
            output_size: [width as f32, height as f32],
            fraction: 0.0,
            separate_ui: f32::from(!frames.hud.is_empty()),
            inverted_depth: 0.0,
            history_velocity_valid: f32::from(frames.predicted),
            frame_time_ratio: 1.0,
            flow_radius: frames.flow_radius,
        };
        let scene = Scene { color: &b, state: shader, overlay: Some((&ui, shader, rgba)) };
        let (root, pipeline) = interpolator.legacy_pipeline.as_ref()?;
        let slot = &mut interpolator.slots[0];
        slot.list.reset();
        slot.record(host, root, pipeline, interpolator.increment, &scene, &views, settings, &images);
        slot.list.close();
        host.execute(&[&slot.list]);

        let read = host.new_list().ok()?;
        let mut buffers = Vec::new();
        // SAFETY: the lists are executed in order, so every readback is mapped
        // after the draws that filled it have landed.
        unsafe {
            for output in &outputs {
                read.list.ResourceBarrier(&[transition(output, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                buffers.push(crate::capture::read_back(&host.device, &read.list, output)?);
            }
            read.close();
            host.execute(&[&read]);
            host.device.GetDeviceRemovedReason().ok()?;
        }
        buffers.iter().map(|(buffer, footprint)| {
            let offset = usize::try_from(footprint.Offset).ok()?;
            let pitch = usize::try_from(footprint.Footprint.RowPitch).ok()?;
            let mut mapped = std::ptr::null_mut();
            // SAFETY: our own readback buffer, unmapped before these rows are used.
            unsafe {
                buffer.Map(0, None, Some(&mut mapped)).ok()?;
                let head = mapped.cast::<u8>().add(offset);
                let rows = (0..height as usize)
                    .map(|y| {
                        let row = std::slice::from_raw_parts(head.add(y * pitch), (width * 4) as usize);
                        row.chunks_exact(4).map(|pixel| [pixel[0], pixel[1], pixel[2], pixel[3]]).collect()
                    })
                    .collect::<Vec<Vec<[u8; 4]>>>();
                buffer.Unmap(0, None);
                Some(rows)
            }
        }).collect()
    }

    /// A body three columns wide that steps three columns between the frames,
    /// over a surface that changed colour in the same breath, with the
    /// interface up in the corner: the two shapes a bad interpolator ghosts.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_moving_silhouette_and_the_hud_survive_both_intermediates() {
        let red = [1.0, 0.0, 0.0, 1.0];
        let blue = [0.0, 0.0, 1.0, 1.0];
        let frames = Frames {
            older: vec![(area(2, 0, 5, 1), red), (area(0, 1, 12, 2), red)],
            newer: vec![(area(5, 0, 8, 1), red), (area(0, 1, 12, 2), blue)],
            older_motion: vec![(area(2, 0, 5, 1), [-3.0, 0.0, 0.0, 0.0])],
            newer_motion: vec![(area(5, 0, 8, 1), [-3.0, 0.0, 0.0, 0.0])],
            older_depth: vec![(area(2, 0, 5, 1), [0.2; 4])],
            newer_depth: vec![(area(5, 0, 8, 1), [0.2; 4])],
            hud: vec![(area(0, 0, 1, 1), [0.0, 0.5, 0.0, 0.5])],
            ..Frames::default()
        };
        let Some(pics) = interpolated(&frames) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        for (index, pic) in pics.iter().enumerate() {
            // Two rendered frames put the body at 2..5 and 5..8, so a third of
            // the way and two thirds of the way it covers 3..6 and 4..7. Any
            // other column this red is the body where no frame ever had it.
            let where_red = pic[0].iter().enumerate()
                .filter(|(_, pixel)| **pixel == [255, 0, 0, 255])
                .map(|(x, _)| x)
                .collect::<Vec<_>>();
            assert_eq!(where_red, (3 + index..6 + index).collect::<Vec<_>>(),
                "the body of intermediate {index}");
            // The row below changed colour instead of moving. Whatever the
            // vectors say about its surface, its own past is not this pixel's.
            assert!(pic[1].iter().all(|pixel| *pixel == [0, 0, 255, 255]),
                "intermediate {index} carried an old surface over a changed one");
            assert_eq!(pic[0][0], [0, 128, 0, 255], "the hud of intermediate {index}");
        }
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn all_three_intermediates_move_the_silhouette_and_keep_the_hud() {
        let red = [1.0, 0.0, 0.0, 1.0];
        let frames = Frames {
            older: vec![(area(1, 0, 7, 1), red)],
            newer: vec![(area(5, 0, 11, 1), red)],
            older_motion: vec![(area(1, 0, 7, 1), [-4.0, 0.0, 0.0, 0.0])],
            newer_motion: vec![(area(5, 0, 11, 1), [-4.0, 0.0, 0.0, 0.0])],
            older_depth: vec![(area(1, 0, 7, 1), [0.2; 4])],
            newer_depth: vec![(area(5, 0, 11, 1), [0.2; 4])],
            hud: vec![(area(0, 0, 1, 1), [0.0, 0.5, 0.0, 0.5])],
            ..Frames::default()
        };
        let pics = interpolated_at(&frames, &[0.25, 0.5, 0.75]).expect("D3D12 readback for the 4x presenter");
        assert_eq!(pics.len(), 3);
        for (index, pic) in pics.iter().enumerate() {
            assert_eq!(pic[0][0], [0, 128, 0, 255]);
            for (x, pixel) in pic[0].iter().enumerate().skip(1) {
                let expected = if (2 + index..8 + index).contains(&x) { [255, 0, 0, 255] } else { [0, 0, 0, 255] };
                assert_eq!(*pixel, expected, "intermediate {index}, pixel {x}");
            }
        }
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn an_unproved_older_sample_does_not_flash_across_four_times_phases() {
        let frames = Frames {
            older_fill: [1.0, 0.0, 0.0, 1.0],
            newer_fill: [0.0, 0.0, 1.0, 1.0],
            newer_motion: vec![(area(0, 0, 12, 2), [13.0, 0.0, 0.0, 0.0])],
            predicted: false,
            ..Frames::default()
        };
        let pics = interpolated_at(&frames, &[0.25, 0.5, 0.75]).expect("D3D12 readback for the 4x presenter");
        assert!(pics.iter().flatten().flatten().all(|pixel| *pixel == [0, 0, 255, 255]));
    }

    /// A surface that moves by a whole texel with honest vectors carries its edge
    /// through the texel it is leaving and the one it is entering: a third of the
    /// step in, the edge lies inside a texel, and the intermediate has to show a
    /// part of it. Rounding that to one texel is what made a moving rim arrive a
    /// frame late and then jump. The camera's dither is no substitute for this
    /// property: displacing the picture by it is what moves a still edge, which
    /// the pair test below forbids.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_moving_edge_is_filtered_at_the_place_its_vectors_put_it() {
        let frames = Frames {
            older: vec![(area(6, 0, 12, 2), [1.0; 4])],
            newer: vec![(area(7, 0, 12, 2), [1.0; 4])],
            older_motion: vec![(area(0, 0, 12, 2), [-1.0, 0.0, 0.0, 0.0])],
            newer_motion: vec![(area(0, 0, 12, 2), [-1.0, 0.0, 0.0, 0.0])],
            ..Frames::default()
        };
        let Some(pics) = interpolated(&frames) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        let row = |pic: &[Vec<[u8; 4]>]| pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
        // The boundary sits at six texels plus the fraction of the step, so
        // column 6 is one minus that fraction inside the body: 170 a third along,
        // 85 two thirds. Held to a texel it would answer 0 or 255 in both, which
        // is the jump the vectors exist to take out.
        let wanted = [170, 85];
        for (index, pic) in pics.iter().enumerate() {
            let shown = row(pic);
            for (column, value) in shown.iter().enumerate() {
                let expected = match column {
                    0..=5 => 0,
                    6 => wanted[index],
                    _ => 255,
                };
                assert!(value.abs_diff(expected) <= 3,
                    "intermediate {index} put the moving edge at {value} in column {column}, where the step says {expected}: {shown:?}");
            }
        }
        assert!(i32::from(row(&pics[0])[6]) - i32::from(row(&pics[1])[6]) >= 40,
            "both intermediates put the moving edge in the same place, so the step between them is a jump");
    }

    /// The domain no single pair can show. The title's camera dithers, so two
    /// neighbouring pairs hand the interpolator opposite sub-pixel phases of one
    /// unmoved edge. Nothing in the scene moved, so nothing may move here: an
    /// answer that follows the phase is the whole image sliding a third of a
    /// texel with the dither and back again the next pair, which is a shimmer at
    /// every edge in the game rather than at the few the vectors got wrong.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn the_cameras_dither_phase_does_not_move_an_edge() {
        let half_texel = 0.5 / 12.0;
        let phase = |sign: f32| Frames {
            older: vec![(area(6, 0, 12, 2), [1.0; 4])],
            newer: vec![(area(6, 0, 12, 2), [1.0; 4])],
            jitter: [sign * half_texel, 0.0],
            previous_jitter: [-sign * half_texel, 0.0],
            ..Frames::default()
        };
        let Some(odd) = interpolated(&phase(1.0)) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        let Some(even) = interpolated(&phase(-1.0)) else { return };
        let row = |pic: &[Vec<[u8; 4]>]| pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
        let whole = (0..12).map(|column| u8::from(column >= 6) * 255).collect::<Vec<_>>();
        for (index, pair) in [odd, even].iter().enumerate() {
            for (phase, pic) in pair.iter().enumerate() {
                // The dither belongs between the two pictures, not between the
                // picture and what is shown: a still scene is given back whole.
                assert_eq!(row(pic), whole,
                    "intermediate {phase} of the {} pair moved an edge the frames agree on",
                    ["odd", "even"][index]);
            }
        }
    }

    /// Two ways neighbouring frames can disagree, which a good interpolator has
    /// to answer differently: dither, which is the same surface and wants the
    /// crossfade, and a change of content, which is not and wants only the
    /// frame that is actually being shown. A hard threshold cannot tell them
    /// apart, and either answer taken for the other is a flicker or a ghost.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn dither_blends_and_a_changed_surface_does_not() {
        let still = |older: u32| Frames {
            older_fill: grey(128),
            newer_fill: grey(128),
            older: vec![(area(6, 0, 7, 2), grey(older))],
            ..Frames::default()
        };
        let Some(dither) = interpolated(&still(136)) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        for (index, pic) in dither.iter().enumerate() {
            // Eight units of dither is inside the band the shader allows a
            // surface, so the pixel crosses from the frame before to the one
            // after instead of jumping between them.
            let value = u32::from(pic[0][6][0]);
            assert!(value > 128 && value < 136, "intermediate {index} dropped the dither: {value}");
            assert_eq!(pic[0][5], [128, 128, 128, 255], "intermediate {index} bled a neighbour");
        }
        assert!(u32::from(dither[0][0][6][0]) > u32::from(dither[1][0][6][0]),
            "the earlier image of a crossing surface is the one that leans back further");

        let Some(changed) = interpolated(&still(208)) else { return };
        for (index, pic) in changed.iter().enumerate() {
            assert_eq!(pic[0][6], [128, 128, 128, 255],
                "intermediate {index} dragged a surface the newer frame replaced");
        }
    }

    /// A neighbour's shift is the only answer a pixel has when its own vectors
    /// do not close on themselves, which is most of what a game moves. Taking it
    /// whole-texel made those pixels hold the frame they came from and then drop
    /// the one they are going to, one step apart: the rim of a moving silhouette
    /// flickering between two places it never was. A borrowed shift has to be
    /// filtered where it falls, and it has to be worth less than the pixel's own
    /// vectors, or a bright neighbour stands in for a surface that stayed put.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_borrowed_shift_lands_where_the_surface_actually_is() {
        // One field that will not close on itself: -0.4 texels left of the body
        // and -1.4 through it, so the pixel's own vectors are refused and the
        // answer has to be borrowed.
        let noisy = Frames {
            older: vec![(area(4, 0, 8, 2), grey(220))],
            newer: vec![(area(5, 0, 9, 2), grey(220))],
            older_motion: vec![(area(4, 0, 6, 2), [-0.4, 0.0, 0.0, 0.0]), (area(6, 0, 9, 2), [-1.4, 0.0, 0.0, 0.0])],
            newer_motion: vec![(area(5, 0, 7, 2), [-0.4, 0.0, 0.0, 0.0]), (area(7, 0, 9, 2), [-1.4, 0.0, 0.0, 0.0])],
            ..Frames::default()
        };
        let Some(pics) = interpolated(&noisy) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        // A body one texel wide of a step, a third and two thirds of the way
        // along it: the edge lies inside a texel, so a whole amount of it
        // belongs to the column behind and the rest to the one in front.
        let covered = |fraction: f64, leading| -> u32 {
            let part = if leading { 1.0 - fraction } else { fraction };
            (part * 220.0).round() as u32
        };
        for (index, pic) in pics.iter().enumerate() {
            let fraction = f64::from(index as u32 + 1) / 3.0;
            for (column, row) in pic.iter().enumerate() {
                let (left, right) = (u32::from(row[4][0]), u32::from(row[8][0]));
                let (was, is) = (covered(fraction, true), covered(fraction, false));
                assert!(left.abs_diff(was) <= 12,
                    "intermediate {index} row {column} holds the silhouette at a texel of its step: the trailing edge is {left}, the body a third along wants {was}");
                assert!(right.abs_diff(is) <= 12,
                    "intermediate {index} row {column} drops the silhouette a frame early: the leading edge is {right}, {fraction:.2} of the step wants {is}");
            }
        }
        // The two images are different phases of one edge, which is what
        // standing on a texel cannot give: held whole, both would answer the
        // same and the rim would jump between the rendered frames.
        let gap = i32::from(pics[0][0][4][0]) - i32::from(pics[1][0][4][0]);
        assert!(gap >= 40, "both intermediates fell on the same side of the borrowed edge: {gap}");
    }

    /// The case a colour threshold cannot tell from dither: the newer frame
    /// replaced a surface from a texel boundary onward, and the picture search
    /// reads a whole texel over, so one of the borrow's ends lands *between* the
    /// replaced column and the quiet one beside it. A quarter of a bright change
    /// is three units, which is what dither costs, and the texel the sample
    /// names is on the quiet side, so the texel test passes it too. Only one end
    /// reaching across a boundary says an edge was dragged where the newer frame
    /// has none; the rim test above is the mirror of it, an edge that moves
    /// reaching across at both ends at once.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_surface_the_newer_frame_replaced_is_not_carried_over_it() {
        let frames = Frames {
            older_fill: grey(128),
            newer_fill: grey(128),
            older: vec![(area(6, 0, 12, 2), grey(208))],
            ..Frames::default()
        };
        let Some(pics) = interpolated(&frames) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        for (index, pic) in pics.iter().enumerate() {
            let shown = pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
            // Half the picture was replaced and the vectors never say so. The
            // boundary column is the hard one: the quiet columns beside it are
            // only reached by a borrow that lands partly inside the change.
            assert_eq!(shown, vec![128; 12], "intermediate {index} carried the replaced surface over it: {shown:?}");
        }
    }

    /// A surface that moves faster than one texel per frame leaves columns the
    /// motion vectors never reach: the vector field belongs to the surface where
    /// the pixel was, not to the one it uncovers. Only a neighbour's vector
    /// carries the silhouette across, and without it the edge holds still and
    /// then jumps, which is the flicker at the rim of a moving object.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_neighbour_vector_finishes_a_silhouette_the_vectors_miss() {
        let red = [1.0, 0.0, 0.0, 1.0];
        let blue = [0.0, 0.0, 1.0, 1.0];
        let base = Frames {
            older: vec![(area(2, 0, 5, 1), red), (area(0, 1, 12, 2), red)],
            newer: vec![(area(5, 0, 8, 1), red), (area(0, 1, 12, 2), blue)],
            newer_motion: vec![(area(5, 0, 8, 1), [-3.0, 0.0, 0.0, 0.0])],
            older_depth: vec![(area(2, 0, 5, 1), [0.2; 4])],
            newer_depth: vec![(area(5, 0, 8, 1), [0.2; 4])],
            predicted: false,
            ..Frames::default()
        };
        let Some(searched) = interpolated(&Frames { flow_radius: 2.0, ..base.clone() }) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        let Some(vectors_only) = interpolated(&Frames { flow_radius: 0.0, ..base }) else { return };
        // Column 4 is body in the older frame and background in the newer one,
        // and its own texel holds no vector: only column 5's does.
        for (x, (borrowed, own)) in searched[0][0].iter().zip(&vectors_only[0][0]).enumerate() {
            if x == 4 {
                assert_eq!(*borrowed, [255, 0, 0, 255], "the silhouette stopped at the vectors that reached it");
                assert_eq!(*own, [0, 0, 0, 255], "the search moved an edge no vector claimed");
            } else {
                assert_eq!(borrowed, own, "column {x} changed for a reason besides the search");
            }
        }
        for (index, pic) in searched.iter().enumerate() {
            assert!(pic[1].iter().all(|pixel| *pixel == [0, 0, 255, 255]),
                "intermediate {index} blended a surface the newer frame replaced");
        }
    }

    /// A pair only the camera moved. Nothing in the scene went anywhere, so the
    /// two pictures are one thing seen from two sub-pixel phases, and what is
    /// shown between them has to be that thing whole: at the newer picture's own
    /// phase, and with all of its contrast. A phase that followed the dither
    /// would slide with it and back again on the next pair, and a mixture of the
    /// two phases is a wider filter than either picture went through, which is a
    /// wall's dither and a shadow's grain going flat two frames out of three.
    /// This is the case the harness could not draw before `Frames::source_size`:
    /// at the size of the output there is no such thing as half a texel, so a
    /// test that moved the phase in the settings alone was asking about a pair of
    /// frames no camera can make.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_pair_only_the_camera_moved_shows_the_scene_whole() {
        // Twelve source columns to an output texel, so a third of a texel is a
        // whole number of source columns and every phase below can be drawn.
        let step = 12i32;
        let source = [12 * step as u32, 2 * step as u32];
        let dither = |shift: i32| -> Vec<(RECT, [f32; 4])> {
            (0..12 * step)
                .map(|at| {
                    let column = (at - shift).rem_euclid(2 * step) / step;
                    (area(at, 0, at + 1, 2 * step), grey(if column == 0 { 120 } else { 136 }))
                })
                .collect()
        };
        let run = |older: Vec<(RECT, [f32; 4])>, newer: Vec<(RECT, [f32; 4])>, apart: f32| {
            interpolated(&Frames {
                source_size: source,
                older_fill: grey(120),
                newer_fill: grey(120),
                older,
                newer,
                jitter: [-apart / 12.0, 0.0],
                predicted: false,
                ..Frames::default()
            })
        };
        let row = |pic: &[Vec<[u8; 4]>]| pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
        // What whole is: the same picture twice, so there is nothing between
        // them to interpolate and the answer is the scene itself.
        let Some(whole) = run(dither(0), dither(0), 0.0) else {
            eprintln!("skipping the interpolation readback: no D3D12 device");
            return;
        };
        let wanted = row(&whole[0]);
        // How far apart the camera left the two pictures, in twelfths of a
        // texel. Each is a phase the older picture can actually be drawn at.
        for apart in [3, 6, 9] {
            let Some(pair) = run(dither(apart), dither(0), apart as f32 / step as f32) else { return };
            for (index, pic) in pair.iter().enumerate() {
                assert_eq!(row(pic), wanted,
                    "image {index} of a pair the camera moved {apart} twelfths of a texel is not the scene whole");
            }
        }
    }

    /// The pair a game actually makes: something in the scene moved *and* the
    /// camera dithered between the two pictures. What is shown has to be the
    /// scene at the place the motion puts it, drawn at the phase the newer
    /// picture has — the step belongs to the surface and the dither to the
    /// camera, and a position that carried both would slide with the dither and
    /// back again on the next pair. Both of those are pictures this harness can
    /// draw, so the answer is compared against a drawing instead of an argument.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_moving_surface_under_a_dithering_camera_lands_between_the_two() {
        // Twelve source columns to an output texel, so the third of a texel the
        // surface travels between two images is a whole number of them.
        let step = 12i32;
        let span = 12 * step;
        let source = [span as u32, 2 * step as u32];
        // Dark to the left of `at` and light from it on: one edge, whose place in
        // the picture is the whole of what is being measured.
        let edge = |at: i32| vec![(area(at, 0, span, 2 * step), [1.0; 4])];
        let field = |per_frame: f32| vec![(area(0, 0, 12, 2), [per_frame, 0.0, 0.0, 0.0])];
        let run = |older: i32, newer: i32, apart: f32, moves: Option<f32>| {
            interpolated(&Frames {
                source_size: source,
                older: edge(older),
                newer: edge(newer),
                older_motion: moves.map(field).unwrap_or_default(),
                newer_motion: moves.map(field).unwrap_or_default(),
                jitter: [-apart / 12.0, 0.0],
                predicted: false,
                ..Frames::default()
            })
        };
        let row = |pic: &[Vec<[u8; 4]>]| pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
        // A whole output texel a frame, and half of one. The half is the case
        // that matters: it sits just above the band under which a surface counts
        // as standing still, so it is where a rule meant for a still scene would
        // show up taking a step that really happened — and two images that agree
        // are not an interpolation, they are the newer picture held twice.
        for (per_frame, reach, stride) in [(-1.0f32, 12i32, 4i32), (-0.5, 6, 2)] {
            for apart in [3, 6, 9] {
                let Some(pair) =
                    run(60 + apart, 60 + reach, apart as f32 / step as f32, Some(per_frame))
                else {
                    eprintln!("skipping the interpolation readback: no D3D12 device");
                    return;
                };
                for (index, pic) in pair.iter().enumerate() {
                    // That far along the surface's own step, drawn with no dither
                    // at all: the phase of what is shown is the newer picture's,
                    // because the camera's is not the surface's.
                    let at = 60 + reach - stride * (2 - index as i32);
                    let Some(truth) = run(at, at, 0.0, None) else { return };
                    assert_eq!(row(pic), row(&truth[index]),
                        "image {index} of a surface stepping {reach} twelfths of a texel a frame under a camera \
                         {apart} twelfths apart is not the scene at {at}, which is where its own motion puts it");
                }
            }
        }
        // And the two images of a pair have to be two places, which is the same
        // fact from the other side: a still scene is allowed to hold one picture,
        // a moving one is not. At a whole texel a frame — at half of one the two
        // places are a sixth of a texel apart, which is below what any read at
        // the size of the output can tell, so there would be nothing to assert.
        let Some(pair) = run(60 + 3, 72, 3.0 / step as f32, Some(-1.0)) else { return };
        assert_ne!(row(&pair[0]), row(&pair[1]),
            "both images of a moving pair landed in the same place, so the step is shown once and held twice");
    }

    /// A scene that stands still under a camera that dithers. Both pictures are
    /// drawn at the size of the output and each one is the whole of the scene its
    /// own footprint covered, which is what the title hands over: a fine pattern
    /// keeps its contrast at one phase and loses it at another, so the two
    /// pictures of a pair are two different low-passes of one scene. Nothing in
    /// the scene moved, so there is no motion to place and what is shown has to
    /// be the newer picture whole — mixing in the blurrier one is a wider filter
    /// than either went through, and it costs a different amount of contrast in
    /// each image of the pair, which is a wall's dither and a shadow's grain
    /// breathing at the generator's rate.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_still_scene_under_a_dithering_camera_keeps_its_contrast() {
        // The scene, twelve times finer than the output, in stripes one output
        // texel wide: the scale a wall's dither and a shadow's grain live at.
        let sub = 12i32;
        let scene = |at: i32| if (at / sub).rem_euclid(2) == 0 { 120u32 } else { 136 };
        // What the title renders with its footprint `phase` twelfths of a texel
        // back: the picture's content stands that much further to the right,
        // which is the same convention the other phase tests use, and so the one
        // the sign of `jitter` below is written against. Every column is flat,
        // because that is what a render of it is, and the twelfths divide exactly.
        let frame = |phase: i32| -> Vec<(RECT, [f32; 4])> {
            (0..12)
                .map(|column| {
                    let start = column * sub - phase;
                    let sum: u32 = (0..sub).map(|at| scene(start + at)).sum();
                    (area(column, 0, column + 1, 2), grey(sum / sub as u32))
                })
                .collect()
        };
        let row = |pic: &[Vec<[u8; 4]>]| pic[0].iter().map(|pixel| pixel[0]).collect::<Vec<_>>();
        // The newer picture, straight off the scene: at this phase every column
        // is one whole stripe, so no averaging is left to do.
        let wanted = (0..12).map(|column| scene(column * sub) as u8).collect::<Vec<_>>();
        // With and without the older frame's vectors seeding the search. A run
        // has a history, so it takes the second path, and a fix that only holds
        // on the first one is a fix that is not in the game.
        for predicted in [false, true] {
            for apart in [3i32, 6, 9] {
                let Some(pair) = interpolated(&Frames {
                    older: frame(apart),
                    newer: frame(0),
                    jitter: [-apart as f32 / 144.0, 0.0],
                    previous_jitter: [apart as f32 / 144.0, 0.0],
                    predicted,
                    ..Frames::default()
                }) else {
                    eprintln!("skipping the interpolation readback: no D3D12 device");
                    return;
                };
                for (index, pic) in pair.iter().enumerate() {
                    assert_eq!(row(pic), wanted,
                        "image {index} of a still scene the camera left {apart} twelfths of a texel apart \
                         flattened what the newer picture holds whole (history vectors on: {predicted})");
                }
            }
        }
    }

    #[test]
    fn compiles_interpolator_on_d3d12() {
        if let Some(host) = super::super::host() {
            Interpolator::new(host, DXGI_FORMAT_R8G8B8A8_UNORM).expect("interpolation pipeline");
        }
    }
}
