# Leonix performance notes: Ryzen 5 5600X and RX 7600

This note separates changes supported by the code and AMD SDK from performance
results that still need a capture on the target PC. No FPS increase is claimed
without an A/B run on that hardware.

## Current runtime changes

The landing worker pool now accepts `VICTORY_LAND_THREADS=auto`. It chooses
roughly one worker per four logical processors, clamped to 1–6. The Ryzen 5
5600X exposes 12 logical processors, so this selects three pool participants
(including the calling thread). `scripts/play.ps1` uses this setting instead of
forcing six participants on every CPU. Numeric overrides remain available for
controlled comparisons. This changes only the landing pool; it does not resize
the other worker pools.

The launcher now requests `-Upscaler auto` by default. The AMD SDK selects the
newest provider supported by its signed DLLs and the active GPU. Leonix logs the
provider name when the upscaler context is created; use that log as the source
of truth for the active version. Shader warm-up is requested for `auto`, but the
Rust runtime performs it only when the provider name begins with `4.`.

## What the RX 7600 can use

AMD's FidelityFX SDK 2.4 lists FSR Upscaling 4.1.2 for RX 9000, RX 7000 and RX
6000 discrete GPUs. The RX 7600 is RDNA 3, so it is in the supported GPU family
for FSR Upscaling 4.1.2, subject to the SDK/runtime requirements. FSR Frame
Generation 4.0.2 is a separate feature and requires RX 9000 or newer; on the RX
7600 the SDK falls back to analytical FSR Frame Generation 3.1.6. The runtime
log identifies which provider actually loaded. See the [AMD FSR SDK
requirements](https://gpuopen.com/amd-fsr-sdk/) and [FSR 3.1 integration
notes](https://gpuopen.com/learn/amd_fsr_3_1_release/).

The game's current request is 1280×720 rendered into a 1920×1080 output. The
settings helper cannot raise that internal render size, so a sharper filter can
improve reconstruction but cannot restore detail that was never rendered. FSR
Frame Generation adds displayed images; it does not raise the native render
rate. AMD recommends a substantially higher base frame rate for best FSR 3
Frame Generation quality and latency, so a generated-FPS number must not be
reported as native FPS.

## Eight GB VRAM texture residency

The Series S performance launcher now passes `VICTORY_PRESSURE_COUNT=1`. When
the local VRAM budget cannot hold a full texture copy, the runtime can leave out
one largest mip instead of its default two. One omitted level keeps about a
quarter of that texture's bytes; two keep about a sixteenth. This spends more
VRAM to show sharper textures and reduce the blurry or missing vegetation that
can appear during streaming. The one-level setting was used in the December 1
33-minute stable test on the project's 8 GB RX 6600 reference card. That test
did not measure FPS and does not prove a gain on this RX 7600.

The setting only governs texture copies when local VRAM is tight. It does not
solve Windows RAM or page-file pressure. The older RX 7600 logs showed less than
1 GiB of commit headroom, so memory pressure remains a plausible source of the
stutters on a 16 GB system. A current `-NativeSamples` run is needed to separate
that from CPU and GPU limits.

The session settings report a 60 Hz output. For the borderless frame-generation
path, the launcher now defaults the source cap to 30 FPS and turns VSync off;
fullscreen keeps VSync on and does not use frame generation. AMD notes that VSync
can hold frames for uneven refresh intervals when the source rate falls below
half refresh, producing micro-stutter, and recommends half-refresh capping in
windowed presentation. This improves pacing when the GPU cannot sustain 30 FPS;
it does not raise the native render rate. See the [AMD frame-generation
swapchain guidance](https://gpuopen.com/manuals/fsr_sdk/techniques/frame-interpolation-swap-chain/).

## RAM is the highest-risk hardware constraint

The checked-in baseline reports 24 GB available on its reference system and
recommends 32 GB. Its separate late-session capture recorded about 20 GB of
private memory, 102 MiB minimum physical RAM available and 317 MiB minimum
commit headroom. Those are measurements from the reference PC, not from this
RX 7600 system, but they make 16 GB a serious risk for paging, long frame times
and instability. Increasing RAM to 32 GB is the strongest hardware-side action
to investigate if Leonix logs show the same pressure. It is not a guaranteed
FPS multiplier.

## Controlled check on the target PC

Keep the same save, route, camera, output size and graphics settings. Warm the
shader cache first. Compare native frames with frame generation disabled, then
measure frame generation in a separate run. Try landing pool overrides of 2,
3, 4 and 6 participants one at a time; `-More @{VICTORY_LAND_THREADS='3'}`
overrides the automatic choice for a run. Use `scripts/measure-native.ps1` for
native FPS, 1% low and frametime percentiles, and `scripts/measure-resources.ps1`
for GPU-memory budgets, physical/commit headroom, process memory, streaming and
pipeline samples. Keep each run's log and outcome together.

The most useful next data is the same 30–45 second gameplay interval with the
automatic pool and with one override, plus the resource summary. That will show
whether CPU preparation, GPU budget, system-memory pressure, copies or pipeline
work is limiting this machine. Until that capture exists, the worker count is a
hardware-informed candidate, not a proven FPS improvement.

