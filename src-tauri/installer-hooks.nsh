; Pulsar NSIS installer hooks — auto-install the bundled Windows drivers so the
; user never installs anything by hand, and tell them a reboot is needed (kernel
; drivers activate on the next restart).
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

; LogicLib (${If}) + x64.nsh (${IsNativeARM64}). Tauri's main.nsi already includes these, but guard so this hook also
; compiles standalone.
!include "LogicLib.nsh"
!include "x64.nsh"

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
; Sentences for the closing message about drivers that could not be installed.
Var DriverNote

; Install one driver: only when there is none. An official one, or another program's, is never
; touched; an update does nothing unless Pulsar's own driver is older. This installer is already
; elevated. The command ends by itself (time limits inside) and never restarts the PC.
; Changes $0 and $1. ID: the flag, NAME: for the user, WINDOWS: the oldest one that takes it.
!macro PULSAR_DRIVER_SETUP ID NAME WINDOWS
  ${If} ${FileExists} "$INSTDIR\pulsar.exe"
    DetailPrint "Pulsar: ${NAME}..."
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
    ${ElseIf} $0 != 0
    ${AndIf} $0 != ${DRIVER_RESTART}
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

; Substring matching uses StrFunc's ${StrLoc}, which Tauri's generated installer.nsi
; already declares (`${StrLoc}` near the top of that file) before it !includes this
; hook — so it's in scope here with zero extra dependencies and no double-declaration.
; ${StrLoc} $out "<haystack>" "<needle>" ">"  →  $out = offset of needle, "" if absent.

