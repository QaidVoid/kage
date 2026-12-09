; Windows installer for the kage desktop client, with the kage command
; line beside it. The release workflow stages kage-desktop.exe and
; kage.exe in one folder and runs makensis with VERSION and SOURCE_DIR
; defined; a plain `makensis kage.nsi` builds a placeholder installer
; from whatever the default source folder holds.
;
; This is a per-user install, like the engine the app installs for
; itself: the files go under %LOCALAPPDATA%\Programs\kage, nothing asks
; for elevation, and the uninstaller registers under HKCU so it shows
; in Apps & features for the same user.

Unicode true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "WinMessages.nsh"

!ifndef VERSION
  !define VERSION "0.0.0"
!endif
!ifndef SOURCE_DIR
  !define SOURCE_DIR "kage-desktop-x86_64-windows"
!endif
!ifndef OUT_DIR
  !define OUT_DIR "..\..\dist"
!endif

!define APP_NAME "kage"
!define APP_PUBLISHER "QaidVoid"
!define APP_URL "https://github.com/QaidVoid/kage"
!define APP_EXE "kage-desktop.exe"
!define CLI_EXE "kage.exe"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\kage"
; Slice cap for un.RemoveFromPath, above any realistic user PATH.
!define PATH_LIMIT 8192

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_DIR}\kage-desktop-x86_64-windows-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\kage"
InstallDirRegKey HKCU "Software\kage" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ShowInstDetails show

!define MUI_ABORTWARNING
!define MUI_ICON "assets\kage.ico"
!define MUI_UNICON "assets\kage.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "Launch kage"
!define MUI_FINISHPAGE_LINK "kage on GitHub"
!define MUI_FINISHPAGE_LINK_LOCATION "${APP_URL}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

Section "kage (desktop and command line)" SEC_CORE
  SectionIn RO

  SetOutPath "$INSTDIR"
  SetOverwrite on
  File "${SOURCE_DIR}\${APP_EXE}"
  File "${SOURCE_DIR}\${CLI_EXE}"
  File "${SOURCE_DIR}\LICENSE"
  File "${SOURCE_DIR}\README.md"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Per-user install, so $SMPROGRAMS is the user's Start menu.
  CreateDirectory "$SMPROGRAMS"
  CreateShortcut "$SMPROGRAMS\kage.lnk" "$INSTDIR\${APP_EXE}"

  WriteRegStr HKCU "Software\kage" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME} ${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKCU "${UNINST_KEY}" "URLUpdateInfo" "${APP_URL}/releases"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "Add kage to PATH" SEC_PATH
  Call AddToPath
SectionEnd

Section "Desktop shortcut" SEC_DESKTOP
  CreateShortcut "$DESKTOP\kage.lnk" "$INSTDIR\${APP_EXE}"
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  Call un.RemoveFromPath
  Delete "$DESKTOP\kage.lnk"
  Delete "$SMPROGRAMS\kage.lnk"
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\${CLI_EXE}"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "Software\kage"
SectionEnd

Function .onInit
  SetShellVarContext current
  ; The desktop shortcut is the one piece offered unchecked.
  SectionSetFlags ${SEC_DESKTOP} 0
FunctionEnd

Var PathList
Var PathEntry
Var PathWanted
Var PathFound
Var PathIndex
Var PathChar
Var PathOut
Var PathRest
Var PathStop

; Sets $PathFound to 1 when the ;-separated list in $PathList holds
; $PathWanted. StrCmp ignores case, as Windows paths do, and the
; entries are compared whole, so C:\kage never matches C:\kage2.
Function HasPathEntry
  StrCpy $PathFound 0
  StrCpy $PathRest "$PathList;"
  StrLen $PathStop "$PathWanted;"
  StrCpy $PathIndex 0
  ${Do}
    StrCpy $PathChar "$PathRest" $PathStop $PathIndex
    ${If} $PathChar == ""
      ${ExitDo}
    ${EndIf}
    ${If} $PathChar == "$PathWanted;"
      StrCpy $PathFound 1
      ${ExitDo}
    ${EndIf}
    IntOp $PathIndex $PathIndex + 1
  ${Loop}
FunctionEnd

; Appends $INSTDIR to the user PATH when no entry is already there.
Function AddToPath
  StrCpy $PathWanted "$INSTDIR"
  ReadRegStr $PathList HKCU "Environment" "Path"
  Call HasPathEntry
  ${If} $PathFound == 1
    Return
  ${EndIf}
  ${If} $PathList == ""
    WriteRegExpandStr HKCU "Environment" "Path" "$INSTDIR"
  ${Else}
    WriteRegExpandStr HKCU "Environment" "Path" "$PathList;$INSTDIR"
  ${EndIf}
  ; The uninstaller removes the entry only when this installer added it,
  ; so a folder the user put on PATH themselves stays after uninstall.
  WriteRegDWORD HKCU "Software\kage" "PathAdded" 1
  ; Notifies running programs so Explorer and new shells pick up the change.
  System::Call 'user32::SendMessageTimeoutW(i ${HWND_BROADCAST}, i ${WM_SETTINGCHANGE}, i 0, w "Environment", i 2, i 5000, p 0)'
FunctionEnd

; Drops every $INSTDIR entry from the user PATH and keeps the rest in
; order. Empty entries go too, and the value is left empty rather than
; deleted when nothing remains.
Function un.RemoveFromPath
  ReadRegDWORD $PathFound HKCU "Software\kage" "PathAdded"
  ${If} $PathFound != 1
    Return
  ${EndIf}
  ReadRegStr $PathList HKCU "Environment" "Path"
  StrCpy $PathRest "$PathList;"
  StrCpy $PathOut ""
  ${Do}
    ${If} $PathRest == ""
      ${ExitDo}
    ${EndIf}
    StrCpy $PathIndex 0
    ${Do}
      StrCpy $PathChar "$PathRest" 1 $PathIndex
      ${If} $PathChar == ";"
        ${ExitDo}
      ${EndIf}
      ${If} $PathChar == ""
        ${ExitDo}
      ${EndIf}
      IntOp $PathIndex $PathIndex + 1
    ${Loop}
    StrCpy $PathEntry "$PathRest" $PathIndex
    IntOp $PathIndex $PathIndex + 1
    StrCpy $PathRest "$PathRest" ${PATH_LIMIT} $PathIndex
    ${If} $PathEntry == ""
      ${Continue}
    ${EndIf}
    ${If} $PathEntry == "$INSTDIR"
      ${Continue}
    ${EndIf}
    ${If} $PathOut == ""
      StrCpy $PathOut "$PathEntry"
    ${Else}
      StrCpy $PathOut "$PathOut;$PathEntry"
    ${EndIf}
  ${Loop}
  WriteRegExpandStr HKCU "Environment" "Path" "$PathOut"
  System::Call 'user32::SendMessageTimeoutW(i ${HWND_BROADCAST}, i ${WM_SETTINGCHANGE}, i 0, w "Environment", i 2, i 5000, p 0)'
FunctionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE} "The kage desktop client and the kage command line, installed together."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_PATH} "Puts kage on your PATH so it runs from any newly opened terminal."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_DESKTOP} "Adds a kage shortcut to your desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END
