# 使用与发行包相同的 NSIS 脚本，仅在编译时指定隔离目录及一次性注册表项。
param(
    [Parameter(Mandatory = $true)][string]$ArchivePath,
    [string]$MakeNSIS
)
$ErrorActionPreference = 'Stop'
$zip = Get-Item -LiteralPath $ArchivePath
if ($zip.BaseName -notmatch '^goldbot-v(.+)-windows-x86_64$') { throw 'Unexpected Windows ZIP name.' }
$version = $Matches[1]
$setup = Get-Item -LiteralPath (Join-Path $zip.DirectoryName ($zip.BaseName + '-Setup.exe'))
if ($setup.VersionInfo.ProductVersion -cne $version) { throw 'Setup version mismatch.' }
$checksums = Get-Content -LiteralPath (Join-Path $zip.DirectoryName 'SHA256SUMS.txt')
foreach ($file in $zip, $setup) {
    $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash
    if ($checksums -notcontains "$hash  $($file.Name)") { throw "Checksum mismatch for $($file.Name)." }
}

$id = [Guid]::NewGuid().ToString('N')
$parent = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$work = Join-Path $parent "goldbot-setup-$id"
$key = "HKCU:\Software\GoldBot-Setup-Test-$id"
$installer = Join-Path $work 'Test-Setup.exe'
$payload = Join-Path $work 'payload'
$bin = Join-Path $work '安装 目录'
$cli = Join-Path $bin 'goldbot.exe'
$desk = Join-Path $bin 'goldesk.exe'
$marker = Join-Path $bin '.goldbot-install.lock'
$uninstaller = Join-Path $bin 'Uninstall-GoldBot.exe'
$menu = Join-Path $work '开始菜单\程序\Goldesk.lnk'
$desktop = Join-Path $work '同步目录\桌面\Goldesk.lnk'
$environment = "HKCU:\Software\GoldBot-Setup-Path-$id"
$originalPath = '%USERPROFILE%\Existing;C:\Another'
$originalId = $env:GOLDBOT_SETUP_TEST_ID

function Invoke-Setup([string]$Options = '', [switch]$ExpectFailure) {
    $log = Join-Path $work 'failure.txt'
    $p = Start-Process -FilePath $installer -ArgumentList "/S $Options /D=$bin" -Wait -PassThru -WindowStyle Hidden
    if (($p.ExitCode -eq 0) -eq $ExpectFailure.IsPresent) {
        if (Test-Path -LiteralPath $log) { Write-Host ([IO.File]::ReadAllText($log)) }
        throw "Unexpected Setup exit code $($p.ExitCode) for $Options"
    }
    if (Test-Path -LiteralPath $log) { Remove-Item -LiteralPath $log }
}

function Assert-UserPath([string]$Expected) {
    $envKey = Get-Item -LiteralPath $environment
    if ($envKey.GetValue('Path', '', 'DoNotExpandEnvironmentNames') -cne $Expected -or
        $envKey.GetValueKind('Path') -ne 'ExpandString') { throw 'Unexpected user PATH or registry type.' }
}

function Assert-Setup([int]$Mask) {
    $info = Get-ItemProperty -LiteralPath $key
    if ($info.InstallLocation -ine $bin -or $info.UninstallString -ine ('"{0}"' -f $uninstaller) -or
        $info.ShortcutMask -ne $Mask -or !(Test-Path -LiteralPath $marker -PathType Leaf) -or
        !(Test-Path -LiteralPath $uninstaller -PathType Leaf)) { throw 'Incorrect installation registration.' }
    foreach ($exe in $cli, $desk) {
        $source = Join-Path $payload ([IO.Path]::GetFileName($exe))
        if ((Get-FileHash -LiteralPath $exe).Hash -ne (Get-FileHash -LiteralPath $source).Hash) { throw 'Binary mismatch.' }
    }
    Assert-UserPath "$originalPath;$bin"
    foreach ($path in $menu, $desktop) {
        $flag = if ($path -eq $menu) { 1 } else { 2 }
        if ($Mask -band $flag) {
            $folder = (New-Object -ComObject Shell.Application).NameSpace([IO.Path]::GetDirectoryName($path))
            if (!(Test-Path -LiteralPath $path) -or $folder.ParseName('Goldesk.lnk').GetLink.Path -ine $desk) {
                throw "Wrong shortcut: $path"
            }
        } elseif (Test-Path -LiteralPath $path) { throw "Unchecked shortcut created: $path" }
    }
}

