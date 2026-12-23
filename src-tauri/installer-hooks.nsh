; Pulsar NSIS installer hooks — auto-install the bundled Windows drivers so the
; user never installs anything by hand, and tell them about what did not work at once.
;
; Wired up in tauri.windows.conf.json:
;   "bundle": { "windows": { "nsis": { "installerHooks": "./installer-hooks.nsh" } } }
; Payloads are fetched into resources/ by scripts/fetch-drivers.mjs (run before
; `tauri build`; CI runs it automatically).
;
; Every step is guarded with IfFileExists, so a missing payload can never fail the
; install — it just skips that driver.

; LZMA dictionary in MB. Tauri packs everything as one stream; its larger files are far apart
; in it, and the default of 8 MB forgets the first ones. Unpacking takes as much memory. This
; file is included before the first data. makensis warns that the command is "effectively
; ignored", because Tauri's first function comes before it; it is not (0.5 MB smaller, and the
; packed stream says 32 MB).
!pragma warning push
!pragma warning disable 8026
SetCompressorDictSize 32
!pragma warning pop

; LogicLib (${If}). Tauri's main.nsi already includes it, but guard so this hook also
; compiles standalone.
!include "LogicLib.nsh"

; The signed drivers for the host's virtual controllers (ViGEmBus, usbip-win2): pulsar.exe
; decides and does the work (src-tauri/src/driver_setup). Its exit codes; a test there compares
; the numbers. 0 = fine.
!define DRIVER_WOULD_ACT 100
!define DRIVER_RESTART 3010
!define DRIVER_NOT_ELEVATED 5
!define DRIVER_USB_BOOT 20
!define DRIVER_OLD_WINDOWS 21
!define DRIVER_WRONG_ARCH 22
!define DRIVER_OTHER_PROGRAM 26
!define DRIVER_IN_USE 27
; Sentences for the closing message about drivers that do not work (yet).
Var DriverNote
; Installing (or removing) the usbip-win2 driver makes Windows restart the USB hubs.
!define USB_PAUSE "USB keyboard, mouse, network and disks pause for 4 to 10 seconds."

; Install one driver: only when there is none. An official one, or another program's, is never
; touched; an update does nothing unless Pulsar's own driver is older. This installer is already
; elevated. The command ends by itself (time limits inside) and never restarts the PC.
; Changes $0 and $1. ID: the flag, NAME: for the user, WINDOWS: the oldest one that takes it,
; USB: "usb" when it restarts the USB hubs; the user is told before that. The box waits for them
; (a copy to a USB disk may be running); an update and a passive or silent install ask nothing.
!macro PULSAR_DRIVER_SETUP ID NAME WINDOWS USB
  ${If} ${FileExists} "$INSTDIR\pulsar.exe"
    DetailPrint "Pulsar: ${NAME}..."
    !if "${USB}" == "usb"
      ExecWait '"$INSTDIR\pulsar.exe" --${ID}-setup --check' $0
      ${If} $0 == ${DRIVER_WOULD_ACT}
        DetailPrint "${USB_PAUSE}"
        ${If} $UpdateMode <> 1
        ${AndIf} $PassiveMode <> 1
          MessageBox MB_OK|MB_ICONINFORMATION "Pulsar installs the ${NAME} now. ${USB_PAUSE}" /SD IDOK
        ${EndIf}
      ${EndIf}
    !endif
    ClearErrors
    ExecWait '"$INSTDIR\pulsar.exe" --${ID}-setup' $0
    ${If} ${Errors}
      StrCpy $0 "not started"
    ${EndIf}
    DetailPrint "Pulsar: ${NAME} finished (code $0)."
    StrCpy $1 ""
    ${If} $0 == ${DRIVER_USB_BOOT}
      StrCpy $1 "The ${NAME} was not installed: Windows runs from a USB disk, or its disk type could not be read. Pulsar works without it."
    ${ElseIf} $0 == ${DRIVER_OLD_WINDOWS}
      StrCpy $1 "The ${NAME} was not installed: it needs ${WINDOWS} or newer. Pulsar works without it."
    ${ElseIf} $0 == ${DRIVER_WRONG_ARCH}
      StrCpy $1 "The ${NAME} was not installed: this Pulsar is for another processor type. Install the Pulsar for this PC to use it."
    ${ElseIf} $0 == ${DRIVER_RESTART}
      StrCpy $1 "The ${NAME} works after the next restart of the computer."
    ${ElseIf} $0 != 0
      StrCpy $1 "The ${NAME} could not be installed (code $0). Pulsar works without it; you can try again in Settings, Controllers."
    ${EndIf}
    ${If} $1 != ""
      StrCpy $DriverNote "$DriverNote$\r$\n$\r$\n$1"
    ${EndIf}
  ${EndIf}
