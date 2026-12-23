# Audio streaming (host → client)

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Audio streaming (host → client)

A second Opus/RTP stream parallel to video. Implementation lives in
**pulsar-core `audio/`**; this repo spawns it from `src-tauri/src/host/handlers.rs`
(`start_audio_and_mute`) and the modules in `src-tauri/src/host/handlers/`. No capture needs an
ffmpeg CLI; an installed one is the last fallback, always in stereo.

- **Windows default: process loopback, Exclude mode** — every process except
  Pulsar's own tree (`spawn_process_loopback_audio` with
  `ProcessLoopbackMode::Exclude` and our PID). It taps the app streams *before*
  the endpoint volume and mute, so a host muted or at 0 % still streams full-level
  audio. Measured on the Realtek host muted at 0 %: endpoint loopback = pure
  silence, process loopback = a test tone at −14 dBFS. 48 kHz f32, in stereo
  while the output is stereo and in the output's own channels when it has more (below); Win10 20H1+. A launched game / picked window uses Include mode on
  its PID instead. Also used while a host-silent redirect to the virtual sink is
  armed: the host's volume slider is then the sink's, and that sink's endpoint
  loopback neither ignored it (−12 dB at 0.41 → 0.10) nor ran in real time
  (46.8k–56.4k samples/s, measured) — game-mode crackle.