function Invoke-Uninstall {
    $p = Start-Process -FilePath $uninstaller -ArgumentList '/S' -Wait -PassThru -WindowStyle Hidden
    if ($p.ExitCode -ne 0) { throw 'Uninstaller failed.' }
    foreach ($item in $key, $cli, $desk, $uninstaller, $marker, $menu, $desktop) {
        if (Test-Path -LiteralPath $item) { throw "Unexpected uninstall residue: $item" }
    }
}

if ((Test-Path -LiteralPath $key) -or (Test-Path -LiteralPath $environment)) { throw 'Unexpected existing test registration.' }
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $env:GOLDBOT_SETUP_TEST_ID = $id
    New-Item -Path $environment | Out-Null
    Set-ItemProperty -LiteralPath $environment -Name Path -Type ExpandString -Value $originalPath
    Expand-Archive -LiteralPath $zip.FullName -DestinationPath $payload
    & (Join-Path $PSScriptRoot 'windows\build-setup.ps1') -Payload $payload -Output $installer -Version $version -MakeNSIS $MakeNSIS -TestId $id

    New-Item -ItemType Directory -Path $bin | Out-Null
    [IO.File]::WriteAllText($desk, 'portable')
    Invoke-Setup -ExpectFailure
    if ([IO.File]::ReadAllText($desk) -ne 'portable' -or (Test-Path -LiteralPath $marker)) { throw 'Portable copy was modified.' }
    Remove-Item -LiteralPath $desk
    Invoke-Setup
    Assert-Setup 3

    $data = Join-Path $bin 'user-data.txt'
    [IO.File]::WriteAllText($data, 'keep')
    [IO.File]::WriteAllText($cli, 'old CLI')
    [IO.File]::WriteAllText($desk, 'old desktop')
    Invoke-Setup '/SHORTCUTS=1'
    Assert-Setup 1
    # 模拟 CLI 更新调用安装脚本，只替换卸载项查询和已知目录，验证不会补建已取消的桌面项。
    & {
        . (Join-Path $payload 'install.ps1') -InstallDir $bin -NoShortcut -NoPath
        $registration = Get-ItemProperty -LiteralPath $key
        function Get-ItemProperty {
            param($LiteralPath, $ErrorAction)
            if ($LiteralPath -ine 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\GoldBot') {
                throw 'Unexpected registration lookup.'
            }
            $registration
        }
        function Get-GoldBotKnownFolder {
            param($Folder)
            if ($Folder -eq 'Programs') { return [IO.Path]::GetDirectoryName($menu) }
            throw "Unexpected shortcut folder after upgrade: $Folder"
        }
        Install-GoldBot -InstallDir $bin -NoPath -SourceDir $payload
    }
    Assert-Setup 1
    Invoke-Setup
    Assert-Setup 1
    Invoke-Setup '/SHORTCUTS=2'
    Assert-Setup 2
    Invoke-Setup '/SHORTCUTS=0'
    Assert-Setup 0
    Invoke-Setup '/SHORTCUTS=3'
    Assert-Setup 3

    Invoke-Uninstall
    Assert-UserPath $originalPath
    if ([IO.File]::ReadAllText($data) -ne 'keep') { throw 'Uninstall modified user data.' }

    # 旧脚本可能把默认目录放在新安装目录前面。模拟旧版内置标识，不运行待识别的文件。
    $legacyDir = (New-Item -ItemType Directory -Path (Join-Path $work '.goldbot\bin') -Force).FullName
    $legacyCli = Join-Path $legacyDir 'goldbot.exe'
    $legacyData = Join-Path $legacyDir 'keep.txt'
    $legacyImage = 'MZ goldbot/1.0.0GOLDhjy/GoldBot https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1'
    [IO.File]::WriteAllText($legacyCli, $legacyImage)
    [IO.File]::WriteAllText($legacyData, 'keep')
    $originalPath = "$legacyDir;$originalPath"

    # 从脚本安装迁移，模拟桌面路径被占用。失败后允许重新安装，保留原有的 PATH 项。
    & (Join-Path $payload 'install.ps1') -InstallDir $bin -NoShortcut -NoPath
    Set-ItemProperty -LiteralPath $environment -Name Path -Type ExpandString -Value "$originalPath;$bin"
    New-Item -ItemType Directory -Path $desktop | Out-Null
    Invoke-Setup -ExpectFailure
    if (!(Test-Path -LiteralPath $key)) { throw 'Missing registration after shortcut failure.' }
    if ([IO.File]::ReadAllText($legacyCli) -cne $legacyImage) { throw 'Failed installation removed the legacy CLI.' }
    Remove-Item -LiteralPath $desktop
    Invoke-Setup
    Assert-Setup 3
    if ((Test-Path -LiteralPath $legacyCli) -or [IO.File]::ReadAllText($legacyData) -cne 'keep') {
        throw 'Legacy CLI cleanup failed or modified unrelated data.'
    }
    $savedPath = $env:Path
    try {
        $env:Path = "$legacyDir;$bin;$savedPath"
        $resolved = (Get-Command goldbot).Source
        if ($resolved -ine $cli) { throw "Expected $cli on PATH, got $resolved." }
        if ((goldbot --version | Out-String).Trim() -cne "GoldBot $version") { throw 'Wrong CLI version on PATH.' }
    } finally { $env:Path = $savedPath }
    Invoke-Uninstall
    Assert-UserPath "$originalPath;$bin"

    # 同目录升级只接受可识别的旧 CLI，不能接管任意同名程序。
    $bin = $legacyDir
    $cli = $legacyCli
    $desk = Join-Path $bin 'goldesk.exe'
    $marker = Join-Path $bin '.goldbot-install.lock'
    $uninstaller = Join-Path $bin 'Uninstall-GoldBot.exe'
    Set-ItemProperty -LiteralPath $environment -Name Path -Type ExpandString -Value $originalPath
    [IO.File]::WriteAllText($cli, 'unrelated')
    Invoke-Setup -ExpectFailure
    if ([IO.File]::ReadAllText($cli) -cne 'unrelated') { throw 'Unknown CLI was overwritten.' }
    [IO.File]::WriteAllText($cli, $legacyImage)
    Invoke-Setup '/SHORTCUTS=0'
    if ((Get-FileHash -LiteralPath $cli).Hash -ne (Get-FileHash -LiteralPath (Join-Path $payload 'goldbot.exe')).Hash) {
        throw 'In-place legacy migration failed.'
    }
    Invoke-Uninstall
    Assert-UserPath $originalPath
    if ([IO.File]::ReadAllText($legacyData) -cne 'keep') { throw 'Legacy data lost.' }
    Write-Host 'OK: checksums, version, portable protection, fresh install, Setup and script upgrades, shortcuts 3/1/1/2/0/3, legacy migration, repair, uninstall, user data and PATH.'
} finally {
    $env:GOLDBOT_SETUP_TEST_ID = $originalId
    if (Test-Path -LiteralPath $key) { Remove-Item -LiteralPath $key -Force }
    if (Test-Path -LiteralPath $environment) { Remove-Item -LiteralPath $environment -Force }
    $full = [IO.Path]::GetFullPath($work)
    if ([IO.Path]::GetDirectoryName($full) -eq $parent.TrimEnd('\') -and [IO.Path]::GetFileName($full) -eq "goldbot-setup-$id") {
        Remove-Item -LiteralPath $full -Force -Recurse
    }
}
