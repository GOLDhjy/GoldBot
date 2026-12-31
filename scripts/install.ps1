# GoldBot and Goldesk Windows installer. Supports PowerShell 5.1 and PowerShell 7.
# | iex downloads the latest release. The copy in an extracted bundle installs offline.
param(
    [string]$InstallDir = $(if ($env:GOLDBOT_INSTALL_DIR) { $env:GOLDBOT_INSTALL_DIR } else { "$env:USERPROFILE\.goldbot\bin" }),
    [string]$Version = "latest",
    [string]$ArchivePath,
    [string]$Sha256,
    [ValidateNotNullOrEmpty()][string]$ShortcutDir,
    [switch]$NoPath,
    [switch]$NoShortcut,
    [switch]$MachinePath,
    [switch]$FunctionsOnly
)
$ErrorActionPreference = "Stop"

function Enable-Tls12 {
    try {
        $current = [System.Net.ServicePointManager]::SecurityProtocol
        if (($current -band [System.Net.SecurityProtocolType]::Tls12) -eq 0) {
            [System.Net.ServicePointManager]::SecurityProtocol = $current -bor [System.Net.SecurityProtocolType]::Tls12
        }
    } catch {
        # Ignore on platforms where ServicePointManager is not applicable.
    }
}

function Invoke-WebRequestCompat {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Uri,
        [Parameter(Mandatory = $true)]
        [string]$OutFile,
        [int]$Retries = 3
    )

    $supportsUseBasicParsing = (Get-Command Invoke-WebRequest).Parameters.ContainsKey("UseBasicParsing")
    for ($attempt = 1; $attempt -le $Retries; $attempt++) {
        try {
            if ($supportsUseBasicParsing) {
                Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing
            } else {
                Invoke-WebRequest -Uri $Uri -OutFile $OutFile
            }
            return
        } catch {
            if ($attempt -ge $Retries) {
                throw
            }
            Start-Sleep -Seconds $attempt
        }
    }
}

function Get-LatestTag {
    param(
        [string]$Repo = "GOLDhjy/GoldBot"
    )
    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $headers = @{ "User-Agent" = "goldbot-installer" }
    # Use a GitHub token for the higher authenticated API rate limit.
    if ($env:GITHUB_TOKEN) {
        $headers["Authorization"] = "Bearer $env:GITHUB_TOKEN"
    }
    try {
        $resp = Invoke-RestMethod -Uri $apiUrl -Headers $headers
        if (-not $resp.tag_name) {
            throw "No tag_name in GitHub API response."
        }
        return [string]$resp.tag_name
    } catch {
        Write-Host "GitHub API failed ($($_.Exception.Message)), falling back to redirect resolution..." -ForegroundColor DarkYellow
    }

    # On PowerShell 5.1, read the release redirect directly if the API is unavailable.
    $releaseUrl = "https://github.com/$Repo/releases/latest"
    $location = $null
    try {
        $req = [System.Net.HttpWebRequest]::Create($releaseUrl)
        $req.AllowAutoRedirect = $false
        $req.UserAgent = "goldbot-installer"
        $req.Timeout = 15000
        $resp = $req.GetResponse()
        try {
            $location = $resp.Headers["Location"]
        } finally {
            $resp.Close()
        }
    } catch [System.Net.WebException] {
        if ($_.Exception.Response -and $_.Exception.Response.Headers) {
            $location = $_.Exception.Response.Headers["Location"]
        }
    } catch {
        Write-Host "Redirect resolution failed: $($_.Exception.Message)" -ForegroundColor DarkYellow
    }
    if ($location) {
        $tag = ([string]$location).TrimEnd("/") -split "/" | Select-Object -Last 1
        if ($tag -match "^v\d+(\.\d+)*$") {
            return $tag
        }
    }
    throw "Failed to resolve latest release tag from $apiUrl or $releaseUrl."
}

function Expand-GoldBotExecutables {
    param([string]$ZipPath, [string]$Destination)
    Add-Type -AssemblyName System.IO.Compression.FileSystem | Out-Null
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        # Never extract archive-provided paths.
        foreach ($name in 'goldbot.exe', 'goldesk.exe') {
            $entries = @($zip.Entries | Where-Object { $_.FullName -ieq $name })
            if ($entries.Count -ne 1 -or $entries[0].Length -le 0) {
                throw "Expected exactly one $name at the root of this release. Use a complete desktop + terminal bundle."
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], (Join-Path $Destination $name), $false)
        }
    } finally {
        $zip.Dispose()
    }
}

