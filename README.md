# Dark VIctory

**A Dark fork of VIctory for Radeon RX 6600 and Intel Core i7-14700KF.**

Dark VIctory is a compatibility layer that runs an Xbox Series title on Windows
from files the user supplies. This fork focuses on making the translation layer
faster and more memory-efficient on mid-range AMD hardware, while keeping the
upstream architecture and credits intact.

**This repository contains no game files, code, or assets.** You need your own
copy of the game. This project is not affiliated with or endorsed by the game's
developer or publisher.

## Does it run?

Yes, through the prologue and into the playable map. The default Series S profile
was stable at **24–28 FPS with FidelityFX frame generation** in tested open-world
stretches on the RX 6600 reference machine below. Those stretches rendered about
12–14 native FPS and generated about 12–14 additional FPS.

All performance numbers here are self-reported measurements from one machine.
They are not guarantees for other scenes, drivers, or systems.

## Verified reference machine

| Component | Tested configuration |
|---|---|
| OS | Windows 11 x64 |
| CPU | Intel Core i7-14700KF, 28 logical processors |
| GPU | AMD Radeon RX 6600, 8 GB, RDNA2 |
| RAM | 23.76 GB available to Windows |
| Output | 1920×1080, Full HD |
| Console profile | Xbox Series S |
| Ray tracing | Off by default |

## Current milestone

The November 28, 2026 open-world playtest used the Series S profile at
1920×1080 borderless, Ultra Low graphics, FSR 4 Quality, frame generation and
shader warm-up. Streaming and scene complexity still affect frame rate.

A controlled A/B with the same save and settings confirmed
`VICTORY_INPLACE=2` as the default: in-place title buffers produced **2–3 more
displayed FPS** than `VICTORY_INPLACE=0` with frame generation, with **no visual
artifacts**. Set `VICTORY_INPLACE=0` only when diagnosing the host-copy path.
The log separates native and generated rates in
`victory_gpu::framegen ... real_fps=... generated_fps=...` lines.

The November 30, 2026 playtest promoted two faulting-path switches to the Series S
performance profile after isolated in-run `VICTORY_AB` on this RX 6600:
`VICTORY_STORE_BESIDE=1` (faulting stores run beside the guard through the vectored
handler — pages written down ~72%, median frame time ~3% better, smoother tail) and
`VICTORY_OPEN_ONE_VIEW=0` (the toggled default-on fast path opened only the written
view and refaulted when the title wrote through the page's other views; forcing it
off was the faster arm in two isolated A/B, ~19–22% µs/draw better). This is the
validated stable baseline; `VICTORY_LIST_VIEWS` was left at its default (isolated A/B
was a median-vs-tail trade, not a clean win).

The December 1, 2026 playtest is the **validated stable base**: 33 minutes in the
map at 1920×1080 borderless, Series S, FSR 4 Quality, FidelityFX frame generation
at 2× through the SDK's own swap-chain proxy, the title's middle quality preset
applied, `VICTORY_PRESSURE_COUNT=1`, and `VICTORY_LOG=off` so nothing was
measured inside the frame loop. No crash, no device removal, and the picture was
kept on sight rather than on a number.

The performance launcher now sets `VICTORY_PRESSURE_COUNT=1` for the target's
8 GB VRAM. This keeps the tested texture-residency choice in normal launches:
when memory is tight, the runtime omits one top mip instead of two, reducing
blurred or missing streamed textures while preserving the VRAM budget guard.

What that run changed is how the title's settings get applied, rather than which
switches are on. `scripts/set-quality-graphics.ps1` printed the settings it
intended to raise and never wrote them (no `SetAttribute` call anywhere), so every
Full HD run before it had been played at Ultra Low: preset 0, `manualMipBias`
−0.5, `lodScale` 0.85, no sharpening, no high-detail vehicles. The script now
writes and verifies 27 keys, and the profile it writes is the middle preset with
the detail that is cheap next to frame generation raised: `lodScale` 1.2,
`manualMipBias` 0, `ssroSampleCount` 2, `vehicleHDCount` 2, `anisotropicFiltering`
2, 512×256 water reflections, a 60 FPS ceiling, and the title's own full-screen
sharpen left off because two sharpening stages put the edge ringing back that
reads as pixelation. Two more things came out of the same look. The Series X
profile used to lose every promoted lever and the whole FidelityFX block, because
the launcher gated its speed profile on `-ConsoleProfile series-s`; it is gated on
`-Native`/`-Safe` now, since nothing in the runtime depends on the console except
the memory figure and the device type the title is told about. And the title's own
request is a 1280×720 render presented as 1920×1080 (`ffx: upscale context on the
host GPU render=[1280, 720] upscale=[1920, 1080]`), which no key in the settings
file changes — `graphics/fsrQuality=0` is the least-upscaled stop its menu
offers — so the picture stays an enlargement of a smaller render until that scale
is patched at the source.

