# Client video — native renderer, Linux/RK3588, gaming overlay

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Client video — native renderer everywhere (webview video is GONE)

The old in-webview WebCodecs video path (`h264.ts`) was **removed — too slow**.
Video renders **natively on every platform** via the separate `pulsar-render`
process: Linux GStreamer (VA-API and V4L2 dmabuf → EGL, NVDEC → CUDA-GL interop, else a system-memory upload; rkmpp
through libavcodec on Rockchip builds), Windows MF+D3D11 zero-copy (DXVA), macOS
VideoToolbox+Metal zero-copy (mpv only as a fallback — see "macOS renderer" below). The egui overlay draws on the video natively. Audio is native
too (`src-tauri/src/native_audio.rs`, libopus + SDL3; see audio.md), so no media
reaches the webview. Don't resurrect a webview video path.

## Decoder order, and when a codec does not work (2026-12-22, not run on hardware)

| Client | Order for one codec |
| --- | --- |
| Windows | Media Foundation (DXVA) on the default GPU; if it has no profile for the codec, the whole renderer runs on the GPU that has one (`win/adapter.rs`, `PULSAR_DECODE_OTHER_GPU=0` = off); a fresh synchronous GPU decoder; the same MFT on the CPU |
| Linux, desktop on NVIDIA | `nv*dec`, `va*dec`, `vaapi*dec`, V4L2, software |
| Linux, else | `va*dec` on the display GPU, `vaapi*dec`, `nv*dec`, VA on another GPU and V4L2, software |
| Linux, RK3588 vendor kernel (libav build) | `rkmpp`, other hardware, software |
| macOS | VideoToolbox (it picks hardware or software itself), one fresh session |

The automatic codec pick is AV1, HEVC, H.264 among the codecs decoded in hardware, then among the
others. A codec only a second GPU decodes counts only when the first decodes none in hardware.

**The renderer replaces a decoder by itself, the app replaces the codec** (`src-tauri/src/play/decoder.rs`):

- `vidsink-nodec <codec>` (all three renderers) = nothing here decodes the stream. The app restarts
  it in another negotiated codec: hardware first, then H.264, HEVC, AV1. With none left the session
  gets `!@session.noDecoder…`. The codec stays out of new sessions for 10 minutes, unless it is the
  only one.
- `vidsink-decsw <codec>` (all three) = it decodes on the CPU. The app moves on only when the probe
  had promised hardware for it and another codec has hardware. Not printed with `PULSAR_YUV444`:
  4:4:4 may be on the CPU on purpose.
- The host's error names another codec (`host_gave_up`) = its encoder is gone. The app takes
  H.264, or after a failed AV1 start the automatic pick among the rest. Once per codec and session;
  other hosts are still asked for that codec. pulsar-mobile and pulsar-ps5 do not do this yet.
- "Dead" on Windows and macOS (`health.rs`): 45 access units and 1 s from a keyframe on without a
  picture. Linux has its own walk (below).
- A connecting session survives a host error for 25 s (`HOST_RETRY_GRACE_MS`), because the host
  tries again after 5 and 15 s; the connecting screen says so. The app's own `!@…` errors end it at
  once.
- **Store extension:** when a GPU decodes AV1 or HEVC and only the Microsoft Store extension is
  missing, the probe says `store-extension-missing` and the app asks once per codec whether to open
  the Store page.

**Linux decode backends** (`crates/pulsar-render/Cargo.toml` features):

