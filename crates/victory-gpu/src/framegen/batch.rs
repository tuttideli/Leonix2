use super::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::PCWSTR;

const DLL: &str = "victory_fidelityfx_batch_dx12.dll";
const DISPATCH: u64 = 0x20003;
const NO_SWAPCHAIN_NOTIFY: u32 = 1 << 3;
const COMMON: u32 = 1;
const UAV_USAGE: u32 = 1 << 1;

#[repr(C)]
struct Dispatch {
    header: Header,
    list: *mut c_void,
    color: Resource,
    output: [Resource; 4],
    count: u32,
    reset: bool,
    transfer: u32,
    luminance: [f32; 2],
    rect: [i32; 4],
    id: u64,
}

const _: () = {
    assert!(std::mem::offset_of!(Dispatch, reset) == 268);
    assert!(std::mem::offset_of!(Dispatch, rect) == 284);
    assert!(std::mem::offset_of!(Dispatch, id) == 304);
    assert!(size_of::<Dispatch>() == 312);
};

type RawExport = unsafe extern "system" fn() -> isize;
type BatchAbi = unsafe extern "C" fn() -> u32;
type BatchCreate = unsafe extern "C" fn(*mut *mut c_void, *mut Header) -> u32;
type BatchDestroy = unsafe extern "C" fn(*mut *mut c_void) -> u32;

struct Exports {
    create: BatchCreate,
    destroy: BatchDestroy,
    configure: CallFn,
    dispatch: CallFn,
}

fn api() -> Result<&'static Exports, &'static str> {
    static EXPORTS: OnceLock<Result<Exports, &'static str>> = OnceLock::new();
    EXPORTS
        .get_or_init(|| {
            use std::os::windows::ffi::OsStrExt;
            let root = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?;
            let path = std::env::var_os("VICTORY_FFX_BATCH_DLL").map_or_else(
                || Path::new(&root).join("victory").join(DLL),
                std::path::PathBuf::from,
            );
            let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: the absolute path is NUL-terminated and the DLL stays loaded for the run.
            unsafe {
                let library = LoadLibraryW(PCWSTR(wide.as_ptr()))
                    .map_err(|_| "AMD batch provider DLL unavailable")?;
                let export = |name| {
                    GetProcAddress(library, name).ok_or("AMD batch provider export unavailable")
                };
                use windows::core::s;
                let abi =
                    std::mem::transmute::<RawExport, BatchAbi>(export(s!("victoryFfxBatchAbi"))?);
                if abi() != 1 {
                    return Err("AMD batch provider ABI mismatch");
                }
                Ok(Exports {
                    create: std::mem::transmute::<RawExport, BatchCreate>(export(s!(
                        "victoryFfxCreate"
                    ))?),
                    destroy: std::mem::transmute::<RawExport, BatchDestroy>(export(s!(
                        "victoryFfxDestroy"
                    ))?),
                    configure: std::mem::transmute::<RawExport, CallFn>(export(s!(
                        "victoryFfxConfigure"
                    ))?),
                    dispatch: std::mem::transmute::<RawExport, CallFn>(export(s!(
                        "victoryFfxDispatch"
                    ))?),
                })
            }
        })
        .as_ref()
        .map_err(|reason| *reason)
}

pub(crate) fn available() -> bool {
    api()
        .inspect_err(|reason| tracing::warn!(%reason, "FidelityFX 4x unavailable"))
        .is_ok()
}

pub(crate) struct Batch {
    api: &'static Exports,
    context: *mut c_void,
    next_id: u64,
    size: [u32; 2],
}

