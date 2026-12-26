# Verify installation in a disposable directory with an isolated Start menu.
param([Parameter(Mandatory = $true)][string]$ArchivePath)
$ErrorActionPreference = 'Stop'
$zip = (Resolve-Path -LiteralPath $ArchivePath).ProviderPath
$parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$work = Join-Path $parent ("goldbot-test-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $bin = Join-Path $work 'Example User\bin'
    $menu = Join-Path $work 'Menu'
    $extract = Join-Path $work 'bundle'
    $installer = Join-Path $PSScriptRoot 'install.ps1'
    $options = @{ InstallDir = $bin; NoPath = $true; ShortcutDir = $menu }
    $originalPath = $env:PATH
    $digest = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    & $installer @options -ArchivePath $zip -Sha256 $digest
    $cli = Join-Path $bin 'goldbot.exe'
    $desk = Join-Path $bin 'goldesk.exe'
    $version = (& $cli --version | Out-String).Trim()
    if ($version -notmatch '^GoldBot (.+)$') { throw 'CLI is missing.' }
    $expected = "Goldesk $($Matches[1])"
    if ((& $desk --version | Out-String).Trim() -cne $expected) { throw 'Desktop version mismatch.' }
    if ((& $cli gui --version | Out-String).Trim() -cne $expected) { throw 'CLI did not launch the matching desktop.' }
    if ($env:PATH -cne $originalPath) { throw 'Unexpected PATH update.' }
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut((Join-Path $menu 'Goldesk.lnk'))
    if ($link.TargetPath -ine $desk) { throw 'Shortcut target mismatch.' }

    Expand-Archive -LiteralPath $zip -DestinationPath $extract
    if (!(Test-Path -LiteralPath (Join-Path $extract 'docs\goldesk.md'))) { throw 'Missing offline guide.' }
    $offline = Join-Path $extract 'install.ps1'
    Set-Content -LiteralPath $cli -Value 'old CLI'
    Set-Content -LiteralPath $desk -Value 'old desktop'
    $original = (Get-FileHash -LiteralPath $cli).Hash
    $originalDesk = (Get-FileHash -LiteralPath $desk).Hash
    $locked = [IO.File]::Open($desk, 'Open', 'Read', 'Read')
    $failed = $false
    try {
        & $offline @options
    } catch {
        $failed = $true
    } finally {
        $locked.Dispose()
    }
    if (!$failed -or (Get-FileHash -LiteralPath $cli).Hash -ne $original -or (Get-FileHash -LiteralPath $desk).Hash -ne $originalDesk) {
        throw 'Update did not roll back after failure to move the second executable.'
    }
    & $offline @options
    if ((& $cli --version | Out-String).Trim() -cne $version -or (& $desk --version | Out-String).Trim() -cne $expected) {
        throw 'Offline upgrade failed.'
    }

    $locked = [IO.File]::Open((Join-Path $bin '.goldbot-install.lock'), 'Open', 'ReadWrite', 'None')
    $failed = $false
    try { & $offline @options } catch { $failed = $true } finally { $locked.Dispose() }
    if (!$failed) { throw 'Concurrent upgrade was not rejected.' }
    if ((Get-FileHash -LiteralPath $desk).Hash -ne (Get-FileHash -LiteralPath (Join-Path $extract 'goldesk.exe')).Hash) {
        throw 'Concurrent install modified the desktop.'
    }
    $incomplete = Join-Path $work 'incomplete.zip'
    Compress-Archive -LiteralPath $cli -DestinationPath $incomplete
    $failed = $false
    try { & $installer @options -ArchivePath $incomplete } catch { $failed = $true }
    if (!$failed -or !(Test-Path -LiteralPath $desk)) { throw 'Incomplete package accepted.' }
    $failed = $false
    try { & $installer @options -ArchivePath $zip -Sha256 'bad' } catch { $failed = $true }
    if (!$failed) { throw 'Bad checksum accepted.' }
    # Mirror the release layout without touching GitHub or the actual user profile.
    & {
        $remoteBin = Join-Path $work 'custom install'
        $oldDir = $env:GOLDBOT_INSTALL_DIR
        $oldProfile = $env:USERPROFILE
        $fixtureTag = 'v' + $version.Split(' ')[1]
        $fixtureAsset = "goldbot-$fixtureTag-windows-x86_64.zip"
        $fixtureBase = "https://github.com/GOLDhjy/GoldBot/releases/download/$fixtureTag"
        function Invoke-RestMethod {
            param($Uri, $Headers)
            if ($Uri -ne 'https://api.github.com/repos/GOLDhjy/GoldBot/releases/latest') { throw 'Unexpected release request.' }
            return @{ tag_name = $fixtureTag }
        }
        function Invoke-WebRequest {
            param($Uri, $OutFile)
            if ($Uri -eq "$fixtureBase/$fixtureAsset") {
                Copy-Item -LiteralPath $zip -Destination $OutFile
            } elseif ($Uri -eq "$fixtureBase/SHA256SUMS.txt") {
                Set-Content -Encoding Ascii -LiteralPath $OutFile -Value "$digest  dist/$fixtureAsset"
            } else {
                throw "Unexpected asset request."
            }
        }
        try {
            $env:GOLDBOT_INSTALL_DIR = $remoteBin
            $env:USERPROFILE = $work
            & $installer -NoPath -NoShortcut
            if ((& (Join-Path $remoteBin 'goldbot.exe') gui --version | Out-String).Trim() -cne $expected) {
                throw 'Release upgrade in custom directory failed.'
            }
            $digest = 'bad'
            $failed = $false
            try { & $installer -NoPath -NoShortcut } catch { $failed = $_.Exception.Message -like '*checksum mismatch*' }
            if (!$failed) { throw 'Remote archive with wrong checksum accepted.' }
        } finally {
            $env:USERPROFILE = $oldProfile
            $env:GOLDBOT_INSTALL_DIR = $oldDir
        }
    }
    Write-Host 'OK: pair, shortcut, rollback, concurrent installer, local and remote upgrade, incomplete package and checksums.'
} finally {
    $full = [IO.Path]::GetFullPath($work)
    if (([IO.Path]::GetDirectoryName($full) -eq $parent.TrimEnd('\')) -and ([IO.Path]::GetFileName($full) -match '^goldbot-test-[0-9a-f]{32}$')) {
        # Windows may retain the image mapping briefly after the process exits.
        for ($attempt = 0; $attempt -lt 8 -and (Test-Path -LiteralPath $full); $attempt++) {
            try {
                Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction Stop
            } catch {
                if ($attempt -eq 7) { throw }
                Start-Sleep -Milliseconds (100 * ($attempt + 1))
            }
        }
    }
}
