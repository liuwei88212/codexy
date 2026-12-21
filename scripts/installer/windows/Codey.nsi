Unicode true

!include "MUI2.nsh"
!include "FileFunc.nsh"

!ifndef VERSION
  !define VERSION "0.1.0"
!endif

!ifndef PROJECT_ROOT
  !define PROJECT_ROOT "..\..\.."
!endif
!ifndef BINARY_DIR
  !define BINARY_DIR "${PROJECT_ROOT}\target\release"
!endif
!ifndef OUTPUT_DIR
  !define OUTPUT_DIR "${PROJECT_ROOT}\dist\windows"
!endif
!ifdef FILE_VERSION
  VIProductVersion "${FILE_VERSION}"
  VIAddVersionKey "ProductName" "Codey"
  VIAddVersionKey "FileDescription" "Codey Setup"
  VIAddVersionKey "FileVersion" "${VERSION}"
  VIAddVersionKey "ProductVersion" "${VERSION}"
  VIAddVersionKey "LegalCopyright" "Codey contributors"
!endif
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Codey"

Name "Codey"
OutFile "${OUTPUT_DIR}\Codey-${VERSION}-windows-x64-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\Codey"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma
Icon "${PROJECT_ROOT}\backend\icons\Codey.ico"

!define MUI_ABORTWARNING
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Var Isolated

; 仅供独立解包：必须静默指定新目录，避免改写已安装版本、注册表或快捷方式。
Function .onInit
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "/ISOLATED" $1
  IfErrors done
  IfSilent +2
  Abort
  StrCpy $Isolated "1"
  StrCmp $INSTDIR "$LOCALAPPDATA\Programs\Codey" refused
  ReadRegStr $2 HKCU "${UNINSTALL_KEY}" "InstallLocation"
  StrCmp $INSTDIR $2 refused
  IfFileExists "$INSTDIR\." refused done
  refused:
    SetErrorLevel 2
    Abort
  done:
FunctionEnd

Section "Codey" SEC_CODEY
  SectionIn RO
  SetOutPath "$INSTDIR"
  File "/oname=Codey.exe" "${BINARY_DIR}\codey.exe"
  File "${BINARY_DIR}\codey-fastctx.exe"
  File "${BINARY_DIR}\olem.exe"
  File "${PROJECT_ROOT}\README.md"
  File "${PROJECT_ROOT}\LICENSE"
  File "${PROJECT_ROOT}\THIRD_PARTY_NOTICES.md"
  SetOutPath "$INSTDIR\licenses\FastCtx"
  File "${PROJECT_ROOT}\licenses\FastCtx\LICENSE-APACHE"
  File "${PROJECT_ROOT}\licenses\FastCtx\NOTICE"
  SetOutPath "$INSTDIR\licenses\Olem"
  File "${BINARY_DIR}\licenses\Olem\LICENSE"
  File "${BINARY_DIR}\licenses\Olem\THIRD_PARTY_NOTICES.md"
  SetOutPath "$INSTDIR\licenses\ComputerUse"
  File "${PROJECT_ROOT}\vendor\ComputerUse\LICENSE"
  SetOutPath "$INSTDIR"
  ; 更新助手在安装结束后读回这个标记，确认文件真的落到了目标目录：
  ; 静默安装失败时 NSIS 往往仍以 0 退出，只看退出码会把"装到别处/没换文件"
  ; 误判为成功。
  FileOpen $0 "$INSTDIR\version.txt" w
  FileWrite $0 "${VERSION}$\r$\n"
  FileClose $0

  StrCmp $Isolated "1" done
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\Codey"
  CreateShortcut "$SMPROGRAMS\Codey\Codey.lnk" "$INSTDIR\Codey.exe" "" "$INSTDIR\Codey.exe" 0
  CreateShortcut "$SMPROGRAMS\Codey\Uninstall Codey.lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Codey"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\Codey.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  done:
SectionEnd

Section "Desktop shortcut" SEC_DESKTOP
  StrCmp $Isolated "1" +2
  CreateShortcut "$DESKTOP\Codey.lnk" "$INSTDIR\Codey.exe" "" "$INSTDIR\Codey.exe" 0
SectionEnd

Section "Uninstall"
  Delete "$DESKTOP\Codey.lnk"
  Delete "$SMPROGRAMS\Codey\Codey.lnk"
  Delete "$SMPROGRAMS\Codey\Uninstall Codey.lnk"
  RMDir "$SMPROGRAMS\Codey"
  Delete "$INSTDIR\Codey.exe"
  Delete "$INSTDIR\codey-fastctx.exe"
  Delete /REBOOTOK "$INSTDIR\olem.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\THIRD_PARTY_NOTICES.md"
  Delete "$INSTDIR\version.txt"
  Delete "$INSTDIR\licenses\FastCtx\LICENSE-APACHE"
  Delete "$INSTDIR\licenses\FastCtx\NOTICE"
  RMDir "$INSTDIR\licenses\FastCtx"
  Delete "$INSTDIR\licenses\Olem\LICENSE"
  Delete "$INSTDIR\licenses\Olem\THIRD_PARTY_NOTICES.md"
  RMDir "$INSTDIR\licenses\Olem"
  Delete "$INSTDIR\licenses\ComputerUse\LICENSE"
  RMDir "$INSTDIR\licenses\ComputerUse"
  RMDir "$INSTDIR\licenses"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
