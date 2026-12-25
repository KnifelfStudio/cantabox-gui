; Windows 安装程序。由 scripts/package-windows.sh 调用，传入 VERSION、SRC（要装的文件）、OUT、ICON
Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

; 与 src/windows.rs 一致（有单测）。TUN 服务装在 SERVICE_DIR，卸载服务会整个删掉它，所以应用不能装进去
!define SERVICE "CantaBoxTun"
!define SERVICE_DIR "$PROGRAMFILES64\CantaBox"
!define UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\CantaBoxGUI"

Name "CantaBox"
OutFile "${OUT}"
InstallDir "$PROGRAMFILES64\CantaBox GUI"
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString Running ${LANG_ENGLISH} "CantaBox is running. Quit it from the tray icon, then try again."
LangString Running ${LANG_SIMPCHINESE} "CantaBox 正在运行。请先从托盘图标退出，再重试。"

; 在跑的程序打不开写。不代为强杀：那样内核会留下，系统代理也不会还原
!macro RefuseIfOpen File
  ${If} ${FileExists} "$INSTDIR\${File}"
    ClearErrors
    FileOpen $0 "$INSTDIR\${File}" a
    ${If} ${Errors}
      MessageBox MB_OK|MB_ICONEXCLAMATION "$(Running)" /SD IDOK
      SetErrorLevel 2
      Abort
    ${EndIf}
    FileClose $0
  ${EndIf}
!macroend

!macro RefuseIfRunning
  !insertmacro RefuseIfOpen "cantabox-gui.exe"
  !insertmacro RefuseIfOpen "mihomo.exe"
  !insertmacro RefuseIfOpen "sing-box.exe"
!macroend

Function .onInit
  !insertmacro RefuseIfRunning
FunctionEnd

Function un.onInit
  !insertmacro RefuseIfRunning
FunctionEnd

Section
  SetRegView 64
  SetShellVarContext all
  SetOutPath "$INSTDIR"
  File /r "${SRC}\*"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\CantaBox.lnk" "$INSTDIR\cantabox-gui.exe" "" "$INSTDIR\app-icon.ico"
  WriteRegStr HKLM "${UNINSTALL}" "DisplayName" "CantaBox"
  WriteRegStr HKLM "${UNINSTALL}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTALL}" "Publisher" "KnifelfStudio"
  WriteRegStr HKLM "${UNINSTALL}" "DisplayIcon" "$INSTDIR\app-icon.ico"
  WriteRegStr HKLM "${UNINSTALL}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTALL}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINSTALL}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINSTALL}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTALL}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext all
  ; 主设计 §8：连 TUN 服务一起移除。Stop-Service 会等它停下
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "if (Get-Service ${SERVICE} -ErrorAction SilentlyContinue) { Stop-Service ${SERVICE} -Force; sc.exe delete ${SERVICE} }"`
  Pop $0
  RMDir /r "${SERVICE_DIR}"
  ; 开机启动项（提权的是当前用户时才删得到；换了管理员账户提权的话留着，指向的程序已经没了）
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "CantaBox"
  ; clash:// 还指着我们才删：用户后来可能把它交给了别的客户端
  ReadRegStr $0 HKCU "Software\Classes\clash\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\cantabox-gui.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\clash"
  ${EndIf}
  Delete "$SMPROGRAMS\CantaBox.lnk"
  DeleteRegKey HKLM "${UNINSTALL}"
  ; 只删自己装的文件：卸载程序被拷到别处运行时，递归删目录会删掉别人的东西
  Delete "$INSTDIR\geo\geoip.metadb"
  Delete "$INSTDIR\geo\GeoSite.dat"
  Delete "$INSTDIR\geo\GeoIP.dat"
  Delete "$INSTDIR\geo\ASN.mmdb"
  RMDir "$INSTDIR\geo"
  Delete "$INSTDIR\cantabox-gui.exe"
  Delete "$INSTDIR\mihomo.exe"
  Delete "$INSTDIR\sing-box.exe"
  Delete "$INSTDIR\libcronet.dll"
  Delete "$INSTDIR\app-icon.ico"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD-PARTY.md"
  Delete "$INSTDIR\THIRD-PARTY-RUST.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