function Test-IsAdministrator {
    try {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

function Path-ContainsDir {
    param(
        [string]$PathValue,
        [string]$Dir
    )
    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        return $false
    }
    $needle = $Dir.Trim().TrimEnd('\')
    return ($PathValue -split ';' |
        ForEach-Object { $_.Trim().TrimEnd('\') } |
        Where-Object { $_ -ieq $needle } |
        Select-Object -First 1) -ne $null
}

function Ensure-UserPathContains {
    param(
        [Parameter(Mandatory = $true)]
        [string]$InstallDir
    )
    $existingPath = [Environment]::GetEnvironmentVariable("Path", [EnvironmentVariableTarget]::User)
    if ([string]::IsNullOrWhiteSpace($existingPath)) {
        $newPath = $InstallDir
    } elseif (-not (Path-ContainsDir -PathValue $existingPath -Dir $InstallDir)) {
        $newPath = "$existingPath;$InstallDir"
    } else {
        return
    }
    [Environment]::SetEnvironmentVariable("Path", $newPath, [EnvironmentVariableTarget]::User)
    Write-Host "Added $InstallDir to user PATH. Restart terminal to take effect." -ForegroundColor Yellow
}

function Ensure-SystemPathContains {
    param(
        [Parameter(Mandatory = $true)]
        [string]$InstallDir
    )

    if (-not (Test-IsAdministrator)) {
        Write-Host "Skipped system PATH update (run PowerShell as Administrator to enable)." -ForegroundColor DarkYellow
        return
    }

    try {
        $existingPath = [Environment]::GetEnvironmentVariable("Path", [EnvironmentVariableTarget]::Machine)
        if ([string]::IsNullOrWhiteSpace($existingPath)) {
            $newPath = $InstallDir
        } elseif (-not (Path-ContainsDir -PathValue $existingPath -Dir $InstallDir)) {
            $newPath = "$existingPath;$InstallDir"
        } else {
            return
        }
        [Environment]::SetEnvironmentVariable("Path", $newPath, [EnvironmentVariableTarget]::Machine)
        Write-Host "Added $InstallDir to system PATH (Machine)." -ForegroundColor Yellow
    } catch {
        Write-Host "Failed to update system PATH: $($_.Exception.Message)" -ForegroundColor DarkYellow
    }
}

function Install-GoldBotPair {
    param([string]$SourceDir, [string]$InstallDir)

    $InstallDir = [IO.Path]::GetFullPath($InstallDir)
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $lockPath = Join-Path $InstallDir '.goldbot-install.lock'
    $lock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    $token = [Guid]::NewGuid().ToString('N')
    $items = @()
    try {
        foreach ($name in 'goldbot.exe', 'goldesk.exe') {
            $source = Join-Path $SourceDir $name
            $target = Join-Path $InstallDir $name
            if (!(Test-Path -LiteralPath $source -PathType Leaf) -or (Get-Item -LiteralPath $source).Length -eq 0) {
                throw "Missing or empty $name in the bundle."
            }
            if (Test-Path -LiteralPath $target -PathType Container) {
                throw "$target is a directory."
            }
            $entry = [pscustomobject]@{
                Target = $target
                Staged = "$target.$token.new"
                Backup = "$target.old"
                BackedUp = $false
                Installed = $false
            }
            if (Test-Path -LiteralPath $entry.Backup) {
                $entry.Backup = "$target.$token.old"
            }
            $items += $entry
            Copy-Item -LiteralPath $source -Destination $entry.Staged -ErrorAction Stop
            if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $entry.Staged -Algorithm SHA256).Hash) {
                throw "Staging check failed for $name."
            }
        }
        # Back up both files before replacing either executable.
        foreach ($entry in $items) {
            if (Test-Path -LiteralPath $entry.Target -PathType Leaf) {
                Move-Item -LiteralPath $entry.Target -Destination $entry.Backup -ErrorAction Stop
                $entry.BackedUp = $true
            }
        }
        foreach ($entry in $items) {
            Move-Item -LiteralPath $entry.Staged -Destination $entry.Target -ErrorAction Stop
            $entry.Installed = $true
        }
        foreach ($entry in $items) {
            if ($entry.BackedUp) {
                Remove-Item -LiteralPath $entry.Backup -Force -ErrorAction SilentlyContinue
            }
        }
    } catch {
        $failure = $_
        foreach ($entry in $items) {
            try {
                if ($entry.Installed) { Remove-Item -LiteralPath $entry.Target -Force -ErrorAction Stop }
                if ($entry.BackedUp) { Move-Item -LiteralPath $entry.Backup -Destination $entry.Target -ErrorAction Stop }
            } catch {
                Write-Warning "Manual recovery may be required. Previous file retained at $($entry.Backup)."
            }
        }
        throw $failure
    } finally {
        foreach ($entry in $items) {
            Remove-Item -LiteralPath $entry.Staged -Force -ErrorAction SilentlyContinue
        }
        $lock.Dispose()
    }
}

function Get-GoldBotKnownFolder {
    param([Environment+SpecialFolder]$Folder)
    [Environment]::GetFolderPath($Folder, 'DoNotVerify')
}

function Get-LegacyGoldBotCli {
    param(
        [string]$ProfileDir = (Get-GoldBotKnownFolder UserProfile),
        [string]$PathValue = ([Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User'))
    )

    # 旧安装脚本只在默认目录安装单个 CLI，可能同时写入用户和系统 PATH。
    $homeDir = Join-Path $ProfileDir '.goldbot'
    $bin = Join-Path $homeDir 'bin'
    $cli = Join-Path $bin 'goldbot.exe'
    if (!(Path-ContainsDir -PathValue $PathValue -Dir $bin) -or
        !(Test-Path -LiteralPath $cli -PathType Leaf)) { return }
    foreach ($path in $homeDir, $bin, $cli) {
        if ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint) { return }
    }
    foreach ($name in 'goldesk.exe', '.goldbot-install.lock', 'Uninstall-GoldBot.exe') {
        if (Test-Path -LiteralPath (Join-Path $bin $name)) { return }
    }

    # 1.0.0 不支持 --version，执行它会进入交互界面。只读取内置更新地址和版本。
    if ((Get-Item -LiteralPath $cli -Force).Length -gt 64MB) { return }
    $image = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($cli))
    if ($image.StartsWith('MZ') -and
        $image.Contains('https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1') -and
        $image -cmatch 'goldbot/(0\.\d+|1\.0)\.\d+(?![\d.])') {
        return $cli
    }
}

function Remove-LegacyGoldBotCli {
    param([string]$InstallDir, [string]$Legacy)

    if (!$legacy -or [IO.Path]::GetDirectoryName($legacy) -ieq $InstallDir.TrimEnd('\')) { return }
    try {
        Remove-Item -LiteralPath $legacy -ErrorAction Stop
        Write-Host "Removed legacy GoldBot CLI: $legacy"
    } catch {
        throw "Could not remove $legacy. Close the old GoldBot terminal and retry installation."
    }
}

function Install-GoldeskShortcuts {
    param([string]$InstallDir, [string]$ShortcutDir)
    $directories = if ($ShortcutDir) {
        $ShortcutDir
    } else {
        $setup = Get-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\GoldBot' -ErrorAction SilentlyContinue
        $mask = if ($setup.InstallLocation -ieq $InstallDir -and $null -ne $setup.ShortcutMask) { $setup.ShortcutMask } else { 3 }
        if ($mask -band 1) { Get-GoldBotKnownFolder Programs }
        if ($mask -band 2) { Get-GoldBotKnownFolder DesktopDirectory }
    }
    $paths = foreach ($dir in $directories) {
        if (!$dir) { continue }
        $folder = New-Item -ItemType Directory -Force -Path $dir
        Join-Path $folder.FullName 'Goldesk.lnk'
    }
    if (!$paths) { return }
    $target = Join-Path $InstallDir 'goldesk.exe'
    # WScript.Shell cannot set a target outside the system code page.
    $shell = New-Object -ComObject Shell.Application
    foreach ($path in ($paths | Sort-Object -Unique)) {
        if (Test-Path -LiteralPath $path -PathType Container) { throw "A directory blocks the shortcut: $path" }
        $folder = $shell.NameSpace([IO.Path]::GetDirectoryName($path))
        if (Test-Path -LiteralPath $path) {
            $link = $folder.ParseName('Goldesk.lnk').GetLink
            if ($link.Path -ine $target) {
                Write-Warning "Preserving an existing shortcut to another program: $path"
            }
            continue
        }
        # GetLink needs a file. Publish a new shortcut only after Save succeeds.
        $staged = [IO.Path]::ChangeExtension($path, "$([Guid]::NewGuid()).lnk")
        [IO.File]::Open($staged, 'CreateNew', 'Write', 'None').Dispose()
        try {
            $link = $folder.ParseName([IO.Path]::GetFileName($staged)).GetLink
            $link.Path = $target
            $link.WorkingDirectory = $env:USERPROFILE
            $link.Description = 'GoldBot Desktop'
            $link.Save($staged)
            [IO.File]::Move($staged, $path)
        } finally {
            if (Test-Path -LiteralPath $staged) { Remove-Item -LiteralPath $staged -Force }
        }
    }
}

function Install-GoldBot {
    param(
        [string]$Version = "latest",
        [string]$Repo = "GOLDhjy/GoldBot",
        [string]$InstallDir = "$env:USERPROFILE\.goldbot\bin",
        [string]$ArchivePath,
        [string]$SourceDir,
        [string]$Sha256,
        [string]$ShortcutDir,
        [switch]$NoPath,
        [switch]$NoShortcut,
        [switch]$MachinePath
    )
    $InstallDir = [IO.Path]::GetFullPath($InstallDir)
    $tempParent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
    $tempRoot = Join-Path $tempParent ("goldbot-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tempRoot | Out-Null
    try {
        if (!$SourceDir) {
            if (!$ArchivePath) {
                Enable-Tls12
                $tag = $Version
                if ($tag -eq "latest") { $tag = Get-LatestTag -Repo $Repo }
                if ($tag -notmatch '^v[0-9]+(\.[0-9]+){2}([-+][a-zA-Z0-9.-]+)?$') { throw "Invalid release tag." }
                $asset = "goldbot-$tag-windows-x86_64.zip"
                $base = "https://github.com/$Repo/releases/download/$tag"
                $ArchivePath = Join-Path $tempRoot $asset
                $checksums = Join-Path $tempRoot 'SHA256SUMS.txt'
                Write-Host "Downloading $asset ..." -ForegroundColor Cyan
                Invoke-WebRequestCompat -Uri "$base/$asset" -OutFile $ArchivePath
                Invoke-WebRequestCompat -Uri "$base/SHA256SUMS.txt" -OutFile $checksums
                $lines = @(Get-Content -LiteralPath $checksums | Where-Object { ($_ -split '\s+')[-1] -eq "dist/$asset" -or ($_ -split '\s+')[-1] -eq $asset })
                if ($lines.Count -ne 1) { throw "Release checksum not found." }
                $Sha256 = ($lines[0] -split '\s+')[0]
            }
            $archive = (Resolve-Path -LiteralPath $ArchivePath).ProviderPath
            if ($Sha256 -and (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $Sha256) {
                throw "Archive checksum mismatch. No changes were made."
            }
            Expand-GoldBotExecutables -ZipPath $archive -Destination $tempRoot
            $SourceDir = $tempRoot
        }
        Install-GoldBotPair -SourceDir $SourceDir -InstallDir $InstallDir
        if (!$NoPath) {
            if (!(Path-ContainsDir -PathValue $env:PATH -Dir $InstallDir)) {
                $env:PATH = "$InstallDir;$env:PATH"
            }
            Ensure-UserPathContains -InstallDir $InstallDir
            if ($MachinePath) { Ensure-SystemPathContains -InstallDir $InstallDir }
        }
        if (!$NoShortcut) {
            Install-GoldeskShortcuts -InstallDir $InstallDir -ShortcutDir $ShortcutDir
        }
        if (!$NoPath) {
            Remove-LegacyGoldBotCli -InstallDir $InstallDir -Legacy (Get-LegacyGoldBotCli)
        }
        Write-Host "Installed goldbot.exe and goldesk.exe in $InstallDir" -ForegroundColor Green
        Write-Host "Run 'goldbot' in a terminal or 'goldbot gui' to open this directory in Goldesk."
    } finally {
        $full = [IO.Path]::GetFullPath($tempRoot)
        if (([IO.Path]::GetDirectoryName($full) -eq $tempParent.TrimEnd('\')) -and ([IO.Path]::GetFileName($full) -match '^goldbot-install-[0-9a-f]{32}$')) {
            Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($FunctionsOnly) { return }
$bundle = $null
if ($MyInvocation.MyCommand.CommandType -eq 'ExternalScript' -and $PSScriptRoot -and !$ArchivePath -and $Version -eq 'latest') {
    if ((Test-Path -LiteralPath (Join-Path $PSScriptRoot 'goldbot.exe')) -or (Test-Path -LiteralPath (Join-Path $PSScriptRoot 'goldesk.exe'))) {
        $bundle = $PSScriptRoot
    }
}
Install-GoldBot -InstallDir $InstallDir -Version $Version -ArchivePath $ArchivePath -SourceDir $bundle -Sha256 $Sha256 -ShortcutDir $ShortcutDir -NoPath:$NoPath -NoShortcut:$NoShortcut -MachinePath:$MachinePath
