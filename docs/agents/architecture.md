# Architecture — Node, relay config, UI bridge, stable ID

Part of the pulsar-desktop agent docs — index: [`CLAUDE.md`](../../CLAUDE.md).

## Core concepts

- **`Node`** (pulsar-core `connection`) is the heart: `register()` gets the
  relay-assigned ID; `connect()` does rendezvous + hole-punch and returns a
  `Session` (`Direct` or `Relay` transport, E2E encrypted).
- **Configurable relay**: `Config.relay` + `Config.network_mode`
  (`auto`/`p2p-only`/`relay-only`), user-editable in Settings → Ağ, persisted.
- **UI ↔ core**: `lib/api.ts` calls Tauri commands in Tauri, falls back to a
  deterministic mock so `vite dev` + tests work without the native shell.

## Stable device ID

The relay maps **pubkey → id** (`by_pubkey` in the `relay` repo), so a returning
device keeps its 9-digit ID. Client persists its X25519 identity per-user
(`Identity::load_or_create` → `<app_config_dir>/identity.key`,
`Node::bind_with_identity`). ID is stable across restarts, distinct per OS user
(ASTER seats keep separate IDs). Per-user single-instance guard (Windows `Local\`
named mutex).
That is **per-user mode**; with the setting "Kullanıcılar arası ortak Pulsar" on, the identity
and the other data files are machine-wide instead (next section). Every data-file path goes
through `util::data_dir` (`config_path`, `identity_path`, known peers, `pairing.rs`,
`device_creds.rs`); never build one from `app_config_dir()` directly.

## Shared (machine-wide) mode — "Kullanıcılar arası ortak Pulsar"

`src-tauri/src/shared_mode.rs`, Settings → Genel. Windows, Linux and macOS (the Unix side is
`crates/pulsar-machine`, see "Linux / macOS" below; **untested on Linux and macOS hardware**).

| | **ON — one Pulsar per PC** | **OFF — per-user (the old behaviour)** |
| - | - | - |
| identity / ID | one, `%ProgramData%\Pulsar\shared\identity.key` | per Windows user, `%APPDATA%\dev.pulsar.app\identity.key` |
| config, `paired_devices.json`, `known_peers.json`, `device_creds.json`, saved-devices list (`peers.json`) | shared dir | per-user dir (saved devices: webview localStorage) |
| hosts | one machine-wide: whoever holds `Global\PulsarSharedHost` | every user's Pulsar (Duo seats hosted separately) |

- **Switch:** `%ProgramData%\Pulsar\mode.json` `{"shared": bool}`. Read once per process
  (`shared_mode::resolved()`, first call in `run()`); a change applies on restart. The toggle
  (`set_shared_mode`) restarts the app; other users' Pulsar follows on its next start.
- **Default (`decide`, unit-tested):** marker present → it wins. No marker: if ANY profile has
  per-user Pulsar data (`identity.key` or `config.json`, not marked provisional) → OFF, and an
  elevated launch writes `{"shared": false}` (so a new Windows user on that PC doesn't flip it).
  Fresh machine + elevated → ON (`{"shared": true}`). Fresh but not elevated (UAC declined) →
  per-user for that launch only; the data is marked `.shared-mode-provisional` and doesn't count
  as an existing install, so the next elevated launch still defaults ON and adopts it.
  **"Default ON" therefore means fresh installs only — an existing per-user ID never changes
  unless someone turns the setting on.**
- **Migration (`migration_plan`, unit-tested):** going ON copies the CURRENT user's files into
  the shared dir only when it has no `identity.key` yet (their ID becomes the PC's); a shared dir
  that already has an identity is kept whole (its pairings belong to it). Copies are read+write so
  they inherit the shared ACL; `device_creds.json` is re-sealed from user-scope to machine-scope
  DPAPI (`"dpapi-m"`). Other users' files are never read or changed. Going OFF only flips the
  marker: every user is back on their untouched per-user files (changes made while shared, e.g.
  new pairings, stay in the shared dir and come back when it is turned on again).
- **Security:** the shared dir has a protected DACL `SYSTEM + Administrators` only;
  `%ProgramData%\Pulsar` itself adds Users read (for `mode.json`). An existing dir must be
  owned by SYSTEM/Administrators and not be a reparse point, else shared mode refuses it (a
  standard user could pre-create it to read the key). So only an **elevated** Pulsar uses shared
  mode; `main.rs` always elevates when the marker is on. A non-elevated one (UAC declined, or a
  standard user) gets `SHARED_NO_ACCESS`: no hosting, a note in Settings. Why not the sysagent:
  it isn't deployed yet, and a key-serving or crypto-oracle pipe would add SYSTEM attack surface
  (and a core `Identity` change) for the standard-user case only; the elevated path is the same
  trust level as reading the key yourself as admin. Brokering through the sysagent is the
  follow-up for standard-user machines.
- **One host (`shared_mode::lease`):** a dedicated thread owns the `Global\PulsarSharedHost`
  mutex (SDDL SYSTEM + Administrators). Every 2 s: not held + our WTS session `WTSActive` → try
  to take it (abandoned = taken) → `shared-host {held:true}` → the UI calls `go_online` (no UI:
  `headless::restart`). Held + session not Active for 2 ticks (fast user switch, RDP takeover,
  disconnect — a LOCKED session stays Active, so a locked host stays up) → mark not held, take
  the node fully offline (`host::go_offline`: serve/session tasks, node, LAN beacon), release,
  `{held:false}`. `bring_online` refuses without the lease (`SHARED_STANDBY:<user>`); the UI
  shows "Bu bilgisayarın Pulsar'ı şu an <user> oturumunda yayında" and keeps its retry loop.
  Logoff/crash releases the mutex via the OS. The holder writes `host.json` (user, session, ID).
- **Not done:** a standby Pulsar has no node, so it can't connect OUT either (would need an
  ephemeral client identity); a session whose user never started Pulsar gets no host (follow-up:
  the SYSTEM sysagent launches `pulsar.exe` in the active session, Parsec/Sunshine-style); Duo
  multi-seat with shared ON = first Active seat hosts; the toggle doesn't notify other users'
  running Pulsar.

### Linux / macOS (`crates/pulsar-machine`, 2026-11-14 — untested on Linux and macOS hardware)

Same model, same `shared_mode.rs` code paths (`decide`, `migration_plan`, lease thread,
`SHARED_*` codes); the Unix plumbing is its own libc-only crate so its macOS code type-checks
from a non-Mac (`cargo check --target aarch64-apple-darwin -p pulsar-machine`).

| Windows | Linux / macOS |
| - | - |
| `%ProgramData%\Pulsar` (Users read) | `/var/lib/pulsar` · `/Library/Application Support/Pulsar`, `root:root 0755` (holds `mode.json`, 0644) |
| `…\shared` SYSTEM + Administrators only | `…/shared` `root:<admin group> 2770`, files 0660 |
| owner SYSTEM/Administrators, no reparse point | `lstat`: not a symlink, a real dir, owner uid 0, no group/other write on the machine dir, no "other" bits + group = an admin group on the shared dir (`check_machine_dir` / `check_shared_dir`, unit-tested); `mode.json` is only believed from a root-owned regular file |
| elevated token | root or a member of an admin group: `sudo`/`wheel`/`admin` on Linux, `admin` on macOS |
| DPAPI machine scope (`device_creds.json`) | none: the admin-group-only dir IS the protection; passwords stay `"plain"` (as in per-user mode on Unix), the file is written 0660 in shared mode |
| `Global\PulsarSharedHost` mutex | `flock(LOCK_EX\|LOCK_NB)` on `…/shared/host.lock` (opened `O_NOFOLLOW`; released by the kernel on exit/crash = abandoned mutex) |
| WTS session `WTSActive` | logind `loginctl show-session $XDG_SESSION_ID -p Active` · `CGSessionCopyCurrentDictionary` `kCGSSessionOnConsoleKey` (locked = still active; unknown = active) |
| elevated Pulsar creates the dirs + writes the marker | Pulsar never runs as root: the toggle runs ONE setup script as root behind the system's own password prompt — `pkexec /bin/sh -c …` (polkit) · `osascript -e 'do shell script … with administrator privileges'` |

- **Setup script (`setup_script`, unit-tested; run end-to-end as root in a test that only
  runs under root — done in WSL):** refuses a machine/shared path that is a symlink or not a
  dir (exit 3) or not owned by root (exit 4) — it never re-owns a dir someone else created;
  re-applies `chown`/`chmod`; gives regular files already in the shared dir the admin group +
  0660; writes `mode.json` atomically. Group name is validated before it is spliced in.
- **Toggle (`set_shared_mode`, async):** not in an admin group → `SHARED_ELEVATION`; prompt
  dismissed → `SHARED_CANCELLED`; polkit says no → `SHARED_DENIED`; script refused →
  `SHARED_DIR:<reason>`. Then (ON) migrate this user's files if the shared dir is usable, and
  restart. A group membership granted after login isn't in the process yet → after the restart
  Settings shows "no access" until the user logs in again.
- **Default (fresh machine → ON, like Windows), per package format:**
  - **deb / rpm:** the post-install (`src-tauri/linux/postinst.sh`, runs as root) carries a
    block generated by `pulsar_machine::postinst_shared_default` (a unit test fails when the
    file is out of date). It runs the same setup body with `{"shared":true}` only when
    `/var/lib/pulsar/mode.json` does not exist AND no `/root/.config/dev.pulsar.app` or
    `/home/*/.config/dev.pulsar.app` holds `identity.key`/`config.json` (an existing install
    keeps its per-user ID; an upgrade with data is left alone), picking the first existing
    group of `sudo wheel admin`. Never fails the install. A user with a custom
    `$XDG_CONFIG_HOME` (or a home outside `/home`) is invisible to it.
  - **AppImage / macOS `.app` (+ `.dmg`):** no install step runs as root (Tauri builds no
    macOS `.pkg`), and Pulsar never prompts for a password at start, so such a machine stays
    per-user until someone turns the setting on. A macOS `.pkg` with a `postinstall` would
    close this; there is none today.
  - Pulsar itself never decides the default on Unix, so it writes no provisional marker there
    (no shared-mode file work at all on a normal per-user start).
- **Identity (`shared_mode::load_identity`):** a new `identity.key` (pulsar-core writes 0600)
  is hardened to 0660 right after it is created, not on the next lease tick; an existing but
  unreadable one → `SHARED_REPAIR` (UI: "toggle off/on to repair" — the setup script re-applies
  the modes), never a silently generated random identity under the wrong device ID.
- **Group membership:** Linux `getgroups` + the admin group's gid. macOS: `getgroups` is capped
  at 16 groups, so `my_gids` also asks `getgrouplist(<login>, <primary gid>)`
  (opendirectoryd); `check_access` relies on the kernel's `access(R|W|X)` there instead of our
  own gid test.
- **Setup exit codes:** the script body runs in a subshell and its own 126/127 (e.g. a missing
  tool under `set -e`) is reported as 5, so it is never read as pkexec's "dismissed" (126) /
  "not authorized" (127).
- **No systemd-logind (Devuan, Alpine, elogind without `loginctl`):** `session_active()` can't
  tell and answers "active", so after a fast user switch the first holder keeps the lease and
  the second user's Pulsar stays in standby until the first one quits or logs out.
- **File modes:** `identity.key` (pulsar-core writes 0600), atomic rewrites (umask 0644) and
  `host.lock` are fixed to 0660 by `harden_dir` at start, after migration and on every lease
  tick (2 s) — `identity.key` also right after creation (above); only files this user owns, decided on the `O_NOFOLLOW` fd (no symlink chmod).
  Files inside are never readable by other users anyway (the dir is 2770).
- **Why no systemd system unit / LaunchDaemon:** the host captures the user's graphical
  session — XDG portal + PipeWire / X11 on Linux, ScreenCaptureKit under the user's TCC
  Screen Recording grant on macOS — and injects input into it. A system service (root, no
  session) has neither: no Wayland portal, no TCC grant, no WindowServer session. So, like
  Windows, the host runs in the active user's Pulsar and the lease hands it over; the
  "session whose user never started Pulsar" gap is the same as on Windows.
- `main.rs`'s "always elevate in shared mode" stays Windows-only (`requires_admin()` is false
  on Unix: group membership can't be gained by relaunching).

## Auth: saved device passwords + pairing

- **Saved password** (Devices → add/edit, `DeviceFormModal`): stored by Rust in
  `<app_config_dir>/device_creds.json` (`device_creds.rs`), DPAPI-sealed on Windows, 0600
  plain elsewhere — never localStorage. `client_authenticate` sends it up front as a PAKE
  offer (and repeats the offer, not the empty probe, while it waits), so a matching
  password never opens the prompt. Relay ids are keyed per relay, addresses alone.
- **Pairing** (`pairing.rs`, wire: core `DataMsg::PairRequest/Unpair/PairResult`): the host
  trusts the client's static X25519 key (`Session::peer_pubkey`, same identity as
  same-device pre-auth) in `<app_config_dir>/paired_devices.json`. A paired key skips the
  password and the Allow/Deny popup and is checked before the per-peer lockout; **2FA still
  applies**. The client's post-quantum identity (`Session::peer_pq_key`, known only after its first
  message) is stored too: when it pairs, or for an older entry at the next connection the pairing
  lets in. From then on the key counts only with that identity, also for the pre-auth grace; any
  other one is asked like a stranger, and pairing again stores the identity it has then. Pairing is never silent: a session that proved a password/OTP pairs at once,
  any other (operator Allow, pre-auth, unattended, or without control) gets a pairing popup (`Approve.svelte`,
  `pw = "pair"`). Settings → Güvenlik lists and revokes paired keys; revoking also ends the
  device's live sessions and its pre-auth (`pairing::revoke`; a session still connecting is
  refused, also at the 2FA prompt, `revoked_since`, or caught by `end_if_revoked`). The client unpairs locally and, when the host is reachable,
  sends `Unpair`. Decision logic (`gate`, `needs_totp`, `pair_decision`) is unit-tested.
- **Guess limits** (`auth::throttle`): every password / 2FA guess is charged before it is
  checked and given back when right. Per source (relay id, IPv4 address, IPv6 /64): 5, then
  5 min lockout. Over all sources: a budget for the connect password (20) and for the 2FA
  code (10), +1 every 5 min; after 20 wrong 2FA codes in 24 h only +1 an hour. At 10 in 24 h
  the host user gets a toast that stays until closed (`toast::guessing`, once a day). A 2FA
  code lets one session in (`twofa::check_code`); for 90 s after it the same device key is not
  asked again (`twofa::proved`: in memory, not renewed by use, dropped on revoke, unpair, host
  disconnect and a changed access setting). Devices that are paired, or proved the connect password / 2FA
  here before (`known_clients.json`, grants no access), have counters of their own, so
  others cannot lock them out. "Disconnect" on a session also drops its device's 90 s pre-auth
  and 2FA grace (`auth::disconnect`): the next session authenticates again, unless the device is
  paired or the host is unattended. The one-time password stays usable when the connect
  password's budget is empty. With all 3 popup slots taken, a new connection gets no popup but
  can still use a password (`popup_plan`).
- **Changed access settings** (`access.rs`): when the owner changes or removes the connect password,
  the one-time password (by hand, not its rotation after a use), unattended access or 2FA, every
  90 s pre-auth and 2FA grace ends, also the one of a live session (it goes on, but a second pane or
  a reconnect authenticates again). A session still being let in is refused when what let it in no
  longer counts (`access::enter`), and a live one no longer pairs without the popup on such a password
  (`LetIn::pairs_as`). Paired devices stay. Write these settings only through
  `access::change`.
- **Without control** (`ConnInfo::view_only`: "Allow without control", "Start new connections
  without control", Connections window): the host drops input AND refuses files, clipboard
  (both ways), game launch, reverse direction and leaving apps out of the audio, read per
  message (`state::has_control`). `host/control.rs` takes the parts that act on the host out of
  its stream requests (`adapt`, `mute_host`) and drops clipboard / file data still queued when
  control goes. A copy of files stops at once, and the sender is told once
  ([file-transfer.md](file-transfer.md)). A refused file request of an older client, and its upload
  cut half way (once, `transfers::OldUploads`), gets a listing with one notice line
  (`fs_browse::no_control`);
  the protocol has no refusal for clipboard, launch and reverse direction. A
  follow-up session that skips the password (pre-auth) inherits it, and so does any further session
  of a device while one of its sessions only watches, unless the host user clicks Allow for it
  (`control::Start`). "Block control" and "Allow control" act on all open sessions of the device key,
  paired or not (`pairing::set_block`). On a PAIRED
  device the block is stored with its key (`PairedDevice::blocked`): all its sessions,
  however let in, until the host user allows it (Connections window, Settings → Paired devices)
  or removes the pairing. A client that unpairs itself stays blocked (`left_blocked`). A device
  blocked by hand (`ConnInfo::blocked`) before it pairs takes the block along (`pairing::add_in`). The other
  ways to start without control store nothing. The client's own "Only
  watch" is separate: it only holds back that client's input.
- **File manager**: jailed to HOME; Pulsar's own folders are never served (`fs_browse::is_own`).
  Copying: [file-transfer.md](file-transfer.md).

## Startup without a window (locked session)

The host core must come online even when no webview can be created. Inside a LOCKED Windows
session (LogonUI up, e.g. an unattended Duo seat, autostart, a restart after a crash) WebView2
controller creation hangs or fails after ~2 min with `0x800705B4`, and Tauri builds config
windows before `setup` and panics on failure. So the main window is `create:false` in
`tauri.conf.json` and built by `ui_start.rs`: right away in a usable session (normal startup
unchanged); deferred while the session is locked (WTS lock flag / input desktop name, polled
every 2 s) or retried with a backoff after a failed build. Meanwhile `headless.rs` runs
`go_online` itself (same 3→12 s retry as the UI); the UI's first plain `go_online` adopts that
node instead of rebinding, so sessions accepted while locked survive the window showing up. A
60 s watchdog does the same when a built UI never calls `go_online`. While locked the host opens
no approval popup (password only), connections window, toast or remote-cursor window.
Test hooks: `PULSAR_TEST_LOCKED=<secs>`, `PULSAR_TEST_WEBVIEW_FAIL=1`.
