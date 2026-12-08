; Sonora Windows installer (NSIS).
;
; Built by .github/workflows/release.yml from the staged payload dir,
; which must be the current working directory when invoking makensis:
;   sonora.exe     icon + version info compiled in (crates/sonora/build.rs)
;   *.dll          GStreamer MSVC runtime (all of gst's bin\)
;   plugins\*.dll  GStreamer plugin objects
; The app finds the plugins at startup via GST_PLUGIN_SYSTEM_PATH_1_0,
; set when a `plugins` dir sits next to the exe
; (crates/sonora/src/gst_bundle.rs).
;
;   makensis /DVERSION=0.1.23 /DINSTALLER_ICON=<abs path to icon.ico> sonora.nsi
;
; The in-app updater downloads this installer and launches it with
; ShellExecute (so UAC runs) and `/INSTDIR=<directory of the running
; sonora.exe>`. Sonora stays open through the wizard. The install
; section waits until that process is gone — a mapped exe cannot be
; overwritten — then copies the new files. The finish page can create a
; desktop shortcut and start Sonora again. If the new exe is not on
; disk, the section aborts and Sonora is not started.
;
; `/S` stays non-interactive: no finish page, so the desktop shortcut is
; created here and Sonora is not started.

!ifndef VERSION
  !error "VERSION must be defined (pass /DVERSION=x.y.z)"
!endif

Unicode true
SetCompressor /SOLID lzma

Name "Sonora"
OutFile "Sonora-Setup-${VERSION}.exe"
InstallDir "$PROGRAMFILES64\Sonora"
; Legacy installers wrote this key in the 32-bit view. New installs use
; the 64-bit view (SetRegView in .onInit). .onInit also checks that view
; so an upgrade still finds the previous directory.
InstallDirRegKey HKLM "Software\Sonora" "InstallDir"
RequestExecutionLevel admin

; VIProductVersion wants exactly four parts.
VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=0 "ProductName" "Sonora"
VIAddVersionKey /LANG=0 "FileDescription" "Sonora - native Apple Music client"
VIAddVersionKey /LANG=0 "CompanyName" "Sonora contributors"
VIAddVersionKey /LANG=0 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=0 "ProductVersion" "${VERSION}"

!ifndef INSTALLER_ICON
  !define INSTALLER_ICON "icon.ico"
!endif
!define MUI_ICON "${INSTALLER_ICON}"
!define MUI_UNICON "${INSTALLER_ICON}"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Create desktop shortcut"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION CreateDesktopShortcut
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "Run Sonora"
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchSonora

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

!macro SetUninstallValue KEY VALUE
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Sonora" "${KEY}" "${VALUE}"
!macroend

; `/INSTDIR=` from the updater names the directory of the running exe.
; A stale registry key must not send the copy somewhere else. Without
; that argument, prefer the 64-bit InstallDir, then the 32-bit key
; written by installers that predate SetRegView 64, and only when that
; directory already contains sonora.exe.
Function .onInit
  SetRegView 64
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/INSTDIR=" $R1
  ${IfNot} ${Errors}
  ${AndIf} $R1 != ""
    StrCpy $INSTDIR $R1
  ${Else}
    SetRegView 64
    ReadRegStr $0 HKLM "Software\Sonora" "InstallDir"
    ${If} $0 == ""
      SetRegView 32
      ReadRegStr $0 HKLM "Software\Sonora" "InstallDir"
      SetRegView 64
    ${EndIf}
    ${If} $0 != ""
    ${AndIf} ${FileExists} "$0\sonora.exe"
      StrCpy $INSTDIR $0
    ${EndIf}
  ${EndIf}
FunctionEnd

; $0 = "1" when sonora.exe or sonora.exe.old is still in the process
; list. $R9 is the taskkill/tasklist directory (Sysnative or System32).
; tasklist is invoked directly so the filter quotes are not parsed by cmd.
Function SonoraImageRunning
  StrCpy $0 "0"
  nsExec::ExecToStack '"$R9\tasklist.exe" /NH /FI "IMAGENAME eq sonora.exe"'
  Pop $1
  Pop $2
  ${If} $2 ${Contains} "sonora.exe"
    StrCpy $0 "1"
    Return
  ${EndIf}
  nsExec::ExecToStack '"$R9\tasklist.exe" /NH /FI "IMAGENAME eq sonora.exe.old"'
  Pop $1
  Pop $2
  ${If} $2 ${Contains} "sonora.exe.old"
    StrCpy $0 "1"
  ${EndIf}
FunctionEnd

Function CreateDesktopShortcut
  SetShellVarContext all
  CreateShortCut "$DESKTOP\Sonora.lnk" "$INSTDIR\sonora.exe"
FunctionEnd

Function LaunchSonora
  Exec '"$INSTDIR\sonora.exe"'
FunctionEnd

Section "Sonora" SecMain
  SetShellVarContext all
  SetRegView 64
  ; 32-bit NSIS sees $SYSDIR as SysWOW64. Sysnative is the 64-bit
  ; System32, which can see and kill the 64-bit sonora.exe. No /T: the
  ; installer must not kill its own process tree.
  ; First jump is "file exists" (next instruction). Second is missing.
  IfFileExists "$WINDIR\Sysnative\taskkill.exe" 0 sonora_sysdir
    StrCpy $R9 "$WINDIR\Sysnative"
    Goto sonora_sysroot_ready
  sonora_sysdir:
    StrCpy $R9 "$SYSDIR"
  sonora_sysroot_ready:

  ; taskkill returns non-zero when nothing is running, and ExecWait
  ; leaves the error flag set. Clear it before every Rename / IfErrors.
  ; Move the existing exe aside before File. An in-place overwrite of a
  ; mapped image fails and leaves the old bytes there; "the file exists"
  ; would then launch that old build. A mapped image can be renamed.
  StrCpy $R8 0
  sonora_move_aside:
    ExecWait '"$R9\taskkill.exe" /F /IM sonora.exe'
    ExecWait '"$R9\taskkill.exe" /F /IM sonora.exe.old'
    Sleep 300
    ClearErrors
    Delete "$INSTDIR\sonora.exe.old"
    ClearErrors
    Rename "$INSTDIR\sonora.exe" "$INSTDIR\sonora.exe.old"
    IfErrors 0 sonora_aside
    IfFileExists "$INSTDIR\sonora.exe" 0 sonora_copy
    IntOp $R8 $R8 + 1
    ${If} $R8 < 25
      Goto sonora_move_aside
    ${EndIf}
    MessageBox MB_ICONSTOP "Sonora is still running, so the new version could not replace it. Quit Sonora and run the installer again."
    Abort

  sonora_aside:
    ; The process may still be executing the renamed image and holding
    ; the DLLs. Wait until it is gone, then copy. Put the old exe back
    ; if it never dies, so the install is not left without sonora.exe.
    StrCpy $R8 0
  sonora_wait_dead:
    ExecWait '"$R9\taskkill.exe" /F /IM sonora.exe.old'
    ExecWait '"$R9\taskkill.exe" /F /IM sonora.exe'
    Sleep 400
    Call SonoraImageRunning
    ${If} $0 == "0"
      Goto sonora_copy
    ${EndIf}
    IntOp $R8 $R8 + 1
    ${If} $R8 < 20
      Goto sonora_wait_dead
    ${EndIf}
    ClearErrors
    Rename "$INSTDIR\sonora.exe.old" "$INSTDIR\sonora.exe"
    MessageBox MB_ICONSTOP "Sonora is still running, so the new version could not replace it. Quit Sonora and run the installer again."
    Abort

  sonora_copy:
  SetOverwrite on
  SetOutPath "$INSTDIR"
  File "sonora.exe"
  File "*.dll"
  SetOutPath "$INSTDIR\plugins"
  File "plugins\*.dll"
  SetOutPath "$INSTDIR"

  ${IfNot} ${FileExists} "$INSTDIR\sonora.exe"
    ClearErrors
    Rename "$INSTDIR\sonora.exe.old" "$INSTDIR\sonora.exe"
    MessageBox MB_ICONSTOP "The new Sonora executable was not installed."
    Abort
  ${EndIf}
  ; The new file is the one just extracted. The previous build is .old.
  Delete "$INSTDIR\sonora.exe.old"

  WriteRegStr HKLM "Software\Sonora" "InstallDir" "$INSTDIR"
  !insertmacro SetUninstallValue "DisplayName" "Sonora"
  !insertmacro SetUninstallValue "DisplayVersion" "${VERSION}"
  !insertmacro SetUninstallValue "Publisher" "Sonora contributors"
  !insertmacro SetUninstallValue "DisplayIcon" "$INSTDIR\sonora.exe"
  !insertmacro SetUninstallValue "UninstallString" '$\"$INSTDIR\uninstall.exe$\"'
  !insertmacro SetUninstallValue "QuietUninstallString" '$\"$INSTDIR\uninstall.exe$\" /S'
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Sonora" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Sonora" "NoRepair" 1

  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortCut "$SMPROGRAMS\Sonora.lnk" "$INSTDIR\sonora.exe"
  ; The finish page is skipped for /S, so create the shortcut here.
  IfSilent create_desktop skip_desktop
  create_desktop:
    CreateShortCut "$DESKTOP\Sonora.lnk" "$INSTDIR\sonora.exe"
  skip_desktop:
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  SetRegView 64
  Delete "$INSTDIR\sonora.exe"
  Delete "$INSTDIR\sonora.exe.old"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\plugins\*.dll"
  RMDir "$INSTDIR\plugins"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Sonora.lnk"
  Delete "$DESKTOP\Sonora.lnk"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Sonora"
  DeleteRegKey HKLM "Software\Sonora"
  SetRegView 32
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\Sonora"
  DeleteRegKey HKLM "Software\Sonora"
SectionEnd
