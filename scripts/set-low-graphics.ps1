# Apply the Low Full HD profile to a session copy of settings.xml.
param(
    [Parameter(Mandatory)][string]$SettingsFile,
    [switch]$ReduceSceneDetail,
    [switch]$FsrQuality,
    [ValidateRange(24, 240)][int]$FrameCap = 30,
    [ValidateSet('0', '1', '2')][string]$VSync = '0'
)

$ErrorActionPreference = 'Stop'
$SettingsFile = (Resolve-Path -LiteralPath $SettingsFile).Path
$document = [System.Xml.XmlDocument]::new()
$document.PreserveWhitespace = $true
$document.Load($SettingsFile)
$lowSettings = @{
    'video/uiResolution/width' = '1920'
    'video/uiResolution/height' = '1080'
    'video/resolutionFullscreen/width' = '1920'
    'video/resolutionFullscreen/height' = '1080'
    'graphics/desiredFPS' = "$FrameCap"
    'video/frameRateLimit' = "$FrameCap"
    'advancedGraphics/damageModelsEnabled' = 'false'
    'advancedGraphics/lensFlaresScreenResDivExponent' = '3'
    'advancedGraphics/motionBlur' = 'false'
    'advancedGraphics/rtDynamicShadows' = 'false'
    'advancedGraphics/shadowParticleShadows' = 'false'
    'advancedGraphics/sharpenEnabled' = 'false'
    'advancedGraphics/fsrSharpen' = '0.000000'
    'advancedGraphics/ssroSampleCount' = '1'
    'advancedGraphics/waterReflectionResX' = '256'
    'advancedGraphics/waterReflectionResY' = '128'
    'advancedGraphics/waterReflectionSSR' = 'false'
    'video/vSync' = $VSync
}
if ($FsrQuality) { $lowSettings['graphics/fsrQuality'] = '0' }
if ($ReduceSceneDetail) {
    $lowSettings['advancedGraphics/grassLod'] = '0.600000'
    $lowSettings['advancedGraphics/lodScale'] = '0.850000'
    $lowSettings['advancedGraphics/manualMipBias'] = '-0.500000'
}
foreach ($setting in $lowSettings.GetEnumerator()) {
    $element = $document.DocumentElement.SelectSingleNode($setting.Key)
    if ($null -eq $element -or -not $element.HasAttribute('value')) {
        throw "Missing graphics setting $($setting.Key) in $SettingsFile."
    }
    $element.SetAttribute('value', $setting.Value)
}
$document.Save($SettingsFile)