Memory under that profile was sampled outside the game every 5 s and plateaued
instead of climbing: about 14 GiB resident, about 21.7 GiB private, about 3.3 GiB
of physical RAM free by the end. That is the four promoted donor levers doing what
they were ported for, and the reason the Full HD profile copies textures with one
mipmap level left out rather than two.

Frame generation requires the signed AMD FidelityFX SDK 2.4 directory: when
calling the low-level `_play-perf-lab.ps1` launcher directly, pass
`VICTORY_FFX_DIR` in `-More`; `scripts\play.ps1 -FidelityFxDir <path>` sets it for
the normal profile. Without it the runtime logs
`ffx: set VICTORY_FFX_DIR to load frame generation` and no generated frames are
produced.

| Metric | Result in tested gameplay stretches |
|---|---:|
| Native frame rate | About 12–14 FPS |
| Generated frame rate | About 12–14 FPS |
| Combined frame rate | **24–28 FPS** |

Historical milestone-15 measurements from the final map segment:

| Metric | Result |
|---|---:|
| Frame rate | **9.5–10.7 FPS**, normally near 10 |
| CPU preparation | About 75 ms per frame |
| Buffer refresh checks | About 8,000–10,000 per frame |
| Worst descriptor synchronization stall | About 163 ms in one observed window |
| GPU-to-CPU readback/change traffic | About 50–53 MiB per frame |
| Private memory | About 19.5 GiB |
| Resident memory | About 15 GiB |
| Lowest Windows commit headroom during loading | About 224 MiB |
| VRAM headroom near the measured limit | About 200 MiB |

The next validation target is:

- Average native frame rate of at least **20 FPS**.
- 95% of native frames at or below **55 ms**.
- No crash during loading and at least 15 minutes in the map, including streaming.
- Better Windows commit headroom than milestone-15.
- Recorded RAM and VRAM peaks during loading.

## What Dark VIctory changes

The Dark fork keeps the upstream VIctory foundation and adds focused work on:

- Bounded freshness proofs for repeated buffer-refresh checks.
- Tracked 4 KiB descriptor synchronization with a full-scan fallback.
- Async-compatible D3D12 pass timestamps for render, copy, compare, and readback.
- Live render-target/depth dimension logging, separate from swap-chain size.
- Smaller known-size host-copy windows for root constant-buffer views.
- Snapshot and host-window memory diagnostics.
- Experimental upload-pool growth controls adapted from the Cool Fox fork.
- Full HD output/fullscreen support and reproducible run-local save profiles.

See [docs/findings.md](docs/findings.md) and the source comments for the detailed
implementation and the meaning of each `VICTORY_...` switch.

## Requirements

- Windows 10/11 x64.
- CPU with AVX2.
- Direct3D 12 GPU with shader model 6.6 and mesh shaders.
- Rust toolchain pinned by `rust-toolchain.toml`.
- MSVC build tools and Windows SDK.
- Your own dump of the title and its archives.
- 24 GB RAM was used for the RX 6600 baseline; **32 GB is recommended** for
  additional headroom during streaming and loading.

## Build and run

```powershell
git clone https://github.com/darksidexc/Dark-Victory-RX6600-I714700KF-VI.git
cd Dark-Victory-RX6600-I714700KF-VI
copy victory.example.toml victory.toml
# Edit victory.toml and set game_dir, cache_dir, and data_dir for your machine.

cargo build --locked --profile diag -p victory --features diagnostics --target-dir target/fg-paced
.\scripts\play.ps1 -Exe '<path-to-your-title-executable>' -SettingsFile '<path-to-session-settings.xml>' -GraphicsProfile balanced
```