!macroend

; Offer to remove a driver, when Pulsar itself installed it and nothing else is known to use
; it. "No" is the default. Changes $0. QUESTION: what the user must know before a "Yes".
!macro PULSAR_DRIVER_REMOVE ID NAME QUESTION
  ExecWait '"$INSTDIR\pulsar.exe" --${ID}-remove --check' $0
  ${If} $0 == ${DRIVER_WOULD_ACT}
  ${AndIf} ${Cmd} `MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "${QUESTION}" /SD IDNO IDYES`
    DetailPrint "Pulsar: removing the ${NAME}..."
    ExecWait '"$INSTDIR\pulsar.exe" --${ID}-remove' $0
    DetailPrint "Pulsar: removal finished (code $0)."
    ${If} $0 == ${DRIVER_RESTART}
      MessageBox MB_OK|MB_ICONINFORMATION "The ${NAME} is removed after the next restart of the computer." /SD IDOK
    ${ElseIf} $0 == ${DRIVER_OTHER_PROGRAM}
    ${OrIf} $0 == ${DRIVER_IN_USE}
      MessageBox MB_OK|MB_ICONINFORMATION "The ${NAME} was kept: another program, or another user's Pulsar, uses it." /SD IDOK
    ${ElseIf} $0 != 0
      MessageBox MB_OK|MB_ICONEXCLAMATION "The ${NAME} could not be removed (code $0). It does no harm; Pulsar itself is being uninstalled." /SD IDOK
    ${EndIf}
  ${EndIf}
!macroend

