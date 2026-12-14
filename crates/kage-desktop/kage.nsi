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
!define SETTINGS_KEY "Software\kage"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_DIR}\kage-desktop-x86_64-windows-setup.exe"
InstallDir "$LOCALAPPDATA\Programs\kage"
InstallDirRegKey HKCU "${SETTINGS_KEY}" "InstallDir"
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

Var PathList
Var PathType
Var PathMissing
Var PathMatches
Var PathMatchStart
Var PathMatchEnd
Var ManagedUpgrade
Var UpgradeStage
Var UpgradeRollbackFailed

; Windows keeps the handle alive until this process exits.
!macro AcquireInstallerLock
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\kage-windows-installer") p.r0 ?e'
  Pop $1
  ${If} $0 == 0
  ${OrIf} $1 == 183
    MessageBox MB_OK|MB_ICONSTOP "Another kage installer or uninstaller may be running. Close it and retry." /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}
!macroend

!macro NormalizeInstallDir
  System::Call 'kernel32::GetFullPathNameW(w "$INSTDIR", i ${NSIS_MAX_STRLEN}, w .r0, p 0) i.r1'
  ${If} $1 == 0
  ${OrIf} $1 >= ${NSIS_MAX_STRLEN}
    MessageBox MB_OK|MB_ICONSTOP "The kage install folder could not be resolved." /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}
  StrCpy $INSTDIR "$0"
!macroend

!macro InstallPayload
  File "${SOURCE_DIR}\${APP_EXE}"
  File "${SOURCE_DIR}\${CLI_EXE}"
  File "${SOURCE_DIR}\LICENSE"
  File "${SOURCE_DIR}\README.md"
!macroend

!macro MoveUpgradeFile FILE
  ${If} ${FileExists} "$INSTDIR\${FILE}"
    System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\${FILE}") i.r0'
    ; Do not move directories or reparse points out of the managed folder.
    IntOp $0 $0 & 0x410
    StrCmp $0 0 +2
    Goto restore
    Rename "$INSTDIR\${FILE}" "$UpgradeStage\old\${FILE}"
    IfErrors restore
  ${EndIf}
  Rename "$UpgradeStage\${FILE}" "$INSTDIR\${FILE}"
  IfErrors restore
!macroend

!macro RestoreUpgradeFile FILE
  ${If} ${FileExists} "$UpgradeStage\old\${FILE}"
    System::Call 'kernel32::MoveFileExW(w "$UpgradeStage\old\${FILE}", w "$INSTDIR\${FILE}", i 1) i.r0'
    ${If} $0 == 0
      StrCpy $UpgradeRollbackFailed 1
    ${EndIf}
  ${Else}
    ${IfNot} ${FileExists} "$UpgradeStage\${FILE}"
      ClearErrors
      Delete "$INSTDIR\${FILE}"
      ${If} ${Errors}
        StrCpy $UpgradeRollbackFailed 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro DeleteUpgradeFiles DIR
  Delete "${DIR}\${APP_EXE}"
  Delete "${DIR}\${CLI_EXE}"
  Delete "${DIR}\LICENSE"
  Delete "${DIR}\README.md"
  Delete "${DIR}\uninstall.exe"
!macroend

