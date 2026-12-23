# Windows drivers — keyboard capture + virtual gamepad

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Windows drivers: keyboard capture + virtual gamepad

Both are **bundled and auto-installed** (GPLv3 build is license-clear):

- **Keyboard capture under ASTER** (`src-tauri/src/kbdhook.rs` + `kbdhook/imp.rs`).
  `WH_KEYBOARD_LL` misses ASTER-multiseat physical keys, so we load the
  **Interception** driver's `interception.dll` at runtime (`libloading`) and
  capture below the hook layer; LL-hook is the fallback. Set-1 scancodes → evdev
  via `scancode_to_evdev`; leave-combo + suppress/forward logic shared
  (`handle_key`). Interception: LGPL-3.0 non-commercial w/ redistribution — fine
  for GPLv3; commercial Pulsar would need their commercial license.
- **Virtual gamepad** (pulsar-core `input`, `vigem.rs`): **ViGEmBus** (X360 + DS4
  via the vendored `vigem-client` fork). Linux uses uinput; macOS an `IOHIDUserDevice`
  virtual HID pad (`mac_hid.rs`, needs the virtual-HID entitlement — see status.md). No
  ViGEmBus → the client gets a `PadUnavailable` notice (`vigem_missing`) and the host a toast.
- **Virtual DualSense** (pulsar-core `input::ds5`): **usbip-win2** — see below.