The Series S performance profile defaults to Full HD borderless,
shader warm-up, Stage 3 submission, **in-place title buffers
(`VICTORY_INPLACE=2` by default)**, recorded buffer dependencies, texture prefetch
and partial texture uploads. This is the tested pacing and streaming baseline
from November 29, 2026. It leaves GPU keep-awake off and requests FSR 4 with 2×
frame generation when the signed AMD SDK 2.4 is available. Pass the session's
settings XML under the configured `data_dir` with `-SettingsFile`; the default
`-GraphicsProfile balanced` applies the validated middle preset and texture/LOD
settings. Use `-GraphicsProfile performance` to apply Ultra Low instead. For
the 60 Hz display in the current settings file, the balanced profile caps source
rendering at 30 FPS and disables VSync in borderless mode to avoid uneven holds
below half refresh. Fullscreen keeps VSync on and disables frame generation. Set
`-FrameCap` to half your monitor's refresh rate if it differs from 60 Hz.

For a low-overhead native-FPS capture, add `-NativeSamples`. The launcher writes
five-second batches of native present intervals and the active FSR provider to
the latest log in `$env:LOCALAPPDATA\victory\logs`. This keeps frame generation
enabled while measuring the real render rate separately from generated frames.
After a 30–45 second route, share the matching lines from the latest log:

```powershell
$log = Get-ChildItem "$env:LOCALAPPDATA\victory\logs" -Filter '*.log' |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
Select-String -Path $log.FullName -Pattern 'native present samples|real_fps=|generated_fps=|upscale context'
```

For the original Ultra Low profile, pass `-GraphicsProfile performance`.
To update a session file without starting the title, run:

```powershell
.\scripts\set-quality-graphics.ps1 -SettingsFile '<path-to-session-settings.xml>'
```

Pass
`-FidelityFxDir <path-to-signedbin>` to select your SDK installation.
`-Native` selects the original path, `-NoFrameGeneration` keeps
FidelityFX upscaling active, and `-Windowed` opens a window up to 1600×900.
`-FrameLog` emits more detailed timing logs and has more overhead than
`-NativeSamples`.
`-ConsoleProfile series-x` changes only what the title is told about the machine;
the levers and the upscaler stay the same. See
[the FidelityFX setup](docs/fidelityfx.md).

For the Dark Full HD/fullscreen profile:

```powershell
.\scripts\play.ps1 -Exe '<path-to-your-title-executable>' -Fullscreen
```

Use `scripts\play.ps1 -Safe` when diagnosing a new problem. Ray tracing is opt-in
with `-RayTracing`; the validated Dark baseline keeps it off.

Before the first run, shader and pipeline preparation can be done ahead of time:

```powershell
.\target\fg-paced\diag\victory.exe shaders '<path-to-shader-archives>'
.\target\fg-paced\diag\victory.exe warm --used
```

Upstream command reference:
[docs/README-fxceless.md](docs/README-fxceless.md).

## Known limitations

- The translation layer remains memory-heavy; 24 GB is enough for the measured
  baseline but leaves limited commit headroom during loading.
- Heavy scenes and streaming can still reduce frame rate well below the target.
- Some outdoor geometry and streamed textures can flicker or appear late.
- Indoor areas can be too dark without the optional ray-tracing path.
- A new driver or build can stutter while pipelines are created.
- Full HD scene-buffer dimensions are logged because output size alone does not
  prove every internal 3D pass is rendering at 1920×1080.

## Credits

Dark VIctory is a tree of other people's work with more on top. Upstream history
and authorship remain acknowledged.

- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors:
  loader, runtime services, Direct3D 12 back end, and shader recompiler.
- **[avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX)**:
  the high-performance AMD fork this tree builds on.
- **[fxceless/victory-fork](https://github.com/fxceless/victory-fork)** and its
  contributors.
- **[DexNom/VIctory](https://github.com/DexNom/VIctory)**: ray-tracing fixes,
  cube gradients, and sparse textures.
- **[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)**:
  ambient light, pipeline workers, and work by romainhedouin.
- **[FQY55kai/ZJOU-VICTORY](https://github.com/FQY55kai/ZJOU-VICTORY)**.
- **[myokex/victory-amd](https://github.com/myokex/victory-amd)**: page-view guards
  and title-memory reads, with Spexivus, joroyt, tightfall, and Joshua Odom.
- **Geckomacabre** and **cxy0072019-sketch**: texture read-back.
- **[codec-d/cool_fox](https://github.com/codec-d/cool_fox)**: upload-pool growth
  and memory-admission work adapted for the Dark experiments.
- **[XCL](https://github.com/ivall/xcl)** was studied for platform behavior; no XCL
  code is included here.
- Dark fork maintenance and RX 6600/i7-14700KF tuning: **darksidexc**.

## License

GPL-3.0-or-later, as VIctory. See [LICENSE](LICENSE). The repository asset policy
is documented in [docs/asset-policy.md](docs/asset-policy.md).