impl Batch {
    pub(crate) fn new(
        device: &ID3D12Device,
        size: [u32; 2],
        input: &FrameInputs,
    ) -> Result<Self, u32> {
        let api = api().map_err(|_| 4u32)?;
        let mut backend = BackendDx12 {
            header: header(BACKEND_DX12),
            device: device.as_raw(),
        };
        let mut desc = Create {
            header: Header {
                kind: CREATE,
                next: &mut backend.header,
            },
            flags: input.flags & MOTION_DEPTH_FLAGS,
            display: size,
            max_render: size,
            format: RGBA8_UNORM,
        };
        let mut context = null_mut();
        // SAFETY: the descriptor chain and context slot are live.
        let code = unsafe { (api.create)(&mut context, &mut desc.header) };
        if code != OK || context.is_null() {
            return Err(code.max(1));
        }
        Ok(Self {
            api,
            context,
            next_id: 0,
            size,
        })
    }

    pub(crate) fn record(
        &mut self,
        list: &HostList,
        input: &Inputs,
        color: &ID3D12Resource,
        outputs: [&ID3D12Resource; 3],
        count: usize,
        reset: bool,
    ) -> Result<(), u32> {
        let id = self.next_id;
        let size = self.size;
        let rect = [0, 0, size[0] as i32, size[1] as i32];
        let empty = Resource {
            resource: null_mut(),
            description: [0; 8],
            state: 0,
        };
        let mut configure = Configure {
            header: header(CONFIGURE),
            swapchain: null_mut(),
            present_callback: null(),
            present_user: null_mut(),
            generate_callback: None,
            generate_user: null_mut(),
            enabled: true,
            allow_async: false,
            hudless: empty,
            flags: NO_SWAPCHAIN_NOTIFY,
            only_generated: false,
            rect,
            id,
        };
        let reset = reset || id == 0;
        let mut prepare = Prepare {
            header: header(PREPARE),
            id,
            flags: 0,
            list: list.list.as_raw(),
            render: input.frame.render,
            jitter: input.frame.jitter,
            scale: input.frame.motion_scale,
            time_ms: input.frame.frame_time_ms,
            reset,
            camera: input.frame.camera,
            depth: read(list, &input.depth, input.frame.depth_desc),
            motion: read(list, &input.motion, input.frame.motion_desc),
            camera_position: [0.0; 3],
            camera_up: [0.0, 1.0, 0.0],
            camera_right: [1.0, 0.0, 0.0],
            camera_forward: [0.0, 0.0, 1.0],
        };
        list.keep(&input.depth.texture);
        list.keep(&input.motion.texture);
        list.keep(color);
        let surface = |resource: &ID3D12Resource, usage, state| Resource {
            resource: resource.as_raw(),
            description: [2, RGBA8_UNORM, size[0], size[1], 1, 1, 0, usage],
            state,
        };
        let mut output = [empty; 4];
        for (index, resource) in outputs.into_iter().take(count).enumerate() {
            output[index] = surface(resource, UAV_USAGE, COMMON);
            list.keep(resource);
        }
        let mut dispatch = Dispatch {
            header: header(DISPATCH),
            list: list.list.as_raw(),
            color: surface(color, 0, FFX_COMPUTE_READ),
            output,
            count: count as u32,
            reset,
            transfer: 0, // sRGB
            luminance: [0.0, 100.0],
            rect,
            id,
        };
        // SAFETY: the context is presenter-owned and all descriptors, textures
        // and the open command list are kept live by the caller through execution.
        unsafe {
            let code = (self.api.configure)(&mut self.context, &mut configure.header);
            if code != OK {
                return Err(code);
            }
            let code = (self.api.dispatch)(&mut self.context, &mut prepare.header);
            if code != OK {
                return Err(code);
            }
            let code = (self.api.dispatch)(&mut self.context, &mut dispatch.header);
            if code != OK {
                return Err(code);
            }
        }
        self.next_id += 1;
        Ok(())
    }
}

// SAFETY: access is serialized by the host presenter.
unsafe impl Send for Batch {}

impl Drop for Batch {
    fn drop(&mut self) {
        // SAFETY: the owning presenter drains the render queue before releasing us.
        unsafe { (self.api.destroy)(&mut self.context) };
    }
}
