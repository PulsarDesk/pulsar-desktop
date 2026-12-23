# Layout — where things live

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Layout

```
pulsar-desktop/
  crates/pulsar-capture/  # Windows-only native capture+encode: DXGI Desktop
                          #   Duplication (+ WGC) → NVENC SDK → hand-rolled RTP
                          #   (the Sunshine technique, no ffmpeg). Also
                          #   nvenc_codecs() real-silicon probe via nvEncodeAPI64.dll.
                          #   Linux: only the NVENC SDK encoder on CUDA (NvencCuda,
                          #   libnvidia-encode + libcuda dlopen) for the X11/Wayland host.
  crates/pulsar-render/   # native renderer PROCESS for ALL platforms: Linux
                          #   GStreamer/EGL (rkmpp via `--features libav`), Windows Media Foundation + D3D11 zero-copy
                          #   decode, macOS VideoToolbox + Metal (src/mac/, a panel
                          #   kept over the app window), egui in-session overlay,
                          #   `--probe` decoder probe.
  crates/pulsar-macinput/ # macOS client input capture (CGEventTap): engine (combos,
                          #   held keys, engage lifecycle, mouse rules - tested on every
                          #   OS), key map, rect math, the tap thread (macOS only).
  crates/pulsar-setup/    # egui branded Windows bootstrapper installer
                          #   (Discord-style, embedded payload, silent/uninstall).
  crates/pulsar-machine/  # Linux/macOS shared (machine-wide) mode plumbing: root-owned
                          #   machine dir checks, admin group, flock host lease, session
                          #   active, pkexec/osascript setup (libc only; mac-checkable).
  crates/pulsar-prio/     # session scheduling on every OS: per-thread boosts (Windows
                          #   priority + MMCSS, macOS QoS, Linux nice via setpriority/rtkit),
                          #   process opt-outs (EcoQoS, App Nap), tokio worker hook, media
                          #   children. Never realtime classes. `PULSAR_PRIO=0` = off.
                          #   Linux: rtkit only for media threads/children (6/20 s budget,
                          #   fire-and-forget), workers setpriority only; nice does not cross
                          #   cgroups (a game in its own systemd scope is not outranked).
  src-tauri/              # `pulsar-tauri` crate (bin name `pulsar`)
    src/lib.rs            #   command registration / glue
    src/host.rs,host/     #   host side; handlers.rs = capture/encode/audio spawn
    src/caps.rs           #   startup capability probe (see below)
    src/process.rs        #   encoder validation, renderer choice, ffmpeg_bin() (PATH fallback)
    src/viewer.rs         #   UDP→WebSocket relay (now audio-only path to webview)
    src/native_view*/     #   embedded native video (spawn.rs: spawn_mpv & co.)
    src/kbdhook.rs,kbdhook/ # OS-key capture: Windows Interception/LL-hook (imp.rs), Linux
                          #   evdev (linux.rs), macOS CGEventTap glue (mac.rs -> pulsar-macinput)
    src/relay_mode.rs     #   `pulsar --relay …` — the app can run as a relay
    src/pkg_update.rs     #   Linux .deb/.rpm in-app update (pkexec apt-get/dnf)
    src/pad_wake.rs       #   pad wake / bring forward (+ mac_activate.rs on macOS)
    src/firewall*.rs      #   Windows program rules, macOS Application Firewall
    src/transfers.rs      #   copying files and folders over a session (file-transfer.md)
    src/{auth,avatar,connections,files,fs_browse,audio_io,io_cmds,…}.rs
    tauri.conf.json       #   frameless 1200×780 window; updater plugin (minisign)
  src/                    # SvelteKit frontend
    routes/+page.svelte   #   shell; routes/page/{Tabs,SplitPicker,Chrome,Sidebar,
                          #     GamingShell,UpdateModal,…}.svelte — multi-session
                          #     tabs + split view
    lib/api.ts            #   bridge, split into api.{commands,dom,events,invoke,types}.ts
    lib/i18n/             #   5-language lazy i18n: en/tr/ru/kk/zh (+ src-tauri/lang/)
    lib/screens/          #   Home, Devices, Settings/(4 tabs), Connecting, Session/,
                          #     Gaming/(6 comps), Games/, Approve, Connections,
                          #     FilesWindow, HostChat
  drivers/                # signed ViGEmBus driver files (x64, arm64), byte for byte
  scripts/                # fetch-drivers.mjs, unpack-{vigembus,usbip}.py (driver files out of
                          #   the official installers), pack-setup.py (pulsar-setup's package),
                          #   fetch-ffmpeg.mjs (dev/tests only),
                          #   gen-update-manifest.mjs, bump-version.mjs,
                          #   rkmpp/ (Rockchip renderer variant for linux-arm64)
```
