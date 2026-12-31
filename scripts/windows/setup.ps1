# 此脚本由 NSIS 解压到私有临时目录，仅使用随包文件。
param(
    [Parameter(Mandatory = $true)][string]$InstallDir,
    [ValidateRange(0, 3)][int]$ShortcutMask = 3,
    [switch]$Uninstall,
    [ValidatePattern('^[a-f0-9]{32}$')][string]$TestId
)
$ErrorActionPreference = 'Stop'
# 启动向导的程序可能传入不兼容的 PSModulePath，只使用 Windows 自带模块。
$env:PSModulePath = Join-Path $PSHOME 'Modules'
Import-Module Microsoft.PowerShell.Utility
trap {
    if ($TestId -and $TestId -eq $env:GOLDBOT_SETUP_TEST_ID) {
        $log = Join-Path ([IO.Path]::GetTempPath()) "goldbot-setup-$TestId\failure.txt"
        [IO.File]::WriteAllText($log, "$($_.Exception.Message) $($_.ScriptStackTrace)")
    }
    throw
}
if ($env:GOLDBOT_SETUP_TEST_ID -and $TestId -ne $env:GOLDBOT_SETUP_TEST_ID) { throw 'Missing test isolation.' }
$InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\GoldBot'
if ($TestId) {
    # 仅测试版传入编译时生成的标识。所有写入限定在临时目录和一次性注册表子项。
    $sandbox = Join-Path ([IO.Path]::GetTempPath()) "goldbot-setup-$TestId"
    if (!$InstallDir.StartsWith("$sandbox\", [StringComparison]::OrdinalIgnoreCase)) { throw 'Outside test root.' }
    $key = "HKCU:\Software\GoldBot-Setup-Test-$TestId"
    $environment = "HKCU:\Software\GoldBot-Setup-Path-$TestId"
} else {
    $environment = 'HKCU:\Environment'
}

function Set-GoldBotUserPath([string]$Value) {
    $envKey = Get-Item -LiteralPath $environment
    $kind = if ($envKey.GetValueNames() -contains 'Path') { $envKey.GetValueKind('Path') } else { 'ExpandString' }
    if ($Value) {
        Set-ItemProperty -LiteralPath $environment -Name Path -Type $kind -Value $Value
    } elseif ($envKey.GetValueNames() -contains 'Path') {
        Remove-ItemProperty -LiteralPath $environment -Name Path
    }
}

function Remove-GoldeskLink([string]$Directory) {
    if (!$Directory) { return }
    $file = Join-Path $Directory 'Goldesk.lnk'
    if (!(Test-Path -LiteralPath $file -PathType Leaf)) { return }
    $link = (New-Object -ComObject Shell.Application).NameSpace($Directory).ParseName('Goldesk.lnk').GetLink
    if ($link.Path -ieq (Join-Path $InstallDir 'goldesk.exe')) {
        Remove-Item -LiteralPath $file -Force
    }
}

$info = Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue
if ($info -and $info.InstallLocation -ine $InstallDir) { throw 'Use the registered installation directory.' }
$marker = Join-Path $InstallDir '.goldbot-install.lock'
$managed = Test-Path -LiteralPath $marker -PathType Leaf
$programs = 'goldbot.exe', 'goldesk.exe'
$uninstaller = 'Uninstall-GoldBot.exe'
$userPath = (Get-Item -LiteralPath $environment).GetValue('Path', '', 'DoNotExpandEnvironmentNames')
if ($TestId) {
    $menu = Join-Path $sandbox '开始菜单\程序'
    $desktop = Join-Path $sandbox '同步目录\桌面'
} else {
    $menu = [Environment]::GetFolderPath('Programs', 'DoNotVerify')
    $desktop = [Environment]::GetFolderPath('DesktopDirectory', 'DoNotVerify')
}

if ($Uninstall) {
    if (!$info -or !$managed) { throw 'This is not the registered installation.' }
    $lock = [IO.File]::Open($marker, 'Open', 'ReadWrite', 'None')
    try {
        $running = Get-Process -Name goldbot,goldesk -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and [IO.Path]::GetDirectoryName($_.Path) -ieq $InstallDir }
        if ($running) { throw 'Close GoldBot and Goldesk before uninstalling.' }
        foreach ($name in $programs) {
            $file = Join-Path $InstallDir $name
            if (Test-Path -LiteralPath $file -PathType Leaf) { Remove-Item -LiteralPath $file -Force }
        }
        if ($info.ShortcutMask -band 1) { Remove-GoldeskLink $menu }
        if ($info.ShortcutMask -band 2) { Remove-GoldeskLink $desktop }
        if ($info.PathAdded) {
            $remaining = @($userPath -split ';' | Where-Object { $_.Trim().TrimEnd('\') -ine $InstallDir })
            Set-GoldBotUserPath ($remaining -join ';')
        }
        Remove-Item -LiteralPath $key -Force
    } finally {
        $lock.Dispose()
    }
    Remove-Item -LiteralPath $marker -Force
    return
}

# 与独立脚本共用旧版识别和双程序替换逻辑，向导自行管理 PATH 和快捷方式。
. (Join-Path $PSScriptRoot 'install.ps1') -InstallDir $InstallDir -FunctionsOnly
$legacyOptions = @{}
if ($TestId) { $legacyOptions = @{ ProfileDir = $sandbox; PathValue = $userPath } }
foreach ($name in $programs) {
    if (!(Test-Path -LiteralPath (Join-Path $PSScriptRoot $name) -PathType Leaf)) { throw 'Incomplete offline installer.' }
    $target = Join-Path $InstallDir $name
    if (!$managed -and (Test-Path -LiteralPath $target) -and
        $target -ine (Get-LegacyGoldBotCli @legacyOptions)) {
        throw 'Choose a separate directory for the installed copy.'
    }
}
$uninstallPath = Join-Path $InstallDir $uninstaller
if (!$info -and (Test-Path -LiteralPath $uninstallPath)) { throw 'Unrecognized uninstaller in the selected directory.' }
Install-GoldBotPair -SourceDir $PSScriptRoot -InstallDir $InstallDir
# 先登记归属和卸载入口，PATH 或快捷方式写入失败后仍可修复或卸载。
if (!$info) { New-Item -Path $key -Force | Out-Null }
Set-ItemProperty -LiteralPath $key -Name InstallLocation -Value $InstallDir
Copy-Item -LiteralPath (Join-Path $PSScriptRoot $uninstaller) -Destination $uninstallPath -Force
# GUI 和 CLI 可以独立更新两个程序，因此卸载项不缓存安装时的版本。
$values = @{
    DisplayName = 'GoldBot (Goldesk)'
    DisplayIcon = (Join-Path $InstallDir 'goldesk.exe')
    UninstallString = ('"{0}"' -f $uninstallPath)
    QuietUninstallString = ('"{0}" /S' -f $uninstallPath)
    NoModify = 1
    NoRepair = 1
    ShortcutMask = $ShortcutMask
}
foreach ($entry in $values.GetEnumerator()) {
    Set-ItemProperty -LiteralPath $key -Name $entry.Key -Value $entry.Value
}
if (!(Path-ContainsDir -PathValue $userPath -Dir $InstallDir)) {
    Set-GoldBotUserPath $(if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir })
    Set-ItemProperty -LiteralPath $key -Name PathAdded -Value 1
}
$selected = @()
if ($ShortcutMask -band 1) { $selected += $menu }
if ($ShortcutMask -band 2) { $selected += $desktop }
foreach ($directory in @($menu, $desktop) | Sort-Object -Unique) {
    if (!$directory) { continue }
    if ($selected -contains $directory) {
        Install-GoldeskShortcuts -InstallDir $InstallDir -ShortcutDir $directory
    } else {
        Remove-GoldeskLink $directory
    }
}
# 快捷方式或登记失败时保留旧入口，修复成功后再清理。
Remove-LegacyGoldBotCli -InstallDir $InstallDir -Legacy (Get-LegacyGoldBotCli @legacyOptions)
