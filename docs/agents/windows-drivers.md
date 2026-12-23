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
  ViGEmBus → the client gets a `PadUnavailable` notice (`vigem_missing`) and the host a toast,
  both naming Settings › Controllers, where "Repair driver" installs it.
- **Virtual DualSense** (pulsar-core `input::ds5`): **usbip-win2** — see below.

**Bundling:** `interception.dll` ships next to the exe (x64); the NSIS installer runs
`pulsar.exe --vigem-setup` and `--usbip-setup` (elevated). Payloads are put into
`src-tauri/resources/` by `scripts/fetch-drivers.mjs` (`bun scripts/fetch-drivers.mjs
[--arch x64|arm64]`; default = this machine's arch). Every payload must also be listed under
`bundle.resources`, or Tauri never copies it into `$INSTDIR`. (`install-interception.exe` is
neither extracted nor listed: the Interception step is a no-op, see the umbrella
`windows-input-plan.md`.) For a plain `cargo check`/`build`, zero-byte stubs at the listed paths
are enough (for the driver files too; a build with stubs says "driver files changed" and
installs nothing).

**Two resource lists:** `tauri.windows.conf.json` is x64. ARM64 has its own complete list,
`tauri.windows-arm64.conf.json`, without `interception.dll`, which can only work on x64. A test in
`driver_setup/files.rs` keeps the two in step. CI passes it for the ARM64 job; locally on ARM64:
`bun run tauri build --config src-tauri/tauri.windows-arm64.conf.json` (the same for `dev`; for a
plain `cargo` run put the file's content into the `TAURI_CONFIG` environment variable).

**Uninstall policy:** Pulsar's uninstallers (NSIS and `pulsar-setup --uninstall`) remove
no shared driver on their own. ViGEmBus and usbip-win2 have no uninstaller when Pulsar
installed them, so both uninstallers offer to remove them (default: no), and only when Pulsar
installed them and nothing else is known to use them (below). A driver that was kept can be
removed later by hand: `pulsar.exe --vigem-remove` of a new install, or Device Manager › System
devices › "Nefarius Virtual Gamepad Emulation Bus" › Uninstall device.

**No virtual audio driver:** until 0.48 the x64 and ARM64 NSIS packages also installed the
Virtual-Audio-Driver ("Virtual Audio Driver by MTT") with `nefconw.exe`, for host-silent
streaming. It has no Microsoft signature, so Windows never loaded it. Silent streaming uses Steam
Streaming Speakers or a VB-Audio cable when there is one, else it mutes the output
(`VIRTUAL_SINK_CANDIDATES` in `host/handlers.rs`). Updates delete the old files. The dead device the old installer
left (`ROOT\MEDIA\nnnn`, hardware id `ROOT\VirtualAudioDriver`, code 28 or 52) stays: nothing
proves that Pulsar made it. Checked on a PC that has one (2026-12-23): Windows' install log names
Pulsar's `nefconw.exe --install-driver`, but not who created the device; the device has no driver
package that could point back at us; and its first install date is that of a later boot, not of
our setup. It uses nothing; Device Manager › the device without a name › Uninstall device
removes it.

## The driver engine (`src-tauri/src/driver_setup/`)

One engine installs, repairs and removes both drivers. `catalog.rs` describes each driver (files
with sha256, INFs, hardware ids, device name, registry record, oldest Windows); `files.rs` checks
the files; `plan.rs` decides, pure; `win.rs` does. What differs in code is in the few `match
d.kind` functions at the top of `win.rs`.

`pulsar.exe --<driver>-setup [--repair]`, `--<driver>-remove`, `--<driver>-status`, with `vigem` or
`usbip`; several of them and `--firewall-*` can run behind one prompt. With `--check` the first two
only answer (no elevation): exit code 100 = there is something to do. The other codes are
`Outcome::code`; with several drivers it is the first problem. A caller that needs each one's code
passes `--run-id=<n>` and reads `HKLM\SOFTWARE\Pulsar\DriverSetup` (`vigem` / `usbip` =
`<n>:<code>`).

Rules for both:

- An official installation, or another program's device: never changed, no record, never removed.
- Our own driver there: nothing, also when it does not answer. A newer bundled version replaces
  it when no pad is plugged in; "Repair driver" reinstalls it when it does not work.
- Nothing there: install, unless Windows is too old or the files are for another arch (an x64
  Pulsar on an ARM64 PC).
- Steps: copy the files into a new folder only administrators can write (a per-user install
  folder is writable for the user); check the hashes and Microsoft's signature on the catalogs
  (the arm64 `.sys` files have no signature of their own, the catalog covers them); `pnputil
  /add-driver`; create the device; put the driver on it; wait until it answers. A failure takes
  the new device away again. A driver that is in place but does not answer: "works after the next
  restart", unless Windows reports a problem with the device (it blocks the driver, say); that is a
  failure (30), with the problem code in the log.
- Our device is `ROOT\PULSAR_VIGEM\nnnn` / `ROOT\PULSAR_USBIP\nnnn`. The official ones are named after
  their class (`ROOT\SYSTEM\nnnn`, `ROOT\USB\nnnn`), a number Windows gives again, so only the name
  tells ours from another program's. With another program's device next to ours nothing is
  updated: a driver update goes to all of them.
- What was installed is written to `HKLM\SOFTWARE\Pulsar\VigemDriver` / `UsbipDriver`: version,
  device id, the `oemNN.inf` names with their hashes (only packages that were not there before),
  and a log of the last run (`--<driver>-status` prints it; the setupapi lines are in it).
- Removing: our device, then our packages (`pnputil /delete-driver … /uninstall`, never
  `/force`), each only if its INF still has the recorded hash. Kept while a pad is plugged in, or
  when an official install, another device or another Pulsar install (its firewall rule tells)
  needs it. `--<driver>-remove --ignore-other-installs` drops only that last condition.
- One setup at a time (`Global\PulsarUsbipSetup`, the name older versions use too). Each driver has
  a time limit (6 minutes). No reboot is ever started: 3010 = "works after the next restart",
  said in plain words.

**Callers:** NSIS (`installer-hooks.nsh`, already elevated) runs the setups on installs and
updates and deletes older releases' bundled installers; its uninstaller asks (never in an update
or a silent / passive uninstall). pulsar-setup (`src/drivers.rs`) runs `--check` first and then the
drivers and the firewall rules behind ONE UAC prompt; `/S` never prompts, so it skips the drivers.
pulsar-setup installs both drivers (`drivers::INSTALLED`). Before the usbip step both say that USB
devices pause for 4 to 10 seconds: pulsar-setup in its window, 3 s before the prompt dims it
(`drivers::hint`); NSIS in its status line and, in an interactive install, in a box that waits.
A quiet in-app update has no window for it; it only gets there when the PC has no usbip
driver yet. A declined prompt or a
failure never fails the Pulsar install. Settings › Controllers shows a row with "Repair driver"
for each driver that does not work (`DriverRow.svelte`). pulsar-setup has English and Turkish texts
only; the NSIS sentences are English like the rest of that hook.

## ViGEmBus (virtual Xbox 360 and DualShock 4 on the host)

**What ships:** the signed driver package of ViGEmBus 1.22.0 (`ViGEmBus.{inf,sys}`, `vigembus.cat`,
package version 1.21.442.0), byte for byte, 0.27 MB; until 0.48 it was the 6 MB official
installer. Upstream is archived (2023), so the files are committed in `drivers/vigembus/{x64,arm64}`
and a build downloads nothing. Where they come from can be checked:
`python -I scripts/unpack-vigembus.py <official installer> <folder>` takes them out of the official
installer without running it, with the pins in `scripts/vigembus.json`; the test next to it compares
the result with the committed files. `.gitattributes` keeps git from changing a byte.

**What is special** (`catalog::VIGEM`):

- Other programs use the same driver: DS4Windows, Sunshine, and HP's Omen software, which has a
  changed ViGEmBus with a hardware id of its own. So a running device that offers ViGEm's
  interface counts as "there is one", not just the two known hardware ids. The driver refuses a
  second bus anyway.
- "Official" = a program for all users named "ViGEm…" or "…Virtual Gamepad Emulation…" in Windows'
  list. One from an earlier Pulsar counts too: it stays, with its entry in that list.
- The official installer run after ours: two devices, one of them works; both stay
  (`Driver::alone` is false). Removing then takes only our device and starts the other one.
- The official uninstaller, run while ours is there, removes the package and one device: ours. Its
  own one stays behind without a driver (seen 2026-12-23). `Facts::leftovers` finds such dead
  devices; the row offers the repair, and it (or the next setup) removes them and installs ours again.
- An official ViGEmBus before 1.17 works, but its DualShock 4 has no PS button. Pulsar does not
  update it; the row says to install 1.22.0.
- Windows does not say which programs use the bus. A pad that is plugged in blocks the removal;
  for the rest, the uninstall question names DS4Windows and Sunshine.
- No filter, so no USB hub restart and no rule about USB disks. Windows 10 1607 (older
  ones have no `pnputil /add-driver`), on ARM64 1709.

**Checking the driver on a PC:** pulsar-core's `vigem_check` example (`status`, `check`, `cycles`,
`crash`) plugs in both pads, reads buttons and sticks back through Windows and sends rumble; the
same for the DualSense is `usbip_check`.

