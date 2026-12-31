# 在临时目录隔离安装位置、开始菜单和桌面，兼容 Windows PowerShell 5.1。
param([Parameter(Mandatory = $true)][string]$ArchivePath)
$ErrorActionPreference = 'Stop'

function Assert-GoldeskShortcut {
    param([string]$Directory, [string]$Target)
    $links = @(Get-ChildItem -LiteralPath $Directory -Filter '*.lnk' -File)
    if ($links.Count -ne 1 -or $links[0].Name -cne 'Goldesk.lnk') {
        throw "Expected exactly one Goldesk.lnk in $Directory."
    }
    $link = (New-Object -ComObject Shell.Application).NameSpace($Directory).ParseName('Goldesk.lnk').GetLink
    if ($link.Path -ine $Target) { throw "Shortcut target mismatch in $Directory." }
}

$zip = (Resolve-Path -LiteralPath $ArchivePath).ProviderPath
$parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$work = Join-Path $parent ("goldbot-test-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    # WScript.Shell 写入系统代码页之外的目标会失败，在中英文系统上都覆盖此情况。
    $bin = Join-Path $work 'Example 用户🌐\bin'
    $custom = Join-Path $work '自定义目录'
    $extract = Join-Path $work 'bundle'
    $installer = Join-Path $PSScriptRoot 'install.ps1'
    $options = @{ InstallDir = $bin; NoPath = $true; ShortcutDir = $custom }
    $originalPath = $env:PATH
    $digest = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    Expand-Archive -LiteralPath $zip -DestinationPath $extract
    if (!(Test-Path -LiteralPath (Join-Path $extract 'docs\goldesk.md'))) { throw 'Missing offline guide.' }
    $offline = Join-Path $extract 'install.ps1'
    if ((Get-FileHash -LiteralPath $offline).Hash -ne (Get-FileHash -LiteralPath $installer).Hash) {
        throw 'The ZIP does not contain the current install.ps1.'
    }
    & $installer @options -ArchivePath $zip -Sha256 $digest
    $cli = Join-Path $bin 'goldbot.exe'
    $desk = Join-Path $bin 'goldesk.exe'
    $version = (& $cli --version | Out-String).Trim()
    if ($version -notmatch '^GoldBot (.+)$') { throw 'CLI is missing.' }
    $expected = "Goldesk $($Matches[1])"
    if ((& $desk --version | Out-String).Trim() -cne $expected) { throw 'Desktop version mismatch.' }
    if ((& $cli gui --version | Out-String).Trim() -cne $expected) { throw 'CLI did not launch the matching desktop.' }
    if ($env:PATH -cne $originalPath) { throw 'Unexpected PATH update.' }
    Assert-GoldeskShortcut $custom $desk

    & {
        . $offline -FunctionsOnly
        $legacyDir = (New-Item -ItemType Directory -Path (Join-Path $work '.goldbot\bin') -Force).FullName
        $legacyCli = Join-Path $legacyDir 'goldbot.exe'
        $legacy = @{ ProfileDir = $work; PathValue = "$legacyDir\;$bin" }
        $image = 'MZ goldbot/1.0.0GOLDhjy/GoldBot https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1'
        foreach ($other in 'MZ goldbot/1.0.0', $image.Replace('1.0.0', '1.1.0'), $image.Replace('1.0.0', '2.0.0')) {
            [IO.File]::WriteAllText($legacyCli, $other)
            if (Get-LegacyGoldBotCli @legacy) { throw 'Unrelated or newer program marked for removal.' }
        }
        [IO.File]::WriteAllText($legacyCli, $image)
        if (Get-LegacyGoldBotCli -ProfileDir $work -PathValue $bin) { throw 'Off-PATH CLI marked for removal.' }
        foreach ($name in 'goldesk.exe', '.goldbot-install.lock', 'Uninstall-GoldBot.exe') {
            $sibling = Join-Path $legacyDir $name
            [IO.File]::WriteAllText($sibling, 'keep')
            if (Get-LegacyGoldBotCli @legacy) { throw "Ignored protected installation: $name" }
            Remove-Item -LiteralPath $sibling
        }
        if ((Get-LegacyGoldBotCli @legacy) -ine $legacyCli) { throw 'Legacy CLI not detected.' }
        Remove-LegacyGoldBotCli -InstallDir $legacyDir -Legacy (Get-LegacyGoldBotCli @legacy)
        if (!(Test-Path -LiteralPath $legacyCli)) { throw 'In-place CLI was deleted.' }

        # 隔离 PATH 读写，在旧文件被占用时必须提示失败，重试后才能报告成功。
        $lookup = (Get-Command Get-LegacyGoldBotCli).ScriptBlock
        function Get-LegacyGoldBotCli { & $lookup @legacy }
        function Ensure-UserPathContains { param($InstallDir) }
        $upgradeDir = Join-Path $work 'upgrade'
        $env:Path = "$legacyDir;$upgradeDir;$originalPath"
        try {
            $upgrade = @{ InstallDir = $upgradeDir; SourceDir = $extract; NoShortcut = $true }
            Install-GoldBot @upgrade -NoPath
            $locked = [IO.File]::Open($legacyCli, 'Open', 'Read', 'Read')
            $failed = $false
            try { Install-GoldBot @upgrade } catch {
                $failed = $_.Exception.Message -like '*Close the old GoldBot terminal*'
            } finally { $locked.Dispose() }
            if (!$failed) { throw 'Locked legacy CLI did not block cleanup.' }
            Install-GoldBot @upgrade
            if (Test-Path -LiteralPath $legacyCli) { throw 'Legacy CLI survived a successful retry.' }
        } finally { $env:Path = $originalPath }
    }

    # Windows 在版本查询退出后可能仍占用映像。等到可独占打开再测试原地升级。
    foreach ($exe in $cli, $desk) {
        for ($attempt = 0; ; $attempt++) {
            try {
                [IO.File]::Open($exe, 'Open', 'ReadWrite', 'None').Dispose()
                break
            } catch [IO.IOException] {
                if ($attempt -ge 50) { throw }
                Start-Sleep -Milliseconds 100
            }
        }
    }

    & {
        # 只替换系统目录查询。改 USERPROFILE 无法隔离 Windows 已知文件夹。
        $menu = Join-Path $work '开始菜单\程序'
        $desktop = Join-Path $work 'Redirected Folder\桌面'
        $folders = @{ Programs = $menu; DesktopDirectory = $desktop }
        $isolated = @{ InstallDir = $bin; NoPath = $true; SourceDir = $extract }
        $skipped = Join-Path $work 'Skipped'
        . $offline -InstallDir $bin -NoPath -NoShortcut -ShortcutDir $skipped
        if (Test-Path -LiteralPath $skipped) { throw 'NoShortcut created a custom directory.' }
        foreach ($name in 'Programs', 'DesktopDirectory') {
            if ((Get-GoldBotKnownFolder $name) -ine [Environment]::GetFolderPath($name, 'DoNotVerify')) {
                throw "Unexpected known folder mapping for $name."
            }
        }
        function Get-GoldBotKnownFolder {
            param([Environment+SpecialFolder]$Folder)
            if (!$folders.ContainsKey("$Folder")) { throw "Unexpected known folder: $Folder" }
            $folders["$Folder"]
        }
        Install-GoldBot @isolated -NoShortcut
        Install-GoldBot @isolated -ShortcutDir $custom
        Assert-GoldeskShortcut $custom $desk
        if ((Test-Path -LiteralPath $menu) -or (Test-Path -LiteralPath $desktop)) {
            throw 'NoShortcut or ShortcutDir wrote to a default directory.'
        }

        $isolated.InstallDir = Join-Path $work '全新安装\bin'
        $freshDesk = Join-Path $isolated.InstallDir 'goldesk.exe'
        Install-GoldBot @isolated
        Assert-GoldeskShortcut $menu $freshDesk
        Assert-GoldeskShortcut $desktop $freshDesk
        Remove-Item -LiteralPath (Join-Path $desktop 'Goldesk.lnk')
        Install-GoldBot @isolated
        Assert-GoldeskShortcut $menu $freshDesk
        Assert-GoldeskShortcut $desktop $freshDesk

        $folders.DesktopDirectory = "$menu\"
        Install-GoldeskShortcuts -InstallDir $isolated.InstallDir
        Assert-GoldeskShortcut $menu $freshDesk
        Install-GoldeskShortcuts -InstallDir $bin -ShortcutDir $menu
        Assert-GoldeskShortcut $menu $freshDesk
    }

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
    if ($env:PATH -cne $originalPath) { throw 'Unexpected PATH update.' }
    Write-Host 'OK: bundled script, pair, desktop and Start menu links, custom/skip/reinstall, rollback, concurrent installer, local and remote upgrade, incomplete package and checksums.'
} catch {
    Write-Host $_.ScriptStackTrace
    throw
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