; SYSTEM input agent (PulsarSysAgent service, docs/agents/system-agent.md). Before the files
; are copied, stop the installed service so the update can replace its exe: `stop` ends the
; service, and the service ends its helpers. taskkill catches a helper that outlived it.
; A first install has no exe here yet; a service registered elsewhere does not lock $INSTDIR.
!macro NSIS_HOOK_PREINSTALL
  Push $0
  IfFileExists "$INSTDIR\resources\pulsar-sysagent.exe" 0 sysagent_pre_done
    DetailPrint "Pulsar: stopping the system agent service..."
    nsExec::ExecToLog '"$INSTDIR\resources\pulsar-sysagent.exe" stop'
    Pop $0
    nsExec::ExecToLog 'taskkill /F /IM pulsar-sysagent.exe'
    Pop $0
  sysagent_pre_done:
  Pop $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5

  ; Files older releases shipped that this one does not: the bundled ffmpeg / ffplay (~100 MB
  ; each; ffmpeg is now only a fallback found on PATH) and an old exe an update renamed aside.
  ; An update installs over the old files and would otherwise leave them behind.
  Delete "$INSTDIR\resources\ffplay.exe"
  Delete "$INSTDIR\resources\ffmpeg.exe"
  Delete "$INSTDIR\pulsar.old-*.exe"
  ; The official driver installers, replaced by the driver files alone, and nefconw.exe for
  ; another processor type.
  Delete "$INSTDIR\resources\ViGEmBus_Setup.exe"
  Delete "$INSTDIR\resources\usbip\USBip-x64.exe"
  Delete "$INSTDIR\resources\usbip\USBip-arm64.exe"
  Delete "$INSTDIR\resources\nefcon\arm64\nefconw.exe"
  RMDir "$INSTDIR\resources\nefcon\arm64"
  !if "${ARCH}" == "arm64"
    ; x64 only: they never worked on ARM64.
    Delete "$INSTDIR\interception.dll"
    Delete "$INSTDIR\resources\interception\interception.dll"
    RMDir "$INSTDIR\resources\interception"
    Delete "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.inf"
    Delete "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.sys"
    Delete "$INSTDIR\resources\virtual-audio-driver\virtualaudiodriver.cat"
    RMDir "$INSTDIR\resources\virtual-audio-driver"
    Delete "$INSTDIR\resources\nefcon\x64\nefconw.exe"
    RMDir "$INSTDIR\resources\nefcon\x64"
    RMDir "$INSTDIR\resources\nefcon"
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
  ; DualSense; installing that one makes Windows restart the USB hubs once, so mouse and
  ; keyboard can pause for a second or two.
  StrCpy $DriverNote ""
  !insertmacro PULSAR_DRIVER_SETUP vigem "virtual gamepad driver" "Windows 10 (on ARM: version 1709)"
  !insertmacro PULSAR_DRIVER_SETUP usbip "virtual DualSense driver" "Windows 10 version 1903"

  ; Virtual Audio Driver — a sinkless render endpoint we redirect the default
  ; output to so the host can STREAM its audio while staying silent (Sunshine
  ; model: redirect → capture that device's loopback → restore on teardown; we
  ; never mute the real endpoint). nefconw creates the ROOT\VirtualAudioDriver
  ; device node, then installs the signed INF (no [DefaultInstall] section, so
  ; --install-driver, not --inf-default-install). HWID/class come from the INF:
  ;   HWID=ROOT\VirtualAudioDriver  Class=MEDIA  GUID={4d36e96c-e325-11ce-bfc1-08002be10318}
  ; Device shows in Device Manager as "Virtual Audio Driver by MTT"; the render
  ; endpoint friendly name is likewise "Virtual Audio Driver by MTT".
  ;
  ; DORMANT until MS-attestation-signed: our bundled Virtual-Audio-Driver is only
  ; SignPath-code-signed, so on modern Windows it *installs* but the kernel will
  ; NOT *load* it (CM_PROB_UNSIGNED_DRIVER, code 52) until we get it MS-signed.
  ; The runtime therefore PREFERS any already-present *loadable* virtual sink —
  ; "Steam Streaming Speakers" (MS-signed, present whenever Steam is installed —
  ; exactly what Sunshine uses), then VB-Audio / CABLE — and only uses our node
  ; once it can load. See VIRTUAL_SINK_CANDIDATES in host/handlers.rs.
  ;
  ; CHECK-FIRST: if a usable virtual render endpoint is ALREADY present we SKIP the
  ; VAD install entirely — installing a dormant (non-loadable) node on top would be
  ; pointless clutter. We scan the MMDevices render-endpoint registry for a friendly
  ; name the runtime would prefer. The friendly name lives under each endpoint's
  ;   ...\MMDevices\Audio\Render\{epguid}\Properties
  ; in value {a45c254e-df1c-4efd-8020-67d146a850e0},2 (PKEY_Device_FriendlyName).
  StrCpy $1 0           ; HKLM\...\Render subkey index
  StrCpy $2 ""          ; set to a friendly name once a usable sink is found
  vad_scan_loop:
    ClearErrors
    EnumRegKey $3 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render" $1
    IfErrors vad_scan_done
    StrCmp $3 "" vad_scan_done
    IntOp $1 $1 + 1
    ReadRegStr $4 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\$3\Properties" "{a45c254e-df1c-4efd-8020-67d146a850e0},2"
    StrCmp $4 "" vad_scan_loop
    ; Match the runtime's preferred sinks (substring) — Steam first, then our own
    ; prior VAD node, then common virtual cables. Any hit → a usable sink exists.
    ; ${StrLoc} $5 haystack needle ">"  →  $5 = "" when the needle is NOT present.
    ${StrLoc} $5 "$4" "Steam Streaming Speakers" ">"
    StrCmp $5 "" 0 vad_found
    ${StrLoc} $5 "$4" "Virtual Audio Driver" ">"
    StrCmp $5 "" 0 vad_found
    ${StrLoc} $5 "$4" "VB-Audio" ">"
    StrCmp $5 "" 0 vad_found
    ${StrLoc} $5 "$4" "CABLE Input" ">"
    StrCmp $5 "" 0 vad_found
    Goto vad_scan_loop
  vad_found:
    StrCpy $2 $4
  vad_scan_done:
  StrCmp $2 "" 0 vad_skip
    ; No usable virtual sink present — install ours (dormant until MS-signed).
    ; It is an x64 driver, so an ARM64 PC can not use it.
    ${If} ${IsNativeARM64}
      Goto vad_done
    ${EndIf}
    StrCpy $0 "$INSTDIR\resources\nefcon\x64\nefconw.exe"
    IfFileExists "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.inf" 0 vad_done
    IfFileExists "$0" 0 vad_done
      DetailPrint "Pulsar: installing the virtual audio driver (silent host streaming)..."
      ; --no-duplicates makes the node create idempotent: an upgrade re-run won't
      ; spawn a SECOND ROOT\VirtualAudioDriver device node.
      ExecWait '"$0" --create-device-node --hardware-id "ROOT\VirtualAudioDriver" --class-name "MEDIA" --class-guid "4d36e96c-e325-11ce-bfc1-08002be10318" --no-duplicates'
      ExecWait '"$0" --install-driver --inf-path "$INSTDIR\resources\virtual-audio-driver\VirtualAudioDriver.inf"'
    Goto vad_done
  vad_skip:
    DetailPrint "Pulsar: existing virtual audio device found ($2), driver install skipped."
  vad_done:

  ; The app loads interception.dll from next to its exe at runtime.
  IfFileExists "$INSTDIR\resources\interception\interception.dll" 0 +2
    CopyFiles /SILENT "$INSTDIR\resources\interception\interception.dll" "$INSTDIR\interception.dll"

  Pop $5
  Pop $4
  Pop $3
  Pop $2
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
  ; install, so skip the reboot note — a modal here would also hold back the /R relaunch.
  ; /SD IDOK: a scripted `/S` install (no /UPDATE) must not wait on this box either — it is
  ; invisible there (e.g. over SSH) and the installer would hang forever (2026-11-10).
  ${If} $UpdateMode <> 1
    MessageBox MB_OK|MB_ICONINFORMATION "Pulsar is installed. Restart the computer once so the keyboard/gamepad and virtual audio drivers take effect.$DriverNote" /SD IDOK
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
  IfFileExists "$INSTDIR\resources\pulsar-sysagent.exe" 0 +5
    nsExec::ExecToLog '"$INSTDIR\resources\pulsar-sysagent.exe" uninstall'
    Pop $0
    nsExec::ExecToLog 'taskkill /F /IM pulsar-sysagent.exe'
    Pop $0
  Pop $0
  IfFileExists "$INSTDIR\pulsar.exe" 0 +2
    ExecWait '"$INSTDIR\pulsar.exe" --firewall-remove'
  Push $0
  ${If} $UpdateMode <> 1
  ${AndIf} $PassiveMode <> 1
  ${AndIf} ${FileExists} "$INSTDIR\pulsar.exe"
    !insertmacro PULSAR_DRIVER_REMOVE vigem "virtual gamepad driver" "Pulsar installed the virtual gamepad driver (ViGEmBus). DS4Windows, Sunshine and similar programs may use it too; Windows can not tell. Remove it?"
    !insertmacro PULSAR_DRIVER_REMOVE usbip "virtual DualSense driver" "Pulsar installed the virtual DualSense driver (usbip-win2) and no other program uses it. Remove it too?$\r$\n$\r$\nUSB devices such as the mouse and keyboard can stop for a few seconds."
  ${EndIf}
  Pop $0
!macroend
