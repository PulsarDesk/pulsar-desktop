# Usage modes + CLI/headless start

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Two usage modes (product direction — keep consistent everywhere)

Pulsar is ONE app with **two mode-aware personalities**, chosen at connect time
(`startConnect(target, mode: 'remote' | 'game')`). Mode drives **menu content,
overlay content, the look, and the encode profile**:

| | **Remote Desktop** (AnyDesk/RustDesk) | **Game Streaming** (Moonlight/Parsec) |
| - | - | - |
| Focus | general remote control + management | lowest latency, gaming |
| Menu | **full**: resolution/quality · codec/encoder · **file transfer · clipboard · multi-monitor** · chat · mic · reverse-direction · settings | **slim, game-only**: codec · bitrate (Mbit) · **fps** · resolution · quality/perf · encoder/decoder · controllers · end. **NO file/clipboard/mic/multi-monitor** |
| Overlay | thin info strip (connection/transport) | perf HUD (latency/fps/bitrate) + controller status + leave-combo hint |
| Look | neutral/general | gaming (cyan accent, immersive — `data-gaming`) |
| Encode | quality-focused | low-latency (mode-aware on the host) |

Established with the maintainer: **entering game streaming makes the whole app
gaming-focused; remote desktop makes it general remote-control-focused.**

**"Otomatik ayar"** (both modes; Settings → Görüntü and the in-session menu's Yayın row,
persisted as `ui.autoAdjust`, applied live): on = the adaptive controller moves bitrate /
resolution / fps with the link (the picks are a preferred maximum); off = the picks stay fixed
like Moonlight (an automatic bitrate = the rate measured to work), loss recovery keeps working.
See `client-video.md` "Bad-link stability".

## Couch interface (gaming mode's TV launcher, 2026-12-06, untested in the real app)

Gaming mode renders `routes/page/CouchShell.svelte` while Settings → Genel → Oyun kolu →
"Koltuk arayüzü" (`ui.couchUi`, default ON) is on; off = the classic `GamingShell` (device
home + bottom dock). Idea from ZerkSense5's Couch Mode (MIT), written from scratch.

- Tabs on top (LB/RB = `gamingNav` bumpers): Home · Library · Devices
  (`Couch/CouchDevices.svelte`) · Settings. A device's games = `GamesScreen` over the tabs (B returns). Button
  hints at the bottom (✕○L1R1 for a DualShock/DualSense, else A B LB RB), clock, pad count +
  battery, split button. Always dark: the shell sets `data-couch` on `:root`, which reuses
  the dark palette in `app.css`.
- Home: the last game played (hero + its art filling the screen behind), "Continue playing",
  Favorites, the devices found on this network (LAN discovery), then "Games": every device's
  stored games in ONE row (`Couch/allGames.ts`), each tile naming its device. Its first game is
  the default pad focus and the hero shows it; the hero has no Connect button (the network
  row ends with a "Connect to a device" tile).
- Library: THIS computer's own games (`gameStore`, what it publishes as a host, minus
  Desktop). A starts the game here with `launch_local_game` (`process::launch_local_game`:
  no session hook, not in the Job Object, so it outlives Pulsar). Devices tab: the saved
  devices only (`savedPeers`) + "Connect to a device".
- Library import (`src-tauri/src/library_scan.rs` `scan_libraries`, `lib/libraryImport.svelte.ts`):
  once per app run when game mode opens, and on "Scan for games" in the Library, the games
  Steam (every `libraryfolders.vdf` library; Win/mac/Linux incl. Flatpak), Epic (launcher
  `Manifests/*.item`; Win/mac) and GOG (`GOG.com\Games` registry; Windows) installed join
  `gameStore` — on Linux Epic/GOG come from Heroic / legendary. Each starts through its
  launcher URI (`steam://rungameid/…`, `com.epicgames.launcher://…`, `heroic://launch…`) as a
  program (explorer.exe / open / xdg-open) or, for GOG on Windows, its own exe. Steam art =
  the public `library_hero.jpg` URL. No duplicates: keys (`steam:570`) are remembered in
  `gameStore.libKeys` (a deleted game is not re-added) and a game whose title or launch is
  already listed is skipped. Progress: `library-scan` events → a bottom-right card shown only
  after 600 ms. Also (Windows): Xbox / Microsoft Store = every package (HKCU AppModel
  `Repository\Packages` → `PackageRootFolder`) with a `MicrosoftGame.config`, started as
  `shell:AppsFolder\<family>!<app id>`; Ubisoft (`uplay://launch/<id>/0`); EA app / Battle.net
  via their uninstall entries' exe; Riot (`RiotClientServices --launch-product`). Linux: Lutris
  (`lutris -lo -j`). Not covered: GOG on macOS, Amazon, itch.io, stand-alone launchers.
  Art (`library_scan::art`, an `art` pass after the scan, system `curl`, 8 at a time, a
  failure just leaves it empty): Xbox = Store product API by the config's `<StoreId>` (widest
  hero image); GOG = `api.gog.com/products/<id>?expand=images` background; Epic = the
  launcher's offline `catcache.bin` (Linux: Heroic/legendary metadata `keyImages`). Only
  https URLs (the list goes to clients in one datagram). Re-scans fill art into already
  imported games that have none; a user-set image is never replaced.
- Top bar: battery + clock are one pill; A opens the quick settings (`CouchQuick`). Display
  rows (`qs_display.rs`) besides brightness / mode / HDR: **VRR**, shown only when the
  display can do it (Windows: EDID FreeSync / HDMI VRR / DisplayID Adaptive-Sync / EDID 1.4
  continuous range; the switch is the global Graphics setting `VRROptimizeEnable` in HKCU
  `DirectX\UserGpuPreferences`; KDE: `vrrpolicy` never/automatic), and **Scale** (Windows:
  undocumented DisplayConfig DPI get/set -3/-4 on the path's source, 100 %+ only, since Windows
  has no scale below 100 %; KDE: 50-300 %; GNOME: the current mode's supported scales).
  macOS / X11 / wlroots: neither row.
- Home hero follows the focused tile: a game (recents / favorites / games), a network device
  (its name, games count, "Games" button, its picture as backdrop) or the Connect tile.
  "Recently played" is its own row of normal tiles, above Favorites.
- Controllers panel: each pad card = model (`src-tauri/src/pad_model.rs`: "DualSense Edge
  (PS5)", "Xbox Elite Series 2", … from the USB vid/pid in the SDL GUID; else the family,
  else the OS name), battery, its own settings button (`Controllers pad=<uuid>`: on/off,
  emulation, vibration, DualSense headset) and Turn off. The button below opens the general
  settings (`Controllers general`: player order + DualSense passthrough).
- A game's page is full-screen: tab bar and hint bar hidden (`immersive` in `CouchShell`). A
  device's games (`GamesScreen`) keep both; its selected art goes to the shell's full-screen
  backdrop (`onBackdrop`), like Home, instead of its own backdrop cropped between them.
- Q / E / PageUp / PageDown (keyboard bumpers) play the `page` cue like LB/RB.
- Fast by design: a view in the running webview, and `lib/couchStore.svelte.ts` keeps each
  host's last game list + its large art (`game-art`) in IndexedDB and the played games
  (`recordGamePlay`, called from `sessions.svelte.ts` on every game-mode connect) in
  localStorage — all loaded at app start. A host is asked (`list_remote_games`) only when its
  page is opened or its row refreshed; the stored list shows meanwhile. No background fetch
  of every host: that would raise password / Allow-Deny prompts on hosts.
- Backdrop: art narrower than 480 px (console icons) is never stretched; no blur filter
  (software-painted webviews); every animation is finite.
- Kiosk look: in fullscreen `+page.svelte` hides the title bar (`Chrome`) and tab strip while
  couch is on screen. The quick menu (`couchMenu` in couchStore; the ≡ button or the
  Guide / PS button, which outside couch still toggles the mode) holds the window actions:
  running sessions (resume), controllers, split, settings, leave fullscreen, leave gaming
  mode (locked while a session runs), minimize, close. Open sessions also show as pills in
  couch's top bar. Couch popups are `Couch/CouchSheet.svelte` (right-side panel, pad hints);
  every other `Modal` (and `ConnectModal`, `SplitPicker`, `Numpad`) gets a darker couch style
  under `:root[data-couch]`, and the pad focus ring turns white there (`app.css`). The
  Settings tab and the device page (`GamesScreen`) are the
  classic screens restyled by `.settings-wrap` / `.cstage` overrides in `CouchShell` (one code
  path; the classic gaming shell and split panes keep their own look).
- Controller panel: `Couch/CouchPads.svelte` (connected pads: player, name, battery) and one
  "Controller settings" button that turns the panel into the full `Controllers` options
  (order, on/off, emulation, vibration, DualSense) in couch style; B goes back to the list.
- Sounds (Settings → "Interface sounds", `ui.couchSounds`, default on): `gamingNav.setCue`
  reports move / select / back / page; couch sends them to `ui_sound` (`src-tauri/src/ui_sound.rs`,
  synthesized tones through SDL3 `pcm_out`: no webview autoplay rule, same on every OS; the
  device opens on the first cue and closes after 20 s idle). The idea comes from ZerkSense5's
  `HubSounds`; the tones are our own.
- This device's battery next to the clock: `system_battery` (`sys_battery.rs`: Windows
  `GetSystemPowerStatus`, Linux `/sys/class/power_supply`, macOS `pmset -g batt`), polled every
  60 s; hidden on a machine without one.