- **Virtual DualSense plugged → default-endpoint loopback**
  (`host/handlers/ds5_route.rs`, logic in pulsar-core `audio/endpoint_route.rs`).
  Process loopback is endpoint-agnostic: what a game renders to the pad's own
  endpoint ("Speakers (N- DualSense Wireless Controller)", ch 1/2 speaker, 3/4
  haptics) was played in the client's audio (verified 2026-11-11). While a usbip
  pad is up on this host (`ds5::host::audio_pad_plugged`), the stream comes from
  the default render endpoint's loopback instead, divided by its master
  attenuation (`GetMasterVolumeLevel` dB — not the slider scalar, which is an
  audio taper; 1.0 for an endpoint with hardware volume), polled every 20 ms,
  glided over 10 ms, clamped to ±1. Process loopback keeps running and stays
  the source when: the endpoint is muted or at 0 (nothing to recover; the pad
  audio leaks then, accepted), the default IS a DualSense endpoint, the endpoint
  capture fails (retried with 2 s…60 s backoff) or isn't 48 kHz, or an
  Include stream (launched game / picked window) runs next to another
  in-process stream on the host (same-host co-op keeps per-app isolation). A
  lone Include stream does switch: it then carries the whole system mix, not
  just the game. Both captures write one encoder through a mux — only the
  active source passes, switched once the endpoint capture delivers PCM, so a
  switch never doubles; the old source fades out over 5 ms and the new one in
  (`SwitchFader`), so it doesn't click. With a **host-silent redirect armed**
  (game mode's usual case), or the virtual sink picked by hand, the default is the virtual sink, whose slider is the
  host's volume (compensated the same way) and whose loopback isn't real-time
  (above): it is paced — no silence fill, `DriftResampler` jitter buffer (30 ms
  target, +5 ms per underrun up to 60 ms, back down after 30 s calm; ratio =
  measured source rate ±3 % (idle time does not count, or the next sound plays
  flat) × a ±0.5 % fill trim; crossfaded drop past target +
  60 ms; faded silence on underrun) drained by a wall-clock pacer in 5 ms
  blocks. Stats every 10 s: `audio: virtual-sink jitter buffer`. A default-device change restarts the
  endpoint capture on the new id (process loopback meanwhile). The endpoint is
  never opened while muted (latched silence, below). Only the in-process
  encoder path does this, in stereo and in surround; the ffmpeg fallback does not.
- **Encoded in-process** (`host/handlers/opus_rtp.rs`): libopus, 10 ms frames,
  128 kb/s, RTP PT 97 to the same destination; stops when the session's
  `ProcEpoch` moves (re-stream / teardown). ffmpeg reading the PCM from a pipe
  held it in 85 ms lumps (its raw-PCM demuxer reads 4096-sample packets; no
  flag changes that) — ~85 ms extra delay and bursty packets. ffmpeg remains
  the fallback if the encoder can't start.
- **Fallback: WASAPI loopback** of the default render endpoint (the
  OBS/Sunshine approach — no virtual-audio-capturer/Stereo Mix needed). Used
  when process loopback fails to start. Without an ffmpeg CLI it feeds the in-process encoder
  (`endpoint_pcm.rs`); with one, a Rust thread still pipes PCM into ffmpeg `pipe:0`, which does
  Opus/RTP (with the 85 ms lumps above). Silence-filled so the timeline tracks
  wall-clock.
- **A stereo client of a 5.1 / 7.1 output**: see "Stereo from a wide output" below. **A client that
  asked for 5.1 / 7.1**: see "Surround".
- **Audio quality** (`StreamReq.audio_quality`, `AudioQuality`): Standard =
  Opus 128 kb/s, High = Opus 320 kb/s, Raw = uncompressed L16 (RTP PT 98, 5 ms
  / 960 B packets, ~1.6 Mb/s) from the in-process encoder; hosts that can send
  Raw advertise `audio_raw`, ffmpeg paths send High instead. The client's
  "Otomatik" (`play.rs` `auto_audio_quality`) picks Raw on a LAN the probe
  measured at ≥15 Mbit/s (and not when this client's route to the host is Wi-Fi:
  `mobile_link::wifi`), High at ≥3 Mbit/s, else Standard; the pick is
  Settings → Görüntü / the session menu's Ses view (a re-stream). The host's
  audio forwarder passes PT 97 and 98 only.
- **macOS system mix (2026-11-14, LOCAL, untested on macOS hardware)** — ScreenCaptureKit audio
  (pulsar-core `audio::run_system_audio_capture`, macOS 13+): every app except Pulsar
  (`excludesCurrentProcessAudio`), 48 kHz stereo f32, silence written while SCK sends nothing so
  the timeline keeps moving. No BlackHole / virtual device; needs the Screen Recording
  permission. Default whenever no AVFoundation device is named (`audio_loopback()` is now true
  on macOS for an empty / `loopback` / `system` device) and also with a host-silent redirect
  armed (SCK taps the apps, not the output device). Encoded by the same in-process Opus/L16
  encoder as Windows (`handlers/opus_rtp.rs`, `spawn_system_audio_mac`), ffmpeg on its stdin as
  the fallback. Stereo only, also for a client that asked for surround (below); macOS < 13 or a
  start failure keep the
  AVFoundation input below (`AvFoundation(0)` is usually the microphone). The idle silence
  follows the wall clock (frames owed since the idle stretch began minus frames written). A
  `system` / `loopback` / `wasapi` sentinel is never passed to ffmpeg as a device name:
  `audio_input()` maps it to the OS default.
- **Linux (2026-11-15, LOCAL, untested on Linux hardware):** the pulse source (default
  `@DEFAULT_MONITOR@`, the host-silent null sink's `.monitor`, or a named source) is read by
  `parec --raw --format=float32le --rate=48000 --channels=2 --latency-msec=10` into the same
  in-process Opus / L16 encoder (`spawn_pulse_audio_linux`), so Linux hosts advertise
  `audio_raw` too. ffmpeg `-f pulse` stays the fallback (no `parec` /
  pulseaudio-utils (the packages recommend it), `PULSAR_LINUX_PAREC=0`, or a `parec` that ends without data or delivers
  none in 3 s (then killed) — its reader thread starts the fallback itself, under the `procs`
  lock and only for the same stream generation, `process::spawn_tracked_current`; `parec` dies
  with Pulsar like every tracked child) and now reads 10 ms fragments (`-fragment_size 1920
  -fflags nobuffer`; the server-sized ~50 ms ones delayed every packet). Whether a capture
  of `@DEFAULT_MONITOR@` follows a default-output change mid-stream is not verified (it is
  resolved when the stream connects; a re-stream picks the new default).
- **A capture device picked by name** (`Config::audio_input`, Settings → Streaming → Audio source;
  2026-12-22, not run on hardware): Windows and macOS record it with SDL3 into the in-process
  encoder (`host/handlers/named_source.rs`), Linux names a pulse source for `parec`. The Windows
  list (`list_audio_sources`) is SDL's recording devices, whose names are the endpoint names
  DirectShow has too, so a saved choice keeps working; an installed ffmpeg adds its DirectShow
  filters (`virtual-audio-capturer`). macOS lists nothing, as before: a hand-written name works
  now, and an AVFoundation index (the only form it had) counts SDL's list without an ffmpeg (the
  two orders were not compared). A device that is not found goes to an installed ffmpeg
  (`-f dshow` / `-f avfoundation`), else the system mix is streamed. One that disappears while it
  runs is silent until it is back. A device with exactly 6 or 8 channels is sent as surround to a
  client that asked for it.
- **Audio parity (2026-11-15, LOCAL, untested in a real session):** a client that sends
  `StreamReq::audio_fec` (media-over-session) gets Reed-Solomon parity next to the audio
  (`TAG_AUDIO_FEC`, pulsar-core `media::AudioFecEncoder`, built in the host's audio forwarder
  from the RTP stream whatever encoded it): RS(2+1) over 10 ms Opus, RS(4+2) over 5 ms L16 —
  ~20 ms per block, 50 % parity (+64 kbit/s on Standard). Every desktop host advertises
  `audio_fec`. The mobile host (Kotlin encoder, no forwarder parity) does not send it.

## Stereo from a wide output (Windows, 2026-12-23, tests only: not run on hardware)

A stereo process loopback of an output with more channels (real 5.1 / 7.1, a headset with virtual
7.1, the virtual sink kept wide by a surround client) is folded down by Windows, 13.6 dB too quiet
(measured on a 7.1 sink), front channels included. **Every release up to and including the one from
main `fb4adb5` has this:** its only process loopback asks for two channels.

- `surround_win.rs` now runs every client's sound. More than two channels at the output: process
  loopback in all of them, `remix.rs` `stereo_routes` makes stereo: front full, centre and surrounds
  -3 dB, LFE left out (pulsar-core's `downmix_frame`, for any speaker mask). Plain stereo sound gives
  the very packets a stereo output gives (tested). What adds up past full scale is turned down by the
  encoder's `Limiter`, which every stream has already: no added delay.
- **A stereo output stays on pulsar-core's stereo capture**, unchanged. Also a DualSense as the
  default output (its back pair is haptics).
- The downmix happens in each capture, before the DualSense `Mux` and the App-sounds mixer. That
  mixer cuts off at full scale, so remixed captures go through it at 1/8 (`REMIX_SCALE`).
- **Endpoint loopback** had no quiet fold (`StereoConverter` downmixes itself) but cut loud sums off
  before the limiter and knew only quad / 5.1 / 7.1; wide endpoints use the same downmix now, with the
  volume compensation before the sum. A pad as the default output gives its front pair only. The
  ffmpeg fallback keeps ffmpeg's downmix (same levels, checked).
- The output is looked at every second as for surround: a changed one is followed after 1 to 2 s with
  a new capture (sequence jump, a short dip). Until then a newly wide output is still quiet.
- **Which output is looked at:** the default one, since a process loopback hears the apps wherever
  that is; the host-silent virtual sink only while one is armed, and then only at the start and for an
  endpoint loopback. The session that armed the sink may leave before this one: the real output counts
  from then on, and an endpoint loopback of the sink is started again there.
- No capture of every channel: Windows' stereo as before (`no capture of every channel` in the log),
  not the endpoint loopback, which has the host's volume and Pulsar's own sound in it.
  `PULSAR_SURROUND_CAPTURE=endpoint` tries it for stereo clients too, `=0` gives the old capture.
- Not covered: a program playing into another, wide output while the default one is stereo; and a
  named capture device with 6 or 8 channels, which SDL folds to stereo about as quiet (front x 0.29 /
  0.21).

## Surround (5.1 / 7.1)

Only the PS5 app asks for it (its Surround setting: `StreamReq.audio_layout`); the desktop and
mobile clients ask for stereo, play stereo and get stereo. **Before 2026-12-22 no host ever sent
it:** ffmpeg refuses the stream ("Multistream opus not supported in RTP", checked with ffmpeg in
WSL), and the host capped every request at `Config.audio_layout`, which is stereo and has no
setting. The cap is gone: the client gets the layout it asked for when the captured output has more
than two channels, plain stereo otherwise. Never a third count: nothing in the stream names it.

- **Encoder** (`opus_ms.rs`): libopus's surround encoder through `opusic-sys` (the library the
  `opus` crate links), mapping family 1: 5.1 = 4 streams, 2 coupled, `[0,4,1,2,3,5]`; 7.1 = 5, 3,
  `[0,6,1,2,3,4,5,7]`; channels in Vorbis order (FL FC FR RL RR LFE / FL FC FR SL SR RL RR LFE).
  `ChannelLayout::opus_mapping()` of pulsar-core says identity: do not use it. Same settings as
  stereo (restricted low delay, 10 ms, VBR, complexity 10, PT 97), 256 / 450 kb/s Standard and
  510 / 640 kb/s High (Raw = High). A packet is held to `RTP_MAX_PACKET` (1136 B).
- **Remix** (`remix.rs`): by speaker mask into the asked layout. 7.1 into 5.1 adds the back pair
  3 dB down; 5.1 into 7.1 puts its pair at the sides; quad, 2.1, 7.1.4 keep their speakers.
- **Changing channels in a running stream**: `StreamLink` retires the old sink and jumps the
  sequence number by 0x4000, once per change however many captures were tried. A sink keeps the
  stream generation its session began with, so a switch that overlaps a re-stream ends. The PS5 app takes a stream for stereo after 8 packets its surround
  decoder refused and only looks again on `Repaired::Restart` (more than 64 ahead).
- **Windows** (`surround_win.rs`): process loopback in the output's own channel count and mask
  (own code, pulsar-core's asks for stereo) with the DualSense and App-sounds routing, then the
  endpoint loopback, then stereo. The endpoint loopback hears the host's mute and volume 0: stereo
  process loopback then, surround again after. A DualSense that became the default output (its back
  pair is haptics) counts as stereo. The output is looked at every second; a change seen twice
  restarts the capture. With host-silent armed the virtual sink is set to the asked layout, so
  games render surround on a PC with stereo speakers. `PULSAR_SURROUND_CAPTURE=process|endpoint|0`.
- **Linux**: the source's channels come from `pactl` (`pulse_channels`), `parec` records 6 or 8
  with a spelled-out channel map; the call echo is removed per channel. Decided when the stream
  starts: another default output needs a re-stream. A null sink armed by a stereo session stays
  stereo until it is released.
- **macOS**: stereo. ScreenCaptureKit records 1 or 2 channels (Apple's documentation of
  `SCStreamConfiguration.channelCount`; other values fall back to stereo). Core Audio process taps
  (macOS 14.2+) might give more; not done.
- **Tests** decode with the PS5 app's decoder settings, copied into `opus_ms::ps5`: a tone per
  channel (place, level), one channel at a time, loudest packets, stereo ↔ surround through the
  real `AudioRepair`, and on Linux the whole capture with stand-in `pactl` / `parec` scripts.
  `process_loopback_delivers_every_channel` (ignored, `PULSAR_TEST_SURROUND=1`) checks the real
  Windows capture without a sound: tones into the virtual sink only, set to 5.1 / 7.1 meanwhile.

## Client playback (every desktop platform)

Native and in-process, Moonlight's model: `src-tauri/src/native_audio.rs`.

- `viewer.rs` takes the audio RTP on a UDP port and broadcasts it in-process. No
  WebSocket; the webview never sees audio.
- The player decodes with **libopus** (`opus` crate → `opusic-sys`, built from
  source with CMake like SDL3). It conceals up to 5 lost packets (PLC) and
  restarts the decoder on a longer gap or a new stream.
- **Repair before decode** (pulsar-core `audio::AudioRepair`, shared with mobile): packets
  are put back in sequence order and rebuilt from the host's audio parity. A hole is held open
  for what the SDL queue covers minus one device pull and 5 ms (at most 40 ms; nothing while
  prebuffering), so the device never pulls a short buffer while it waits — a reordered packet
  or its parity fills it in order; past that it is concealed. Before, a
  packet one step late was concealed AND then dropped as late. Stats line: `late`,
  `recovered`.
- Output is an **SDL3** audio stream (10 ms device buffer requested). The queue
  is a sawtooth; its LOW point is held at a margin (`PULSAR_AUDIO_TARGETMS`,
  default 15 ms; +10 ms per dry burst — dry queues within 200 ms count once — up to
  120 ms, 60 ms on a wired LAN path (a Wi-Fi client keeps 120 ms for power-save / scan /
  mesh stalls; `client_wifi` is asked on every LAN path, `mobile_link::wifi`, which on Linux
  follows the route to the peer); back down only after 20 s without one, then −5 ms every 4 s,
  ~100 s from 120 ms, while stalls repeating inside 20 s keep the raise) by slowly nudging the rate
  (max ±2 %). Prebuffers before playing; flushes far past the target. The device
  opens on the first packet. `audio: player stats` every 5 s (in_hz, dry,
  flushes, gap_max_ms, q_ms, ratio).
- The old ±3 %-per-packet steering on the post-push level sat at +3 % (1030 Hz
  for a 1 kHz tone) with 114 dropouts / 478 clicks per 30 s — the crackle.
  Check audio with the tone test: host plays a 1 kHz WAV, the client's Pulsar
  output is recorded with process loopback (Include, its PID) and analysed.
- Stereo only: `opus` has no multistream decoder, and the client always asks for
  stereo.
- This replaced the webview path (WebCodecs + WebAudio over a loopback
  WebSocket, Windows/macOS) and Linux's ffmpeg → SDL3 subprocess.
- Live check: `cargo test -p pulsar-tauri native_audio -- --ignored` plays a
  quiet tone through the player and captures it back with process loopback.
- **DualSense headset jack** (`ds5/headset.rs`, Settings → Kumandalar → DualSense →
  "Kolun kulaklık girişi"): with headphones in a driven pad's jack, every decoded packet
  goes to that pad (`ds5::headset::tap`) and the client output stays silent; while the
  route is shed by auto-degrade the packets are dropped (never back to the laptop while
  the headphones are in). The last local packet fades out (5 ms), the first one after
  the route ends fades in and the SDL queue re-buffers. Pulsar has no other UI sounds.
  Every pad of the session with its headphones in gets the audio (each mixes its own
  pad-speaker/haptics stream); the laptop stays silent while any is routed. Per-pad level:
  the in-session menu's bars (`hpvol` stdin/overlay lines, `ui.headsetVolume`).
  Design: pulsar-core `docs/dualsense.md` ("Headset jack").

## Host policy

Config toggles: `transmit_audio`, `mute_host_audio`. **Game mode forces
`transmit` on but NOT `mute_host`** (`AudioSettings::policy`, unit-tested). This
caveat applies to the endpoint loopback fallback only: on common codecs the WASAPI loopback tap is post-mute/post-volume, so a capture
opened *into* a muted endpoint latches **pure silence** (verified live, −91 dBFS,
fixed 2026-06-13). Never force-mute the captured endpoint; user-set `mute_host`
is still honored (mid-session muting is safe). Windows mute = endpoint **mute
flag**, NOT volume-0. Un-muted on teardown.
Mic side-channel PCM (s16le 48 kHz mono, `DataMsg::Audio`): captured with
`src-tauri/src/mic_capture.rs` (below), played with `pcm_out::voice_sink` (SDL3 on every OS,
the old `audio_io::spawn_audio_player` process — Linux only — as the fallback). Before
2026-11-17 the host played it ONLY through that Linux process: Windows / macOS hosts never
played the client's mic.

## Voice calls (2026-11-17, LOCAL, untested on hardware)

Phone-style, either side can call (`src-tauri/src/call.rs`; the protocol/state machine and the
built-in tones are pulsar-core `call.rs`, shared with mobile, which supports calls as client
and host too). Host: the phone button on a row
of the connections window. Client: in-session menu → Audio, first row. Signalling is
`DataMsg::Call(CallSignal)` (pulsar-core: `Ring` / `Accept` / `Decline` / `Cancel` / `End`; old
peers ignore it, so a ring to them rings out → "No answer"). The callee hears the ringtone
(`ringtone.rs`: synthesized `classic` / `chime` / `pulse`, `none`, or a `custom` file decoded
in-process with symphonia, an ffmpeg on PATH only for formats it lacks; Settings → Display → Audio, `ui.ringtone` / `ui.ringtonePath`, pushed with
`set_ringtone`) and gets a sticky toast card with Answer / Decline (`toast.rs` `call_card`,
`ToastWindow.svelte`) on both sides; the client also gets a banner over the video and the
menu rows (`callstate <idle|out|in|active> <since_ms> <name>` renderer line,
`overlay::call_line`). While a call is up BOTH mics stream: the client's through the mic switch
(`io_cmds::set_client_mic`), the host's through its own `mic_capture` into the session's
outbound queue; the client plays the host's mic in `play/hold.rs` (`voice_sink`).

Loss handling (the session is UDP): the caller repeats `Ring` every 2 s; a `Ring` that reaches
a callee already in the call gets `Accept` again, one right after a decline gets `Decline`
again; final signals go 3×; both sides time out on their own (caller 40 s, callee 35 s).
Echo: `pcm_out::far_end` keeps the played far end on a timeline (`now + SDL queued`); the mic
(`mic_capture` `EchoGuard`) and, on a Linux host, the parec system-audio reader
(`CallEchoStereo`, the monitor hears our own playback — Windows/macOS captures exclude
Pulsar's process) run pulsar-core `audio::aec` against it. Passthrough while no far end plays.
Calling is offered only to a peer that said `Hello` (an older Pulsar: disabled button, menu row
"too old"); the renderer gets its `callstate` on (re)spawn (`call::seed_line`).
Not yet heard on real hardware (synthetic AEC tests only).

Since v0.34 `far_end` has two timelines summed by `window`: the call voice (`push`) and, on a
client, the host's session audio as `native_audio` plays it (`push_session`, downmixed) — the
host's sound (a Discord call there) no longer loops speakers → client mic → host → its voice
app. The call voice gets a 60 ms silence cushion when its SDL queue is empty (`CUSHION_MS`).
Settings → Display → Audio → Echo cancellation (`ui.echoCancel`, on unless set off;
`set_echo_cancel` → `far_end::set_enabled`) turns all of it off: `window` / `active` say none.

## App sounds: leave host apps out of the session audio (issue #13, Windows hosts)

The client's menu → Audio → App sounds lists the host's apps playing sound, each on / off.
- Wire (pulsar-core): `DataMsg::AudioApps(Vec<AudioAppInfo>)` host → client, sent by
  `host/app_audio.rs` `spawn_list_watch` on change (1 s poll, at once after a mute); a host that
  never sends it (macOS / Linux, older Windows, older Pulsar) gets no row.
  `DataMsg::AudioAppMute { key, muted }` client → host (`DataHandlers::on_audio_app_mute`).
- Keys are executable names, case-blind, host-wide for the process lifetime (`app_audio::MUTED`).
  Voice-chat apps (`VOICE`) are flagged and listed first.
- Capture (`host/handlers/app_mix.rs`, entered from `ds5_route::start` for the `Exclude` mode):
  nothing left out playing → the single `Exclude(own pid)` capture as before. Otherwise every
  other app with a session is captured `Include(pid)` (children of a captured app and anything
  under Pulsar skipped) and summed by pulsar-core `audio::Mixer`, paced 10 ms into the encoder.
  A 500 ms controller switches modes / joins and drops apps (stop before start: a gap, never
  doubled sound). Misses the system-sounds session and an app's first ≤ 500 ms.
- Client: `audio_apps.rs` turns the list into the renderer's `audioapps <key> <name> <m|v|->…`
  line (re-seeded on respawn) and the renderer's `ov set appmute <key>,<0|1>` into the message.
- Not built: macOS (SCContentFilter `excludingApplications`) and Linux (per-sink-input
  `parec --monitor-stream` + the same mixer); mobile clients show no row yet.

## Client mic + output device picks (2026-11-15, LOCAL, untested on hardware)

In-session menu → Ses: "Mikrofon cihazı" (which mic goes to the host) and "Ses çıkışı" (where
the session plays). Both default to the system default.

- **Capture:** `mic_capture.rs`, in-process SDL3 recording (s16le 48 kHz mono, 20 ms
  `DataMsg::Audio` chunks — the host side is unchanged). Replaced the ffmpeg (`-f wasapi`,
  `-f avfoundation :0`) / parecord recorder process. A recorder process is now only the fallback
  when SDL's audio subsystem cannot start (default device only): `parecord`, `pw-record` or
  `arecord` on Linux, an installed ffmpeg on macOS, none on Windows (the mic is then silent, with a
  log warning). macOS: `src-tauri/Info.plist` carries
  `NSMicrophoneUsageDescription` (merged into the bundle, embedded into the dev binary). A
  hardened-runtime (signed) build would also need the `com.apple.security.device.audio-input`
  entitlement — not added.
- **Picks:** by device NAME (SDL ids are per run), `audio_devices/` (`set_pref`). Saved as
  `ui.micDevice` / `ui.speakerDevice` (webview), pushed with `set_audio_devices` at start and on
  every change; the renderer's `ov set micdev|spkdev <token>` is applied Rust-side in
  `render_stats.rs` and echoed to the webview to save.
- **Renderer protocol:** `micdevs <pick> <dev>…` / `spkdevs <pick> <dev>…`, names
  percent-encoded (`audio_devices::encode` = `overlay::dev_encode`), `*` = system default. The
  1 Hz `audio_devices::start_watcher` thread sends them to every session's renderer when they
  (or the pick) change; respawn seeds send `seed_lines()`. The rows stay hidden until a list
  arrives; a pick that is not connected is listed as "(bağlı değil)".
- **Fallback rules** (`audio_devices/pick.rs`, unit-tested: `resolve`, `needs_reopen`, `Retry`):
  the pick while it is present, else the default; checked every 500 ms. Picked device gone →
  reopen on the default; back (any new SDL id, same name) → move back. A stream on the default
  is left to SDL, which migrates it when the OS default changes or the default is unplugged.
  Nothing opens → silent, retried every 1 s (logged once per streak). Stall: playback whose
  queue does not drain for 1.5 s, or a mic stream that delivers nothing for 1.5 s → reopened.
  Playback no longer ends the player thread when the first open fails.
- DS4 headset jack target (`ds4_headset::target`) still wins over the output pick.
- `cargo test -p pulsar-tauri --lib` does not start on this Windows dev box
  (STATUS_ENTRYPOINT_NOT_FOUND, see status.md); `pick.rs` is std-only so its tests can run in
  a scratch crate (`#[path]` include).

## DS4 headset jack (client, experimental, USB; Windows / Linux / macOS)

`src-tauri/src/ds4_headset.rs`, Kumandalar panel (Games screen / game-mode dock) → "DS4 kulaklık girişi (deneysel)"
(`ui.ds4Headset`, default off, `set_ds4_headset`). A 2 Hz watcher finds a USB DS4
(VID 054C, PID 09CC = v2 / 0BA0 = Sony USB adapter; the v1 05C4 has no USB audio), reads the jack bit from a second read-only HID handle
(USB report 0x01 byte 30 bit 5, psdevwiki layout) and, while headphones are in, points
`native_audio` at the pad's playback device (`ds5::endpoint::find_family(…, Family::Ds4)`:
Windows ContainerId; Linux sysfs sound card + a unique "Wireless Controller" SDL device;
macOS only with one USB DS4 and one such device; Linux hidraw access from
`70-pulsar-ds5.rules`);
`native_audio` reopens its SDL stream when the target changes. **Not verified on
hardware** (written without a DS4, 2026-11-12). The jack bit matches psdevwiki and ds4drv;
the endpoint match and the default jack volume are unconfirmed (nothing is written to the
pad — DS4Windows doesn't set volume either). Bluetooth DS4s (SBC over
HID reports) are not covered.