Section "kage (desktop and command line)" SEC_CORE
  SectionIn RO

  !insertmacro AcquireInstallerLock
  !insertmacro NormalizeInstallDir
  ReadRegStr $0 HKCU "${SETTINGS_KEY}" "InstallDir"
  ${If} $0 != ""
  ${AndIf} $0 != $INSTDIR
    MessageBox MB_OK|MB_ICONSTOP "Uninstall kage from $0 before choosing a different folder." /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}

  StrCpy $ManagedUpgrade 0
  ${If} $0 == $INSTDIR
    ReadRegStr $1 HKCU "${UNINST_KEY}" "UninstallString"
    ${If} $1 == '"$INSTDIR\uninstall.exe"'
      IfFileExists "$INSTDIR\uninstall.exe" 0 +2
      StrCpy $ManagedUpgrade 1
    ${EndIf}
  ${EndIf}

  ClearErrors
  SetOutPath "$INSTDIR"
  IfErrors install_failed
  ${If} $ManagedUpgrade == 1
    Call UpgradeManagedInstall
    IfErrors install_failed
  ${Else}
    SetOverwrite on
    !insertmacro InstallPayload
    IfErrors install_failed
    WriteUninstaller "$INSTDIR\uninstall.exe"
    IfErrors install_failed
  ${EndIf}

  ; Per-user install, so $SMPROGRAMS is the user's Start menu.
  CreateDirectory "$SMPROGRAMS"
  CreateShortcut "$SMPROGRAMS\kage.lnk" "$INSTDIR\${APP_EXE}"

  ${If} $ManagedUpgrade == 1
    IfErrors install_failed
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME} ${VERSION}"
    ${If} ${Errors}
      DetailPrint "Could not refresh the name displayed in Apps & features."
      ClearErrors
    ${EndIf}
    Goto install_done
  ${EndIf}

  WriteRegStr HKCU "${SETTINGS_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME} ${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegStr HKCU "${UNINST_KEY}" "URLUpdateInfo" "${APP_URL}/releases"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  IfErrors install_failed
  Goto install_done

install_failed:
  MessageBox MB_OK|MB_ICONSTOP "Could not finish installing kage. Check the install folder and retry." /SD IDOK
  SetErrorLevel 2
  Abort
install_done:
SectionEnd

; Swap only the managed files, and publish the version after every
; replacement succeeds. The stage stays on the same volume for renames.
Function UpgradeManagedInstall
  StrCpy $UpgradeStage ""
  ClearErrors
  GetTempFileName $UpgradeStage "$INSTDIR"
  IfErrors stage_failed
  Delete "$UpgradeStage"
  IfErrors stage_failed
  CreateDirectory "$UpgradeStage\old"
  IfErrors stage_failed
  SetOutPath "$UpgradeStage"
  IfErrors stage_failed
  SetOverwrite on
  !insertmacro InstallPayload
  WriteUninstaller "$UpgradeStage\uninstall.exe"
  IfErrors stage_failed
  SetOutPath "$INSTDIR"
  IfErrors stage_failed

  !insertmacro MoveUpgradeFile "${APP_EXE}"
  !insertmacro MoveUpgradeFile "${CLI_EXE}"
  !insertmacro MoveUpgradeFile "LICENSE"
  !insertmacro MoveUpgradeFile "README.md"
  !insertmacro MoveUpgradeFile "uninstall.exe"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  IfErrors restore

  Call CleanUpgradeStage
  ClearErrors
  Return

restore:
  StrCpy $UpgradeRollbackFailed 0
  !insertmacro RestoreUpgradeFile "uninstall.exe"
  !insertmacro RestoreUpgradeFile "README.md"
  !insertmacro RestoreUpgradeFile "LICENSE"
  !insertmacro RestoreUpgradeFile "${CLI_EXE}"
  !insertmacro RestoreUpgradeFile "${APP_EXE}"
  ${If} $UpgradeRollbackFailed == 1
    MessageBox MB_OK|MB_ICONSTOP "Could not restore all previous files. Backups remain in $UpgradeStage\old." /SD IDOK
    SetErrors
    Return
  ${EndIf}

stage_failed:
  ${If} $UpgradeStage != ""
    Call CleanUpgradeStage
  ${EndIf}
  SetErrors
FunctionEnd

Function CleanUpgradeStage
  SetOutPath "$INSTDIR"
  !insertmacro DeleteUpgradeFiles "$UpgradeStage\old"
  !insertmacro DeleteUpgradeFiles "$UpgradeStage"
  RMDir "$UpgradeStage\old"
  RMDir "$UpgradeStage"
  Delete "$UpgradeStage"
FunctionEnd

Section "Add kage to PATH" SEC_PATH
  Call AddToPath
SectionEnd