- A game tile opens the game's page (`CouchGamePage`): last played, play time, Play, star,
  the device's games, remove from "Continue playing". Play time = the game-mode session's
  length, added when its tab goes away (`sessions.svelte.ts` `#playStarts` →
  `couchStore.addPlayTime`). Stars live in `couchStore` (`pulsar.couch.fav.v1`) and show as a
  "Favorites" row on Home.
- Library search: the search pill opens `CouchKeyboard` (pad on-screen keyboard, X / Square
  deletes) in a `CouchSheet`; results match every word of this computer's game
  titles, case and accents ignored. B clears the search.
- Quick menu → Power: sleep / restart / shut down THIS machine, armed by the first press and
  run by a second one within 4 s. `system_power` (`sys_power.rs`): Windows `SetSuspendState` /
  `shutdown.exe`, Linux `systemctl suspend|reboot|poweroff` (logind, no root on a local seat),
  macOS `pmset sleepnow` / System Events (may ask once for the Automation permission).
- Split screen with couch on: an empty game pane is `CouchPane` (pane number, "Continue
  playing" = one press into this pane, devices → games / screens / windows from memory while
  `listRemoteSources` refreshes); `PaneGameConnect` stays for couch off. The device list is
  shared with the shell (`Couch/devices.ts`). `+page.svelte` owns `:root[data-couch]` (set
  while couch is on, not only on the couch home) so split bar, pane frame and modals keep the
  couch look.
- Couch button hints follow the input in use (`lib/inputSource.svelte.ts`, set by
  `GamepadNav`): keyboard → Enter / Esc / Q / E (Q / E and Page Up / Down are the keyboard's
  LB / RB), a pad → Xbox letters or PlayStation symbols. No pad connected = keyboard.
- Couch top bar: a sound button → output sheet (`ui.speakerDevice`, '' = system default;
  Pulsar's own output pick, NOT the OS default device), then two nav-focusable indicators
  (`Couch/CouchLink.svelte`, a panel on hover / pad focus; shared polling in
  `linkStats.svelte.ts`):
  - network: kind + details from `network_detail` (`net_detail.rs`: adapter, USB, link speed;
    Wi-Fi generation 4-7 / 6E, band, channel, signal, rate — Windows WLAN API, Linux `iw`,
    macOS `system_profiler`), a ROUTER round-trip graph (`gateway_ping`: Windows
    `IcmpSendEcho`, else `ping -c 1`) with now / avg / jitter / loss, and ALL Pulsar traffic;
  - relay: dot + last round trip; panel = relay address, heartbeat RTT graph, now / avg /
    jitter / answers, and only the RELAYED traffic.
  Both panels: download | upload side by side (rate now, total since start).
  Data comes from `relay_link` (`relay_stats.rs`) ← pulsar-core `Node::relay_stats` (heartbeat →
  `HeartbeatAck` timing; a measuring heartbeat a second while a panel is open, `probe_relay`)
  and `connection::traffic()` (byte counters on the node sockets: all / to-from the relay).
- `CouchSplash.svelte`: the couch's start animation each time couch comes on (after the boot
  splash at launch), with the synthesized start sound (`ui_sound` `startup`); any key / click /
  pad button skips it.
- Couch feedback (`Couch/feedback.ts`, set as the cue of every couch `GamepadNav`): interface
  sounds (`ui.couchSounds`), start sound (`ui.couchStartSound`), their volume
  (`ui.couchSoundVolume`), and a short vibration on the pad last used (`ui.couchRumble` →
  `nav_rumble` → `SdlPads::nav_pulse`, still scaled by that pad's own vibration level; only
  when the last input was a pad). All in Settings → General → Controller. Mouse / touch clicks
  on couch screens (`data-couchui`) sound too (`installClickCues`; `data-cue="back"` = the back
  sound), and a sheet closed by its scrim plays the back sound.
- Pad routes (`gamepadNav` `#route`): `data-navup` / `-down` / `-left` / `-right` = selectors
  (`|` fallbacks) on an item (always) or an ancestor (only when nothing inside it lies that way).
  Settings: rail Up → the couch's current tab, rail Right / search Down → the card, card Up →
  search, card Left → the open category. Scrolling lists glide and keep the focused row out of
  the outer fifth of the box.
- Sound sheet: "System default" shows the OS default device's name (`default_speaker`, SDL's
  default-playback id resolved to the physical device).
