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
  second window on the same host shows the same list. What is unfinished from earlier is put on
  the list before the engine starts, so that only news gets a notice (`Hub::take_in`).
- What is needed to go on is in `<app local data>/transfers/{client,host}`: per OS user, also in
  shared mode (it names that user's files). Two folders because the same peer can be both, and an
  engine takes up every stored copy of its peer. Swept after 14 days.
- Two windows on one host: the core moves a running copy to the newest session, and back when that
  one closes. The app must not call `resume` for that: it counts as the user's word and would go
  round the relay's data limit.
- The client's `on_payload` gets every payload, first of all: it also looks for "password needed".
- `accept` is asked at every start and resume, for fetches too. What began keeps its `Target`
  (`begun`, `host_accepts`); a client's `dest` is checked again each time.
- A source with a filter has its path as `key`; `Config::restore` gives it the filter again.

## The folder exists

A folder that is sent or fetched and exists at the target: the client's user is asked (`Existing::Ask`,
only on the client). Single files always get a number.

- The question is part of `Status` (`question`, `answer_here`). `TransferList` shows it above all
  other copies: *Update the folder* / *Make a new copy* / *Cancel* (`transfer_action` `update`,
  `newcopy`, `cancel`). The text says that updating replaces files that differ, newer ones at the
  target too, and deletes nothing: keep that in every language.
- No Files window on screen: a `file-ask` notice, one per session, that stays until the answer. A
  click opens the window. Closing or minimizing the window with a question open brings the notice
  (`transfers::ask`), the end of the session takes it away.
- It survives a restart. The next session with the device brings it back, with the notice.
- The host may let a client update (`Config::overwrite`, `fs_browse::updatable_in`): below the
  folder the copy goes to, never Pulsar's own folders. When that folder is HOME or above it, not
  `.ssh`, `.config`, `AppData`, `Library` and the like either. A seat host sets none.

## The drive

`transfers/drive.rs` remembers in `Target::note` which drive a copy began on: the volume's serial
number on Windows, the mount point elsewhere. Another drive or an empty mount point: `NoDrive`, and
the copy waits. `before_write` only does two `stat` calls (Windows: `GetLogicalDrives`). A folder
that is not there when a copy begins is `NoFolder`; it is not made.

## Rules

| What | Rule |
|---|---|
| Who | A client with control (`state::has_control`), asked many times a second; taking control away stops everything at once |
| Several windows | "Block control" / "Allow control" act on all sessions of the device (`pairing::set_block`), and so on the engine of each |
| Identity | Copies are kept by the peer's X25519 key and move only in an accepted session. A client with that key but another post-quantum identity is asked like a stranger first. A host reached by its id that shows another one is refused (`check_pq_pin`) |
| Pairing removed | `pairing::forget` / `unpair_device` cancel that device's copies and delete what was kept (`forget_stored`: first the engine, which needs what is kept to report the end). A new id for a saved device (`forget_device_creds`) does not |
| Read from the host | Below HOME, never Pulsar's own folders (`fs_browse::is_own`), also not inside a bigger folder |
| Write to the host | The folder for received files (`dest` = ""), or a folder below HOME the client has open. Not HOME itself, hidden folders, `AppData` or `Library`: a file there can start programs. `steamapps` is allowed anywhere below HOME (`fs_browse::writable_in`) |
| Sent by the client | Anything its user picks, except Pulsar's own folders |
| Unasked files from a host | Refused, except from an old host |
| Existing file | Never replaced: the new one gets a number. Except in a folder the client's user chose to update |
| Symbolic links | Not copied; counted in the list |
| Seat host | Nothing (it runs as SYSTEM) |

The folder for received files is `~/Pulsar Received` (translated) or the one picked in Settings →
General or the Files window (`received_folder.json`, per OS user). Only the local user changes it.

## Old peers

- An old client's `FileBegin` / `FileChunk` / `FileEnd` go to the engine through
  `DataHandlers::transfers`; `FsList` and `FsGet` are still answered by `fs_browse::make_on_fs`.
- An old client's upload without control comes back from the core as `Failed(NoControl)`
  (`refused_old`): the client gets the listing with the "no control" line, as before.
- An old host takes single files into its folder for received files only. The panel hides the
  folder buttons, and a finished upload says that arrival is not confirmed.

## Limits

- A question can only be answered during a session: the Files window belongs to one.
- Continue after `relay_limit` in the same session stops again at once. It needs a new connection.
- Dropping files on the picture depends on the OS handing the drop to the webview below the native
  renderer window. The Files window always takes drops, except when Pulsar runs elevated on
  Windows: Explorer cannot drop on an elevated program. The buttons work there.
- Explorer's `/select,` takes no path of 260 characters or more: the nearest folder above that fits
  is shown (`files::for_explorer`).
