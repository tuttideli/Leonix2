//! Runs the AMD analytical batch provider on the graphics queue. The display
//! worker owns pacing and receives only completed, HUD-composited images.

use super::*;
use crate::compose::{Composer, view};
use crate::framegen::{Inputs, MOTION_DEPTH_FLAGS, batch::Batch};
use windows::Win32::Foundation::HANDLE;

const SLOTS: usize = 2;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8G8B8A8_UNORM;
const COMMON: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_COMMON;
const COMPUTE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
const PIXEL: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

struct RecordSlot {
    commands: HostList,
    fence: u64,
}

pub(super) struct Presenter {
    size: [u32; 2],
    format_flags: u32,
    generator: Batch,
    source: ID3D12Resource,
    intermediate: [ID3D12Resource; 3],
    plane: Composer,
    composite: Composer,
    slots: [RecordSlot; SLOTS],
    gpu_fence: ID3D12Fence,
    last_submission: u64,
    last_frame: Option<(u64, [u32; 2])>,
    logged: bool,
}

// SAFETY: the owning presenter serializes calls and D3D12 resources are free-threaded.
unsafe impl Send for Presenter {}

fn surface(
    host: &Host,
    [width, height]: [u32; 2],
    flags: D3D12_RESOURCE_FLAGS,
) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: FORMAT,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Flags: flags,
        ..Default::default()
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut resource = None;
    // SAFETY: valid description and a live device.
    unsafe {
        host.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            COMMON,
            None,
            &mut resource,
        )?
    };
    resource.ok_or_else(windows::core::Error::empty)
}

impl Presenter {
    pub(super) fn new(host: &Host, size: [u32; 2], input: &Inputs) -> windows::core::Result<Self> {
        let slot = || -> windows::core::Result<RecordSlot> {
            let commands = host.new_list()?;
            commands.close();
            Ok(RecordSlot { commands, fence: 0 })
        };
        let output = || surface(host, size, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let mut this = Self {
            size,
            format_flags: input.frame.flags & MOTION_DEPTH_FLAGS,
            generator: Batch::new(&host.device, size, &input.frame).map_err(|code| {
                tracing::warn!(
                    code,
                    ?size,
                    "FidelityFX 4x could not create its analytical context"
                );
                windows::core::Error::empty()
            })?,
            source: surface(host, size, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)?,
            intermediate: [output()?, output()?, output()?],
            plane: Composer::single_plane(host, FORMAT)?,
            composite: Composer::new(host, FORMAT)?,
            slots: [slot()?, slot()?],
            gpu_fence: host.fence.clone(),
            last_submission: 0,
            last_frame: None,
            logged: false,
        };
        this.invalidate();
        Ok(this)
    }

    pub(super) fn matches(&self, size: [u32; 2], input: &Inputs) -> bool {
        self.size == size && self.format_flags == (input.frame.flags & MOTION_DEPTH_FLAGS)
    }

    pub(super) fn invalidate(&mut self) {
        self.last_frame = None;
    }

    pub(super) fn record(
        &mut self,
        host: &Host,
        output: &display::Output,
        scene: &Scene<'_>,
        input: &Inputs,
        frame: u64,
        wanted: usize,
    ) -> windows::core::Result<usize> {
        let previous = self.last_frame.take();
        let [width, height] = self.size;
        let size = (width, height);
        if !input
            .frame
            .render
            .into_iter()
            .zip(self.size)
            .all(|(render, display)| (1..=display).contains(&render))
        {
            return Ok(0);
        }
        // SAFETY: the fence and the color resource are live.
        let (finished, desc) =
            unsafe { (self.gpu_fence.GetCompletedValue(), scene.color.GetDesc()) };
        let Some((slot_index, slot)) = self
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, slot)| slot.fence <= finished)
        else {
            return Ok(0);
        };
        let Some(color_format) = view(&desc) else {
            return Ok(0);
        };
        let reset = input.frame.reset
            || !previous.is_some_and(|(last, render)| {
                last.wrapping_add(1) == frame && render == input.frame.render
            });
        let generated = if reset { 0 } else { wanted };
        let count = generated.max(1);
        let commands = &slot.commands;
        commands.reset();
        commands.keep(scene.color);
        let list = &commands.list;
        let direct = desc.Format == FORMAT
            && desc.Width == u64::from(width)
            && desc.Height == height
            && desc.MipLevels == 1;
        let color = if direct { scene.color } else { &self.source };
        let own_color_state = if direct { scene.state } else { COMMON };

