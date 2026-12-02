# Raise a session settings.xml from the Ultra Low profile to Full HD with the
# details that are cheap enough to afford beside frame generation.
#
# What this turns up and why, against what `set-low-graphics.ps1` had written:
#   manualMipBias, anisotropicFiltering, texLodScale_*, maxTexUpgradesPerFrame
#       how sharp the textures are and how long they stay blurred while the
#       title streams them in. Bandwidth, not shaders: the clearest gain per
#       millisecond on this card.
#   lodScale, grassLod, decorationResolutionShift, vehicleHDCount
#       how much of the world is drawn, and at what detail.
#   the shadow and ssro quality levels, water reflection size
#       the look of the light. Raised one step each, never to the top.
#
# What stays off, on purpose: ray-traced shadows, tree tessellation, screen
# space water reflection, motion blur and variable rate shading. The first
# three cost more than the frame budget of a 3x run, and motion blur is what a
# generated frame would smear into a trail. The title's own full-screen sharpen
# stays off too: the upscaler already sharpens (fsrSharpen below), and two
# stages of it put the edge ringing back that reads as pixelation.
#
# The title also keeps a preset number of its own. It is set to the middle
# value so the menu stops reading "Ultra Low", but the individual values above
# are what the renderer uses.
#
# In borderless/windowed mode with frame generation, cap source rendering at half
# the 60 Hz display rate and turn VSync off. AMD's swapchain guidance says VSync
# can produce uneven frame holds below half refresh, while disabling it in a
# windowed presentation is not expected to tear. Fullscreen launch keeps VSync on.
# Override FrameCap for a different monitor refresh (normally half its refresh).
#
# One thing this cannot do: the title renders 1280x720 and has the upscaler fill
# a 1920x1080 frame (measured: `ffx: upscale context ... render=[1280, 720]`, and
# the same pair in `q.render_width=1280 q.display_width=1920`). fsrQuality=0 is
# the menu's least-upscaled stop, and no stop is one to one. So the picture stays
# an enlargement of a smaller render however this file is written; a native frame
# needs the title to pick a different size, which is what `-Console series-x`
# asks it to do.
param(
    [Parameter(Mandatory)][string]$SettingsFile,
    [ValidateRange(24, 240)][int]$FrameCap = 30,
    [ValidateSet('0', '1', '2')][string]$VSync = '0',
    [switch]$WhatIf
)

$ErrorActionPreference = 'Stop'
$SettingsFile = (Resolve-Path -LiteralPath $SettingsFile).Path
$document = [System.Xml.XmlDocument]::new()
$document.PreserveWhitespace = $true
$document.Load($SettingsFile)
$profile = [ordered]@{
    'advancedGraphics/fsrSharpen' = '0.200000'
    'advancedGraphics/sharpenEnabled' = 'false'
    'graphics/anisotropicFiltering' = '2'
    'graphics/desiredFPS' = "$FrameCap"
    'graphics/graphicsQualityPreset' = '2.000000'
    'graphics/fsrQuality' = '0'
    'advancedGraphics/manualMipBias' = '0.000000'
    'advancedGraphics/lodScale' = '1.200000'
    'advancedGraphics/grassLod' = '1.000000'
    'advancedGraphics/decorationResolutionShift' = '0'
    'advancedGraphics/maxTexUpgradesPerFrame' = '12'
    'advancedGraphics/texLodScale_LOD' = '1.500000'
    'advancedGraphics/texLodScale_SLOD1' = '3.000000'
    'advancedGraphics/texLodScale_SLOD2' = '6.000000'
    'advancedGraphics/vehicleHDCount' = '2'
    'advancedGraphics/ssroSampleCount' = '2'
    'advancedGraphics/directionalScreenSpaceShadowQuality' = '1.000000'
    'advancedGraphics/worldHeightShadowQuality' = '1.000000'
    'advancedGraphics/shadowLongShadows' = 'true'
    'advancedGraphics/shadowAlphaTintedShadows' = 'true'
    'advancedGraphics/waterReflectionResX' = '512'
    'advancedGraphics/waterReflectionResY' = '256'
    'video/frameRateLimit' = "$FrameCap"
    'video/vSync' = $VSync
}
# Full HD stays the target, whichever way the file got here.
foreach ($size in @(
    @{ path = 'video/uiResolution'; width = '1920'; height = '1080' },
    @{ path = 'video/resolutionFullscreen'; width = '1920'; height = '1080' }
)) {
    $profile["$($size.path)/width"] = $size.width
    $profile["$($size.path)/height"] = $size.height
}
$changed = 0
foreach ($setting in $profile.GetEnumerator()) {
    $element = $document.DocumentElement.SelectSingleNode($setting.Key)
    if ($null -eq $element -or -not $element.HasAttribute('value')) {
        throw "Missing graphics setting $($setting.Key) in $SettingsFile."
    }
    if ($element.GetAttribute('value') -ne $setting.Value) {
        $changed += 1
        "  {0,-52} {1} -> {2}" -f $setting.Key, $element.GetAttribute('value'), $setting.Value
        if (-not $WhatIf) { $element.SetAttribute('value', $setting.Value) }
    }
}
if ($WhatIf) { return }
if ($changed -eq 0) {
    "settings    : already at the Full HD quality profile"
    return
}
$document.Save($SettingsFile)
"$changed settings raised in $SettingsFile"