**Bundling:** `interception.dll` ships next to the exe; the NSIS installer runs
the Interception + ViGEmBus silent installers and `pulsar.exe --usbip-setup` (elevated) with a
"restart required" notice. Payloads fetched by `scripts/fetch-drivers.mjs` into
`src-tauri/resources/` (`bun scripts/fetch-drivers.mjs [--arch x64|arm64]`; default = this
machine's arch). Every payload must also be listed under `bundle.resources` in
`tauri.windows.conf.json`, or Tauri never copies it into `$INSTDIR` and the hook's
`IfFileExists` silently skips it. (Until 2026-11-11 `ViGEmBus_Setup.exe` was fetched but not listed, so no NSIS
install ever ran it. `install-interception.exe` is still neither extracted nor listed: the
Interception step is a no-op, see the umbrella `windows-input-plan.md`.) For a plain `cargo check`/`build`, zero-byte stubs at the
listed paths are enough (for `resources/usbip/usbip2_*` too; a build with stubs says "driver
files changed" and installs nothing).

**Uninstall policy:** Pulsar's uninstallers (NSIS and `pulsar-setup --uninstall`) remove
none of the drivers (Interception, ViGEmBus, Virtual-Audio-Driver): shared system components,
and removing a kernel driver another app uses would break it. Exception: usbip-win2, which has
no uninstaller when Pulsar installed it. Both uninstallers offer to remove it (default: no),
and only when Pulsar installed it and nothing else uses it (below).

## usbip-win2 (virtual wired DualSense on the host)

**Why:** a DualSense's haptics, adaptive triggers, speaker, mic and lightbar only work in
games (and in Windows' own audio stack) when the pad is a real USB device, not a HID-only
ViGEm target. pulsar-core runs a tiny USB/IP server on `127.0.0.1` that emulates a wired
DualSense (`input/ds5/{usbip,device,virtual_pad}.rs`); usbip-win2's vhci driver attaches it,
so Windows sees a genuine USB `VID_054C&PID_0CE6` device. Design: pulsar-core
`docs/dualsense.md`.

**Where the host uses it:** `pulsar_core::input::ds5::attach` talks to the driver directly
(IOCTLs, `vhci_win.rs`; no `usbip.exe`, no C runtime needed). It does so only with the driver
version it knows, **0.9.8.1**. With another version of an installed official usbip-win2 it runs
that one's `%ProgramFiles%\USBip\usbip.exe`, as before. `ds5/host.rs::available()` advertises
`FEAT_DS5` only when one of the two works.

**What ships:** the two signed driver packages of usbip-win2 0.9.8.1, byte for byte, in
`resources/usbip/` (0.25 MB; its own installer is 26 MB on x64, 19 MB on arm64), plus its licence:

- `usbip2_ude.{inf,sys,cat}`: the virtual USB host controller, device `ROOT\USBIP_WIN2\UDE`.
- `usbip2_filter.{inf,sys,cat}`: a filter on every USB 3 hub (`USB\ROOT_HUB30`). Needed:
  without it the pad's sound device (haptics, speaker, mic) does not work.

`fetch-drivers.mjs` downloads the official installer of the target arch, checks its sha256 and
runs `scripts/unpack-usbip.py` (Python 3, standard library). That never runs the installer: it
unpacks the one block with the drivers and checks each file's sha256. All pins are in
`scripts/usbip-win2.json`; `src-tauri/src/usbip_driver/files.rs` has the file hashes again and a
test compares the two. The app checks the hashes at run time.

**Installing** (`src-tauri/src/usbip_driver/`: `plan.rs` decides, pure; `win.rs` does):
`pulsar.exe --usbip-setup [--repair]`, `--usbip-remove`, `--usbip-status`. With `--check` the
first two only answer (no elevation): exit code 100 = there is something to do. The other codes
are `Outcome::code`. Rules:

- An official usbip-win2 (its uninstall key `{199505b0-b93d-4521-a8c7-897818e0205a}_is1` or
  `usbip.exe` in `%ProgramFiles%\USBip`) or a controller another program made: never changed.
- Our own driver there: nothing, also when it does not answer. A newer bundled version replaces
  it when nothing is attached; "Repair driver" reinstalls it when it does not work.
- Nothing there: install, unless Windows runs from a USB disk (or the disk type can't be read:
  VHD boot, some RAID drivers), Windows is older than 1903, or the files are for another arch.
  With the filter on its hubs, a Windows on a USB disk may not start any more (upstream #201).
- Steps: copy the files into a new folder only administrators can write (a per-user install
  folder is writable for the user); check the hashes and Microsoft's signature on both catalogs
  (the arm64 `.sys` files have no signature of their own, the catalog covers them); `pnputil
  /add-driver` for both; install the filter (Windows restarts the USB hubs: mouse and keyboard
  can stop for a second or two); create the controller device; put the driver on it; wait until
  it answers. A failure takes the new device away again.
- Our controller is `ROOT\PULSAR_USBIP\nnnn`. The official one is `ROOT\USB\nnnn`, a number Windows
  gives again, so only the name tells ours from another program's. With another program's
  controller next to ours nothing is updated: a driver update goes to all of them.
- What was installed is written to `HKLM\SOFTWARE\Pulsar\UsbipDriver`: version, device id, the
  `oemNN.inf` names with their hashes (only packages that were not there before), and a log of
  the last run (`--usbip-status` prints it; the setupapi lines are in it).
- Removing: our device, then our packages (`pnputil /delete-driver … /uninstall`, never
  `/force`), each only if its INF still has the recorded hash. Kept while a pad is attached, or
  when an official usbip-win2, another controller or another Pulsar install (its firewall rule
  tells) needs it. `--usbip-remove --ignore-other-installs` drops only that last condition.
- The official installer run next to ours leaves two controllers, which its `usbip.exe`
  refuses. An elevated Pulsar removes its own one at the next start.
- Putting the filter on (or off) the hubs restarts them: keyboard, mouse, USB network and USB
  disks are gone for 4 to 10 s. A program that holds a USB device open vetoes that (ASUS Armoury
  Crate does) and pnputil answers 3010. A new controller works anyway (checked on hardware
  2026-12-23, sound included), so the setup answers 0 then (`plan::install_needs_restart`). A
  removal with such a veto is not tested.
- Everything has a time limit (6 minutes in all). No reboot is ever started: 3010 = "works after
  the next restart", said in plain words.

**Callers:** NSIS (`installer-hooks.nsh`, already elevated) runs the setup on installs and
updates and deletes the old bundled `USBip-*.exe`; its uninstaller asks (never in an update or a
silent / passive uninstall). pulsar-setup (`src/drivers.rs`) runs `--check` first and then the
driver and the firewall rules behind ONE UAC prompt; `/S` never prompts, so it skips the driver.
A declined prompt or a failure never fails the Pulsar install. Settings › Controllers ›
DualSense shows a row with "Repair driver" when the driver does not work. pulsar-setup has
English and Turkish texts only; the NSIS sentences are English like the rest of that hook.

**A new usbip-win2 version:** new pins (the block is the last `zlb\x1a` in the installer, the
files follow each other in the order of `sizes`; `callTransform` is true for x64), `files.rs`,
the structure layouts in pulsar-core `vhci_win.rs` against the tag's `include/usbip/vhci.h`, and a
test on real hardware. Its own `usbip.exe` needs nothing from us.

**C runtime:** the official installer also brought the Visual C++ runtime, which pulsar-render,
pulsar-sysagent and pulsar-update imported. They now link it statically (`static_vcruntime` in
their `build.rs`, as tauri-build does for pulsar.exe), so none of our programs needs it.

**Windows Firewall (both installers):** Windows asks "allow access?" once per program that
listens (pulsar, pulsar-render, and an ffmpeg if one is bundled — releases no longer ship
ffmpeg or ffplay; `--firewall-remove` still deletes an old `ffplay.exe` rule). Instead the app adds one inbound allow rule
per program, named `Pulsar (<file>)` and scoped to its path: `pulsar.exe --firewall-setup` /
`--firewall-remove` (`src-tauri/src/firewall.rs`, needs elevation). NSIS runs them in its
post-install / pre-uninstall hooks (already elevated). pulsar-setup checks the rule
(`netsh … show rule`, no elevation needed) and when it is missing runs the app through ONE UAC
prompt (`src/firewall.rs`, shared with the driver); the headless `/S` path skips it. An elevated app also re-checks at
startup. Rules are per path, so the per-user installs of several Windows users on one PC each
keep their own rule; removal deletes only this install's.
Linux (ufw/firewalld, LAN discovery only) and macOS (Application Firewall, one admin prompt):
[status.md](status.md) "Platform parity".

**usbipd-win coexistence:** usbipd-win (Microsoft's WSL USB tool, a USB/IP *server*) often
owns TCP 3240 on dev machines. Our server binds an ephemeral loopback port and passes it with
`--tcp-port` (pulsar-core `attach.rs`), so the two do not conflict; both can stay installed.

**Licence:** usbip-win2 is **BSD-2-Clause**; its notice ships as
`resources/usbip/LICENSE-usbip-win2.txt`. The driver packages are signed by Microsoft
("Windows Hardware Compatibility Publisher"), so they must stay unchanged.

**In-app updates (Windows):** the updater runs the NSIS installer **quietly**
(`plugins.updater.windows.installMode: "quiet"`), so no installer wizard appears. Right
before `install()` the frontend calls `launch_update_window`, which copies
`resources/pulsar-update.exe` to `%TEMP%` and starts it as
`--updating <ver> --old-pid <pid> --app <exe>`. That exe is `crates/pulsar-setup` built
**without** a payload; its `--updating` screen shows progress and closes once the new
build runs in the same session. If the installer never starts (UAC declined) or the app
does not come back, it offers "Pulsar'ı aç", which passes `--update-failed` so the stale
update marker does not block the launch. CI builds it in the "Build update window" step.
Leftovers: the NSIS post-install hook deletes files older releases shipped (`resources\ffmpeg.exe`,
`resources\ffplay.exe`) and `pulsar.old-*.exe`; at every start the app itself deletes
`pulsar.old-*` / `*.old` exes and `ffplay.exe` next to it (`update_guard::remove_install_leftovers`,
best effort, never the running exe; needs write access, so a non-elevated start in Program Files
leaves them for the next elevated one). It does not delete `ffmpeg.exe`: a dev copy may sit
there on purpose. Other packages need nothing: dpkg / rpm delete files the new version no longer
owns, the macOS updater swaps the whole `.app`, an AppImage is one file.
A local full `tauri build` needs it too:
`cargo build --release -p pulsar-setup && cp target/release/pulsar-setup.exe src-tauri/resources/pulsar-update.exe`.
Mock run for screenshots: `pulsar-setup --updating 0.0.0 --mock-updating`.

## Mouse input inside a Duo seat (investigated 2026-11-11)

Report: in The Witcher 3 (`witcher3.exe`, dx12, imports DINPUT8 + Raw Input + `SetCursorPos`)
on a host running in a Duo seat (`rdp-tcp#0`, session 2), with the host pointer lock on,
the camera spun without stopping after a tiny mouse move.

Checked against the live seat with the throwaway probes in `scripts/windows/`. Each probe
ran as a scheduled task inside the seat (`schtasks /create … /it /ru <seat user>`; the SYSTEM
case used `CreateProcessAsUser` into the seat, as `pulsar-sysagent` does):

- Relative `SendInput` (`MOUSEEVENTF_MOVE`, no ABSOLUTE flag) from the seat user and from
  SYSTEM: Raw Input sees **relative** packets (`usFlags = 0`, `lLastX/lLastY` = the
  injected delta, `hDevice = NULL`). The cursor moves, and a `SetCursorPos` recenter holds.
- DirectInput8 system mouse (background, non-exclusive, relative format):
  `DIPROP_AXISMODE = REL`, and `GetDeviceState` returns the injected deltas, then 0 when idle.
- Seat geometry is consistent: one 1920×1080 monitor at (0,0), and the clip covers the
  whole screen. So the clamp in `pointer_relative` (`SetCursorPos` back onto the streamed
  monitor) is a no-op there.
- While idle, the seat produced no mouse packets from other devices (DuoRdp, Duo's own
  Sunshine).

So the theory that "RDS turns injected relative moves into absolute packets" is **false**
for Duo 1.6 seats. The cause of the spin is still open. The next step is to capture during
a reproduction: run `rawmouse-probe.ps1 -Listen 20000` in the seat while the game spins.
It logs every packet the game can see, with its device and the cursor position.

What Duo offers for input (Duo 1.6 binaries, static analysis):

- `DuoController.dll` exports only `DuoController_{Initialize,Uninitialize,CreateController,
  SendReport,RemoveController}`, for controller types 0–3 (Xbox One, DS4, DualSense, Edge).
  It has **no mouse or keyboard device**.
- Duo's bundled `sunshine.exe` runs as SYSTEM in each seat and injects with plain
  `SendInput`. It uses synthetic pointer devices only for touch and pen. This is the same
  path as Pulsar.
- `DuoRds.dll` is a WRDS protocol provider (`GetInputHandles`, IPC `Global\Duo_RDS_*` for
  connect/config only). `DuoRdp.exe` is a headless aardwolf RDP client that keeps the seat
  connected. `DuoAcRes64.dll` (the per-process shim) hooks HID opens, registry and the
  Steam IPC, not mouse input.

No other relative mouse source exists in a seat: ViGEm has no mouse, and no virtual HID
mouse driver is installed. Duo's per-seat device mechanism covers pads only, so Pulsar
keeps `SendInput` for the mouse in Duo seats.

## Virtual monitor for screen adaptation (Virtual Display Driver)

`src-tauri/src/virtual_monitor.rs`: with Settings › Display › "Virtual monitor for screen adaptation" on
(`StreamCfg.virtual_monitor`, default off) and a split-pane adapt size no real mode of the monitor has (aspect
more than 2 % off, `display_mode::best_aspect_dist`), the host adds a monitor of exactly that size through the
open-source Virtual Display Driver (VirtualDrivers/Virtual-Display-Driver, MIT, SignPath-signed; installed
separately): mode added to `vdd_settings.xml`, `SETDISPLAYCOUNT n+1` on `\.\pipe\MTTVirtualDisplayPipe`, new
output found in `list_displays()`, made primary at the pane size (`display_mode::make_primary_at`), and the
stream's `display_idx` points at it. Session end / adapt off / a fitting real mode: layout restored, count back.
macOS / Linux: not used (real modes only).

- Writing `vdd_settings.xml` needs rights on its folder (`C:\VirtualDisplayDriver` or the `VDDPATH` registry value);
  a host without them logs and falls back to the old real-mode path.
- **Windows ARM64 (24H2+) refuses the SignPath-signed package** ("root certificate which is not trusted by the
  trust provider", even with the cert in TrustedPublisher) — the driver's README says test signing may be needed.
  Not installed on the ARM64 laptop for that reason; test on an x64 host.
- UNTESTED live (2026-11-29). The driver is machine-wide: changing its monitor count also affects other Windows
  sessions using it.
