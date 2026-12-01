# Performance measurement

The runtime records native present intervals, periodic resource-accounting samples, and pipeline-completeness samples. The repository includes `scripts/measure-native.ps1` and `scripts/measure-resources.ps1` to summarize those records.

## Compare runs

Use the same build, save, route, camera, output resolution, graphics settings, and driver for each run. Warm shader and pipeline caches before collecting the comparison window. Keep frame generation disabled while measuring native rendering, then measure generated presentation separately.

Compare native FPS, 1% low, P50/P95/P99 frametime, preparation time, copy and readback time/bytes, DXGI local and nonlocal usage/budget, commit headroom, private memory, working set, and pipeline-cache completeness. Retain the run log, environment, outcome, and resource samples together.

## Interpret the samples

The `native present samples (us)` records describe intervals between native presents. They do not count generated frames. Resource-accounting samples can correlate slow intervals with host preparation, memory pressure, copies, streaming, and resource churn. Pipeline samples show whether a run is still creating or recovering pipelines. Correlation identifies candidates; an isolated A/B is needed to establish whether one setting caused a change.

Do not combine multiple experimental switches in one comparison. Change one factor at a time, preserve the baseline run, and record visible artifacts or stability issues alongside timing results.

The existing `docs/open-world-benchmark.md` contains a route-based long-session procedure and the exact fields emitted by the current runtime.

For the Ryzen 5 5600X / RX 7600 target, hardware-specific findings and the
controlled landing-thread comparison are in
[`rx7600-performance.md`](rx7600-performance.md).