Section "Desktop shortcut" SEC_DESKTOP
  CreateShortcut "$DESKTOP\kage.lnk" "$INSTDIR\${APP_EXE}"
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  !insertmacro AcquireInstallerLock
  !insertmacro NormalizeInstallDir
  ReadRegStr $0 HKCU "${SETTINGS_KEY}" "InstallDir"
  ReadRegStr $1 HKCU "${UNINST_KEY}" "DisplayVersion"
  ${If} $0 != $INSTDIR
  ${OrIf} $1 != "${VERSION}"
    MessageBox MB_OK|MB_ICONSTOP "This uninstaller does not match the registered kage installation. Use Apps & features." /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}

  Call un.PlanPathRemoval
  IfErrors path_failed
  ClearErrors
  Delete "$INSTDIR\${APP_EXE}"
  IfErrors file_failed
  Delete "$INSTDIR\${CLI_EXE}"
  IfErrors file_failed
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\README.md"
  IfErrors file_failed

  ; Re-read PATH after file deletion so the write uses the latest value.
  Call un.PlanPathRemoval
  IfErrors path_failed
  ${If} $PathMatches == 1
    ClearErrors
    ReadRegDWORD $0 HKCU "${SETTINGS_KEY}" "PathWasMissing"
    ClearErrors
    ${If} $PathList == ""
    ${AndIf} $0 == 1
      DeleteRegValue HKCU "Environment" "Path"
    ${Else}
      Call un.WriteUserPath
    ${EndIf}
    IfErrors path_failed
    Call un.NotifyPathChanged
  ${EndIf}

  ClearErrors
  Delete "$DESKTOP\kage.lnk"
  Delete "$SMPROGRAMS\kage.lnk"
  IfErrors file_failed
  Delete "$INSTDIR\uninstall.exe"
  IfErrors file_failed
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegValue HKCU "${SETTINGS_KEY}" "PathAdded"
  DeleteRegValue HKCU "${SETTINGS_KEY}" "PathAddedDir"
  DeleteRegValue HKCU "${SETTINGS_KEY}" "PathWasMissing"
  DeleteRegValue HKCU "${SETTINGS_KEY}" "InstallDir"
  DeleteRegKey /ifempty HKCU "${SETTINGS_KEY}"
  Goto done

path_failed:
  MessageBox MB_OK|MB_ICONSTOP "Could not safely restore your user PATH. It was left unchanged. Check the value and run the uninstaller again." /SD IDOK
  SetErrorLevel 2
  Abort
file_failed:
  MessageBox MB_OK|MB_ICONSTOP "Could not remove the kage files or shortcuts. Close kage and retry uninstalling from Apps & features." /SD IDOK
  SetErrorLevel 2
  Abort
done:
SectionEnd

Function .onInit
  SetShellVarContext current
  ; Only the desktop shortcut starts unchecked, including in silent mode.
  SectionSetFlags ${SEC_DESKTOP} 0
FunctionEnd

!macro PathFunctions PREFIX
Function ${PREFIX}ReadUserPath
  ClearErrors
  StrCpy $PathMissing 0
  StrCpy $0 ${NSIS_MAX_STRLEN}
  IntOp $0 $0 * 2
  ; RegGetValue distinguishes ERROR_FILE_NOT_FOUND from errors such as
  ; ERROR_MORE_DATA. Read only string types without expanding %variables%.
  System::Call 'advapi32::RegGetValueW(p 0x80000001, w "Environment", w "Path", i 0x10000006, *i .r1, w .r2, *i r0) i.r3'
  ${If} $3 == 0
    StrCpy $PathList "$2"
    StrCpy $PathType $1
  ${ElseIf} $3 == 2
    StrCpy $PathList ""
    StrCpy $PathType 2
    StrCpy $PathMissing 1
  ${Else}
    SetErrors
  ${EndIf}
FunctionEnd

Function ${PREFIX}WriteUserPath
  ${If} $PathType == 1
    WriteRegStr HKCU "Environment" "Path" "$PathList"
  ${Else}
    WriteRegExpandStr HKCU "Environment" "Path" "$PathList"
  ${EndIf}
FunctionEnd

Function ${PREFIX}NotifyPathChanged
  System::Call 'user32::SendMessageTimeoutW(p ${HWND_BROADCAST}, i ${WM_SETTINGCHANGE}, p 0, w "Environment", i 2, i 5000, p 0)'
FunctionEnd

