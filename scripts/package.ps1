# Use the same packaging steps in CI and local builds.
param(
    [string]$BinaryDir = (Join-Path $PSScriptRoot '..\target\release'),
    [string]$OutputDir = (Join-Path $PSScriptRoot '..\target\dist'),
    [string]$Tag,
    [string]$MakeNSIS,
    [switch]$ZipOnly
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).ProviderPath
$bin = (Resolve-Path -LiteralPath $BinaryDir).ProviderPath
$cli = Join-Path $bin 'GoldBot.exe'
$gui = Join-Path $bin 'goldesk.exe'
$cliVersion = (& $cli --version | Out-String).Trim()
$guiVersion = (& $gui --version | Out-String).Trim()
if ($cliVersion -notmatch '^GoldBot ([0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.-]+)?)$') { throw "Invalid CLI version." }
$version = $Matches[1]
if ($guiVersion -cne "Goldesk $version") { throw "The two binaries must be the same version." }
if ($Tag -and $Tag -cne "v$version") { throw "Release tag $Tag does not match the Cargo workspace version v$version." }
$name = "goldbot-v$version-windows-x86_64"
$parent = (New-Item -ItemType Directory -Force -Path $OutputDir).FullName
$stage = Join-Path $parent (".package-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage | Out-Null
try {
    Copy-Item -LiteralPath $cli -Destination (Join-Path $stage 'goldbot.exe')
    Copy-Item -LiteralPath $gui -Destination (Join-Path $stage 'goldesk.exe')
    foreach ($file in 'scripts\install.ps1','README.md','README_EN.md','LICENSE','crates\goldesk\LICENSE-LUCIDE') {
        Copy-Item -LiteralPath (Join-Path $root $file) -Destination $stage
    }
    $docs = New-Item -ItemType Directory -Path (Join-Path $stage 'docs')
    foreach ($file in 'goldesk.md','core-architecture.md','session.md') {
        Copy-Item -LiteralPath (Join-Path $root "docs\$file") -Destination $docs.FullName
    }
    $out = Join-Path $parent "$name.zip"
    $artifacts = @($out)
    if (!$ZipOnly) {
        $setup = Join-Path $parent "$name-Setup.exe"
        & (Join-Path $PSScriptRoot 'windows\build-setup.ps1') -Payload $stage -Output $setup -Version $version -MakeNSIS $MakeNSIS
        $artifacts += $setup
    }
    Compress-Archive -LiteralPath (Get-ChildItem -LiteralPath $stage).FullName -DestinationPath $out -Force
    $hashes = Get-FileHash -LiteralPath $artifacts -Algorithm SHA256
    $hashes | ForEach-Object { '{0}  {1}' -f $_.Hash.ToLowerInvariant(), [IO.Path]::GetFileName($_.Path) } |
        Set-Content -LiteralPath (Join-Path $parent 'SHA256SUMS.txt') -Encoding Ascii
    $hashes
} finally {
    $full = [IO.Path]::GetFullPath($stage)
    if (([IO.Path]::GetDirectoryName($full) -eq $parent) -and ([IO.Path]::GetFileName($full) -match '^\.package-[0-9a-f]{32}$')) {
        Remove-Item -LiteralPath $full -Force -Recurse
    }
}
