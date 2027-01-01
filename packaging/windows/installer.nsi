; Windows 安装程序。由 scripts/package-windows.sh 调用，传入 VERSION、SRC（要装的文件）、OUT、ICON
Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

; 与 src/platform/windows.rs 一致（有单测）。TUN 服务装在 SERVICE_DIR，卸载服务会整个删掉它，所以应用不能装进去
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
!define MUI_PAGE_CUSTOMFUNCTION_SHOW ShowPlace
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE LeavePlace
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString Running ${LANG_ENGLISH} "CantaBox is running. Quit it from the tray icon, then try again."
LangString Running ${LANG_SIMPCHINESE} "CantaBox 正在运行。请先从托盘图标退出，再重试。"
LangString Installed ${LANG_ENGLISH} "CantaBox is already installed here and will be updated in place. To move it, uninstall it first, then install again."
LangString Installed ${LANG_SIMPCHINESE} "CantaBox 已经装在这里，会在原处更新。要换地方，先卸载再装。"
LangString BadPlace ${LANG_ENGLISH} "CantaBox cannot be installed here: ${SERVICE_DIR} belongs to its TUN service and is deleted along with it. Choose another folder."
LangString BadPlace ${LANG_SIMPCHINESE} "不能装在这里：${SERVICE_DIR} 是 TUN 服务的目录，卸载服务时会整个删掉。请换一个文件夹。"

; 以前装在哪；空 = 没装过
Var Installed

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

; 拦下服务目录、它里面、外面包着它的目录。退出码不能是 2：升级脚本见了 2 会当成程序还没退完，一直重试
; ponytail: 不认 8.3 短名（C:\PROGRA~1\…），要手敲才会有；真有人碰到再加 GetLongPathName
Function CheckPlace
  ${If} $Installed != ""
    Return
  ${EndIf}
  ; 去掉 `..`、重复的反斜杠；两边都以一个反斜杠结尾，“CantaBox GUI”才不会算在“CantaBox”里
  System::Call 'kernel32::GetFullPathName(t "$INSTDIR\", i ${NSIS_MAX_STRLEN}, t .r0, p 0)'
  StrCpy $1 "${SERVICE_DIR}\"
  StrLen $2 $1
  StrCpy $3 $0 $2
  StrLen $2 $0
  StrCpy $4 $1 $2
  ; 比较不分大小写
  ${If} $3 == $1
  ${OrIf} $4 == $0
    MessageBox MB_OK|MB_ICONEXCLAMATION "$(BadPlace)" /SD IDOK
    SetErrorLevel 3
    Abort
  ${EndIf}
FunctionEnd

Function .onInit
  ; 装过的装回原处：应用内升级是静默安装，不看这个的话会在缺省位置又装一份
  SetRegView 64
  ReadRegStr $0 HKLM "${UNINSTALL}" "InstallLocation"
  ${If} $0 != ""
  ${AndIf} ${FileExists} "$0\cantabox-gui.exe"
    StrCpy $Installed $0
    StrCpy $INSTDIR $0
  ${EndIf}
  ; 静默安装没有选位置那一页
  ${If} ${Silent}
    Call CheckPlace
  ${EndIf}
  !insertmacro RefuseIfRunning
FunctionEnd

Function ShowPlace
  ; 挪地方要连开机启动、链接登记一起改，不给改
  ${If} $Installed != ""
    SendMessage $mui.DirectoryPage.Text ${WM_SETTEXT} 0 "STR:$(Installed)"
    EnableWindow $mui.DirectoryPage.Directory 0
    EnableWindow $mui.DirectoryPage.BrowseButton 0
  ${EndIf}
FunctionEnd

Function LeavePlace
  Call CheckPlace
  ; `.onInit` 里查的是缺省位置，选的这个里面也可能有一份在跑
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
  ; 前面拦过又改对了的，别带着那时的退出码。只能放最后：装到一半失败的不能报成功
  SetErrorLevel 0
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
  nsExec::ExecToLog `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "Get-ScheduledTask -TaskName 'CantaBox-*' -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$$false"`
  ; 链接还指着我们才删：用户后来可能把它交给了别的客户端
  ReadRegStr $0 HKCU "Software\Classes\clash\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\cantabox-gui.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\clash"
  ${EndIf}
  ReadRegStr $0 HKCU "Software\Classes\sing-box\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\cantabox-gui.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\sing-box"
  ${EndIf}
  ReadRegStr $0 HKCU "Software\Classes\singbox\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\cantabox-gui.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\singbox"
  ${EndIf}
  ReadRegStr $0 HKCU "Software\Classes\cantabox\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\cantabox-gui.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\cantabox"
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