- `gst` (default; every release bundle): GStreamer. `gst_probe.rs` picks a decoder per codec by
  really decoding a canned keyframe (order: `nv*dec` when the display GPU is NVIDIA → `va*dec` on
  the display GPU → `vaapi*dec` → `nv*dec` → VA on another GPU / every V4L2 decoder → software `avdec_*`, `openh264dec`, `libde265dec`,
  `dav1ddec`, `av1dec`), `video_gst.rs` runs it. It links no FFmpeg, so one build runs on every distro (issue #24), but
  the decoder PLUGINS must be installed or bundled.
- `libav` (`--no-default-features --features libav`): libavcodec linked directly (`decode.rs` +
  the libav half of `video.rs`). Only the Rockchip renderers use it: `pulsar-render-rkmpp`
  (`scripts/rkmpp/`) and the opi5 `.deb` (`scripts/opi5-image/`). A plain
  `cargo build -p pulsar-render` there has no rkmpp decoder.

`pulsar --selftest` FAILS when H.264 has no working decoder (every OS); the platform smoke and
the AppImage smoke test stop the release on it. The AppImage smoke test wants H.265 and AV1 too.

- `PULSAR_HW_DECODE=0`: software decoders only; the GPU is not probed.
- A decoder that fails in a session is replaced in the same decode pass, never by a new session
  (`video_gst.rs` `Decoder`): bus error → 3 restarts → next candidate; hang (input not taken for
  2 s, or a stop that does not return) → next; pictures that cannot be shown → same decoder with
  system-memory output → next; no picture for 120 access units from a keyframe on → one restart →
  next. A hardware candidate that hangs in the start-up check is given up after 10 s. Test:
  `a_failing_hardware_decoder_falls_to_the_next` (fake decoders, `PULSAR_FALLBACK_TEST=1`, no GPU).
- No decoder for the stream's codec: the video window names the codec (en, tr, zh) and the
  renderer prints `vidsink-nodec <h264|h265|av1>`.
- Software-decoded 10-bit pictures stay 10-bit up to the shader; HDR is tone-mapped (the window
  surface is 8-bit SDR).

### Software decoders in the Linux packages (2026-12-22, not yet built by CI)

| Package | H.264 | HEVC | AV1 |
| --- | --- | --- | --- |
| AppImage (bundled, GStreamer 1.20) | ours, then openh264 | ours, then libde265 | libaom |
| .deb (x64 and arm64) | gst-libav (recommended) or ours, then openh264 | gst-libav or ours, then libde265 | libaom (plugins-bad) |
| .rpm (Fedora, openSUSE) | gst-libav where it has H.264, else ours | the same | libaom (plugins-bad) |
| opi5 .deb | the PPA's libavcodec | same | same |

- **Ours** = `libgstpulsarlibav.so` (about 2.4 MB arm64, 3.1 MB x64), built by
  `scripts/gst/build-gst-libav.sh`: gst-libav 1.20 with only FFmpeg 6.1's H.264 and HEVC
  decoders, linked statically. Same element names as gst-libav (`avdec_h264`, `avdec_h265`),
  including 10-bit and 4:4:4; its output was byte-identical to Ubuntu's gst-libav on the test
  streams. It loads into newer GStreamer versions (tried on 1.28).
- **.deb / .rpm** carry the same file in `/usr/lib/Pulsar/resources/gst-plugins/`, a private folder
  GStreamer does not search. The renderer loads it (`gst_probe.rs` `load_private_plugins`) when
  the system has no `avdec_h264` or no `avdec_h265`. Screenshots run
  `gst-launch-1.0` instead, which has to be given the file (`video_still/linux.rs`).
- **libde265** decodes 8-bit 4:2:0 only and is too slow for 1080p60 on some machines, so the .deb
  also recommends `gstreamer1.0-libav`.
- **Frame threads hang** in gst-libav 1.20 + FFmpeg 6.1 (deadlock while draining, about one file
  in ten under load). Our build defaults to slice threads; do not ask it for `thread-type=frame`.
- **Dependencies:** `scripts/deb/runtime-dependencies.py` writes them for the .deb (dpkg-shlibdeps +
  the plugin packages) and the .rpm (sonames + `gstreamer1(element-…)` names, which Fedora and
  openSUSE share). Recommendations are in `tauri.linux.conf.json`.
- **AppImage plugin list + third-party notices:** `scripts/gst/stage-appimage.sh`.

## 4:4:4 streams (2026-11-15, LOCAL, not tested in a real session)

A host encodes 4:4:4 only in a codec this renderer's probe really decoded in 4:4:4
(`pulsar-render --probe-444`, a separate opt-in probe; the gates are in host-encode.md, "4:4:4
chroma"). Per renderer:

- **Windows** (`win/decode.rs`): the Media Foundation decoder offers no NV12 for a 4:4:4
  stream; `set_output` then takes AYUV and the present VideoProcessor Blts it like NV12. HEVC
  only (the Microsoft H.264 decoder has no 4:4:4), and only where the renderer's D3D11 device
  has HEVC RExt DXVA: yes on NVIDIA (RTX 3080 Laptop), no on AMD Vega / Snapdragon X Adreno —
  a hybrid laptop renders on its iGPU, so it does not ask. No software fallback (the renderer
  links no libavcodec on Windows). Upscaling an AYUV picture uses FSR, never the drivers' RTX /
  Intel VSR (`present.rs::is_ayuv`): VSR is documented for NV12 / P010 input only and was never
  verified on AYUV.
- **macOS** (`mac/decode.rs`): a session whose SPS says 4:4:4 asks VideoToolbox for
  `444f`/`444v` (Metal samples the full-size CbCr plane like NV12's), else falls back to the
  4:2:0 formats; the probe decodes the fixture first. Untested on a Mac.
- **Linux** (`video.rs`): a keyframe whose SPS (`stream::chroma`) says 4:4:4 → the decoder
  switches to a software decoder (`decode::yuv444_decoder`: validated once per process —
  warmed before the first keyframe when `PULSAR_YUV444` is set — so the switch only opens it)
  and its yuv444p goes through the planar GL upload. A later keyframe that says 4:2:0 (the
  host's encoder rebuilt without 4:4:4) switches back to the hardware decoder it replaced. The
  software decode is effectively single-threaded (slice threads; NVENC writes one slice), so
  the app asks for 4:4:4 only within the measured `max_px_s` of `--probe-444` (host-encode.md). VAAPI / CUDA stay out for 4:4:4: their packed
  4:4:4 surfaces and the NV12 interop/readback have no presenter. `libav` builds only: with
  `PULSAR_LINUX_DEMUX=ffmpeg` the SPS may sit in the SDP instead of in-band — then nothing
  switches, and a hardware decoder that accepts 4:4:4 hands out frames no presenter shows (one
  that refuses it falls back to software inside libavcodec). Not compiled on Windows: CI / the
  Pi check it.

## Colour: the stream's matrix + range, BT.709 limited by default (2026-11-15, branch `fix/colour-bt709`)

`crates/pulsar-render/src/colour.rs` (pure, tested everywhere): `Colour { matrix, full_range }`,
default = BT.709 limited (what every host sends, see host-encode.md "Colour space"), the shader
constants (`yuv_consts`, shared with macOS) and the EGL / KMS hint values.

- **Windows:** `win/decode.rs` reads the MF output type's `MF_MT_YUV_MATRIX` /
  `MF_MT_VIDEO_NOMINAL_RANGE` (filled from the VUI; missing = BT.709 limited), and
  `Present::set_colour` sets `VideoProcessorSetStreamColorSpace1` + RGB_FULL_G22_P709 out
  (re-applied after a processor rebuild). The processor's default ignores the tag (measured on
  Adreno: a BT.601 stream came out with red `(255, 24, 0)`). Harness: `win/colour_bars.rs`
  decodes `testdata/colour-{bt709,untagged,bt601}.h264` through MF + the VideoProcessor and
  reads the bars back.
- **Linux:** the GL YUV shaders take `yr` / `ym` uniforms per draw from the AVFrame's
  `colorspace` / `color_range` (`video.rs::set_colour`; P010 dmabuf layers as 10-bit MSB). They
  were fixed BT.709 with full-range chroma gains (limited-range chroma ~12 % desaturated). A
  composed YUV dmabuf (rkmpp NV12 / NV15) gets `EGL_YUV_COLOR_SPACE_HINT_EXT` /
  `EGL_SAMPLE_RANGE_HINT_EXT` (drivers default to BT.601), and the DRM-lease video plane gets
  `COLOR_ENCODING` / `COLOR_RANGE` (`kms_lease.rs`). Not compiled on the Windows dev box: check
  on the Pi / CI.
- **macOS:** VideoToolbox attaches the stream's matrix (`Frame::matrix`, BT.709 when absent) and
  the range follows the pixel format ('420v' / '420f'); the `CAMetalLayer` is now tagged
  `kCGColorSpaceSRGB` (`mac/metal.rs`), so macOS colour-matches it to the display instead
  of showing the values raw (over-saturated on P3 panels). sRGB, NOT `kCGColorSpaceITUR_709`:
  the pixels are sRGB-encoded (hosts capture sRGB and never convert the transfer; the stream's
  BT.709 tag is the YUV matrix), and the 709 camera curve (~1.96) would lift midtones
  (QuickTime's gamma shift) against the host and the Windows / Linux clients. CF / CG pointers
  given to `msg_send!` must be typed (`ffi::CGColorSpaceObj`, pulsar-core `ffi::CFStringObj`):
  objc2 checks argument encodings in debug builds and panics on `*const c_void`. Untested on a
  Mac.
- **Android:** the decoder `MediaFormat` gets BT.709 / limited / SDR-video keys when the stream
  is not HDR (`PulsarVideoPlugin.kt`); the bitstream's VUI still wins. iOS has no video path yet.
- **Linux frame props:** `av_hwframe_map` (VA-API → DRM_PRIME) and `av_hwframe_transfer_data`
  (readback) copy pixels only, so `video.rs` calls `av_frame_copy_props` after either: the VUI
  (a BT.601 tag, full range) reaches `frame_colour`. The `yr` / `ym` uniforms are cached per
  program (`ColourUniforms`) and uploaded only when the colour changes. The DRM-lease plane
  writes `COLOR_ENCODING` / `COLOR_RANGE` only when the plane's enum lists the value
  (`Req::opt_enum`; an unlisted value fails the whole atomic commit with EINVAL).
- **Version skew:** an untagged stream is read as BT.709, so an old host's untagged BT.601
  stream (old Windows NVENC / MF, old ffmpeg / libav) shifts on a new client until the host
  updates; see host-encode.md "Version skew".

## Linux / RK3588 (Orange Pi 5) renderer — the reality (IMPORTANT)

- **VSync (Linux renderer, `linux.rs`):** the swap interval follows the compositor.
  - With a compositing manager running (owner of `_NET_WM_CM_S<n>`, e.g. GNOME/mutter), the
    interval is 0: the compositor syncs to vblank, so nothing tears.
  - Without one (bare X, e.g. the Orange Pi image's openbox), the interval is 1.
  - Why: on the OPi 5B under mutter, interval 1 left `eglSwapBuffers` waiting forever in
    `xcb_wait_for_special_event` for a Present event that never came. The picture froze while
    decode and audio carried on. The rkvdec2 resets seen in the kernel log were most likely a
    consequence (frames never returned → MPP starved).
  - A swap that blocks for 250 ms or more logs `present stalled N ms`. `PULSAR_VSYNC=0|1`
    overrides the choice.
- **Orange Pi 5B appliance image:** `scripts/opi5-image/` (+ `.github/workflows/opi5-image.yml`,
  manual). It builds ubuntu-rockchip 22.04 server + a Pulsar `.deb` linked against the
  rockchip-multimedia PPA's rkmpp libavcodec, set up as a kiosk. The image is prepared but not
  yet built or booted; see the verify checklist in its README.
- **Generic linux-arm64 release on Rockchip boards (`pulsar-render-rkmpp`, 2026-11-15, NOT yet
  built by CI nor run on a board):**
  - The generic arm64 `pulsar-render` decodes through GStreamer, which has no rkmpp decoder
    here, so on an RK3588 it decodes in software.
  - So the release workflow's linux-arm64 job also runs `scripts/rkmpp/build-rkmpp-render.sh`.
    It builds Rockchip MPP, dav1d and a minimal ffmpeg-rockchip (nyanmisaka, FFmpeg 7.1,
    threaded, pinned SHAs) into a private prefix and builds the SAME renderer source against it
    with the `libav` backend.
  - ffmpeg-rockchip 7.x declares the rkmpp decoders' DRM_PRIME output only in their hw configs
    (no `pix_fmts`), so tier 0 in `decode.rs` also accepts a hardware decoder whose hw config
    offers DRM_PRIME with internal setup. The build fails unless `pulsar-render-rkmpp
    --list-zerocopy` names `h264_rkmpp` and `hevc_rkmpp`, and unless its `--probe` decodes all
    three codecs (off-board: the software floor).
  - The bundles (AppImage/.deb/.rpm) then carry `resources/pulsar-render-rkmpp` and its private
    libs in `resources/pulsar-rkmpp/` (libavcodec.so.61, libavformat.so.61, libavutil.so.59,
    librockchip_mpp.so.1, libdav1d.so.7). From the board they need glibc ≥ 2.35, libdrm, and
    libstdc++ / libgcc_s (MPP is partly C++).
  - Selection (`process.rs` `rkmpp_choice`, once per run), in this order. The variant is used
    only when every step passes:
    1. it is bundled;
    2. an MPP node exists (`/dev/mpp_service`, or `/dev/vpu_service` / `/dev/vpu-service` on
       old vendor kernels);
    3. `PULSAR_PREFER_SYSTEM_FFMPEG` is not `1`/`on`/`true` (that keeps `pulsar-render` on the
       generic renderer);
    4. the GENERIC `pulsar-render --probe`, with its usual lib env, puts no codec on a
       zero-copy `*_rkmpp` decoder (the GStreamer renderer never does; a `libav` build on a
       board whose system libavcodec has rkmpp would);
    5. the variant's own `--probe` puts at least one codec on a zero-copy `*_rkmpp` decoder.
    Otherwise `pulsar-render` runs as before: x64, other arm64 boards, mainline-kernel
    Rockchip boards, and boards without access to the MPP nodes. The probe that decided is kept
    and reused by the caps probe (`caps.rs` `probe_decoders`), so startup runs at most two
    probes. A transient probe failure keeps the generic renderer for that run.
  - `apply_render_lib_env` gives the variant LD_LIBRARY_PATH = its private dir first. It does
    not use the system-ffmpeg preference below, so a distro libavcodec.so.61 without rkmpp
    cannot shadow it.
  - `PULSAR_RKMPP_RENDER=0` never uses the variant; `=1` always uses it when bundled (no device
    check, no probe).
  - Software fallback inside the variant (runtime zero-output fallback, codecs MPP rejects):
    native h264/hevc (threaded) and libdav1d for AV1 — the same floor as the generic renderer.
    FFmpeg's native `av1` decoder is hwaccel-only, so it is not built.
  - `pulsar --selftest` adds an optional `pulsar-render-rkmpp` line (a WARN never fails the
    AppImage smoke test).
  - The CI step is best effort (`continue-on-error`): if the MPP or ffmpeg build fails, the
    arm64 bundles are built exactly as before and the run summary shows a warning. If bundling
    fails WITH the variant's resources, the job rebuilds the bundles without them (also with a
    warning). The variant's cargo target dir lives in `$RUNNER_TEMP` (never cached), so a pin
    bump always rebuilds ffmpeg-sys-next against the new headers.
  - To try it without a release: run the manual **Rockchip renderer check** workflow
    (`.github/workflows/rkmpp-check.yml`). It uploads the staged files; its header says how to
    probe them on a board.
  - Still separate: the opi5 `.deb`/image (PPA ffmpeg, its own update channel). On RK3588 the
    host encodes through gst `mpph26xenc`.

- **WebKitGTK can't hardware-decode** the stream. Video MUST be native:
  historically `mpv --wid=<XID>` with `--hwdec` → `h264_rkmpp`/`hevc_rkmpp`
  (`--untimed --no-correct-pts --video-sync=desync` are load-bearing — RTP has no
  usable PTS), now the `pulsar-render` rkmpp/EGL path. `native_view/spawn.rs`.
- **The webview can NOT be composited transparently over native video** on this
  GTK3/WebKitGTK stack (wry webview renders opaque black over GtkGLArea; proven
  with a magenta-clear probe). **Do NOT build a "rich webview UI over live
  video" path on Linux.** Moonlight's model: one native renderer, overlay drawn
  natively; the rich menu is a separate screen you toggle to. (A libmpv-render →
  GtkGLArea single-surface exists behind `PULSAR_SINGLE_SURFACE=1`, still blocked
  by the transparency wall.)
- **Video intake on Linux (Rust RTP path, default):**
  - `play/hold.rs` sends each video RTP datagram to an abstract Unix datagram socket,
    `@pulsar-v-<port>` (`native_view::VideoSink`). It does not use loopback UDP, so the
    packets skip the IP stack and netfilter.
  - `write_sdp` names that socket in the SDP as `a=x-pulsar-unix:`. The renderer binds it.
  - `video.rs` runs `stream::rtp` (the Windows reorder buffer and depacketizer) on that
    socket. It feeds the access units straight into the decoder (`appsrc`, or
    `avcodec_send_packet` in a `libav` build), with no libavformat.
  - The renderer prints `vidsink-needidr` and `vidsink-rfi` like on Windows, and takes
    `ir` and `rfi` on stdin.
  - If nobody has bound the socket (an mpv fallback consumer), the app falls back to UDP
    per packet.
  - `libav` builds only: `PULSAR_LINUX_DEMUX=ffmpeg` (app env, inherited by the renderer)
    restores the old path: loopback UDP and libavformat's SDP/RTP demux with its jitter buffer.
- **Control on Linux** = `kbdhook/linux.rs`: grabs local keyboard+mouse via
  **evdev (EVIOCGRAB)**, hotplug-aware. **Leave combo: Ctrl+Shift+Q**; fullscreen **Ctrl+Shift+F11**.
- **Rendezvous gotcha:** a host serving LAN clients must register with its
  **LAN IP**, not `127.0.0.1`, or the relay hands clients a loopback addr.
- **Auto-update → the appliance runs the AppImage** (`$APPIMAGE` self-replace;
  FUSE required). A `--connect` kiosk checks updates on boot before connecting
  (8 s timeout). Raw `--no-bundle` binary can't self-update. Updater UX in-app:
  `@tauri-apps/plugin-updater` + minisign key in `tauri.conf.json`,
  `src/lib/updater.ts`, `routes/page/UpdateModal.svelte`,
  `scripts/gen-update-manifest.mjs` (consent-based: badge, changelog, progress).
  A `.deb`/`.rpm` install (the Pi) updates through the package manager instead
  (`src-tauri/src/pkg_update.rs`: pkexec + apt-get/dnf, one password prompt from the
  modal, never silently) — see [status.md](status.md) "Platform parity".

## Linux client on a Wayland session = XWayland (hidden-gaps 1.16)

`src-tauri/src/main.rs` forces `GDK_BACKEND=x11` (the renderer embeds as an X11 child window
via `--wid`; a native Wayland surface has no XID). On a Wayland session the whole client then
runs under XWayland. KDE's default (X11 apps scale themselves) stays sharp; GNOME with
fractional scaling (`scale-monitor-framebuffer`) and without mutter 47's
`xwayland-native-scaling` upscales the X11 surface, so the stream looks soft. `main.rs` sets
`PULSAR_FORCED_X11=1` when it forced X11 with `WAYLAND_DISPLAY` set; `link_hint.rs` logs
`client runs under XWayland` at the first session and, when `gsettings get org.gnome.mutter
experimental-features` shows that blur case, shows the one-time hint `hint.xwaylandScale`
(tr/en). Untested on Linux hardware. The real fix, a native `wl_surface` renderer, is not done.

## Linux desktop GPUs — zero-copy needs the decoder on the DISPLAY GPU

`crates/pulsar-render/src/gpu.rs` asks EGL (`EGL_EXT_device_query`) which render node
the renderer's GL runs on; `gst_probe.rs` ranks the decoders display-GPU-first (order above),
`decode.rs` (libav build) VAAPI on that node → CUDA → VAAPI on any other node → Vulkan → DRM.
Each is still validated on the canned keyframe. How frames reach GL (`present path …` in the log):

| Decoder | Display GPU | Path |
| --- | --- | --- |
| VAAPI (Mesa AMD/Intel, nouveau, nvidia-vaapi-driver) | same GPU | `DmabufLayers` — two-layer R8+GR88 dmabuf, two TEXTURE_2D EGLImages |
| NVDEC (`nv*dec`, libav CUDA) | NVIDIA | `CudaInterop` — GPU-side copy into GL textures (libcuda dlopen'ed), NV12 and P010 |
| V4L2, linear NV12 / P010 (Raspberry Pi H.264, Snapdragon, Rockchip mainline) | the SoC's GPU | `DmabufLayers` |
| V4L2, NV12 in 128-byte columns (`SAND128`, Raspberry Pi HEVC), NV15, planar 4:2:0 | the SoC's GPU | one whole-picture EGLImage, sampled as `samplerExternalOES` |
| any | another GPU / unknown | `Nv12Upload` — readback (the old path) |

- GStreamer NVDEC (`gst_cuda.rs`, 2026-12-22, **untested on hardware**): the caps offer
  `memory:CUDAMemory`; the frame's device pointers come from a `GST_MAP_CUDA` map, the CUDA
  context from `gst_cuda_context_get_handle` (GStreamer ≥ 1.22) or `cuPointerGetAttribute` (1.20,
  the AppImage's version, whose `GstCudaMemory` keeps the plane layout in the struct).
- V4L2 (2026-12-22, **untested on hardware**): `DMA_DRM` caps list only layouts with an import
  path (`drm_layout`), so a decoder never picks a tiled one we cannot show. GStreamer older than
  1.24 (stateless) / 1.26 (stateful) gives system-memory caps over exported dmabufs; those are
  imported as linear. Raspberry Pi HEVC needs GStreamer ≥ 1.26 (`NV12:0x0700000000000004`), and
  its 10-bit format (NC30) has no GStreamer name yet. Qualcomm's compressed formats have none
  either, so Snapdragon decoders give linear pictures.
- Hybrid laptops (iGPU + NVIDIA) decode on the iGPU now; under PRIME offload the GL is on
  NVIDIA and CUDA interop wins. A dmabuf can't cross GPUs (tiled layouts), and interop
  only exists inside an NVIDIA GL — so "use the stronger NVDEC" means a copy there.
- A failed import/interop sets `ZC_FAILED` → readback for that decoder (no black screen).
- `PULSAR_ZEROCOPY=0` keeps the order but forces readback (A/B, driver bugs).
- Tier-0 SoC decoders (rkmpp) skip the display-GPU detection entirely (Mali EGL is fragile).
- Measured 2026-10-19 (debug build, local 1080p60 NVENC→RTP, Ryzen/Vega + RTX 3050 Ti laptop),
  renderer CPU: AMD zero-copy 13 % vs readback 31 %; NVIDIA (PRIME offload) interop 15 % vs
  readback 22 %; all 60 fps, colours checked. Not run: Intel, nvidia-vaapi-driver, 10-bit.

## Gaming overlay (in-session, game mode)

Hidden by default, opened with a key combo. Drawn **natively by pulsar-render
(egui)** on the video — controller-navigable; rich game-only menu
(encoder/decoder, codec, fps, quality/perf, bitrate), **NOT**
file/mic/clipboard. Video may pause while the rich menu screen is open —
acceptable; priority is Moonlight-class latency during play.

### Menu layout and navigation (`overlay.rs`, 2026-11-13, LOCAL, not yet approved by the maintainer)

- **Hub** (`View::Root`): header as tall as a section's strip (`HEADER_H`: brand, mode, the
  transport in a well), stat tiles, the category boxes (`categories(mode)`), end session.
  One visual rule for hub and sections: what is CLICKED is a plate (`ROW_BG` / `ROW_HOVER`,
  cursor = `ROW_SEL` + cyan ring), what is only READ is a well (`SEG_BG`: stat tiles, the
  transport, the well behind side-by-side options). End session is a red plate, dim at rest.
  Two colours, the same on the hub and in a section: **where you are** is teal / cyan
  (`ROW_SEL` under the cursor and on the current category of the strip, the `CYAN` ring = the
  cursor itself); **the value in force** is indigo (`ACCENT_DIM` / `ACCENT`: lit option,
  switch, current tile). The strip's current category used to be indigo — the hub and the
  strip marked "this category" in two colours.
  Stat tiles and category boxes take a compact height on a short surface (`short_surface`).
- **Section**: header = a 44 pt back button + the category strip (`draw_section_header`; the
  current section shows its name, the others an icon; Files is hub-only, it opens its own
  window). The panel's top edge is fixed (`panel_top`) so the header never moves under the
  pointer when the page height changes.
- **Rows** (`Rows`, one call per row): 44 pt high (38 on a surface under 620 pt), the shape
  follows the options — on/off → a switch (a click anywhere on the row); 2-4 options that fit
  → side by side, one click each; anything else → the row opens an **options page** of large
  tiles (`UiState::picker`). Rows taller than the surface scroll (`ScrollArea`, fades at the
  cut edges). The old rows changed their value by clicking the left / right half to step
  through the options — do not bring that back.
- **Keys and pad** (same `k up|down|left|right|go|escape` stdin channel): up/down move the
  cursor; up from the first row reaches the strip (left/right walk the sections, down
  returns); left of the first section is the **back button** (`UiState::back_focus`; A goes
  back one level), and up from the first line of an options page goes straight to it;
  left/right flip a switch at once and STAGE a side-by-side option (amber) until
  A / Enter confirms; A / Enter opens an options page and picks in it; B / Escape goes back
  one level (page → rows → hub → closed). A mouse click hides the cursor ring until the next
  key. Stream-restarting choices still wait for the menu to close (`UiState::deferred`).
- **A click beside the menu** (the scrim) closes it AND takes control: `OverlayCmd::Close` +
  `TakeControl` → `ov close`, `ov control`. The app engages on Windows right in
  `render_stats.rs` (as for `ov engage`) and emits `overlay-control`; the session screen
  takes control there the way its platform's video click does. Escape, the combo and the
  pad close without taking control (the click-to-control hint follows).
- Covered by `overlay::rows_tests` (key-driven, headless). To LOOK at it without a session:
  run the renderer in a test window fed by `ffmpeg testsrc2` and drive it over stdin /
  posted mouse messages (the renderer draws no overlay before its first decoded frame).

## Loss recovery — reference-frame invalidation (RFI)

When the host advertises `rfi` (native NVENC — a Windows host, or since 2026-11-14 a Linux
host with an NVIDIA GPU through the NVENC SDK on CUDA, see host-encode.md "Linux NVENC SDK";
untested on Linux hardware), the client asks for `StreamReq::rfi` (H.264 / HEVC; never AV1 —
no recovery tag there).

- **Which clients** (`play.rs` `rfi_client`, 2026-11-15; Windows-only before): every desktop OS
  when the session's renderer is `pulsar-render` — Windows (Media Foundation), macOS
  (VideoToolbox) and Linux (GStreamer / rkmpp) all run the same `stream/rtp.rs` reorder buffer
  + depacketizer (hole reports, release-at-tag, the reorder-aware report delay). Not on Linux's
  `PULSAR_LINUX_DEMUX=ffmpeg` libavformat demux, and not with the mpv fallback: it never
  reports a hole, and `hold.rs` skips the keyframe request on an unrepaired loss while RFI is on
  (`rfi_reach`). Untested in a real Linux / macOS session (unit tests + type checks only).
- The report goes out from the renderer's RTP receive thread (`rtp::report_rfi`, the `pump`
  tick) on all three OSes; Windows and macOS printed it from the render loop before, up to one
  decode + present later.
- A Linux client streaming with RFI no longer flips to intra refresh on sustained loss:
  `hold.rs` `flip_recovery` turns the controller's intra-refresh flip into the short GOP while
  RFI reaches the current codec (re-derived on a codec switch; AV1 keeps intra refresh), which an
  RFI host absorbs, so RFI stays on. An intra-refresh flip used to turn RFI off (`rfi 0`) while
  the host — which cannot start an intra wave mid-session — kept its long GOP.
- No loss `hold` on an RFI stream (Linux renderer; the others ignore `hold`): the depacketizer
  already withholds every access unit until the recovery frame or a keyframe, and the recovery
  frame is no keyframe, so a hold froze the healed picture for its full 300 ms. `hold.rs` sends
  none (`loss_hold_ms`), `video.rs` `hold_for_ms` treats `RFI_MODE` like `IR_MODE`.
- `FEAT_RFI` is per host, not per stream: a stream whose encoder cannot do RFI (another encoder
  pick, a fallback encoder, a Wayland window cast) ignores the reports. Until a stream has shown
  one recovery frame (`Depacketizer::rfi_proven`, reset on an encoder restart) the recovery wait
  is short (`RFI_UNPROVEN_WAIT` 40 ms, or the RTT) before the keyframe request, instead of
  `rfi_timeout` (≥ 150 ms) on every unrepaired loss; a late recovery frame still ends the
  keyframe wait. Cost on a healing stream: at most one early keyframe request per stream.
- Decoder stall watch (`recovery::DecodeStall`: access units in, no picture out → keyframe
  request) runs in all three renderers now (macOS and Linux added 2026-11-15): VideoToolbox
  drops a picture with a missing reference silently, rkmpp may too.
- A Linux resident renderer's `reopen` (reuse for another session, RK3588 codec switch) resets
  `ir` / `rfi` to the wait-for-keyframe default until the app's next stats window, like a fresh
  renderer on Windows / macOS.
The host then keeps a level-5.1-sized DPB (`encode/policy.rs` `rfi_dpb`: 16 at ≤ 1080p,
12 at 1440p, 8 at 4K; one reference for prediction). The flow:

1. The renderer's reorder buffer reports a hole after 3 ms, while NACK repair still runs
   (`vidsink-rfi a b`). hold.rs wakes on it at once and sends `DataMsg::MediaRfi`.
2. The host maps the sequence range to its frames (`RtpEgress` send log) and calls
   `nvEncInvalidateRefFrames`. It tags the next frame with a Pulsar SEI.
3. The reorder buffer stops waiting as soon as the tagged packet arrives. The depacketizer
   drops the frames in between and resumes at the tag.

Waiting out the whole repair window releases a burst of about 24 frames. That burst
overflows the renderer's 8-AU queue and drops the recovery frame.

- **Reach is the host's call** (2026-11-09): the client no longer gates on RTT × fps ≤ 4
  (a 120 fps WAN stream never met it). The host's `RefTracker` declines a loss out of reach,
  a lost IDR, or a failed invalidation (no IDR forced) and marks it unhealed, so a later loss
  is only invalidated together with it; a loss before the newest IDR needs nothing.
- **Fallbacks:** The client asks for a keyframe if no recovery arrives within 150 ms of its
  repair window running out; each new hole while waiting restarts that wait, capped at 1 s
  (`stream/rtp.rs` `RFI_GIVE_UP`).
- **Measured 2026-11-08** (renderer drop 1/600 packets, 1200p120 HEVC, LAN): 0 keyframe
  requests in 45 s with RFI, against 52 in 40 s without it.
- **Knobs:**
  - `PULSAR_RFI=0` (client) turns RFI off.
  - `PULSAR_TEST_DROP=N` (renderer) drops 1 of every N packets.
  - `PULSAR_TEST_DEVICE_LOSS=<after_s>,<failed_attempts>` (Windows, Linux and macOS renderers)
    drops the renderer once as if its D3D device was removed / its GL context was lost, and fails
    the first rebuilds (see "Device loss" and "GL context loss").
  - `PULSAR_GL_ROBUST=0|1` (Linux renderer) forces the reset-notification GL context off / on
    (default: on, except off on the Mali blob driver until the Orange Pi is hardware-tested).

## Frame pacing on the Windows renderer ("Kare eşitleme")

Until 2026-11-14 the switch only changed the menu on Windows: the
renderer presented every picture the moment it was decoded. Now (`win/mod.rs` `deliver` /
`pace_tick`), with the switch on, decoded pictures wait in `pace_q` and leave ONE per display
refresh, oldest first — the Linux pacer's rule (video.rs `take_frame`, Moonlight's per-vblank
metering): trim toward one picture, keep up to 2 (game) / 3 (remote) while the queue keeps
running dry, hard cap 4, an empty refresh keeps the last picture up, a burst flushes the
queue. The refresh clock is DWM's own counter (`DwmGetCompositionTimingInfo().cRefresh`),
polled every loop pass; without it a picture goes out as soon as it is there. Default off
(`ui.framePacing`), sent at session start (`pace 0|1`); the menu switch also acts at once.

## Device loss on the Windows renderer (screen off, driver reset)

`win/mod.rs` `event_loop` checks `GetDeviceRemovedReason` every pass and rebuilds the whole
D3D stack in place (the app does not respawn the renderer). What went wrong on 2026-11-14 — a
laptop whose screen turned off at night with a session connected — and the rules since:

- **Release the swapchain for real before the new one** (`Renderer::retire`): drop every view
  of the back buffer, the swapchain, then `ClearState` + `Flush`. D3D11 destroys a released
  flip-model swapchain only at a flush; until then `CreateSwapChainForHwnd` on the same
  window returns "Access is denied" — the rebuild failed every time.
- **Retry until it works** (every 500 ms, logged once and then once a minute). The first
  version tried once; a failure left `renderer` at `None`, which the removed-device check
  never looked at again — the renderer stayed dead until the app was killed.
- **Keep pumping window messages without a device.** The renderer's window is a child in the
  app's window tree (shared input queue): an unanswered message hangs the APP's UI thread
  (Windows: "pulsar.exe stopped interacting", hang on `pulsar-render.exe`).
- **Drop arriving AUs without a device**, and report backlog overflows at most once per 2 s
  with counts (`OverflowLog`): one line per frame made 2.6 million lines / 415 MB in a night.
- After a rebuild the picture restarts from a keyframe (`NEED_IDR`).

Try it: `PULSAR_TEST_DEVICE_LOSS=6,8` (see Knobs) in a test window — the window keeps
answering, the log shows "renderer rebuilt after 8 failed attempt(s)", the picture returns.

Still open (not a renderer matter): a connected session keeps the client's audio stream
running, so Windows never enters Modern Standby while one is up (sleep study: "Audio Active"
100 %), and the stream goes on all night with the screen off.

## GL context loss on the Linux renderer (GPU reset, suspend/resume)

The Linux twin of the section above (2026-11-14, **untested on Linux hardware**: type-checked
in WSL and unit-tested only). `linux.rs` keeps everything that lives on the GL context in a
`GlStack` (EGL context + window surface, glow, egui painter, `video::Presenter` with its
FSR/CUDA/dmabuf state, and a fresh `egui::Context`) and rebuilds it IN PLACE on the same X
window; the overlay state (`OverlayState`, `UiState`) lives outside it and survives.

- **Detection.** The context is made with `EGL_EXT_create_context_robustness`, asking ONLY
  for the reset-notification strategy `EGL_LOSE_CONTEXT_ON_RESET` (plus
  `EGL_NV_robustness_video_memory_purge` on NVIDIA, whose driver drops video memory on
  suspend/resume and VT switches). Robust buffer access is deliberately NOT requested: it is
  not needed for detection and can cost speed or move a driver off its dmabuf/EGLImage
  zero-copy path. Every pass reads `glGetGraphicsResetStatus`, looked up only when the
  context really has it (`GL_EXT_robustness` / `GL_KHR_robustness`, or the core name on
  ES 3.2+; glvnd hands out a dummy stub for any `gl*` name, `reset_status_names`). Drivers
  without the extension get the old plain ES2 context (attribute lists tried most-robust
  first, `context_attrib_lists`). On the Mali blob driver (`egl_is_mali`: EGL_VENDOR "ARM" /
  a Mali/Valhall/Bifrost/Midgard EGL_VERSION) the robust context is OFF by default
  (`PULSAR_GL_ROBUST=1` turns it on) until the Orange Pi 5B is hardware-tested. An
  `eglSwapBuffers` failing with CONTEXT_LOST / BAD_CONTEXT / BAD_SURFACE /
  BAD_NATIVE_WINDOW also counts as a loss, unless the video window or its parent no longer
  exists (`window_alive`): then the renderer stops instead of retrying forever.
- **Teardown** (`retire_context`): release the KMS lease, delete the presenter's GL objects
  (`Presenter::destroy_gl`, `GlFsr::destroy`; no-ops on a dead context), drop queued frames,
  destroy the context. A Mali context is leaked instead (destroying it corrupted WebKit's
  shared Mali GL on the RK3588, see `IDLE`); Mali is known from EGL before any context is
  made, so the failure paths of `build_gl` never destroy a Mali context either. The window
  surface is kept (in a slot outside the GL stack) and reused by the rebuild; when it no
  longer binds it is destroyed, the slot is cleared at once, and a new one is made, so a
  failed attempt never leaves a dangling `EGLSurface` for the next one.
- **Retry until it works**, every 500 ms, logged once and then once a minute (shared with
  Windows: `stream/recovery.rs` `REBUILD_EVERY`, `rebuild_fail_logged`).
- **Keep answering X meanwhile**: the loop keeps reading X events (resize, WM close), follows
  the parent's size, unmaps the window when the session goes IDLE (so the app UI is not left
  covered by a dead video window), drops decoded frames (`video::drop_frames`). A rebuild
  that fails while the window or its parent is gone stops the renderer. An X child window cannot
  hang the app's UI the way a Windows child window can, but the connection must not back up.
- **After the rebuild**: the host cursor texture is uploaded again (new egui context), a
  keyframe is requested (`NEED_IDR`) and the decode thread reopens a hardware decoder on a
  fresh hw device context (`video::request_decoder_reset`; a VAAPI/CUDA decoder whose device
  died with the GPU never gives a picture again, and the zero-output fallback only watches a
  decoder that never produced one). If it no longer opens, the next candidate is tried.
- **Rate-limited logs**: AU backlog overflow lines go through the shared `OverflowLog`
  (one per 2 s, with counts; it was one per overflow on Linux too); "present stalled" and
  non-loss `eglSwapBuffers` errors through `RateLog` (one per 5 s, with the held count).

Not covered (no OS mechanism reports it to a GL client): Mesa drivers that ignore the
robustness extension report nothing on a reset — the picture can then still freeze; a
display/monitor change needs nothing (the EGL window surface follows the X window, the
X display connection stays).

Try it: `PULSAR_TEST_DEVICE_LOSS=6,8` — the log shows "GL context lost: simulated", "renderer
rebuilt after 8 failed attempt(s)", "reopening decoder … after GL context loss" (HW decoders),
and the picture returns with the overlay as it was.

## Poor-link client behaviour (2026-11-09, LOCAL, unpushed, untested on the field link)

All in `src-tauri/src/play/hold.rs` unless noted. Why: a tethered ~10 Mbit / 78 ms link
showed ~600 ms head-of-line holds, "stream stopped" over a live session and a locked RTT.
Since 2026-11-15 the repair loop itself (gap tracking, reorder / FEC waits, re-NACK, write-off,
window counters, FEC share, keyframe pacing, RTT window, `PongMatcher`), `auto_cap_kbps`,
`path_cap_kbps` and the path-class memory live in pulsar-core (`adapt::{repair, pong, caps,
memory}`) — the mobile client runs the same code; hold.rs feeds `RepairTracker` and actuates.

- **Repair window** (`repair_window_ms`): median of the last 8 RTTs + 2 × their mean
  deviation + 20 ms host slack + the FEC hold, 60–200 ms; sweep every 50 ms. The renderer's reorder wait is
  that + one sweep, capped at 250 ms (`pulsar-render/src/stream/rtp.rs` `MAX_DELAY_CAP_US`;
  `PULSAR_MAXDELAY` pin uncapped). Under >= 10 % pre-repair loss a hole with a whole frame
  behind it is given up after max(2 × RTT, 60 ms) (`rtt <ms> [<jitter ms>]` stdin feeds it; the
  second number is only shown: the hub's latency tile and the HUD read "4 (±0.6)").
- **NACK waits for FEC** while parity flows (`fec_wait_ms`: 2 frame intervals + 8 ms), sent
  early once the block's parity can't cover it (`fec_block_gave_up`); one NACK re-send.
- **Ping/RTT**: Pings never wait for a Pong (lost after 2 s), go out at uneven 350–650 ms gaps
  (`ping_gap_ms`), and `PongMatcher` votes over the last 4 Pongs — with a fixed cadence and no
  ping id, RTT > 500 ms locked onto RTT − 500. Residual ~1–6 % wrong matches; the real fix is a
  ping id (wire change).
- **Liveness**: media counts (`host_silent`: 5 s of nothing, or 15 s without control); the
  renderer no longer declares "stream stopped" itself — hold.rs sends `stopped 1|0` after 5 s
  without video while control lives (`video_stopped`). The renderer shows a "recovering" pill
  while the depacketizer waits for a keyframe/RFI (`win/mod.rs`, `stream/rtp.rs` `WAITING`).
  Under it, whose side the trouble is on (`src-tauri/src/link_cause.rs`): while packets are lost for
  good or the round trip is far over the usual, the app pings its own router twice a second and sends
  `linkcause wifi24|wifi|wired|beyond|none`. Two slow or lost pings of the last ten blame the own link
  until 10 s pass without trouble; six good ones say "beyond"; a router that never answers says nothing.
  Only the viewer's side is measured: "beyond" is the internet or the host.
- **ABR inputs**: `Sample.recv_bytes`/`window_ms` = first-copy video payload per window
  (goodput). Soft pins: the first request asks for `ctl.point()`, not the pick; a shortfall
  toast ("the link can't carry your pick") at most once per 30 s (`shortfall_due`).
- **Path changes both ways** (relay to direct, and the core watchdog's direct-to-relay
  fallback): `ctl.path_changed` with `path_cap_kbps` (relay cap only while relayed).
  `adapt_memory.rs` keys the per-peer hint by path class `lan`/`wan`/`relay` (100.64/10 = wan;
  old peer-only entries dropped) — a LAN rate seeding the mobile session started the collapse.

## Bad-link stability (2026-11-15, LOCAL, unpushed, untested on the field link)

Evidence: a game session over a phone USB tether (stalls to 0.8–1.8 s RTT, ~20 % reordering,
5 % loss bursts) collapsed 14 → 0.33 Mbit and re-flooded the link with keyframes. Controller
side (stall vs congestion, mobile start, adaptive off): pulsar-core `docs/adaptive-streaming.md`.

- **Route detection** (`src-tauri/src/mobile_link.rs`, once per session start): the adapter the
  route to the peer leaves on (behind ZeroTier / a VPN: the default route's) — Windows
  `GetBestInterfaceEx` + `GetAdaptersAddresses` (IfType 243/244, "Remote NDIS", "Apple Mobile
  Device Ethernet", "Mobile Broadband"), macOS `route -n get` + `networksetup` hardware port
  ("iPhone USB"), Linux the default route's driver (`rndis_host`, `ipheth`, `qmi_wwan`,
  `cdc_mbim`) / `DEVTYPE=wwan`; everywhere a 172.20.10.1 gateway (iPhone hotspot). Mobile →
  `adapt::Config::mobile` (start ≤ 6 Mbit, gentler climb). Log: `adaptive controller seeded …
  path=wan/mobile link=mobile link_why=…`. `PULSAR_MOBILE=0|1` overrides.
- **Intra refresh on a bad link** (`play.rs` `ir_bad_link`): a Windows game session over WAN /
  mobile / start RTT ≥ 30 ms to a host advertising `FEAT_IR` (NVENC SDK) starts in
  `LossRecovery::IntraRefresh` — the wave heals a loss, no keyframe; the renderer gets `ir 1`
  and `rfi 0` (NVENC turns RFI off under IR anyway). LAN keeps RFI. **Opt-in (`PULSAR_IR=1`)
  since 8336dd2**: its first tether session froze for good after the first unrepaired hole —
  see "IR / RFI freezes" below; back on by default once a real-link session confirms the fix.
- **IR / RFI freezes on the tether (fix/ir-freeze, reproduced headless 2026-11-15)**:
  - *HEVC + intra refresh*: the Media Foundation HEVC decoder MFT outputs NOTHING once a
    reference is missing — every later AU in, no picture out, until an IDR an IR stream never
    sends (x265 IR variants with/without TMVP, ref 1–3, recovery-point SEI: all the same; H.264
    conceals). Fix: `stream/hevc.rs` `Conceal` — on an IR resume the depacketizer queues, per
    skipped picture order count, a stand-in (the last picture's slices with the missing
    `slice_pic_order_cnt_lsb` patched in; `take_stand_ins`, `AccessUnit.conceal` = decode, never
    show). Windows only (`rtp::HEVC_CONCEAL`). Safety net: `recovery::DecodeStall` — 6 AUs over
    250 ms without a picture → `vidsink-needidr` (re-asked ≤ 1/s); a rebuilt decoder (`health.rs`)
    asks for an IDR too (it waited for one forever on an IR stream).
  - *RFI on a reordering path*: a hole was reported after a fixed 3 ms, so every packet the
    tether delivered 5–60 ms late became an invalidation + recovery frame, and release-at-tag
    then skipped past packets still in flight (reordering turned into loss): 11–13 fps, 0.5–1 s
    freezes with ZERO loss. Now `Reorder::report_after` = 1.25 × the observed reorder lateness
    (peak, halves every 2 s; 3–100 ms; a hole given up on is reported at once, only the head
    hole), release-at-tag skips reported holes only, the recovery wait is
    max(150 ms, 1.5 RTT + 50 ms).
  - Harness (scratch, not in the repo): pre-encoded x264/x265 IR clips → Python RTP sender with
    the host's packetizing + RFI tag / IDR answers → impairment (20 % of packets 5–60 ms late,
    0.75 loss bursts/s of 10–40 packets, optional 600 ms stalls) → pulsar-render off-screen with
    `PULSAR_FRAMELOG=1` (`fl a|d|s|h` lines) → longest gap between presented pictures. Before →
    after, 30 s each: HEVC IR permanent freeze → 50 fps, max gap 190 ms, 4 % of the time in
    >100 ms gaps; H.264 RFI 13 → 51 fps, max 660 → 316 ms, 61 → 12 %; reorder-only RFI 12.5 →
    57.5 fps, max 513 → 73 ms; LAN unchanged (60 fps, 20 ms). RFI keeps a freeze of report +
    RTT per lost hole (it drops the frames up to the recovery frame); IR shows a concealed,
    healing picture instead.
- **Fast drop** (`hold.rs` `fast_drop_on` / `fast_drop_wait_ms`): game mode, median RTT ≥ 35 ms
  (off < 25), RFI or IR → the renderer's `maxdelay` is the reorder / FEC wait + one frame + 10 ms
  (30–80 ms) instead of the RTT-based repair window, the sweep writes holes off at the same
  time, and no NACK is sent (`nack_on`) — Moonlight-like: the hole's frame is dropped, RFI / IR
  heals it, later frames are not held for a repair that needs ≥ 1 RTT. Remote desktop keeps the
  repair window. Log: `game mode, high RTT: holes dropped fast …`.
- **"Otomatik ayar"** (Settings → Görüntü + native menu Yayın row after the bitrate,
  `ui.autoAdjust`, `start_remote_play` `auto_adjust`, `set_play_auto_adjust` →
  `Restream::AutoAdjust`, renderer `autoadj 0|1` / `ov set autoadj on|off`): off = the picks
  stay fixed (`stream_point` = the top rung; bitrate = the pick, or `fixed_rate_kbps()` — the
  proven / last good rate — on "Otomatik", shown as "Otomatik · N Mbit" on the bitrate row);
  FEC / NACK / RFI / IR keep working, the recovery flip too. Back on: `set_adaptive(true)` +
  `set_target(current)` + the pins re-applied.

## Pen and touch on the Windows renderer (2026-11-14, untested on pen / touch hardware)

The video child window covers the webview, so a stylus or a finger on the video reaches
only the renderer, as `WM_POINTER*` (`src/win/pointer.rs`). The app tells it what the host
injects with `pentouch <pen> <touch>` on stdin (sent at spawn and respawn next to `ptrfree`,
from `kbdhook::pen_touch_line(host_pen, host_touch)` with the play's own host features). While
control is engaged and the overlay is closed, those
messages are answered (no mouse is synthesized from them) and reported on stdout:

- `pen <x> <y> <pressure> <tilt_x> <tilt_y> <twist> <flags>` — 0..1 of the video rect
  (`vidsink-vrect`), flags bit 0 in range, 1 contact, 2 eraser, 3 barrel;
- `touch <id>,<x>,<y>,<pressure> …` — every finger of the frame (`GetPointerFrameTouchInfo`,
  one line per frame id); a bare `touch` = all lifted.

`engaged 0` and `open` print the lifts for whatever is still down. `render_stats.rs`
(`parse_pen_touch`) turns the lines into `InputEvent::Pen` / `Touch` on the session's input
channel. For a host without `pen` / `touch` nothing changes: the renderer leaves the messages
to `DefWindowProc` and the mouse hook forwards the synthesized mouse as before.

## Picture upscaling (Settings → Görüntü → Görüntü iyileştirme)

`ui.upscale` = off (default) | auto | fsr | ai | sgsr → `set_upscale` → renderer stdin `upscale <mode>`
(seeded with the other renderer lines at spawn / respawn).

- **Windows** (`crates/pulsar-render/src/win/present.rs`, `fsr.rs`): only when the Blt scales
  UP. `ai` / `auto` on NVIDIA or Intel = the driver's own super resolution through the
  VideoProcessor stream extension (NVIDIA RTX VSR, Intel VSR — the Moonlight technique);
  `fsr` or any other GPU = AMD FSR 1: the VideoProcessor converts into a source-sized texture,
  EASU scales it, RCAS sharpens into the back buffer. Shader failure → plain scaling, never
  black. `cargo test -p pulsar-render fsr` compiles the HLSL. `sgsr` = Snapdragon GSR 1
  (`win/sgsr1.hlsl`, one pass), offered as "Snapdragon GSR" (settings + native menu; never
  picked by `auto`). `PULSAR_UPSCALE=off|auto|fsr|ai|sgsr` pins the mode over the setting
  (diagnostics, Windows / Linux / macOS).
- **macOS pulsar-render** (`crates/pulsar-render/src/mac/metal.rs`, `metalfx.rs`; choice =
  `view::pick`, unit-tested): only when the picture is scaled UP. `ai` / `auto` = Apple's
  **MetalFX spatial scaler** (`MTLFXSpatialScaler`, macOS 13+) when the system has MetalFX and
  `supportsDevice:` says yes — the analogue of NVIDIA/Intel VSR on Windows. MetalFX is NOT
  linked: `dlopen` + the Objective-C runtime, so the binary still starts on macOS 12 and older.
  The YUV pass draws the crop into a source-sized texture, MetalFX scales it (perceptual colour
  mode), a 1:1 blit puts it on the drawable. A size MetalFX refuses a scaler for falls back to
  FSR at that size. `fsr` / `sgsr` (SGSR is not ported to Metal) or no MetalFX = FSR 1 (the
  Windows HLSL ported to MSL, compiled at run time): EASU scales, RCAS sharpens onto the
  drawable; plain scaling if a pipeline does not build. The overlay shows "MetalFX" / "FSR".
  VideoToolbox's low-latency super resolution (`VTLowLatencySuperResolutionScaler`, macOS 15+)
  is not used: it is ML-based, frame-to-frame, and costs far more than a spatial pass.
- **mpv** (the macOS and Linux mpv fallbacks): `--glsl-shaders=<temp>/pulsar-fsr.glsl`
  (`native_view/FSR.glsl`, AMD FSR 1.0.2 MIT, agyild's port) for any mode but off.
- **Linux pulsar-render** (`crates/pulsar-render/src/gl_fsr.rs`): the presenter's draw (any
  decode path) is redirected into a stream-sized FBO texture, EASU scales it into a second one,
  RCAS sharpens onto the screen; GLSL ES 1.00 (guarded divisions instead of bit-cast
  reciprocals). `sgsr` runs Snapdragon GSR 1 in one pass instead (`crates/pulsar-render/src/
  sgsr1.glsl`, GLSL ES 1.00, bilinear source, `textureGather` emulated with 4 texel-centre
  fetches); if its shader does not build, FSR runs. `auto` / `fsr` / `ai` = FSR (no vendor AI
  upscaler on Linux). The menu's stream line names the one really running (`FSR` / `SGSR`).
  Not on the KMS zero-copy (game-mode lease) path, which bypasses GL: the decoded dmabuf goes
  straight to a plane and the display controller scales it — a shader pass there would need a
  GL composite into a scanout buffer, i.e. no longer zero-copy (by design, not done).
- **SGSR math** (both `sgsr1.glsl` and `win/sgsr1.hlsl`): the 2025 revision of upstream's GLSL
  mobile shader — std = 2.181818 / sum, distance weight 0.55, luma change limited to ±23/255.
  Upstream's HLSL still has the 2023 math (std = (10.14185 / sum)², weight 0.5, no limit): on
  desktop text it breaks glyphs into jagged dark halos (the 2026-11-13 result, reproduced).
  **A/B 2026-11-15** (Windows, Adreno X1, headless harness: renderer in an off-screen
  never-activated window, a still UI test picture streamed as H.264 crf 4, PrintWindow grabs;
  1280x720 → 2560x1440, 1600x900 → 2560x1440, 1920x1200 → 2880x1800; reference = Lanczos of the
  renderer's own 1:1 grab): the 2025 math has NO ring past the source's local 3x3 range (FSR
  has a few), the fewest darkened background pixels next to dark-on-light text (2.3–3.0 % vs
  FSR 5.3–7.7 %, plain 25–29 %), the best PSNR on text and lines, and photos untouched (FSR
  over-sharpens them, edge energy ×2). Sharpness sits between plain scaling and FSR (edge
  energy vs reference 0.79–0.89 against 0.68–0.79 plain, 0.88–0.94 FSR); diagonals step a
  little. The 2023 math on the same input: PSNR −5…−18 dB, SSIM 0.55–0.92. Not tested: a real
  stream (codec noise, ClearType colour fringes) and the Linux GLSL on hardware. macOS: the mac
  renderer can reuse `sgsr1.glsl` as is (GLSL ES 1.00 body; needs the prelude `gl_fsr.rs` PRE provides:
  `uv`, `tex`, `con0`) or translate it to Metal.
- ABR: with an upscaler on, game mode uses `min_kbps_scale = 1.25` (gives resolution up earlier).

## HDR10 on the client (2026-11-15, LOCAL branch `feat/hdr`)

A host's HDR stream is HEVC Main10 / AV1 10-bit, BT.2020, SMPTE ST 2084 (PQ), limited range.
Every renderer shows it with the same tone curve when the output is SDR: PQ → nits → BT.709 →
identity up to 80 % of the reference white, a roll-off that puts the peak on 1.0 → sRGB
(`win/hdr.rs::roll_off`, mirrored in MSL and GLSL). Reference white and peak are the HOST's SDR
content brightness and monitor peak (`DataMsg::HdrMeta` → `hdrref <sdr> <peak>` stdin line →
`hdr_ref.rs`), so the streamed desktop is as bright as on an SDR stream whatever the host's
slider says; 203 nits (BT.2408) / 1000 nits until the host sends them. The probe field
`ten_bit` gates the request per codec (see host-encode.md "HDR10"); it must mean "this
renderer really decodes AND presents that codec's 10-bit stream without making it worse".

| Client | Decode | Output | Status |
| --- | --- | --- | --- |
| Windows | MF picks P010 when the decoder lists it ahead of NV12; PQ from `MF_MT_TRANSFER_FUNCTION` (unset on 10-bit = PQ). Probe decodes `testdata/test-hdr10.*` on its own thread under a 4 s budget, after the MFT enumeration (a wedged driver only clears `ten_bit`, never the base caps). | P010 skips the VideoProcessor (its HDR colour-space support is optional per driver) → `win/hdr.rs` shader; a P010 picture the decoder does not flag PQ is drawn as BT.709 SDR (`ps_709`). Monitor in HDR mode (`IDXGIOutput6` colour space): checked at most every 500 ms with `MonitorFromWindow` + a cached factory's `IsCurrent()`, outputs re-walked only on a change; a swapchain that refuses HDR10 is latched SDR until the display setup changes (no ResizeBuffers retry hitch). HDR monitor: swapchain R10G10B10A2 + `RGB_FULL_G2084_NONE_P2020`, PQ passes through, egui re-encoded to PQ at 203 nits. SDR monitor: tone-mapped, then FSR / SGSR (the GPU's VSR is a VideoProcessor feature → FSR there; own failure flag, the overlay names the upscaler that really runs). | Real NVENC HDR10 stream decoded + tone-mapped on the Snapdragon laptop (ignored test `real_hdr10_stream_decodes_and_tone_maps`). HDR10 swapchain switch untested (no HDR monitor here; no windows opened). AV1 10-bit untested (no AV1 MFT on the test laptop). `PULSAR_HDR_OUT=0/1` forces SDR / HDR output, `PULSAR_DEC_10BIT=0` keeps NV12. |
| macOS | VideoToolbox; a format description tagged PQ asks for x420 / xf20 first (8-bit first otherwise). PQ from `kCVImageBufferTransferFunctionKey`. Probe really decodes `testdata/test-hdr10.*`: `ten_bit` only for a 10-bit picture tagged PQ. | `video_fs` tone-maps every PQ-tagged frame (8 or 10 bit) to the 8-bit SDR layer. True HDR output (EDR: RGBA16Float `CAMetalLayer`, `wantsExtendedDynamicRangeContent`, PQ / extended-linear colour space) is not wired. | cargo check aarch64-apple-darwin only; MSL not compiled here. |
| Linux | **`ten_bit` is reported false** (the client never asks for HDR): on every path but one the picture would be worse than the SDR stream with no HDR benefit (the output is 8-bit SDR anyway). Software decode and every hwaccel readback of the libav build go through a single-threaded CPU 10 → 8-bit shift (`video.rs::ten_bit_to_8`; several ms per 1080p frame, and 8-bit PQ bands worse than 8-bit sRGB). rkmpp / v4l2m2m (Orange Pi, RK3588) hand 10-bit out as NV15 / AFBC dmabufs with no import path, and the kiosk's KMS plane has no PQ handling. VAAPI's two-layer R16 + GR1616 dmabuf and the CUDA interop (P010) keep 10 bits to the tone-map; unverified on hardware → `PULSAR_LINUX_TEN_BIT=1` advertises HEVC / AV1 10-bit for that test. A stream that is HDR anyway (`PULSAR_HDR`, an old host) still shows right: readback copies the frame props (`av_frame_copy_props`, the PQ tag survives), PQ frames take tone-mapping twins of all four GL programs (`pq_fragment`, `hdr_ref` uniform), and the DRM-lease KMS plane declines PQ frames (`kms_lease::frame_ok`) so they take the GL path. The external-OES path only fixes the transfer (the driver's matrix converts YUV). X11 / EGL has no HDR output; Wayland colour management could take PQ — not wired. | Not compiled here (no Linux build on this machine), untested on hardware. |

## macOS renderer (`crates/pulsar-render/src/mac/`, 2026-11-14, UNTESTED on Mac hardware)

Written and type-checked on Windows (`cargo check --target aarch64-apple-darwin -p
pulsar-render`); never run on a Mac. The macOS analogue of `win/`:

| File | Does |
| --- | --- |
| `mod.rs` | args, the stdin protocol (copied from `win/mod.rs`), the AU queue (`AU_SOFT_CAP` / `AU_HARD_CAP` / `AU_BURST`, `OverflowLog`), pacing, stall / recovering, device-loss rebuild, the event loop |
| `decode.rs` | VideoToolbox: real-time `VTDecompressionSession`, synchronous drive, IOSurface-backed Metal-compatible NV12 / P010 out; `--probe` JSON (`VTIsHardwareDecodeSupported`) |
| `bitstream.rs` | pure: Annex-B → parameter sets + 4-byte-length samples; AV1 OBUs sized, TDs dropped, `av1C` from the sequence header; `needs_session` (when the VT session is rebuilt) (tests run on every host) |
| `metal.rs` | `CVMetalTextureCache` (no copy) → YUV→RGB shader (BT.601/709/2020 from the buffer's attachment, video/full range, 8/10-bit) → `CAMetalLayer`; FSR EASU + RCAS; MetalFX pass + blit; the egui painter |
| `metalfx.rs` | MetalFX spatial scaler through `dlopen` + `msg_send!` (no link-time dependency) |
| `view.rs` | pure: fit / stretch / original, rotation (quad UVs), upscale mode + `pick` (MetalFX / FSR / none), YUV constants (tests on every host) |
| `window.rs` | the panel + `CVDisplayLink` refresh counter |
| `../health.rs` | when a decoder without output is replaced or given up (shared with Windows) |
| `ffi.rs` | hand-written CF / CM / CV / VT / CG-window-list bindings |

- **Why a panel, not a child window:** macOS has no cross-process child windows (an `NSView`
  can't go into another process' window, `addChildWindow:` needs an `NSWindow` of the same
  process). The renderer is an accessory app (no Dock icon) owning a borderless
  NON-ACTIVATING `NSPanel` at the normal level, ordered directly above the app window
  (`orderWindow:NSWindowAbove relativeTo:<windowNumber>`), re-ordered within 30 ms when
  something comes between them. Its frame = the app window's bounds from the window server
  (`CGWindowListCopyWindowInfo`, polled ≤ every 8 ms; no permission needed for bounds) + the
  session tab's rect. Hidden while the app window is off screen (minimized / another Space),
  on a 0×0 rect, and before the first picture (`--hold-reveal` + `reveal` as on Windows).
  `CanJoinAllSpaces | FullScreenAuxiliary` so it follows a full-screen app window.
- **App side:** `play.rs` spawns it with `--wid <windowNumber>` (`process::window_hwnd` /
  `render_parent`, read on the main thread), `viewrect` is in **points** (CSS px) on macOS
  (`io_cmds::native_view_rect`), tab tear-off sends `reparent 0x<windowNumber>`
  (`tabwin::move_video`), codec / monitor switches respawn it (`respawn_render_for_codec`), and
  `caps.rs` takes the decoders from its `--probe`. A system-installed mpv only plays
  when the renderer fails to start (nothing is bundled for that).
- **Input:** the keyboard never leaves the app (the panel is never key). The panel ignores the
  mouse — clicks reach the app's session view, which already does click-to-control and the
  remote pointer on macOS — except while the overlay is open or the pointer is on the
  closed-state overlay button (`wants_mouse`, polled every pass). So there is no `key`,
  `hkey`, `ov kfocus` or `ov engage` line on macOS.
- **Pacing:** the refresh clock is a `CVDisplayLink` on the panel's display; the layer
  presents without vsync (`displaySyncEnabled = false`) so presentation never throttles
  decoding (the Windows `DO_NOT_WAIT` rule). A hidden panel is never drawn (its drawables would
  never come back), but its frames are still counted (`vidsink-fps`) — the app reveals off them.
- **GPU loss / GPU switch:** a failed command buffer, or the panel moving to a display driven by
  another GPU (`CGDirectDisplayCopyCurrentMetalDevice`, checked once a second), rebuilds Metal
  + egui in place every 500 ms until it works; the VideoToolbox session is kept, a keyframe is
  asked for. A lost VT session (`kVTInvalidSessionErr`, e.g. after sleep) is rebuilt on the
  NEXT AU, keyframe or not, from the kept SPS/PPS/VPS or AV1 sequence header
  (`bitstream::needs_session`): an intra-refresh / RFI stream heals itself (a few broken
  pictures until the refresh wave has passed) instead of freezing until an IDR; an IDR is still
  asked for every 500 ms while decoding fails.
- **Autorelease pools:** the renderer never runs `-[NSApplication run]`, so it drains its own
  pool: every `event_loop` iteration and the startup run inside `objc2::rc::autoreleasepool`.
  Without that, NSEvents, command buffers, encoders and above all the `CAMetalLayer` drawables
  are never released — the drawable pool runs dry, `nextDrawable` blocks for its 1 s timeout
  and the video freezes, and memory grows every frame. Keep any new AppKit / Metal call inside
  the loop body (or its own pool).
- **Errors to the user:** when pulsar-render and mpv both fail (Windows: when pulsar-render
  fails — there is no fallback renderer), `play.rs` sends
  `!@session.rendererFailed` on `host-stats`; the UI maps `!@<key>` through i18n
  (`media.svelte.ts` `statsVideoError`) and shows it as the session's video error.
- **Orphans:** no job object on macOS — the renderer exits when its parent process changes.
- **Known limitations of the cross-process panel (inherent, not fixable from the renderer):**
  when the app window is clicked in front of the panel, the panel can be hidden behind it for up
  to ~30 ms until the re-order runs (a short flicker); moving / dragging the app window makes the
  panel follow with ≥ 8 ms lag, because the window server is polled (no cross-process
  window-move notification exists without Accessibility permission).
- **Not done / unverified:** HDR10 (PQ) is tone-mapped to SDR (no EDR output; HLG is shown as
  SDR — no Pulsar host sends it); every claim above is untested on
  hardware (window ordering against other apps, Spaces / full screen, Retina scale changes
  between displays, AV1 on M3, 10-bit HEVC, MetalFX on Apple silicon / its absence on Intel).
