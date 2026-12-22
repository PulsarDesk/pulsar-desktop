# Development

Build, test and release notes for pulsar-desktop. Back to the [README](../README.md).

## Encoders and decoders per platform

Every host degrades to software encode and every viewer to software decode when no
hardware path validates on that machine; a session that still shows no video says
why on the viewer (host verdict, first-frame watchdog) and in the app log
(Settings → General → *Open log folder*).

| Platform | Host (capture + encode) | Viewer (decode) | Status |
| --- | --- | --- | --- |
| Linux x64 (X11 / Wayland) | GStreamer in-process: NVENC, VAAPI, x264 — one-frame probe-validated | pulsar-render: GStreamer VAAPI, NVDEC, software; runtime fallback on zero output | the former FFmpeg path was verified (AMD iGPU + NVIDIA hybrid); the GStreamer path is not yet |
| Linux ARM64 (Raspberry Pi, Orange Pi / RK3588) | rkmpp (RK3588), x264; KMS zero-copy path optional | pulsar-render: DRM_PRIME zero-copy (rkmpp, v4l2) or software | exercised on RK3588 / Pi during development |
| Windows x64 | native DXGI + NVENC (SDK-validated), Media Foundation (AMD, Intel); an installed ffmpeg as the fallback chain | pulsar-render: Media Foundation (DXVA) with sync-MFT rebuild | verified on NVIDIA + Intel; AMD via the same probe path |
| Windows ARM64 (Snapdragon X) | native DXGI + Media Foundation; an installed ffmpeg as the fallback | Media Foundation inbox decoder | best-effort CI build, no test hardware yet |
| macOS (Apple Silicon, Intel) | ScreenCaptureKit + VideoToolbox; an installed ffmpeg as the fallback | pulsar-render (VideoToolbox + Metal); a system mpv as fallback | builds in CI, not yet verified on hardware |
| Android | — | MediaCodec ([pulsar-mobile](https://github.com/PulsarDesk/pulsar-mobile)) | verified |
| iOS | — | VideoToolbox (pulsar-mobile) | not yet verified |

## Layout

```
pulsar-desktop/
  src/                    # SvelteKit frontend (app shell, screens, WebCodecs viewer)
  src-tauri/              # Tauri commands bridging the UI to the engine (pulsar-tauri)
  crates/
    pulsar-render/        # native video renderer (MF / VideoToolbox / GStreamer decode)
    pulsar-capture/       # screen capture + encode (DXGI/WGC/NVENC on Windows)
  scripts/                # fetch Windows drivers, version stamp, update manifest
```

The shared engine is a git dependency —
[`pulsar-core`](https://github.com/PulsarDesk/pulsar-core) (with
[`pulsar-proto`](https://github.com/PulsarDesk/pulsar-proto) and
[`relay`](https://github.com/PulsarDesk/relay)).

## Run & build

```bash
bun install
bun run tauri dev        # run the real app (Rust + webview) — NOT `cargo tauri`
bun run tauri build      # package installers (no ffmpeg inside: an ffmpeg on PATH is only a fallback)
bun run dev              # UI only in a browser (uses the mock)
```

## Test

```bash
cargo test               # headless crate suite (pulsar-capture)
bun run test:unit        # SvelteKit components
```

## Releases

`release.yml` builds signed installers for Windows / macOS / Linux (x64 + ARM64) and
a rolling auto-update manifest, then attaches them to a GitHub Release cut by
semantic-release (tag + release, no commit-back). The installer matrix is opt-in —
set repo variable `ENABLE_DESKTOP_RELEASE=true` and the `TAURI_SIGNING_PRIVATE_KEY` /
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD` secrets.