Function ${PREFIX}FindInstallPath
  StrCpy $PathMatches 0
  StrCpy $0 0
  StrCpy $1 0
  ${Do}
    StrCpy $2 "$PathList" 1 $1
    ${If} $2 == ";"
    ${OrIf} $2 == ""
      IntOp $3 $1 - $0
      StrCpy $3 "$PathList" $3 $0
      ${If} $3 == $INSTDIR
        IntOp $PathMatches $PathMatches + 1
        StrCpy $PathMatchStart $0
        StrCpy $PathMatchEnd $1
      ${EndIf}
      ${If} $2 == ""
        ${ExitDo}
      ${EndIf}
      IntOp $0 $1 + 1
    ${EndIf}
    IntOp $1 $1 + 1
  ${Loop}
FunctionEnd
!macroend

!insertmacro PathFunctions ""
!insertmacro PathFunctions "un."

Function AddToPath
  Call ReadUserPath
  IfErrors path_failed
  StrCpy $0 0
  ${Do}
    StrCpy $1 "$INSTDIR" 1 $0
    ${If} $1 == ""
      ${ExitDo}
    ${EndIf}
    ${If} $1 == ";"
      Goto path_failed
    ${EndIf}
    ${If} $1 == "%"
    ${AndIf} $PathType == 2
      Goto path_failed
    ${EndIf}
    IntOp $0 $0 + 1
  ${Loop}
  Call FindInstallPath
  ${If} $PathMatches > 0
    Return
  ${EndIf}

  StrLen $0 "$PathList"
  StrLen $1 "$INSTDIR"
  ${If} $0 > 0
    IntOp $1 $1 + $0
    IntOp $1 $1 + 1
  ${EndIf}
  ${If} $1 >= ${NSIS_MAX_STRLEN}
    Goto path_failed
  ${EndIf}
  ${If} $0 == 0
    StrCpy $PathList "$INSTDIR"
  ${Else}
    StrCpy $PathList "$PathList;$INSTDIR"
  ${EndIf}

  ClearErrors
  WriteRegDWORD HKCU "${SETTINGS_KEY}" "PathWasMissing" $PathMissing
  WriteRegStr HKCU "${SETTINGS_KEY}" "PathAddedDir" "$INSTDIR"
  IfErrors path_registration_failed
  Call WriteUserPath
  IfErrors path_registration_failed
  Call NotifyPathChanged
  Return

path_registration_failed:
  DeleteRegValue HKCU "${SETTINGS_KEY}" "PathAddedDir"
  DeleteRegValue HKCU "${SETTINGS_KEY}" "PathWasMissing"
path_failed:
  DetailPrint "Could not safely add kage to your user PATH. Your PATH was left unchanged."
  MessageBox MB_OK|MB_ICONEXCLAMATION "kage is installed, but your user PATH was left unchanged. Check its length, type, and the install folder or use the Start menu." /SD IDOK
  SetErrorLevel 2
FunctionEnd

Function un.PlanPathRemoval
  StrCpy $PathMatches 0
  ReadRegStr $0 HKCU "${SETTINGS_KEY}" "PathAddedDir"
  ClearErrors
  ${If} $0 != $INSTDIR
    Return
  ${EndIf}
  Call un.ReadUserPath
  IfErrors unreadable
  Call un.FindInstallPath
  ; A duplicate manually added after setup makes ownership ambiguous.
  ${If} $PathMatches != 1
    Return
  ${EndIf}
  ${If} $PathMatchStart == 0
    IntOp $PathMatchEnd $PathMatchEnd + 1
    StrCpy $PathList "$PathList" "" $PathMatchEnd
  ${Else}
    IntOp $PathMatchStart $PathMatchStart - 1
    StrCpy $0 "$PathList" $PathMatchStart
    StrCpy $1 "$PathList" "" $PathMatchEnd
    StrCpy $PathList "$0$1"
  ${EndIf}
  Return
unreadable:
  SetErrors
FunctionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_CORE} "The kage desktop client and the kage command line, installed together."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_PATH} "Puts kage on your PATH so it runs from any newly opened terminal."
  !insertmacro MUI_DESCRIPTION_TEXT ${SEC_DESKTOP} "Adds a kage shortcut to your desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END
