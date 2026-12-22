# Copying files and folders

Part of the pulsar-desktop agent docs. Index: [`CLAUDE.md`](../../CLAUDE.md).

The engine is `pulsar_core::transfer` (repair, resume, checksums, safe names, pacing beside the
stream); its design is in pulsar-core `docs/agents/file-transfer.md`. The app decides who may copy
what and where, and shows it: `src-tauri/src/transfers.rs`.

## Wiring

- One engine per live session: `transfers::client` in `play/hold.rs`, `transfers::host` in
  `host.rs`. The returned `Up` guard takes it off the hub when the session ends, also on `abort()`.
- The client starts every copy, in both directions. The host allows, answers, and can pause or
  cancel in the Connections window. A host cannot start a copy.
- `HUB` holds the engines and the last `Status` of every copy, and emits `transfer`
  (`{side, sessions, item}`) to all windows. `sessions` = every live session with that device, so a
  second window on the same host shows the same list.
- What is needed to go on is in `<app local data>/transfers/{client,host}`: per OS user, also in
  shared mode (it names that user's files). Two folders because the same peer can be both, and an
  engine takes up every stored copy of its peer. Swept after 14 days.
- Two windows on one host: the core moves a running copy to the newest session. When that one
  closes, the hub continues it in one that is left.

## Rules

| What | Rule |
|---|---|
| Who | A client with control (`state::has_control`), asked many times a second; taking control away stops everything at once |
| Several windows | "Block control" / "Allow control" act on all sessions of the device (`pairing::set_block`), and so on the engine of each |
| Identity | Copies are kept by the peer's X25519 key and move only in an accepted session. A client with that key but another post-quantum identity is asked like a stranger first. A host reached by its id that shows another one is refused (`check_pq_pin`) |
| Pairing removed | `pairing::forget` / `unpair_device` cancel that device's copies and delete what was kept |
| Read from the host | Below HOME, never Pulsar's own folders (`fs_browse::is_own`), also not inside a bigger folder |
| Write to the host | The folder for received files (`dest` = ""), or a folder below HOME the client has open. Not HOME itself, hidden folders, `AppData` or `Library`: a file there can start programs. `steamapps` is allowed anywhere below HOME (`fs_browse::writable_in`) |
| Sent by the client | Anything its user picks, except Pulsar's own folders |
| Unasked files from a host | Refused, except from an old host |
| Existing file | Never replaced: the new one gets a number. The core decides this |
| Symbolic links | Not copied; counted in the list |
| Seat host | Nothing (it runs as SYSTEM) |

The folder for received files is `~/Pulsar Received` (translated) or the one picked in Settings →
General or the Files window (`received_folder.json`, per OS user). Only the local user changes it.

## Old peers

- An old client's `FileBegin` / `FileChunk` / `FileEnd` go to the engine through
  `DataHandlers::transfers`; `FsList` and `FsGet` are still answered by `fs_browse::make_on_fs`.
- The core drops an old client's upload without control silently. `host_config` notices it by the
  name of the engine's thread (`xfer-old`) and sends the listing with the "no control" line, once per
  upload (`OldUploads`). It cannot see which upload a piece belongs to: refused uploads less than
  5 s apart count as one, and one that pauses for longer is told again.
  `an_old_client_without_control_is_told` fails if the name changes.
- An old host takes single files into its folder for received files only. The panel hides the
  folder buttons, and a finished upload says that arrival is not confirmed.

## Limits

- A folder that contains one of Pulsar's own folders is sent with a filter, which the core cannot
  keep: that copy ends with its session, and the list says so (`Hub::passing`).
- Dropping files on the picture depends on the OS handing the drop to the webview below the native
  renderer window. The Files window always takes drops, except when Pulsar runs elevated on
  Windows: Explorer cannot drop on an elevated program. The buttons work there.
- Explorer's `/select,` takes no path of 260 characters or more: the nearest folder above that fits
  is shown (`files::for_explorer`).
