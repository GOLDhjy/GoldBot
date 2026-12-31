; 当前用户安装。向导和静默安装共用同一份离线脚本及两个程序。
Unicode true
RequestExecutionLevel user
ManifestDPIAware true
SetFont "Microsoft YaHei UI" 9
SetCompressor /SOLID lzma
Name "GoldBot ${VERSION}"
OutFile "${OUTPUT}"
BrandingText "GoldBot  ${VERSION}  ·  Windows x64"
VIProductVersion "${FILEVERSION}"
VIAddVersionKey "ProductName" "GoldBot"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "GoldBot 安装向导"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "GoldBot contributors"

!include MUI2.nsh
!include Sections.nsh
!include FileFunc.nsh
!include x64.nsh
!define MUI_ICON "..\..\crates\goldesk\assets\goldesk.ico"
!define MUI_UNICON "${MUI_ICON}"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${BANNER}"
!define MUI_UNWELCOMEFINISHPAGE_BITMAP "${BANNER}"
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_NODESC
!define MUI_WELCOMEPAGE_TITLE "欢迎安装 GoldBot ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "此向导将为当前用户安装 Goldesk 和 GoldBot，并将安装目录添加到用户 PATH。$\r$\n$\r$\n请先退出 Goldesk 和 GoldBot。向导会自动清理默认目录中识别到的旧版单独安装的终端程序，保留配置和会话。$\r$\n$\r$\n单击“下一步”继续。"
!insertmacro MUI_PAGE_WELCOME
!define MUI_DIRECTORYPAGE_TEXT_TOP "选择安装目录。升级时请保留原安装位置。解压后直接运行的便携副本应存放在其他目录。"
!insertmacro MUI_PAGE_DIRECTORY
!define MUI_PAGE_HEADER_TEXT "选择快捷方式"
!define MUI_PAGE_HEADER_SUBTEXT "选择从哪里打开 Goldesk。"
!define MUI_COMPONENTSPAGE_TEXT_TOP "两个程序将一起安装。你可以取消勾选不需要的快捷方式。"
!define MUI_COMPONENTSPAGE_TEXT_COMPLIST "安装内容"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_TITLE "GoldBot ${VERSION} 安装完成"
!define MUI_FINISHPAGE_TEXT "现在可以启动 Goldesk。$\r$\n$\r$\n要使用终端工具，请关闭并重新打开终端应用，再运行 goldbot --version 确认版本。"
!define MUI_FINISHPAGE_RUN "$INSTDIR\goldesk.exe"
!define MUI_FINISHPAGE_RUN_TEXT "启动 Goldesk"
!insertmacro MUI_PAGE_FINISH
!define MUI_UNCONFIRMPAGE_TEXT_TOP "将移除 GoldBot、Goldesk 和本次安装的快捷方式。你的配置、会话和项目文件会保留。请先退出运行中的程序。"
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH
!insertmacro MUI_LANGUAGE "SimpChinese"

!ifdef TEST_ID
  !define REGKEY "Software\GoldBot-Setup-Test-${TEST_ID}"
  !define TEST_ARGS "-TestId ${TEST_ID}"
  InstallDir "$TEMP\goldbot-setup-${TEST_ID}\安装 目录"
!else
  !define REGKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\GoldBot"
  !define TEST_ARGS ""
  InstallDir "$PROFILE\.goldbot\bin"
!endif
InstallDirRegKey HKCU "${REGKEY}" "InstallLocation"
!define PS '"$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\setup.ps1" -InstallDir "$INSTDIR" ${TEST_ARGS}'

Section "!Goldesk 桌面应用和 GoldBot 终端工具" Core
  SectionIn RO
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "setup.ps1"
  File "${PAYLOAD}\install.ps1"
  File "${PAYLOAD}\goldbot.exe"
  File "${PAYLOAD}\goldesk.exe"
  WriteUninstaller "$PLUGINSDIR\Uninstall-GoldBot.exe"
SectionEnd

Section "开始菜单快捷方式" Menu
SectionEnd

Section "桌面快捷方式" Desktop
SectionEnd

Section -Install
  SectionGetFlags ${Menu} $0
  IntOp $0 $0 & 1
  SectionGetFlags ${Desktop} $1
  IntOp $1 $1 & 1
  IntOp $1 $1 << 1
  IntOp $0 $0 | $1
  DetailPrint "正在安装应用并设置当前用户的快捷方式…"
  nsExec::ExecToLog '${PS} -ShortcutMask $0'
  Pop $0
  ${If} $0 != 0
    MessageBox MB_OK|MB_ICONSTOP "安装失败。请退出运行中的程序，确认目录可写，且没有未安装的同名程序。升级请使用原安装目录。详情见安装日志。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  !ifndef TEST_ID
    SendMessage ${HWND_BROADCAST} ${WM_SETTINGCHANGE} 0 "STR:Environment" /TIMEOUT=2000
  !endif
  SetOutPath "$PROFILE"
SectionEnd

Function .onInit
  SetShellVarContext current
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "需要 64 位 Windows。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  ReadRegDWORD $0 HKCU "${REGKEY}" "ShortcutMask"
  ${If} ${Errors}
    StrCpy $0 3
  ${EndIf}
  ; 静默部署和交互界面使用相同的选择位。1 为菜单，2 为桌面。
  ${GetParameters} $1
  ${GetOptions} $1 "/SHORTCUTS=" $2
  ${IfNot} ${Errors}
    StrCpy $0 $2
  ${EndIf}
  IntOp $1 $0 & 1
  ${If} $1 == 0
    !insertmacro UnselectSection ${Menu}
  ${EndIf}
  IntOp $1 $0 & 2
  ${If} $1 == 0
    !insertmacro UnselectSection ${Desktop}
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetShellVarContext current
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File "setup.ps1"
  DetailPrint "正在移除程序，保留用户数据…"
  nsExec::ExecToLog '${PS} -Uninstall'
  Pop $0
  ${If} $0 != 0
    MessageBox MB_OK|MB_ICONSTOP "卸载失败。请关闭正在运行的 GoldBot 和 Goldesk 后重试。" /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  !ifndef TEST_ID
    SendMessage ${HWND_BROADCAST} ${WM_SETTINGCHANGE} 0 "STR:Environment" /TIMEOUT=2000
  !endif
  Delete "$INSTDIR\Uninstall-GoldBot.exe"
  RMDir "$INSTDIR"
SectionEnd
