"""Compile the public AMD analytical frame-generation shaders and embed their DXIL."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import re
import subprocess

FI = {
    "RECONSTRUCT_AND_DILATE": "reconstruct_and_dilate_pass",
    "SETUP": "setup_pass",
    "RECONSTRUCT_PREV_DEPTH": "reconstruct_previous_depth_pass",
    "GAME_MOTION_VECTOR_FIELD": "game_motion_vector_field_pass",
    "OPTICAL_FLOW_VECTOR_FIELD": "optical_flow_vector_field_pass",
    "DISOCCLUSION_MASK": "disocclusion_mask_pass",
    "GAME_VECTOR_FIELD_INPAINTING_PYRAMID": "compute_game_vector_field_inpainting_pyramid_pass",
    "INPAINTING_PYRAMID": "compute_inpainting_pyramid_pass",
    "INTERPOLATION": "pass",
    "INPAINTING": "inpainting_pass",
    "DEBUG_VIEW": "debug_view_pass",
}
OF = {
    "PREPARE_LUMA": "prepare_luma_pass",
    "GENERATE_OPTICAL_FLOW_INPUT_PYRAMID": "compute_luminance_pyramid_pass",
    "GENERATE_SCD_HISTOGRAM": "generate_scd_histogram_pass",
    "COMPUTE_SCD_DIVERGENCE": "compute_scd_divergence_pass",
    "COMPUTE_OPTICAL_FLOW_ADVANCED_V5": "compute_optical_flow_advanced_pass_v5",
    "FILTER_OPTICAL_FLOW_V5": "filter_optical_flow_pass_v5",
    "SCALE_OPTICAL_FLOW_ADVANCED_V5": "scale_optical_flow_advanced_pass_v5",
}

BINDING = re.compile(
    r"^;\s+(\w+)\s+(cbuffer|sampler|texture|UAV)\s+\S+\s+(\S+)\s+\w+\s+"
    r"(?:cb|[stu])(\d+)(?:,space(\d+))?\s+(\d+)\s*$"
)
FIELDS = (
    "ConstantBuffer", "SRVTexture", "UAVTexture", "SRVBuffer",
    "UAVBuffer", "Sampler", "RTAccelerationStructure",
)


def metadata(dump):
    section = dump.partition("; Resource Bindings:")[2].partition("target datalayout")[0]
    groups = {field: [] for field in FIELDS}
    for line in section.splitlines():
        match = BINDING.match(line)
        if match is None:
            if line.strip("; ") and "HLSL Bind" not in line and not line.lstrip("; ").startswith("-"):
                raise ValueError(f"Unrecognized DXIL binding: {line}")
            continue
        name, kind, dimension, slot, space, count = match.groups()
        if kind == "cbuffer":
            field = "ConstantBuffer"
        elif kind == "sampler":
            field = "Sampler"
        else:
            field = ("SRV" if kind == "texture" else "UAV") + (
                "Buffer" if dimension in ("buf", "r/o", "r/w", "raw", "str", "struct") else "Texture"
            )
        groups[field].append((f'"{name}"', slot, count, space or "0"))
    return groups


def compile_variant(dxc, fg, out, effect, shader, mask):
    is_fi = effect == "frameinterpolation"
    wave64 = bool(mask & (8 if is_fi else 1))
    half = bool(mask & 16) if is_fi else False
    stem = f"ffx_{effect}_{shader}"
    symbol = f"{stem}_{mask}"
    source = fg / "internal" / "shaders" / f"{stem}.hlsl"
    dxil = out / f"{symbol}.dxil"
    defines = ["FFX_GPU=1", "FFX_HLSL=1", f"FFX_HALF={int(half)}"]
    if is_fi:
        for bit, option in enumerate(("LOW_RES_MOTION_VECTORS", "JITTER_MOTION_VECTORS", "INVERTED_DEPTH")):
            defines.append(f"FFX_FRAMEINTERPOLATION_OPTION_{option}={(mask >> bit) & 1}")
    elif wave64:
        defines.append("FFX_PREFER_WAVE64=[WaveSize(64)]")
    argv = [str(dxc), "-T", "cs_6_6" if wave64 else "cs_6_2", "-E", "CS", "-HV", "2021"]
    if half:
        argv.append("-enable-16bit-types")
    for define in defines:
        argv.extend(("-D", define))
    argv.extend(("-I", str(fg / "include" / "gpu"), "-Fo", str(dxil), str(source)))
    subprocess.run(argv, check=True, capture_output=True, text=True)
    dump = subprocess.check_output((str(dxc), "-dumpbin", str(dxil)), text=True)
    groups = metadata(dump)
    data = dxil.read_bytes()
    arrays = [f"static const uint8_t {symbol}_data[] = {{"]
    arrays.extend(",".join(map(str, data[i:i + 32])) + "," for i in range(0, len(data), 32))
    arrays.append("};")
    references = []
    for field, bindings in groups.items():
        if not bindings:
            references.extend(["nullptr"] * 4)
            continue
        for column, values in enumerate(zip(*bindings)):
            array = f"{symbol}_{field}_{column}"
            ctype = "const char*" if column == 0 else "const uint32_t"
            arrays.append(f"static {ctype} {array}[] = {{ {', '.join(values)} }};")
            references.append(array)
    counts = ", ".join(str(len(bindings)) for bindings in groups.values())
    arrays.append(
        f'static const FfxShaderBlob {symbol} = {{ {symbol}_data, sizeof({symbol}_data), '
        f'"CS", {counts}, {", ".join(references)} }};'
    )
    return symbol, "\n".join(arrays)


def write_effect(dxc, fg, out, effect, passes, masks):
    is_fi = effect == "frameinterpolation"
    enum = effect.upper()
    prefix = "frameInterpolation" if is_fi else "opticalflow"
    blob_header = f"ffx_{effect}_shaderblobs.h"
    variants = [(shader, mask) for shader in passes.values() for mask in masks]
    try:
        with ThreadPoolExecutor(max_workers=6) as pool:
            compiled = dict(pool.map(lambda v: compile_variant(dxc, fg, out, effect, *v), variants))
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.stderr or str(error)) from error

    lines = [f'#include "{blob_header}"', *compiled.values(),
             f"FfxErrorCode {prefix}GetPermutationBlobByIndex(",
             f"    Ffx{'FrameInterpolation' if is_fi else 'Opticalflow'}Pass pass, uint32_t options, FfxShaderBlob* out)",
             "{", "    if (!out) return FFX_ERROR_INVALID_POINTER;", "    switch (pass) {"]
    for name, shader in passes.items():
        lines += [f"    case FFX_{enum}_PASS_{name}: {{",
                  "        static const FfxShaderBlob* const table[] = {"]
        lines.extend(f"            &ffx_{effect}_{shader}_{mask}," for mask in masks)
        lines += ["        };", f"        *out = *table[options & {len(masks) - 1}];", "        return FFX_OK;", "    }"]
    lines += ["    default: return FFX_ERROR_INVALID_ENUM;", "    }", "}",
              f"FfxErrorCode {prefix}IsWave64(uint32_t options, bool& wave64)",
              "{", f"    wave64 = (options & {8 if is_fi else 1}) != 0;", "    return FFX_OK;", "}"]
    (out / f"ffx_{effect}_shaders.cpp").write_text("\n".join(lines) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("dxc", type=Path)
    parser.add_argument("fsr3_root", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    write_effect(args.dxc, args.fsr3_root, args.output, "frameinterpolation", FI, range(32))
    write_effect(args.dxc, args.fsr3_root, args.output, "opticalflow", OF, range(2))


if __name__ == "__main__":
    main()