        let result = {
            if !direct {
                let pre = [
                    (scene.color, scene.state, PIXEL),
                    (color, COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET),
                ];
                barriers(list, &pre);
                let result = self.plane.record(
                    host,
                    slot_index,
                    list,
                    [(scene.color, color_format); 2],
                    color,
                    size,
                );
                barriers(
                    list,
                    &[
                        (scene.color, PIXEL, scene.state),
                        (color, D3D12_RESOURCE_STATE_RENDER_TARGET, COMMON),
                    ],
                );
                if let Err(error) = result {
                    commands.close();
                    return Err(error);
                }
            }
            barriers(list, &[(color, own_color_state, COMPUTE)]);
            let result = self.generator.record(
                commands,
                input,
                color,
                self.intermediate.each_ref(),
                count,
                reset,
            );
            barriers(list, &[(color, COMPUTE, own_color_state)]);
            result
        };
        if let Err(code) = result {
            commands.close();
            tracing::warn!(code, frame, "FidelityFX 4x recording failed");
            return Err(windows::core::Error::empty());
        }

        // SAFETY: the provider restores external UAV output resources to COMMON.
        let composition = unsafe {
            if let Some((overlay, state, format)) = scene.overlay {
                commands.keep(overlay);
                barriers(list, &[(overlay, state, PIXEL)]);
                let mut composition = Ok(());
                for (index, image) in self.intermediate.iter().take(generated).enumerate() {
                    let dest = output.image(index);
                    commands.keep(dest);
                    barriers(
                        list,
                        &[
                            (image, COMMON, PIXEL),
                            (dest, COMMON, D3D12_RESOURCE_STATE_RENDER_TARGET),
                        ],
                    );
                    let result = self.composite.record(
                        host,
                        slot_index * 3 + index,
                        list,
                        [(image, FORMAT), (overlay, format)],
                        dest,
                        size,
                    );
                    barriers(
                        list,
                        &[
                            (image, PIXEL, COMMON),
                            (dest, D3D12_RESOURCE_STATE_RENDER_TARGET, COMMON),
                        ],
                    );
                    composition = composition.and(result);
                }
                barriers(list, &[(overlay, PIXEL, state)]);
                composition
            } else {
                for (index, image) in self.intermediate.iter().take(generated).enumerate() {
                    let dest = output.image(index);
                    commands.keep(dest);
                    let src = D3D12_RESOURCE_STATE_COPY_SOURCE;
                    let dst = D3D12_RESOURCE_STATE_COPY_DEST;
                    barriers(list, &[(image, COMMON, src), (dest, COMMON, dst)]);
                    list.CopyResource(dest, image);
                    barriers(list, &[(image, src, COMMON), (dest, dst, COMMON)]);
                }
                Ok(())
            }
        };
        commands.close();
        let (_, fence) = host.execute_own_fence(commands);
        slot.fence = fence;
        self.last_submission = self.last_submission.max(fence);
        if fence == 0 {
            return Ok(0);
        }
        self.last_frame = Some((frame, input.frame.render));
        composition?;
        if !self.logged && generated == 3 {
            self.logged = true;
            tracing::info!(frame, generated, phases = ?[0.25, 0.5, 0.75], "FidelityFX analytical 4x recorded");
        }
        Ok(generated)
    }
}

fn barriers(
    list: &ID3D12GraphicsCommandList,
    states: &[(
        &ID3D12Resource,
        D3D12_RESOURCE_STATES,
        D3D12_RESOURCE_STATES,
    )],
) {
    let transitions: Vec<_> = states
        .iter()
        .filter(|(_, before, after)| before != after)
        .map(|(resource, before, after)| transition(resource, *before, *after))
        .collect();
    if !transitions.is_empty() {
        // SAFETY: the list is open and the caller supplies the actual states in submission order.
        unsafe { list.ResourceBarrier(&transitions) };
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // SAFETY: a null event waits synchronously. The context and scratch
        // textures remain owned here while the renderer finishes its uses.
        unsafe {
            let done = self.gpu_fence.GetCompletedValue();
            if self.last_submission > done {
                let _ = self
                    .gpu_fence
                    .SetEventOnCompletion(self.last_submission, HANDLE::default());
            }
        }
    }
}
