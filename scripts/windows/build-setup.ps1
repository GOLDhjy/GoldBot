param(
    [Parameter(Mandatory = $true)][string]$Payload,
    [Parameter(Mandatory = $true)][string]$Output,
    [Parameter(Mandatory = $true)][string]$Version,
    [string]$MakeNSIS,
    [ValidatePattern('^[a-f0-9]{32}$')][string]$TestId
)
$ErrorActionPreference = 'Stop'
if (!$MakeNSIS) {
    $candidates = @(
        (Get-Command makensis.exe -ErrorAction SilentlyContinue).Source
        "$env:LOCALAPPDATA\tauri\NSIS\makensis.exe"
        (Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'NSIS\makensis.exe')
    )
    $MakeNSIS = $candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
}
if (!$MakeNSIS -or (& $MakeNSIS /VERSION | Out-String).Trim() -ne 'v3.11') {
    throw 'NSIS 3.11 is required. Pass -MakeNSIS with the path to makensis.exe.'
}
if ($Version -notmatch '^(\d+\.\d+\.\d+)([-+][a-zA-Z0-9.-]+)?$') { throw 'Invalid version.' }
$defines = @("/DVERSION=$Version", "/DFILEVERSION=$($Matches[1]).0", "/DPAYLOAD=$Payload", "/DOUTPUT=$Output")
if ($TestId) { $defines += "/DTEST_ID=$TestId" }

# 欢迎页和完成页共用应用图标生成的位图，打包后移除临时文件。
Add-Type -AssemblyName System.Drawing
$banner = Join-Path $Payload ('.wizard-' + [Guid]::NewGuid().ToString('N') + '.bmp')
$bitmap = [Drawing.Bitmap]::new(328, 628, [Drawing.Imaging.PixelFormat]::Format24bppRgb)
$graphics = [Drawing.Graphics]::FromImage($bitmap)
$icon = [Drawing.Icon]::new((Join-Path $PSScriptRoot '..\..\crates\goldesk\assets\goldesk.ico'), 128, 128)
try {
    $graphics.Clear([Drawing.Color]::FromArgb(28, 31, 35))
    $graphics.DrawIcon($icon, [Drawing.Rectangle]::new(100, 250, 128, 128))
    $bitmap.Save($banner, [Drawing.Imaging.ImageFormat]::Bmp)
    & $MakeNSIS /V2 /WX @defines "/DBANNER=$banner" (Join-Path $PSScriptRoot 'setup.nsi')
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $Output -PathType Leaf)) { throw 'Failed to compile the Windows installer.' }
} finally {
    $icon.Dispose()
    $graphics.Dispose()
    $bitmap.Dispose()
    if (Test-Path -LiteralPath $banner) { Remove-Item -LiteralPath $banner }
}
