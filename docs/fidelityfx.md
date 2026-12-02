# FidelityFX experiment

`scripts/play.ps1` defaults to FidelityFX upscaling and frame generation
in the borderless Full HD Series S profile when AMD-signed SDK 2.4 DX12
DLLs are available. Set `-FidelityFxDir` to the SDK's `signedbin` folder
or set `VICTORY_FFX_DIR` before running the launcher.
`-Upscaler auto` is the default: the SDK selects the newest provider supported
by the signed DLLs and host GPU. The runtime logs the provider selected for the
upscale context. Use `-Upscaler fsr3` or `-Upscaler fsr4` only for a controlled
comparison; an explicitly requested provider that is unavailable returns an
error instead of silently switching.
`-NoFrameGeneration` keeps upscaling active. `-Native` restores the
original path. `-Fullscreen` uses exclusive presentation with
interpolation disabled. Shader warm-up is enabled by default. The speed profile
is chosen by `-Native`/`-Safe` and not by `-ConsoleProfile`: a Series X run gets
the same levers and frame generator. The console profile changes the reported
memory and device type.

With the standalone DLL installed, the default paced 4x path uses AMD's
analytical generator. Set `-More @{VICTORY_FRAMEGEN_MULTIPLIER='2'}` for the
signed AMD swapchain or `'3'` for the original experimental interpolator.
Every image gets a whole refresh of the panel, and the refreshes an interval has
are spread over its images rather than used one after the other at its start,
which is what left the rendered frame holding the panel while the next one was
already due.
`VICTORY_FG_MV=1` reads the title's motion vectors the other way around.

The title renders 1280x720 into a 1920x1080 frame (its own upscale request, seen
in `ffx: upscale context on the host GPU`), and `graphics/fsrQuality=0` is the
least-upscaled stop its menu has: there is no one-to-one stop to ask for, so the
picture every profile shows is an enlargement of a smaller render. The generated
frames are placed in that same enlarged space, which is why a run that wants the
cleanest possible motion is better served by whatever frame rate the card can
really reach (`scripts/set-quality-graphics.ps1 -FrameCap`) than by a lower
cap: the interval between two rendered frames is the distance a generated frame
has to guess across.

With AMD FidelityFX SDK 2.4, FSR Upscaling 4.1.2 supports Radeon RX 7000 GPUs
including the RX 7600, subject to its DirectX 12 and shader-model requirements.
FSR Frame Generation 4.0.2 is RX 9000-only; the SDK uses analytical FSR Frame
Generation 3.1.6 on the RX 7600. These are separate capabilities, and the log
must be used to confirm the provider actually loaded. See the [AMD FSR SDK
requirements](https://gpuopen.com/amd-fsr-sdk/).

The local `_play-fidelityfx.ps1` profile also supports
`-FrameGeneration:$false` for native frame-rate comparisons.

The upscaler bridge and RGB9E5 conversion come from
[PastiiJay/klbf-lab at 0a8c5777](https://github.com/PastiiJay/klbf-lab/tree/0a8c5777fbbcab6409c142b0bc1ad7081212fac4).
The frame generation proxy and submission-ordered input handling are
adapted from [AwkGrep256's VIctory PR #1917](https://github.com/Marvisak/VIctory/pull/1917).
Separate UI registration follows [PastiiJay's klbf-amd experiment](https://github.com/PastiiJay/klbf-lab-beta/tree/klbf-amd).
The port retains the upstream GPL-3.0-or-later terms. AMD SDK DLLs are
external dependencies distributed under AMD's SDK terms.

For comparisons, keep the save, route, output resolution and game
settings constant. The host frame meter counts application frames.
The FidelityFX log reports application frames supplied to frame generation and
successful interpolation callback output. These counts describe the inputs and
outputs of the generator. Use presentation tracing to measure the rate of
display changes over the same interval. CPU time in Present measures API
blocking. Use a dedicated latency capture for input-to-display latency.

The paced 4x profile uses a separate build of the AMD FidelityFX SDK 2.4.0
analytical Frame Generation 3.1.6 provider. It computes optical flow once per
rendered pair, reconstructs the three phases from that pair, and composites
the HUD in the presenter. The bundled AMD 2x path remains available with
`VICTORY_FRAMEGEN_MULTIPLIER=2`.

To build the 4x provider, extract the public FidelityFX SDK v2.4.0 and run:

```powershell
.\scripts\fidelityfx\build-batch.ps1 -SdkRoot 'D:\SDKs\FidelityFX-SDK-2.4.0'
```

The build uses Python 3, Git, CMake, and Visual Studio 2022 with the C++ tools.
Pass `-Dxc` or `-CMake` to select an explicit executable.
It tests the three D3D12 output surfaces before installing a separate DLL in
`%LOCALAPPDATA%\victory`. The patches retain AMD's original MIT notices in the
SDK source. The default falls back to the signed AMD 2x provider when the
batch DLL cannot load.


## Experimental AMD analytical 4x

The 4x path is a separate experimental provider. It builds three analytical interpolation phases (25%, 50%, 75%) from the FidelityFX SDK 2.4.0 FSR 3 frame-interpolation source. It does not change the upscaler: on an RX 7600 the SDK may still select its supported FSR 4 upscaler while frame generation uses the SDK's 3.x provider.

Build the provider from the public SDK source with the Windows SDK (DXC), Python 3, CMake, and Visual Studio 2022 C++ Build Tools:

```powershell
$sdk = 'C:\Users\Admin\Desktop\FidelityFX-SDK-2.4.0\FidelityFX-SDK-2.4.0'
.\scripts\fidelityfx\build-batch.ps1 -SdkRoot $sdk
cargo build --locked --profile diag --features diagnostics -p victory --target-dir target/fg-visual
```

The provider is installed as `%LOCALAPPDATA%\victory\victory_fidelityfx_batch_dx12.dll`. The performance launcher requests multiplier 4 and prefers the `target\fg-visual\diag\victory.exe` build. If the provider is missing or cannot initialize, the runtime can use the normal signed AMD FidelityFX swap-chain path instead. Use `-PrepareOnly` to confirm which binary and provider file will be used before launching.

The 4x provider is experimental and was measured on one RX 6600 system. Validate visual artifacts, frame pacing, native FPS, memory use, and stability on each target GPU before treating it as the normal profile.