- Split set-up boxes: "Choose host" head, then "Assign devices" rows — controller, keyboard,
  mouse (per device via `list_input_devices` / `input_device_kinds` on all three OSes; an empty
  list — macOS without Input Monitoring — shows "follows the selected screen"), microphone (`set_play_mic` + `mic_start` / `mic_stop`: one screen per mic,
  `mic_capture` records the play's own pick), sound (`set_play_speaker`).
- Couch menu (2026-12-08, all untested on real hardware):
  - **Quick settings** (`Couch/CouchQuick.svelte`; `qs_display.rs`, `qs_system.rs`): brightness
    (Windows WMI / DDC-CI, Linux backlight / ddcutil, macOS only with the `brightness` CLI),
    resolution + refresh (a change reverts after 15 s unless "Keep" — a mode the TV can't show
    must not strand a pad-only user), HDR (Windows; KDE), Wi-Fi switch / join (password on the
    on-screen keyboard with Shift + symbols; Windows WLAN API, Linux nmcli, macOS networksetup),
    power mode (Windows 11 power-mode overlay / plans, powerprofilesctl, macOS read-only).
  - **Bluetooth** (`Couch/CouchBluetooth.svelte`, `bt_pair.rs`): scan, pair (no PIN dialog),
    forget, radio on. Windows WinRT, Linux bluetoothctl, macOS only with `blueutil` (else it
    opens the system settings).
  - **Screenshot / last 30 s** while a session runs (`replay.rs`): the client taps the video RTP
    in `play/hold.rs`, depacketizes (H.264 / HEVC / AV1), keeps a ring from a keyframe and
    writes it to `Videos/Pulsar` (MP4, video only, own writer `mp4mux.rs`) / decodes the last
    frame to `Pictures/Pulsar` (PNG, `video_still.rs`: the OS decoder); an ffmpeg on PATH is the
    fallback for what those cannot do. "Instant replay" (Settings → General,
    off by default) keeps 30 s and asks the host for a keyframe after 10 s without one.
- Couch game page: **Stream settings** = that game's own resolution / fps / bitrate
  (`ui.gameStream`, `gameStreamKey(host, gameId)`, used by `savedStreamPicks` on connect) and
  **Wake** for an offline host that sent wake details.
- Wake-on-LAN for PC hosts (`wol.rs`): an approved session gets `DataMsg::WakeInfo { mac,
  credential: 0, port: 9 }` (the host's default-route MAC); the client keeps it in
  `wake_store.rs` and sends the magic packet (broadcast + last LAN IP + its /24 broadcast)
  before connecting, like a PS5's DDP wake. Needs Wake on Magic Packet in firmware/driver.
- A search box's input (Settings) puts the nav ring on the whole `.search` box (`app.css`).
- Couch split, choosing a host: an empty screen shows only "Screen N is empty" + **Choose host**
  (`CouchPane` `onChoose`), never its own device list. That button and the set-up box's
  "Choose host" open the couch home in pick mode (`CouchShell` `pickFor`): Home / Library /
  Devices only, no menu / split / settings, a "Choose a host for screen N" bar with Cancel,
  Back at the top cancels. The pick connects into that screen and returns to the set-up.
- Couch split set-up (`Couch/SplitSetup.svelte`, PS5-style): one box per screen in the
  layout's shape: its host ("Choose host"), an "Assign devices" button, and under it ONLY the
  devices that screen has (no shared "not assigned" area). The button opens that screen's
  picker: per kind every device, A = give / take away (a number badge = on that screen now,
  A moves it here), "Sound off", Done / Back. Each device has a "Test": a pad vibrates (`test_controller_rumble`), an
  output plays a chime (`test_speaker`, `device_test.rs`), a microphone opens a level meter
  (`mic_meter` → `mic-level`), a keyboard / mouse opens a "press a key / move it" probe that
  lights up on THAT device's input and names any other device that sent some
  (`input_identify` → `input-activity`; the probe eats keys except Escape). Picks are per screen
  (`splitPicks.svelte.ts` `paneDevs`), work before the screen has a host, and apply when its
  session goes live (`applyPane`, from the page); a live screen's backend routing (a pad joined
  by A) wins on read-back. In the picker LB / RB move the focused device to the previous / next
  screen; a device on no screen follows the selected screen. Controllers → `set_controller_lock`, keyboards / mice → `set_kbm_lock` (per device
  everywhere, see "Per-device keyboard / mouse" below), sound → the new
  `set_play_speaker` (a play's own output or `-` = off; `audio_devices::PLAY_SPEAKER`, read by
  `native_audio::want_output(play_id)` and `emit`). Opens after a layout is picked and from the
  split bar / chrome controllers button; replaces `InputAssign` while couch is on.
- **Per-device keyboard / mouse** (split only; 2026-12-08, Windows / macOS untested on hardware):
  `set_kbm_lock(key, play)` locks a device key to a pane; while the screen is split
  (`split_pane_count > 1`) a locked device's input goes to its owner's `input_tx`, an unlocked
  one to the focused session as before; with no lock nothing changes. Keys are readable names
  (`kbdhook/devkeys.rs`: one key per physical device and kind, duplicates " (2)", a name both
  kinds share gets " (keyboard)" / " (mouse)"). Locks drop with the session
  (`clear_session_locks`); every release edge flushes held keys / buttons per pane.
  - Linux: evdev grab, key = kernel device name (`linux.rs kbm_route`).
  - Windows (`kbdhook/win_devices.rs`, `imp.rs` "Per-device routing"): list from Raw Input
    (`GetRawInputDeviceList`), named by HID product string / devnode, grouped by container id
    (a laptop's own devices = "Built-in keyboard" / "Built-in touchpad / mouse"), Remote
    Desktop / software devices left out, re-listed on plug / unplug. `refresh_kbm_routing`
    (engage sync loop, 100 ms) turns routing on. Interception: device index → key through
    `interception_get_hardware_id`. LL hooks: Windows calls them BEFORE Raw Input and a key a
    hook swallows never reaches Raw Input (mouse input does), so while routing the app's and
    the renderer's keyboard hooks (`kbroute 1` stdin line) let ordinary keys through, Raw Input
    forwards them by device and the engaged renderer drops them locally; Win / Alt+Tab /
    Alt+Esc / Alt+F4 / Alt+Space / Ctrl+Esc stay swallowed and go with the keyboard Raw Input
    saw last. The mouse hook swallows everything and Raw Input sends each mouse as RELATIVE
    motion + buttons + wheel (also the unlocked ones while routing). Combos (Ctrl+Shift+M/Q/F11,
    Ctrl+Alt+Z, 3×RightCtrl) work from any keyboard.
  - macOS (`pulsar-macinput/src/hid.rs`, `kbdhook/mac.rs`): IOHIDManager lists keyboards /
    mice (needs Input Monitoring; asked when the list is first read) and, while routing and
    engaged, forwards each device's HID values (relative raw counts for mice) to its owner;
    the event tap keeps swallowing locally and firing the combos, its own forwarding is
    dropped. Gaps: the free cursor's local pointer still moves in remote mode; keys the tap
    leaves local (Fn, volume) still reach the host as HID values.
- Connect by ID on the couch is a page (`Couch/CouchConnect.svelte`: title + ID box left,
  keypad right), not `ConnectModal` — from Home, the Devices tab (`CouchDevices onConnectNew`)
  and inside a split `CouchPane`. Classic game mode keeps the pop-up.
- Turn off controller: couch pad panel (per pad) and quick menu (all). `pad_power.rs`: a
  Bluetooth pad with a known address (SDL serial = MAC on DS4 / DualSense) → Windows
  `IOCTL_BTH_DISCONNECT_DEVICE`, Linux `bluetoothctl disconnect`, macOS IOBluetooth
  `closeConnection`; a Windows XInput pad on a wireless adapter → `XInputPowerOffController`
  (xinput1_4 ordinal 103). Wired pads: no action (`can_power_off` false). Android can't.
- WebKit (WebKitGTK on Linux / the Pi, WKWebView on macOS): `app.css` makes buttons and inputs
  inherit the app font; without it WebKit drew them in the system control font.

## CLI / headless start (kiosk / appliance — esp. Orange Pi)

`pulsar --connect <id|ip> [--connect-pw <pw>] [--mode game] [--app <name>] [--nofullscreen] [--kiosk]`
auto-connects on launch (splash, no home screen; `AppState.auto_connect`). Without
`--kiosk` (a desktop shortcut) Pulsar goes back to the tray when that session ends (with
"Run in system tray" off it quits, unless someone is connected to this PC; without a usable
tray it stays). `--kiosk` (the Orange Pi player's `pulsar-kiosk.sh`) stays on the home screen. Game mode's target app
defaults to **"Desktop"** — *always present, NOT deletable* (every host exposes a
"Desktop" entry). `pulsar --relay --session-rate 10mbit …` runs the app as a
relay (`relay_mode.rs`, same `pulsar_relay::Limits` flags as the relay repo).

## Second launch (Pulsar already runs for this user)

One Pulsar per user and session. A second process never becomes a second app: it hands its
request to the running one and exits (`src-tauri/src/instance.rs`; transport `instance_win.rs`
= pipe `\\.\pipe\pulsar-launch-<session>-<SID>`, `instance_unix.rs` = per-uid socket; both
check the other end is this user / this exe before a password crosses).

| Launch | Running Pulsar does |
| --- | --- |
| Plain (double-click, Start menu, Dock) | shows its window (the splash while it still starts). Windows: tried BEFORE the UAC relaunch, so no prompt; macOS Dock click = `RunEvent::Reopen` |
| `--background` | nothing (it already runs) |
| `--connect …` | connects like a `--connect` start: new tab (an open session to that device is focused), keyboard engaged, fullscreen unless `--nofullscreen`. Window was hidden → back to the tray when the session ends. `--host-only` instance: refuses with `cli.hostOnly` |
| any, while `--headless-host` runs | message box (`launch.headlessRunning`), nothing opens |

A declined UAC prompt no longer leaves a second, non-elevated Pulsar: the single-instance
lock treats ACCESS_DENIED (an elevated owner) as "already running". macOS `open -a Pulsar --args …`
cannot pass arguments to a running app (LaunchServices); run the binary inside the bundle.

Windows per-user mode: the same account signed in to two sessions (Duo / Pulsar Seat) hosts
from one of them only (`user_host.rs`, exclusive `host.lock` in the data dir); the other stays
a client with `host.otherSession` on Home and takes over when the first quits.

## Host-only and headless host (CLI)

| Flag | What | Where |
| --- | --- | --- |
| `--host-only` | Normal GUI instance (window, tray, single-instance) whose UI only offers hosting: Home shows the SelfCard (ID, password, connected clients) only; the nav is Home + Settings; no connect form, recents, LAN devices, Devices, Games, game mode or split. `--connect` is ignored. Combines with `--background`. | `lib.rs` `HOST_ONLY` + `host_only` command; `+page.svelte` `hostOnly`, `Home.svelte` `hostOnly` |
| `--headless-host` | Host with no window, no tray, no webview (a Tauri app that creates none; `ui_start::set_headless` makes every popup/toast/cursor window a no-op). This user's config, identity, pairings (or shared mode with its lease). `headless::start` loop (retry 3 s → 12 s, stops on `needs_user`). Logs: the normal daily file + stdout (attaches to the parent console). Stops cleanly on `pulsar --headless-stop` (Windows, `Local\PulsarHeadlessHostStop` event), SIGINT/SIGTERM/SIGHUP on Linux/macOS (self-pipe handler; children keep default signal handling), and — **only when started from a console** (the release exe is GUI-subsystem and attaches to the parent console if there is one) — Ctrl+C / Ctrl+Break / console close / logoff / shutdown. Started by a supervisor, Task Scheduler or Explorer there is no console: logoff/shutdown then kill it without teardown, so a supervisor should call `--headless-stop` first. While attached, a Ctrl+C typed later in that shell (prompt already back) also stops it. Linux: still a (window-less) Tauri/GTK app, so it needs a display (`DISPLAY`/`WAYLAND_DISPLAY`); without one (plain systemd unit, ssh) it fails at start. Accepts no other flag. | `headless_host.rs` |
| `--headless-stop` | Signal this session's headless host to stop (exit 0; 1 = none running; 7 = one runs but this process may not signal it). The stop event grants this user `EVENT_MODIFY_STATE` with a Medium label, so a normal shell can stop a host started elevated by the same account. | `headless_host.rs` |
| `--split-seat <id> --data-dir <abs> --log <abs>` | One Pulsar Split seat host (Windows only), started by the Pulsar Split service as SYSTEM. Contract: pulsar-split `docs/agents/pulsar-host-backend.md`. | `headless_host.rs`, `seat/` |

All three headless flags are handled in `main.rs` before the elevation relaunch (no UAC
prompt — start `--headless-host` from an elevated shell to inject into elevated windows)
and before `run()`'s single-instance guard. Approval: with no window the Allow/Deny popup is
never shown — `--headless-host` admits only the password / one-time password, paired devices
and unattended access; a seat host asks the Pulsar Split operator over the pipe.

**Coexistence:** `--headless-host` takes `Local\PulsarSingletonMutex` like the GUI, so it
never runs next to a GUI instance of the same user/session (both would register the same
identity and fight over the relay ID). It exits with code 3 when a GUI runs — also when that
GUI is elevated (the default, `request_admin`) and the headless host is not: the mutex then
exists with a High label and opening it fails with access denied, which the headless path
(`acquire_single_instance_strict`) treats as "running" (the GUI's own guard still fails open
on errors). A GUI started while the headless host runs finds the mutex, signals the show
event nobody listens to, and exits — stop the headless host first. Gap: a non-elevated GUI
with `request_admin` off, started next to an **elevated** headless host, gets access denied
and fails open, so both run; keep them in the same elevation or stop the host first. A seat host takes neither that mutex nor shared mode,
so it coexists with the seat user's own Pulsar.

Exit codes (`headless_host.rs`): 0 ok, 2 bad argv, 3 already running (session / seat),
4 seat pipe could not be opened or its server is not the service, 5 seat pipe lost,
6 seat mutex could not be created (not SYSTEM), 7 `--headless-stop` refused (access denied).

### Split seat host (`--split-seat`)

- Argv is strict: exactly the three flags (any order), seat id = lowercase GUID, absolute
  paths; anything else (e.g. `--connect-pw`) → exit 2 without echoing values. All `PULSAR_*`
  env switches are removed from the process (`seat::strip_dev_env`).
- Takes `Global\PulsarSplit_Seat_<id>_PulsarHost` (DACL `D:P(A;;GA;;;SY)`, exit 3 if it
  exists); never `Local\PulsarSingletonMutex` / `Local\PulsarShowEvent`; shared mode bypassed
  (`lease::may_host` Ok, `util::data_dir` = `--data-dir`, never `%ProgramData%\Pulsar`).
- Logs to `--log` only (append, no stdout, no own rotation, `RUST_LOG` ignored).
- Opens `\\.\pipe\PulsarSplit\seat\<id>\pulsar-host` (retries 5 s), checks the server is
  `pulsar-seat-service.exe` (or the pre-merge `pulsar-split-service.exe`) as SYSTEM in session 0, then speaks protocol 1 (`seat/proto.rs`):
  `hello` (capabilities `approve`, `connect_password`, `otp`, `trust_store`), `secrets.load`
  (identity via `Identity::from_secret_bytes`, never `identity.key`; connect password and
  relay key in memory only), `config.apply` (→ `Config`, never saved; `display_name` is the
  announced name verbatim; `use_local_relay`/`unattended_access` forced off; `capture`
  dxgi/wgc → `PULSAR_CAPTURE`; after start, rebind keys come back in `restart_needed`),
  `status`, `auth.decide`, `auth.otp.get` / `.rotate`, `trust.list` / `.revoke` /
  `.revoke_all`, `relay.auth`, `server.shutdown` (teardown within `grace_ms`, then exit 0).
  The host binds/registers only after both `secrets.load` and `config.apply`.
- Events: `auth.request` / `auth.ended` (replace the popup, same cap 3 and budgets),
  `otp.changed`, `trust.changed`, `relay.state`, `relay.auth_required`, `relay.key_issued`
  (the key is never written to `config.json`).
- `not_supported`: `clients.list`, `clients.kick`, `clients.set_view_only`, `apps.set`,
  `app.launched`, `display.mode.result`, `pad.attach` / `.denied` / `.detach`, `log.level`;
  `config.apply` with `access: approve` or `capture: split_idd` is refused `not_supported`;
  `audio_endpoint_id`, `render_adapter_luid`, `codecs`, `max_clients` are ignored (logged).
- Off in seat mode: pad cleanup (`pad_cleanup::startup`), clipboard, file transfer and the
  remote file browser (SYSTEM would act in the seat user's session), the in-app relay, the
  local-mouse takeover hook and the remote-cursor overlay (never started headless).
- Broken pipe → exit 5 at once (it must not run uncontrolled).

## Input only while Pulsar is focused

While another app is focused, Pulsar acts on NO input (maintainer rule, 2026-11-11):

- **Controllers** (`src-tauri/src/focus_gate.rs`): the host gets a released pad — `GamepadSlot`
  (`play.rs` pad reader) sends the neutral state, the DualSense passthrough
  (`ds5/client.rs`) sends `Ds5Input` with every control let go, both repeated by the keepalive
  until focus returns. The in-app pad UI (gaming menu nav bridge, session overlay nav, the
  overlay/quit combos, split "press A to join") ignores the pad, and after refocus a button
  still held from the other app doesn't fire. Host → pad output (rumble, triggers, haptics,
  speaker) keeps playing. "Focused" = our window tree: on Windows the foreground window's root
  is ours (the `pulsar-render` video is a cross-process `WS_CHILD`), on Linux the evdev
  capture's focus (Tauri map or standalone render window), always true for a kiosk
  `--connect` launch (Orange Pi). Settings → Genel → "Arka planda kol girdisi" (default off)
  lets the pad keep driving the host (not the in-app UI) in the background.
- **Controller touchpad as mouse** (Settings → Genel → Oyun kolu → "Dokunmatik yüzey fare olarak",
  `ui.touchpadAsMouse`, default on, read at connect): a DS4 / DualSense touchpad drives the
  host pointer with the shared gestures of `pulsar_core::input::touchpad_mouse` — one finger
  = relative pointer, two fingers = scroll (natural direction), pad press = left click,
  two-finger press = right click. Readers per OS: **Linux** the pad's evdev touchpad node
  (`pulsar_core::input::touchpad_linux`, both MT slots; gate = `kbdhook::input_active`);
  **Windows + macOS** `src-tauri/src/touchpad_mouse.rs`, fed by `controllers.rs`
  (`PadView::touch`: SDL3 `SDL_GetGamepadTouchpadFinger` + the TOUCHPAD button, or the
  DualSense passthrough's raw report while it owns the pad); gate = Pulsar focused and the
  session menu closed (background input does NOT extend to the mouse); a disabled pad is
  ignored. **Routing** = the gamepad forward gate's rule (`focus_gate::PadRouting` →
  `pulsar_core::input::pad_route::pad_routes_to`, unit-tested in core): several tabs → only
  the focused tab's host; split screen → the pad's lock owner, else the focused pane, and no
  pane while "press to join" waits. Linux applies the same rule with "unlocked" (its evdev
  node is not tied to an SDL pad uuid, so a split-pane lock is not seen there).
  **The pad click reaches the host twice, on every OS** (maintainer decision pending, not a
  regression): as the mouse click, and in the forwarded pad state (`button::TOUCHPAD`, the
  touchpad button of the host's virtual pad) / the DualSense
  passthrough report; the touch contacts also reach the host's virtual DualSense through
  the passthrough. A game that reacts to the touchpad button gets it while the pointer
  clicks. Linux readers mark a new MT tracking id as a new contact (re-seed, no jump when a
  slot swaps fingers inside one frame); SDL and the raw DualSense report carry no contact
  id here, so that rare swap can still jump once on Windows / macOS. SDL contacts are
  scaled back with SDL's own divisors (920 DS4 / 1070 DS5) so motion matches the raw
  paths. **Untested on hardware on all three OSes**
  (macOS: SDL may serve the pad through its GameController/MFi driver instead of HIDAPI —
  that driver also reports the touchpad, unverified).
- **Keyboard/mouse capture**: automatic engages (CLI `--connect` kiosk start, game mode's
  connect-time engage — `kbd_engage { auto: true }`) only happen while Pulsar is focused;
  otherwise they wait and engage when Pulsar gets the focus (Windows `PENDING_ENGAGE` in
  `kbdhook/imp.rs`; Linux's evdev grab is held only while focused anyway; macOS
  `PENDING_ENGAGE` in the `pulsar-macinput` engine). On Windows and macOS a kiosk session
  releases on focus loss too and re-engages on its own when focus returns.

## macOS input capture (CGEventTap) - 2026-11-14, untested on macOS hardware

`src-tauri/src/kbdhook/mac.rs` (Tauri glue) + `crates/pulsar-macinput` (everything else; its
own crate so it type-checks with `cargo check --target aarch64-apple-darwin -p
pulsar-macinput` from a non-Mac, and its engine is unit-tested on every OS with `cargo test -p
pulsar-macinput`). Same surface and rules as the Windows hook (`imp.rs`):

- **Tap**: `CGEventTapCreate(kCGSessionEventTap, kCGHeadInsertEventTap, ...)` on its own
  CFRunLoop thread, created at the first arm and kept (enabled/disabled with the arm). A tap
  macOS disables (callback timeout, secure input) is re-enabled from the callback. A 100 ms
  run-loop timer reads the window list (`CGWindowListCopyWindowInfo`: bounds, owner pid,
  layer, number; no screen-recording permission needed) and the frontmost app.
- **Engaged**: every key is swallowed and forwarded (Cmd+Tab, Cmd+Space, Cmd+Q, Ctrl+arrows
  reach the host). Key map: `keymap.rs` (`kVK_*` to evdev, positional like Windows; Cmd = Meta,
  Option = Alt, Right Option = AltGr on a Windows host). Modifiers come from `FlagsChanged`
  (device bits tell left/right apart). Caps Lock is forwarded as a tap per toggle (the local
  caps state toggles too: the HID system does that before any tap). Fn stays local. A key-up
  whose down acted locally (pressed before engaging) also reaches the local app.
- **Combos**, engaged or merely frontmost: Ctrl+Shift+M (menu, kept-chord rule), Ctrl+Shift+Q
  (end), Ctrl+Shift+F11 or Cmd+Shift+F11 (fullscreen, as on the webview path). Engaged only:
  Ctrl+Alt(Option)+Z and 3xRightCtrl let go. Never while another app is frontmost.
- **Mouse**: relative in game mode and while the host holds a pointer lock. The cursor is
  frozen (`CGAssociateMouseAndMouseCursorPosition(false)`, plus a warp back to the anchor if
  it moves anyway), `kCGMouseEventDeltaX/Y` times the sensitivity are sent, the move is dropped.
  Remote mode: absolute, normalized to the video rect, the move passes locally; an overshoot
  is re-located and `CGWarpMouseCursorPosition`ed to the edge (the confine), re-checked every
  100 ms (window moves). Free cursor ("Serbest imlec"): no confine, leaving the video
  releases, hovering it engages, same rules as Windows. Buttons 0-4 are forwarded
  (3 = back, 4 = forward; see "Keys and mouse buttons on the wire"); higher ones are swallowed. Wheel: point deltas (trackpad)
  or lines x 100 (notched wheel), browser-pixel units like every other client. macOS's
  "natural scrolling" setting is already applied to those deltas and is **kept on purpose**:
  the remote content moves the way the Mac's own content does for this user (the webview
  fallback forwards browser wheel deltas, which carry it too). A Windows/Linux client has no
  such setting, so its deltas are the device's. A click on another app's window releases and
  acts locally.
- **Keys**: positional (`kVK_*` -> evdev). ISO keyboards (`KBGetLayoutType(LMGetKbdType())`,
  read per arm): the § and ` key codes macOS swaps are swapped back, like Chromium/SDL do.
  The volume keys (`kVK_VolumeUp/Down/Mute`) and Fn stay local.
- **Video rect**: the renderer child's window (the one under the cursor, else the largest),
  narrowed by the renderer's `vidsink-vrect` fractions when it reports them. Without a
  renderer window of ours on screen: the session area of the Pulsar window
  (`native_view_rect` -> `set_view`, by Quartz window number so it follows moves).
- **Click-to-engage**: a left click inside the video rect on the video's own window (not a
  Pulsar dialog over it) engages from the tap. The click still acts locally (activates the
  window) and never reaches the host; the host pointer starts at the click. The webview
  `kbd_engage` paths land on the same engage.
- **Focus**: Tauri `Focused(false)` releases only if the frontmost app
  (`NSWorkspace.frontmostApplication`) is neither Pulsar nor a renderer child (a child =
  `proc_pidinfo` parent pid is ours). The 100 ms poll releases when another app becomes
  frontmost (600 ms grace after an engage: activation is asynchronous). `focus_gate`
  (controllers) uses the same answer on macOS.
- **Accessibility permission** (`AXIsProcessTrusted`): without it `CGEventTapCreate` fails, so
  `enable` arms nothing and the session keeps the webview canvas path exactly as before (OS
  shortcuts stay local). `kbd_os_capture` answers `tap_ready()` (trusted **and** the tap really
  created), not trust alone: a stale grant on a rebuilt unsigned binary reports trusted while
  the creation fails; `enable` then emits `kbd-released` and the canvas path stays in charge.
  The tap thread is started once (IDLE -> STARTING -> RUNNING, set by the thread itself); a
  start slower than the 3 s wait is waited for again on the next arm, never doubled, and a tap
  that comes up late stays inert (`TAP_OK`) until the next arm. The first arm per run calls `AXIsProcessTrustedWithOptions` (macOS's
  own prompt) and shows a Pulsar toast (`toast.kbd-perm`, click -> System Settings -> Privacy &
  Security -> Accessibility). `kbd_os_capture` tells the UI which path owns control;
  `Session.svelte` asks again on window focus and hands control from the canvas to the tap
  when the permission was just granted (`SessionInput` `osCapture` keeps the canvas path out
  of the tap's way). TCC binds the grant to the signed app identity: an unsigned dev build may
  have to be re-granted after a rebuild.
- **Touchpad gestures** (3 / 4 fingers): the tap swallows the Dock swipe while engaged and
  forwards it as `InputEvent::Gesture` — per-platform table in status.md "Touchpad gestures".
- **Not done on macOS**: WYSIWYG `Char` typing through the local layout (Linux has xkb; the
  Windows hook is positional too), touchpad pinch -> `InputEvent::Pinch` (separate task),
  media keys (`NX_SYSDEFINED`; no host injector maps media keys and the Windows client leaves
  them local as well).
- **Needs a Mac to verify**: that the session tap really suppresses Cmd+Tab / Cmd+Space /
  Mission Control on current macOS; association + warp with the video panel in front; Caps
  Lock; the window-list geometry with Retina and several displays; that the `src-tauri` side
  compiles (`pulsar-tauri` cannot be type-checked for macOS from Windows).


## Keys and mouse buttons on the wire (2026-11-15, untested on hardware)

- **Game mode = positional keys only, on every client.** The Windows hook / Interception and
  the macOS tap only ever send `Key`; the webview and the Linux evdev grab send a printable key
  as `Char` (the client's own layout, WYSIWYG) in REMOTE mode only (`SESSION_REMOTE`). Games
  read DirectInput / RawInput / scancodes, which never see a Unicode insert, so a `Char` WASD
  or digit never moved and could not be held.
- **Key tables are symmetric.** pulsar-core `input::keytables::CLIENT_KEYS` lists every evdev
  code a client may send (ISO `<>|` 86, JIS Ro / Yen / Henkan / Muhenkan / Kana, Lang1/2,
  Print Screen 99, Pause 119, keypad = and comma, F13-F24). Tests check the Windows host table,
  the macOS host table (`keytables::mac_vk`, ISO section/grave swap from `KBGetLayoutType`),
  the Windows client VK + Interception tables (`kbdhook/imp/keymap.rs`) and the webview
  `keymap.ts` against it (the webview has no code for the JIS keypad comma 95: it arrives as
  `NumpadComma` = 121). The Windows LL hook maps by VK, then by scancode + LLKHF_EXTENDED
  (Numpad Enter 96, JIS Yen 124 / Ro 89, and VKs without a US meaning: VK_OEM_8 = TR-Q `*?\`,
  VK_CLEAR = Numpad 5, Ctrl+Break); engaged, a key neither maps is swallowed instead of acting
  locally, except the volume / media / browser keys (stay local). Pause via Interception is its
  E1 1D 45 pair; Korean Hangul / Hanja (make-only 0xF2 / 0xF1) never reach Interception.
- **Side-button releases are paired.** The webview releases back / forward on blur / stop only
  when it pressed them, and every host drops a side-button up it never pressed (a stray
  WM_XBUTTONUP is a browser Back / Forward on Windows).
- **`Char` on a Linux host** is typed with the HOST layout's key and level
  (pulsar-core `input/host_keymap_linux.rs`: the compositor's `wl_keyboard` keymap on
  Wayland, `_XKB_RULES_NAMES` on X11, else `XKB_DEFAULT_*` / `00-keyboard.conf` /
  `/etc/default/keyboard`). Not on the layout: X11 borrows a free keycode (as `xdotool type`);
  GNOME / IBus get Ctrl+Shift+U + hex + Space; other Wayland desktops drop it (logged once).
  Limits: first layout group only; host Caps Lock tracked only for keys Pulsar injected.
- **Mouse side buttons**: `PointerButton` 3 = back (X1), 4 = forward (X2), from every client
  (webview, Windows LL hook + Interception, Linux `BTN_SIDE`/`BTN_EXTRA`/`BTN_BACK`/
  `BTN_FORWARD`, macOS other-button 3/4). Hosts advertise `FEAT_MOUSE_X` (Windows XBUTTON,
  Linux uinput, macOS other-mouse 3/4, and the per-window injectors); `play/hold.rs` drops 3/4
  for hosts without it, because older hosts turned an unknown button into a LEFT click. Every
  host now ignores ids it does not know. The Windows secure-desktop helper (pulsar-sysagent) and
  the Android host ignore the side buttons.

## Mouse motion batching + hi-res scroll (all desktop clients / hosts, 2026-11-15, untested on hardware)

- **Wire scroll unit** (`InputEvent::Scroll`): browser wheel px, 100 per notch, +y down, +x
  right, fractions kept. Clients: Windows LL hook `WM_MOUSE(H)WHEEL` raw×100/120; Interception
  `rolling`×100/120 on the WHEEL (0x400) **and** HWHEEL (0x800) bit (it used to send raw 120s =
  1.2× too far, and dropped the horizontal wheel); Linux evdev `REL_(H)WHEEL_HI_RES`×100/120 on a
  device that has the axis (its legacy notch is then ignored), else `REL_(H)WHEEL`×100, one
  `Scroll` per evdev batch; macOS tap point deltas / lines×100; webview `WheelEvent` px.
- **Hosts** (pulsar-core `input::wheel`): Windows `mouseData` in 1/120 notch for a desktop
  session (desktop injector + the system agent), but **whole notches ×120 in a game session or
  while the client's last pointer motion was relative** (`host.rs` sets
  `HostInput::set_whole_notch_wheel` per scroll event): many games read Raw Input /
  `WM_MOUSEWHEEL` and do `delta / 120` as an integer, so a hi-res 1/8-notch step is a dead
  wheel there (why mouse drivers keep hi-res off by default on Windows). Linux
  `REL_WHEEL_HI_RES` + the legacy notch at the halfway point (like the kernel), macOS one scale
  (LINE events; finer deltas carry fractional lines in the fixed-point fields). Whole notches
  always: the Windows per-window injector (a launched game), X11 per-window (core button 4-7
  events) and same-host co-op raw-input injection (`coop.rs`). The **Android host** (mobile
  repo) turns each scroll call into one swipe, so it accumulates to whole 100 px notches first.
- **Motion batching** (`play/hold.rs`, pulsar-core `input::coalesce`): pointer-relative /
  absolute / scroll per kind through a 2-deep token bucket refilled every 0.8 ms — a 1 kHz mouse
  with jitter is never held, a sustained >1.25 kHz stream is merged (deltas add) and the tail
  sent when the next token is due; a button / key flushes first. The input arm drains what is
  already queued (≤ 64) and sends it merged but unheld (`push_backlog`): it is late already.
  The client holds the 1 ms Windows timer (`timer_res`) while a session runs so the tail is not
  late. The Windows hook and macOS tap forwarders (`util::input_forwarder_loop`) merge motion on
  a full session channel instead of dropping it; Interception motion goes through the same
  ordered forwarder as its buttons now. The Linux evdev reader stays non-blocking (it holds the
  grab): a batch's motion / scroll refused by a full channel is kept (`MotionCarry`) and added
  to the next batch for that channel; edges keep the plain `try_send`.

## Ctrl+Shift+M toggles the Pulsar menu — the second press has to arrive too

Opening the menu releases control, so the press that closes it comes in on the *disengaged*
key path. Every path must read it (2026-11-14: it opened and never closed):

- **Linux** — the evdev thread checks the chord before its suspend gate, on the live kernel
  key state (`chord_mods`).
- **Windows** (`kbdhook/imp.rs` `handle_key`) — fed by the LL hook, the renderer's hook
  (`hkey`) and, where the LL hook is never called while Pulsar is focused, the webview relay
  in `Session.svelte` (`kbd_web_key`). The relay runs while the menu is open as well, and it
  always passes the modifiers (also from an input field), so their up-strokes are seen.
- **Kept chord** — the release flush clears the modifier booleans (a missed up-stroke must not
  let a bare key fire a combo), but after this combo Ctrl+Shift are still physically down and
  the OS doesn't know (their down-strokes were swallowed while engaged; the webview gets the
  next M as a bare "m"). `keep_chord` keeps them as held until their next real edge, a focus
  loss or `CHORD_KEEP` (5 s); the `overlay-toggle` event carries `true` so the relay treats
  the bare M / Q / F11 as the combo for the same time.
- **macOS** (`pulsar-macinput` engine `handle_key`, a port of the Windows one incl. the kept
  chord), fed by the event tap, which sees the real modifier edges while disengaged too.
- **Webview key path** (macOS without Accessibility, phone hosts, the Windows fallback) — `SessionInput.onKey` only
  reads combos while controlling, so `SessionUi` (the Escape handler) reads Ctrl+Shift+M
  itself while the overlay is open.

Two sources may report one press (Linux evdev + the webview): both end in
`SessionUi.toggleOverlay`, whose 250 ms debounce keeps one.

**Closing by the toggle takes control again** (2026-11-14): the combo opened the menu out of
the session and closes it back into it — `SessionUi` calls `takeControl` (Session.svelte: the
OS capture on Windows native / macOS with Accessibility / game mode, the canvas path otherwise) once the close is
applied. So does a click on the video beside the menu (`ov control`, client-video.md).
Escape, the menu's own close and B on the pad leave control released (click-to-control). Tests: `ui.svelte.test.ts`,
`kbdhook::imp::chord_tests`.

## Sleep ends the viewed sessions, wake-up connects them again (2026-11-14)

A connected session keeps the CLIENT machine awake — its audio stream alone holds Windows
out of Modern Standby — and keeps the host encoding (a laptop left connected streamed into a
dark screen all night). So when the machine that VIEWS goes into a sleep-like state, its
sessions end, and they come back by themselves afterwards:

- **Sleep-like** = the system suspends, its display turns off (on a Modern Standby machine
  that is its sleep; no suspend event comes while audio plays), or the session locks (unlock =
  wake). An automatic resume with the display still off does not count as awake.
- `src-tauri/src/power_watch.rs` (Windows: `PowerRegisterSuspendResumeNotification` +
  `PowerSettingRegisterNotification(GUID_CONSOLE_DISPLAY_STATE)`, callbacks, no window, plus
  the WTS session lock state polled every 2 s; macOS: NSWorkspace sleep / screens-sleep and the
  `com.apple.screenIsLocked` / `screenIsUnlocked` distributed notifications) emits
  `system-sleep`, then stops every play itself — the webview may be throttled with the
  display off, so the UI is not trusted to do it — and emits `system-wake` on the way back.
- `SessionManager.systemSleep` remembers each remote session (target, mode, game, monitor,
  tab name) and ends it; `systemWake` connects them again in rounds (`RESUME_DELAYS_MS`:
  the network returns after the screen), stops if the machine sleeps again, and gives up after
  the last round (the error shows on Home like any failed connect). A local host-game tab is
  not a viewed session and stays. A reconnect goes through the host's normal access rules
  (password / approval prompt again where the host asks for one). Split panes come back as
  tabs.
- The HOST's own sleep is not handled here (its clients see it go silent).
- **Keep-awake** (`src-tauri/src/keep_awake.rs`, one refcounted OS request per process): the
  host holds display + system awake from a session's first stream request to its end on every
  capture path; the client holds it while a session is viewed, Pulsar is the focused app (or
  "Arka planda kol girdisi" is on), the session is not locked, and until a set time after its
  last real input (Settings → Genel → "Ekranı uyanık tut": 30 min default / 2 h / always / off;
  `PULSAR_CLIENT_AWAKE_MIN` overrides it, 0 = off; pads count only on a button / trigger change,
  a real stick move or a DualSense touchpad touch / move — their 1 Hz keepalive and a
  DualSense's sensor stream do not). So a pad-only session no longer hits the display timeout,
  a watch-only one does only after that time without input (30 min by default), and a
  forgotten one still does. The hold also holds back the screen saver and an idle screen LOCK
  (e.g. a 5 min policy lock): pick "Kapalı" where the machine must lock on time. Only idle
  sleep is held: lid / power button / lock still end the sessions as above — on Windows and
  macOS the lock is watched directly, because both keep the lock screen lit while a display
  request is held (no display-off edge would come). The ANDROID client has no equivalent yet:
  it keeps `FLAG_KEEP_SCREEN_ON` for the whole stream and does not end it on screen-off, so a
  phone left connected keeps the host awake (pulsar-mobile `docs/agents/layout.md`).
  Windows `PowerCreateRequest` + `PowerSetRequest(Display, System)`; macOS `IOPMAssertion`
  `PreventUserIdleDisplaySleep`; Linux `org.freedesktop.ScreenSaver.Inhibit` (GNOME Session idle
  inhibitor as fallback), `org.freedesktop.PowerManagement.Inhibit`, a logind `idle` block lock
  and `XResetScreenSaver` every 20 s on X11 — bare wlroots compositors only have the Wayland
  idle-inhibit protocol (needs a surface of ours): not covered there.
- **Linux** (`power_watch/linux.rs`, plain threads with blocking zbus / Xlib connections;
  untested on Linux hardware): logind `PrepareForSleep` on the system bus, with a logind
  *delay* inhibitor held while awake so the suspend waits (≤ 3 s of our own, capped by
  `InhibitDelayMaxSec`) until the sessions are stopped; "display off" = the desktop screen
  saver / lock screen `ActiveChanged(true)` (`org.freedesktop.ScreenSaver`: KDE, Xfce,
  Cinnamon, MATE, LXQt; `org.gnome.ScreenSaver`: GNOME) or, in an X11 session, the X server's
  DPMS level ≠ On (polled every 2 s). Locking the screen therefore also ends the sessions.
  Because the evdev grab hides local input from the desktop's idle timer, every forwarded
  event (`kbdhook/linux.rs` `fwd` → `power_watch::note_input`) is reported as user activity
  at most every 20 s: `XResetScreenSaver` on X11, `org.freedesktop.ScreenSaver.SimulateUserActivity`,
  and on GNOME (no such call) an `org.gnome.SessionManager` idle inhibitor held until 60 s
  after the last input. **Not possible:** on Wayland compositors with neither screen-saver
  service (bare wlroots: sway, Hyprland …) display-off is not detectable — there is no
  portable protocol to read the output power state; only the suspend is seen there.
- **macOS** (`power_watch/macos.rs`; untested on macOS hardware): NSWorkspace
  `willSleep` / `didWake` (suspend) and `screensDidSleep` / `screensDidWake` (display off)
  observers on the workspace notification center, delivered on the main thread's run loop
  (the app's own NSApplication loop — no extra thread). macOS gives no way to delay a sleep
  from willSleep for long, so the stops are fired and not awaited. `macos.rs` only uses objc2
  crates and was type-checked for aarch64-apple-darwin in a scratch crate (`pulsar-tauri` as a
  whole cannot be checked for macOS from Windows).
- Same events (`system-sleep` / `system-wake`) and the same stop logic on all three.

## Free cursor ("Serbest imleç", remote mode, all desktop platforms)

Parsec-style handover, issue #3. Settings → Görüntü + the session menu's Görüntü view
(`ui.pointerFree`, default OFF; `set_pointer_free` command; renderer `ptrfree 0|1` /
`ov set ptrfree on|off`). Only remote-mode sessions (`kbdhook::set_session_remote` from
`kbd_capture_start`); game mode always keeps the cursor clipped to the video.

- `kbdhook/imp.rs` `free_mode()`: setting on + remote session + no host pointer lock + the
  WH_MOUSE_LL mechanism (the Interception path sends relative deltas and freezes the local
  cursor, so it keeps the clip). `CONFINE` still holds the video rect (pointer
  normalization), but no `ClipCursor` is applied.
- Engaged + the pointer leaves the video (no button held) → the move passes through, nothing
  is forwarded, and `handle_hover` on hook_thread releases (`HOVER_LEAVE`). A drag that
  started inside keeps driving the remote, pinned to the edge, until the button is up.
- Disengaged + the pointer is over the video + Pulsar is the foreground app + no button
  down → engage, no click. Not while the session menu is open (`overlay_suspend`), not while
  the stream is stopped, and not after an explicit release (Ctrl+Alt+Z, 3×RightCtrl, the
  overlay combo): `HOVER_ARMED` waits until the pointer has left the video once.
- The renderer reports its overlay-open button (`vidsink-ovbtn`); over it the pointer counts
  as outside the video, so the button stays clickable.
- Handover edges skip the renderer tooltip (`kbdhook::hover_edge` in `render_hint`), except
  the first engage of a session.
- **macOS with the Accessibility permission**: the event tap does it (`pulsar-macinput`
  engine `free_mode` / `handle_hover`, same rules as Windows); the canvas path is off.
- **Linux / macOS without the permission (and phone hosts): the canvas path**, `Session/input.svelte.ts`
  (`pointerFree` input, off on Windows where the hook does it). No `confine_pointer`; a
  `pointerenter`/move over the canvas with no button, Pulsar focused (`document.hasFocus`) and
  nothing blocking (session menu open, stream stopped) → `startControl`; `pointerleave` with
  no button → `stopControl` (keyboard grab released too). A drag holds pointer capture, so
  the leave comes after the release. Explicit releases (Ctrl+Alt+Z, Ctrl+Shift+F11, the
  native `kbd-detach`) wait for a leave. The in-control hint shows only on the first hover
  engage (`quietHint`). Tests: `Session/input.svelte.test.ts`.
  - Linux: works where the video container is input pass-through (the default embedded
    renderer). The standalone render window (`--connect` kiosk) and the KMS-lease presenter
    take the pointer themselves, so there it stays click-to-engage.
  - macOS: the video is pulsar-render's panel, which passes the mouse to the Pulsar window
    under it (client-video.md "macOS renderer"). In the mpv fallback the video is mpv's own
    window, so there the handover covers the Pulsar window's canvas only.

## Host pointer marker (remote mode, issue #7)

While the person AT the host uses their own mouse (`host::takeover`, which holds remote
pointer input back for 1.2 s), the client marks the host's pointer and shows its own.

- **Host** (`host/handlers.rs` `spawn_host_pointer_watch`, remote sessions only): ~30 Hz
  `DataMsg::HostPointer { active: true, x, y }` while `takeover::active()`, one `active: false`
  when idle. Position = the pointer within the streamed monitor (Windows: GetCursorPos vs
  `display_rect`; Linux X11: XQueryPointer vs the captured monitor, `takeover::PointerPos`;
  macOS: the main display, `pulsar_core::input::local_pointer_macos::pointer_on_main_display`);
  `-1` = unknown (Wayland, a window capture, the pointer on another monitor).
- **Takeover detection per OS** (`host/takeover.rs`): Windows `WH_MOUSE_LL` minus
  `LLMHF_INJECTED`. Linux: evdev read of every `/dev/input` pointer except `Pulsar*` uinput
  devices (needs the `input` group) **plus**, on X11, an XInput2 raw-event listener (RawMotion /
  RawButton* on the root, no permission needed) that skips `Pulsar*` and `XTEST` slave devices
  (`is_synthetic_device`); its device-id cache is cleared on `XI_HierarchyChanged` (X reuses
  ids when our per-session uinput devices go away). Wayland without `/dev/input` access: **not
  done yet, but possible** — the ScreenCast portal offers `CursorMode::Metadata` (GNOME/KDE),
  whose PipeWire buffers carry the pointer position (`SPA_META_Cursor`); "pointer moved with no
  Pulsar injection in the last few ms" would give takeover detection and the marker x/y without
  the `input` group. It needs a capture path that reads PipeWire buffers itself (GStreamer's
  `pipewiresrc` drops the cursor meta) and the cursor drawn over the video another way (the
  client's cursor overlay), since Metadata mode removes it from the frames. Until then Wayland
  sends `-1/-1` and detects takeover only via evdev. macOS: listen-only `CGEventTap`
  (`pulsar_core::input::local_pointer_macos::watch_local_pointer`); every event Pulsar's
  injector posts carries `kCGEventSourceUserData = "PULS"` and is skipped (plus our own pid).
  Mouse-only listen taps need no TCC grant on 10.15+ (only keyboard taps need Input
  Monitoring); `request_listen_access` still asks once, and a failed tap is retried every 10 s
  so a later grant works without a restart; while it fails, remote input always applies. **Linux X11 and macOS untested on hardware.**
- **Host-side ghost** (`remote_cursor.rs`, the client's pointer while held back): Linux = GTK
  popup; Windows/macOS = transparent click-through webview. On macOS it is made a system-wide
  overlay (`pulsar_core::overlay_macos::make_overlay_window`: status-window level, joins every
  Space; showing over another app's full-screen Space is **unverified** — a plain NSWindow may
  not, and the fix would be an NSPanel with `NSWindowStyleMaskNonactivatingPanel`) and kept out of the avfoundation capture by
  `content_protected` (`NSWindowSharingNone`). Untested on macOS hardware; mixed-DPI monitor
  layouts may misplace it (Tauri physical coordinates).
- **Desktop client**: `play/hold.rs` → renderer `hostptr 1 x y` / `hostptr 0`, `hostname <name>`
  (from `PeerName`), `hostptrshow 0|1` (setting). `overlay.rs` `draw_host_pointer`: amber ring +
  "Host · name" label at the mapped point (Windows `video_point`, Linux `VIDEO_RECT`, macOS the
  whole viewport) and a top notice; fades 1.5 s after idle. The
  local cursor is un-hidden meanwhile (Windows/Linux renderer `hide_local_cursor` / `want_hidden`;
  the webview canvas path via the `host-pointer` event → `Session.svelte` `hostBusy`).
- **Setting**: `ui.hostCursor` (default ON) → `set_host_cursor`; session menu Görüntü row
  `ov set hostptr on|off`. Never in game mode (renderer `Mode::Remote` gate + no host send).
- **Mobile client** (pulsar-mobile): `datachan.rs` emits `host-pointer`; `ui/js/app.js` draws the
  same marker over the video rect (slot 0, not split, not game mode); Settings toggle
  `hostCursor` (prefs, default on).

## Start with the computer / in the background (Settings → Genel)

`src-tauri/src/autostart.rs`: Windows = a logon task "Pulsar autostart (<user>)" at highest
privileges when Pulsar is elevated (a Run-key start would ask UAC at every sign-in), else the
HKCU Run key; Linux = `~/.config/autostart/pulsar.desktop`; macOS =
`~/Library/LaunchAgents/com.pulsardesk.pulsar.plist`. "In the background" adds `--background`:
no splash, the window stays hidden (tray) — shown anyway when there is no tray (`splash.rs`
`stay_hidden` / `show_hidden_background`).

## Several sessions to one device (Settings → Genel, default off)

`ui.duplicateSessions`: a repeat connect to the same host/mode/game opens another session
instead of focusing the open one (`SessionManager.startConnect` de-dup).

## Same-host co-op: per-window input (all desktop OSes, 2026-11-14)

When a session's stream shows ONE window (a game this session launched, or a window the
client picked), its keyboard/mouse go to that window instead of the global desktop, so two
panes on one host do not fight over the single focus. `host.rs` `on_input` holds a
`pulsar_core::input::WindowInput` built from `win_capture_hwnd` — the window the CURRENT
stream confirmed capturing (`make_on_stream` publishes it). Same API on every OS; when the
window is in front, keys go through the global injector (`desk_keys` keeps each UP on the
path its DOWN took).

| OS | Window id | Backend (pulsar-core `input/`) | Reaches | Does not reach |
| --- | --- | --- | --- | --- |
| Windows | HWND | `window_win.rs`: PostMessage | Win32 message-pump apps | Raw Input / DirectInput / GetAsyncKeyState games (the ProtoInput co-op isolation in `coop.rs` covers those) |
| Linux X11 / XWayland | XID | `window_x11.rs`: background = core `SendEvent` to the window (deepest child under the pointer); front = XTest | apps reading core X events; front window = everything | background XI2 clients (GTK3/4, Qt5/6 pointer, SDL relative mouse, most games), Xt apps without `allowSendEvents`, `/dev/input` readers |
| Linux native Wayland | — | **impossible**: no protocol lets one client inject into another's surface; uinput / RemoteDesktop portal are seat-global | — | everything (global injector stays) |
| macOS | CGWindowID | `window_mac.rs`: `CGEventPostToPid` to the owning PID (+ window number fields); front = HID tap | AppKit/NSEvent apps, SDL keyboard, many windowed games | IOHID / GameController readers; keyboard of a second window of the SAME process goes to that process's key window |

**Per-window capture source (what publishes `win_capture_hwnd`), per OS:**

| OS | Window list (client picker, `QueryWindows`) | Launched game → window | Capture | State |
| --- | --- | --- | --- | --- |
| Windows | `pulsar_capture::list_capture_windows` (EnumWindows) | `find_window_for_launch` (PID + child PIDs) | native WGC + NVENC | wired |
| Linux X11 | `window_src::list` → `pulsar_core::window_capture` (`_NET_CLIENT_LIST`) | `window_capture::find_for_launch` (largest window of the pid tree), polled 10 s | `window_src` (`parity/window-capture`): gst `ximagesrc xid=`, or an installed ffmpeg's `x11grab -window_id` (5.1+), the window's aspect fitted into the request | wired 2026-11-14 |
| Linux Wayland | one portal entry (`PORTAL_PICK`) | none | portal WINDOW cast (no window id) | impossible for input (see above); global injector |
| macOS | `window_src::list` → ScreenCaptureKit `SCShareableContent` | `window_capture::find_for_launch` | ScreenCaptureKit window → VideoToolbox in-process (host-encode.md "Per-window capture") | wired at the `parity/all` merge |

Since the `parity/all` merge, `make_on_stream` publishes the window `host_window` resolved
(X11 XID, or the `CGWindowID` once its ScreenCaptureKit stream started) as the input target
and in `coop::set_capture`; a screen stream clears it. The co-op branch's own X11 capture
block (`x11_window`, `StreamPlan.window_id`) was folded into that path. A resized window
re-streams through the window watcher (see host-encode.md "Per-window capture"); an unmapped
(minimized) X11 window captures black.

`WindowInput` caches its window-server answers (`is_alive`, `in_front`, size, X11 child
under the pointer) for 200 ms, because the host asks on every input event. X11 "front"
needs the X input focus inside the target AND (with EWMH) `_NET_ACTIVE_WINDOW` naming it
(XWayland keeps `_NET_ACTIVE_WINDOW` stale when a Wayland window takes focus). macOS
"front" = owner pid is `NSWorkspace.frontmostApplication` AND the window is that pid's
top on-screen window; relative mouse deltas are divided by the display's backing scale.

The ProtoInput instance isolation (`coop.rs`) is DLL injection into a Windows process
and has no Linux/macOS counterpart.

**Untested on Linux and macOS hardware** (type-checked + unit tests only).

## Reverse direction

The requesting client pre-authorizes the host's E2E key for its connect back (one use, 60 s:
`auth::preauth::expect_reverse` / `take_reverse`) — no password or Allow/Deny; it ends its own
session and hides Pulsar. The other side brings Pulsar forward (`pad_wake::bring_forward`,
AttachThreadInput — never a synthetic Alt: that opened the window menu loop and froze the UI;
Linux X11 `_NET_ACTIVE_WINDOW`, macOS app activation, Wayland only `present()` — see
[status.md](status.md) "Platform parity").