; SYSTEM input agent (PulsarSysAgent service, docs/agents/system-agent.md). Before the files
; are copied, stop the installed service so the update can replace its exe: `stop` ends the
; service, and the service ends its helpers. taskkill catches a helper that outlived it; by its
; full path, because Windows looks for a bare name next to this (elevated) installer first, and
; that is the Downloads or a temp folder.
; A first install has no exe here yet; a service registered elsewhere does not lock $INSTDIR.
!macro NSIS_HOOK_PREINSTALL
  Push $0
  IfFileExists "$INSTDIR\resources\pulsar-sysagent.exe" 0 sysagent_pre_done
    DetailPrint "Pulsar: stopping the system agent service..."
    nsExec::ExecToLog '"$INSTDIR\resources\pulsar-sysagent.exe" stop'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM pulsar-sysagent.exe'
    Pop $0
  sysagent_pre_done:
  Pop $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  Push $0
  Push $1

  ; Files older releases shipped that this one does not: the bundled ffmpeg / ffplay (~100 MB
  ; each; ffmpeg is now only a fallback found on PATH) and an old exe an update renamed aside.
  ; An update installs over the old files and would otherwise leave them behind.
  Delete "$INSTDIR\resources\ffplay.exe"
  Delete "$INSTDIR\resources\ffmpeg.exe"
  Delete "$INSTDIR\pulsar.old-*.exe"
  ; The official driver installers, replaced by the driver files alone.
  Delete "$INSTDIR\resources\ViGEmBus_Setup.exe"
  Delete "$INSTDIR\resources\usbip\USBip-x64.exe"
  Delete "$INSTDIR\resources\usbip\USBip-arm64.exe"
  ; The virtual audio driver and its install tool: Windows never loaded that driver. The dead
  ; device they left stays, nothing tells whose it is (docs/agents/windows-drivers.md).
  Delete "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.inf"
  Delete "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.sys"
  Delete "$INSTDIR\resources\virtual-audio-driver\virtualaudiodriver.cat"
  RMDir "$INSTDIR\resources\virtual-audio-driver"
  Delete "$INSTDIR\resources\nefcon\x64\nefconw.exe"
  Delete "$INSTDIR\resources\nefcon\arm64\nefconw.exe"
  RMDir "$INSTDIR\resources\nefcon\x64"
  RMDir "$INSTDIR\resources\nefcon\arm64"
  RMDir "$INSTDIR\resources\nefcon"
  !if "${ARCH}" == "arm64"
    ; x64 only: it never worked on ARM64.
    Delete "$INSTDIR\interception.dll"
    Delete "$INSTDIR\resources\interception\interception.dll"
    RMDir "$INSTDIR\resources\interception"
  !endif

  ; SYSTEM input agent: create the service, or point an existing one (an older version or a
  ; dev install elsewhere) at this exe, then start it. On every install and update, so the
  ; service always matches the app's helper protocol and trusts this install dir.
  IfFileExists "$INSTDIR\resources\pulsar-sysagent.exe" 0 sysagent_post_done
    DetailPrint "Pulsar: installing the system agent service..."
    nsExec::ExecToLog '"$INSTDIR\resources\pulsar-sysagent.exe" install'
    Pop $0
    DetailPrint "Pulsar: system agent install finished (exit code $0)."
  sysagent_post_done:
  ; Interception — keyboard capture below the OS hook layer (works under ASTER).
  IfFileExists "$INSTDIR\resources\interception\install-interception.exe" 0 +3
    DetailPrint "Pulsar: installing the Interception keyboard driver..."
    ExecWait '"$INSTDIR\resources\interception\install-interception.exe" /install'

  ; ViGEmBus — virtual Xbox 360 and DualShock 4 pads. usbip-win2 — the host's virtual wired
  ; DualSense.
  StrCpy $DriverNote ""
  !insertmacro PULSAR_DRIVER_SETUP vigem "virtual gamepad driver" "Windows 10 version 1607 (on ARM: 1709)" ""
  !insertmacro PULSAR_DRIVER_SETUP usbip "virtual DualSense driver" "Windows 10 version 1903" usb

  ; The app loads interception.dll from next to its exe at runtime.
  IfFileExists "$INSTDIR\resources\interception\interception.dll" 0 +2
    CopyFiles /SILENT "$INSTDIR\resources\interception\interception.dll" "$INSTDIR\interception.dll"

  Pop $1
  Pop $0

  ; Windows Firewall: one inbound allow rule per shipped program ("Pulsar (<file>)"), so
  ; Windows does not ask once per program on first use. The app does it (firewall.rs); the
  ; installer is already elevated. Same paths on update → a quick no-op.
  IfFileExists "$INSTDIR\pulsar.exe" 0 +3
    DetailPrint "Pulsar: adding firewall rules..."
    ExecWait '"$INSTDIR\pulsar.exe" --firewall-setup'

  ; In-app updates (the updater passes /UPDATE → Tauri's $UpdateMode) run the installer in
  ; passive mode: a progress window, no clicks. The drivers were set up by the first
  ; install, so skip the note — a modal here would also hold back the /R relaunch.
  ; /SD IDOK: a scripted `/S` install (no /UPDATE) must not wait on this box either — it is
  ; invisible there (e.g. over SSH) and the installer would hang forever (2026-11-10).
  ${If} $UpdateMode <> 1
    MessageBox MB_OK|MB_ICONINFORMATION "Pulsar is installed.$DriverNote" /SD IDOK
  ${EndIf}
!macroend

; Uninstall: remove our firewall rules (only this install's paths) while pulsar.exe still
; exists. The drivers stay (shared system components, see windows-drivers.md), except the
; ViGEmBus and usbip-win2 drivers when Pulsar itself installed them and nothing else is known to
; use them: then the user is asked. Never asked, never removed: in an update (`$UpdateMode`, the
; old version's uninstaller runs first) and in a silent or passive uninstall.
!macro NSIS_HOOK_PREUNINSTALL
  ; Remove the SYSTEM input agent service (its exe is deleted with $INSTDIR).
  Push $0
  IfFileExists "$INSTDIR\resources\pulsar-sysagent.exe" 0 sysagent_un_done
    nsExec::ExecToLog '"$INSTDIR\resources\pulsar-sysagent.exe" uninstall'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM pulsar-sysagent.exe'
    Pop $0
  sysagent_un_done:
  Pop $0
  ; Its log, or the folders would stay (and Windows would be told to delete them at a restart).
  ${If} $UpdateMode <> 1
    Delete "$INSTDIR\resources\logs\sysagent.log*"
    RMDir "$INSTDIR\resources\logs"
  ${EndIf}
  IfFileExists "$INSTDIR\pulsar.exe" 0 +2
    ExecWait '"$INSTDIR\pulsar.exe" --firewall-remove'
  Push $0
  ${If} $UpdateMode <> 1
  ${AndIf} $PassiveMode <> 1
  ${AndIf} ${FileExists} "$INSTDIR\pulsar.exe"
    !insertmacro PULSAR_DRIVER_REMOVE vigem "virtual gamepad driver" "Pulsar installed the virtual gamepad driver (ViGEmBus). DS4Windows, Sunshine and similar programs may use it too; Windows can not tell. Remove it?"
    !insertmacro PULSAR_DRIVER_REMOVE usbip "virtual DualSense driver" "Pulsar installed the virtual DualSense driver (usbip-win2) and no other program uses it. Remove it too?$\r$\n$\r$\n${USB_PAUSE}"
  ${EndIf}
  Pop $0
!macroend

; The copy NSIS_HOOK_POSTINSTALL made is not in the package's file list. Here and not above:
; until now a running Pulsar kept it locked. The folder goes only when it is empty.
!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$INSTDIR\interception.dll"
  RMDir "$INSTDIR"
!macroend