**Licence:** BSD-3-Clause; `ViGEmBus.sys` contains parts of Microsoft's DMF (MIT). Both notices ship
as `resources/vigem/LICENSE-ViGEmBus.txt`.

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
`scripts/usbip-win2.json`; `src-tauri/src/driver_setup/catalog.rs` has the file hashes again and a
test compares the two. The app checks the hashes at run time.

**What is special** (`catalog::USBIP`; the rules above apply):

- "Official" = its uninstall key `{199505b0-b93d-4521-a8c7-897818e0205a}_is1` or `usbip.exe` in
  `%ProgramFiles%\USBip`.
- Not installed when Windows runs from a USB disk (or the disk type can't be read: VHD boot,
  some RAID drivers): with the filter on its hubs, such a Windows may not start any more
  (upstream #201). Needs Windows 10 1903.
- Two packages. Putting the filter on (or off) the hubs restarts them: keyboard, mouse, USB
  network and USB disks are gone for 4 to 10 s. A program that holds a USB device open vetoes
  that (ASUS Armoury Crate does) and pnputil answers 3010. A new controller works anyway (checked
  on hardware 2026-12-23, sound included), so the setup answers 0 then
  (`plan::install_needs_restart`). A removal with such a veto is not tested.
- The official installer run next to ours leaves two controllers, which its `usbip.exe`
  refuses (`Driver::alone`). An elevated Pulsar removes its own one at the next start.

**A new usbip-win2 version:** new pins (the block is the last `zlb\x1a` in the installer, the
files follow each other in the order of `sizes`; `callTransform` is true for x64), `catalog.rs`,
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
prompt (`src/firewall.rs`, shared with the drivers); the headless `/S` path skips it. An elevated app also re-checks at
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

**Installer size:** pulsar-setup carries the app as one xz stream over all files
(`scripts/pack-setup.py` packs, `crates/pulsar-setup/src/payload.rs` unpacks; the format is described in both).
A sha256 over the whole package is checked before the old Pulsar is closed, so a damaged or
cut-off download changes nothing; each file is checked again while unpacking.
`pulsar-setup.exe --check-payload` unpacks everything into nowhere and exits 0 or 1 (CI runs it on the
finished x64 installer). That exe is built with the `setup` profile (opt-level "s");
`pulsar-update.exe` is not, because it then packs worse into the NSIS package (0.6 MB). NSIS uses a
32 MB dictionary (`SetCompressorDictSize` in `installer-hooks.nsh`); unpacking needs that much memory.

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
