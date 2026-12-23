//! Session file manager (AnyDesk-style): HOME-jailed directory listing, and the folders a peer
//! may read from and write to (`transfers.rs` does the copying; `FsGet` streaming here is for
//! clients from before it). The host answers a client's `FsList`/`FsGet` through `make_on_fs`;
//! the client's left ("yerel") pane uses the same listing via the `local_ls`
//! command — one code path so both panes behave identically.
//!
//! Every request path is **relative to the user's HOME** ("" = HOME itself, `/`
//! separators). It is joined under HOME and canonicalized (which resolves `..`
//! AND symlinks), then prefix-checked against the canonicalized HOME — so a
//! symlink pointing outside HOME can't escape the jail either. Pulsar's own folders
//! (config, identity, logs) are not served at all (`is_own`).

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use pulsar_core::service::{DataMsg, FsEntry};
use tokio::sync::mpsc::Sender;

/// Chunk size for file streaming to a client from before `pulsar_core::transfer`: the session
/// transport is one datagram per message, and
/// serde_json encodes `Vec<u8>` as a number array (≈4 chars/byte worst case),
/// so 2 KiB raw ≈ 8.3 KB JSON — under even macOS's default 9216-byte UDP send
/// limit (net.inet.udp.maxdgram). Bigger chunks fail EMSGSIZE and are silently
/// dropped (serve_with/hold swallow send errors) → broken transfers.
const CHUNK: usize = 2048;
/// Nothing sends a lost chunk again there, and the queue itself is drained at line rate, which lost
/// most of a file on a gigabit network. So this many go out at once, ...
const BURST: u32 = 12;
/// ... and then no more until this long after them (4 MB/s of file).
const BURST_TIME: Duration = Duration::from_millis(6);
/// The end waits this long after the last chunk: it is small, overtakes the chunks (they are split
/// on the wire), and an old client drops the file when it comes first.
const END_AFTER: Duration = Duration::from_millis(250);

/// A process-unique id for one file transfer. Tags every `FileBegin`/`FileChunk`/
/// `FileEnd` of a single stream so concurrent transfers on the same session (two
/// downloads, an upload racing a download, …) can interleave on the unordered UDP
/// wire without their reassembly state colliding on the receiver. Starts at 1 so 0
/// stays reserved for an old peer's un-tagged (single-transfer) messages.
pub(crate) fn next_transfer_id() -> u32 {
	use std::sync::atomic::{AtomicU32, Ordering};
	static NEXT: AtomicU32 = AtomicU32::new(1);
	NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The user's HOME directory — the jail root for every file-manager path.
/// (`USERPROFILE` is the Windows equivalent; `HOME` is checked first so the
/// behavior matches `files::received_dir`.)
fn home_dir() -> Option<PathBuf> {
	std::env::var_os("HOME")
		.or_else(|| std::env::var_os("USERPROFILE"))
		.map(PathBuf::from)
}

/// The canonicalized HOME jail root — the prefix every resolved path must keep.
pub(crate) fn canonical_home() -> Option<PathBuf> {
	std::fs::canonicalize(home_dir()?).ok()
}

/// Is the canonical `real` path inside one of Pulsar's own folders? By name it covers the
/// per-user config / data / cache / log folders of every OS (all called `APP_ID`); `own` (the
/// data dir in use, canonical too) covers a custom or linked place. Case-blind, like most
/// file systems here.
pub(crate) fn is_own(real: &Path, own: &Path) -> bool {
	let eq = |a: Component, b: Component| a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
	if real
		.components()
		.any(|c| c.as_os_str().eq_ignore_ascii_case(crate::shared_mode::APP_ID))
	{
		return true;
	}
	let mut r = real.components();
	own.components().all(|o| r.next().is_some_and(|c| eq(c, o)))
}

/// Resolve a HOME-relative request path to a real filesystem path, refusing
/// anything that escapes HOME. Returns `None` for absolute/rooted requests,
/// non-existent paths, any resolution that lands outside the canonical HOME, and
/// Pulsar's own folders (`own` = the data dir in use, `util::data_dir`).
pub(crate) fn resolve_jailed(rel: &str, own: &Path) -> Option<PathBuf> {
	resolve_in(&canonical_home()?, rel, own)
}

pub(crate) fn resolve_in(home: &Path, rel: &str, own: &Path) -> Option<PathBuf> {
	// An absolute/rooted request would *replace* the base in `join` — reject it
	// outright instead of letting it address arbitrary paths.
	let p = Path::new(rel);
	if p.is_absolute()
		|| p.components()
			.any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
	{
		return None;
	}
	// Windows: no file name has a ':'; there it only selects an NTFS stream.
	if cfg!(windows) && rel.contains(':') {
		return None;
	}
	// Canonicalize resolves `..` and symlinks, so the prefix check below is the
	// actual security boundary (symlink-escape safe).
	let real = std::fs::canonicalize(home.join(p)).ok()?;
	(real.starts_with(home) && !is_own(&real, &canonical_or_same(own))).then_some(real)
}

pub(crate) fn canonical_or_same(p: &Path) -> PathBuf {
	std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The folder at `rel` when a client may save into it. HOME itself and the places where a new
/// file changes what the system or a program does (hidden folders, `AppData`, `Library`) are
/// left out: a client that could add an autostart entry there would keep control of this machine
/// after the session. Steam's game folders are the exception, wherever they are.
pub(crate) fn writable_in(home: &Path, rel: &str, own: &Path) -> Option<PathBuf> {
	let real = resolve_in(home, rel, own).filter(|p| p.is_dir())?;
	let below: Vec<String> =
		real.strip_prefix(home).ok()?.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect();
	let ok = !below.is_empty() && (!below.iter().any(|n| system(n)) || below.iter().any(|n| n == "steamapps"));
	ok.then_some(real)
}

/// A folder of HOME where programs look for what to start (lower case).
fn system(name: &str) -> bool {
	name.starts_with('.') || name == "appdata" || name == "library"
}

/// May a client that updates a folder replace or add `p`? `folder` is where its copies go (what
/// [`writable_in`] or the user here chose); `p` need not exist, and has its real name if it does.
/// All paths canonical. When HOME itself is that folder, or below it, the places [`writable_in`]
/// keeps closed stay closed: there the client's `.ssh` would be the one of this user.
pub(crate) fn updatable_in(folder: &Path, home: Option<&Path>, p: &Path, own: &Path) -> bool {
	if is_own(p, own) || !p.starts_with(folder) {
		return false;
	}
	match home.filter(|h| h.starts_with(folder)) {
		None => true,
		Some(home) => {
			let first = p.strip_prefix(home).ok().and_then(|b| b.components().next());
			first.is_some_and(|c| !system(&c.as_os_str().to_string_lossy().to_lowercase()))
		}
	}
}

/// List a directory by its HOME-relative path, sorted dirs-first then
/// alphabetically (case-insensitive). An empty Vec doubles as the REJECT reply:
/// jailed-out, unreadable, or not-a-directory paths all answer with no entries
/// so the client always gets a response.
pub(crate) fn list_dir(rel: &str, own: &Path) -> Vec<FsEntry> {
	canonical_home().map(|home| list_in(&home, rel, own)).unwrap_or_default()
}

fn list_in(home: &Path, rel: &str, own: &Path) -> Vec<FsEntry> {
	let Some(dir) = resolve_in(home, rel, own) else {
		return Vec::new();
	};
	let own = &canonical_or_same(own);
	let Ok(rd) = std::fs::read_dir(&dir) else {
		return Vec::new();
	};
	let mut entries: Vec<FsEntry> = rd
		.filter_map(|e| e.ok())
		.filter_map(|e| {
			// `symlink_metadata` does NOT follow links, so the listing never
			// reflects a symlink TARGET's attributes by default. For a symlink we
			// canonicalize + jail-check the target: an in-jail target is followed
			// (so a linked dir lists as a dir and stays navigable), while an
			// out-of-jail (or broken) target is reported with neutral attributes —
			// resolve_jailed would refuse it on open anyway, so we don't disclose
			// its existence/type/size as a real dir/file.
			let path = e.path();
			let lmd = std::fs::symlink_metadata(&path).ok()?;
			if is_own(&path, own) {
				return None;
			}
			let md = if lmd.file_type().is_symlink() {
				match std::fs::canonicalize(&path).ok() {
					Some(target) if target.starts_with(home) && !is_own(&target, own) => {
						std::fs::metadata(&path).ok()?
					}
					_ => {
						return Some(FsEntry {
							name: e.file_name().to_string_lossy().into_owned(),
							dir: false,
							size: 0,
							sentinel: false,
						});
					}
				}
			} else {
				lmd
			};
			Some(FsEntry {
				name: e.file_name().to_string_lossy().into_owned(),
				dir: md.is_dir(),
				size: if md.is_dir() { 0 } else { md.len() },
				sentinel: false,
			})
		})
		.collect();
	entries.sort_by(|a, b| {
		b.dir
			.cmp(&a.dir)
			.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
	});
	entries
}

/// Stream one jailed file into a session's data queue: `FileBegin` (name + size
/// + chunk count) → `CHUNK`-sized `FileChunk`s → `FileEnd`, for a client from before
/// `pulsar_core::transfer`. `None` = refused (jail) or an I/O error mid-stream.
pub(crate) async fn send_file_at(
	tx: &Sender<DataMsg>,
	rel: &str,
	own: &Path,
	allowed: &(impl Fn() -> bool + Sync),
) -> Option<()> {
	stream_file(tx, &resolve_jailed(rel, own)?, allowed).await
}

/// The chunker behind it. `allowed` is asked before every chunk, so a transfer stops when
/// the client loses control half way.
async fn stream_file(
	tx: &Sender<DataMsg>,
	abs: &Path,
	allowed: &(impl Fn() -> bool + Sync),
) -> Option<()> {
	use tokio::io::AsyncReadExt;
	let md = tokio::fs::metadata(abs).await.ok()?;
	if !md.is_file() {
		return None;
	}
	let name = abs.file_name()?.to_string_lossy().into_owned();
	let size = md.len();
	let chunks = size.div_ceil(CHUNK as u64) as u32;
	let id = next_transfer_id();
	tx.send(DataMsg::FileBegin {
		id,
		name,
		size,
		chunks,
	})
	.await
	.ok()?;
	let mut f = tokio::fs::File::open(abs).await.ok()?;
	let mut buf = vec![0u8; CHUNK];
	let mut index = 0u32;
	let mut burst = tokio::time::Instant::now();
	loop {
		if index > 0 && index % BURST == 0 {
			tokio::time::sleep_until(burst + BURST_TIME).await;
			burst = tokio::time::Instant::now();
		}
		let mut filled = 0;
		while filled < CHUNK {
			match f.read(&mut buf[filled..]).await {
				Ok(0) => break,
				Ok(n) => filled += n,
				Err(_) => return None,
			}
		}
		if filled == 0 {
			break;
		}
		if !allowed() {
			return None;
		}
		tx.send(DataMsg::FileChunk {
			id,
			index,
			data: buf[..filled].to_vec(),
		})
		.await
		.ok()?;
		index += 1;
	}
	if index > 0 {
		tokio::time::sleep(END_AFTER).await;
	}
	tx.send(DataMsg::FileEnd { id }).await.ok()?;
	Some(())
}

/// Trim a listing to the session's one-datagram wire budget. `FsEntries` goes out
/// as ONE serde_json datagram; a big directory (Downloads, node_modules) would
/// serialize past the UDP send limit, the send fails EMSGSIZE, serve_with swallows
/// it — and the client's remote pane silently never fills. Budget ≈ name bytes +
/// per-entry JSON overhead, kept conservatively under the smallest practical
/// datagram for the HOST platform (macOS only sends ~9216 bytes by default —
/// net.inet.udp.maxdgram; 65507 elsewhere). A "… N daha" sentinel entry marks
/// the cut.
fn cap_for_wire(mut entries: Vec<FsEntry>) -> Vec<FsEntry> {
	// Per-entry JSON beyond the name: {"name":…,"dir":false,"size":<u64>} ≈ 48 B.
	const ENTRY_OVERHEAD: usize = 48;
	const MAX_ENTRIES: usize = 500;
	let budget: usize = if cfg!(target_os = "macos") {
		7 * 1024
	} else {
		48 * 1024
	};
	let mut used = 0usize;
	let mut keep = 0usize;
	for e in &entries {
		used += e.name.len() + ENTRY_OVERHEAD;
		if used > budget || keep == MAX_ENTRIES {
			break;
		}
		keep += 1;
	}
	if keep < entries.len() {
		let more = entries.len() - keep;
		entries.truncate(keep);
		// `sentinel: true` marks this entry as a non-actionable truncation
		// notice so the client can render it as inert text instead of as a
		// clickable file row with a download button.
		entries.push(FsEntry {
			name: format!("… {more} daha"),
			dir: false,
			size: 0,
			sentinel: true,
		});
	}
	entries
}

/// The listing a client without control gets: one inert line that says why (its app shows it in
/// its own language, see `Files.svelte`; an older one as it is).
pub(crate) fn no_control() -> Vec<FsEntry> {
	vec![FsEntry {
		name: crate::i18n::wire("files.noControl").to_string(),
		dir: false,
		size: 0,
		sentinel: true,
	}]
}

/// An upload of session `sid` was refused for lack of control. Uploads have no reply of their
/// own, so its file manager gets the "no control" listing instead.
pub(crate) fn refuse_upload(app: &tauri::AppHandle, sid: u64) {
	use tauri::Manager;
	tracing::info!(sid, "file refused: this client has no control");
	let state = app.state::<crate::state::AppState>();
	let host_out = state.host_out.lock().unwrap();
	if let Some((_, tx)) = host_out.get(&sid) {
		let _ = tx.try_send(DataMsg::FsEntries { path: String::new(), entries: no_control() });
	}
}

/// Build the per-session `on_fs` handler (host side): `FsList` answers with the
/// jailed listing as `FsEntries`, `FsGet` streams the file back — both through
/// the same outbound queue the serve loop drains. Filesystem work runs off the
/// serve loop (blocking task / spawned task) so a slow disk can't stall it. While `allowed`
/// says no (the client has no control) nothing is read: the listing says so ([`no_control`]) and
/// a download fails, with that listing for its folder.
pub(crate) fn make_on_fs(
	out_tx: Sender<DataMsg>,
	own: PathBuf,
	allowed: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> impl FnMut(DataMsg) + Send + 'static {
	move |m: DataMsg| match m {
		DataMsg::FsList { path } => {
			let tx = out_tx.clone();
			let own = own.clone();
			let allowed = allowed.clone();
			tokio::spawn(async move {
				let entries = tokio::task::spawn_blocking({
					let path = path.clone();
					let allowed = allowed.clone();
					move || if allowed() { cap_for_wire(list_dir(&path, &own)) } else { no_control() }
				})
				.await
				.unwrap_or_default();
				// A slow listing may outlive the permission it started with.
				let entries = if allowed() { entries } else { no_control() };
				let _ = tx.send(DataMsg::FsEntries { path, entries }).await;
			});
		}
		DataMsg::FsGet { path } => {
			let tx = out_tx.clone();
			let own = own.clone();
			let allowed = allowed.clone();
			tokio::spawn(async move {
				let sent = allowed() && send_file_at(&tx, &path, &own, &allowed).await.is_some();
				if !allowed() {
					let folder = path.rsplit_once('/').map_or("", |(dir, _)| dir).to_string();
					let _ = tx.send(DataMsg::FsEntries { path: folder, entries: no_control() }).await;
				}
				if !sent {
					// The host refused or failed (no control, jailed path, missing/non-file, I/O
					// error mid-stream).  Send a synthetic FileBegin{chunks:1} +
					// FileEnd with no intervening chunk so the client's reassembler
					// sees expected=Some(1) but 0 chunks → complete=false →
					// file-recv{ok:false}.  This drains the client's concurrency slot
					// immediately instead of holding it for the full no-response
					// timeout.
					//
					// Name: the basename of the requested path as a plain String —
					// the client keys pendingDownloads by sanitizeFilename(basename),
					// so using the raw basename here lets the existing sanitize path
					// in files.rs (called on FileEnd save) emit the same key.
					let name = Path::new(&path)
						.file_name()
						.map(|n| n.to_string_lossy().into_owned())
						.unwrap_or_else(|| path.clone());
					let id = next_transfer_id();
					// FileBegin announces 1 chunk that will never arrive.
					let _ = tx.send(DataMsg::FileBegin {
						id,
						name,
						size: 0,
						chunks: 1,
					}).await;
					// FileEnd with no preceding chunk → reassembler marks incomplete
					// → file-recv{ok:false} fires on the client side promptly.
					let _ = tx.send(DataMsg::FileEnd { id }).await;
				}
			});
		}
		_ => {}
	}
}

/// Client-local listing for the file panel's LEFT ("yerel") pane — same JSON
/// shape and the same HOME jail as the remote side, so the two panes behave
/// identically.
#[tauri::command]
pub(crate) async fn local_ls(app: tauri::AppHandle, path: String) -> Result<Vec<FsEntry>, String> {
	let own = crate::util::data_dir(&app);
	tokio::task::spawn_blocking(move || list_dir(&path, &own))
		.await
		.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::sync::Arc;

	/// A fresh fake HOME with a document, a per-user config folder and a data folder elsewhere.
	fn home(name: &str) -> (PathBuf, PathBuf) {
		let home = std::env::temp_dir().join(format!("pulsar-fs-{name}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&home);
		for d in ["docs", ".config/dev.pulsar.app", "custom/data"] {
			std::fs::create_dir_all(home.join(d)).unwrap();
		}
		for f in ["docs/a.txt", ".config/dev.pulsar.app/config.json", "custom/data/identity.key", "custom/b.txt"] {
			std::fs::write(home.join(f), b"x").unwrap();
		}
		let home = std::fs::canonicalize(home).unwrap();
		let own = home.join("custom").join("data");
		(home, own)
	}

	fn names(v: Vec<FsEntry>) -> Vec<String> {
		v.into_iter().map(|e| e.name).collect()
	}

	#[test]
	fn own_folders_are_not_served() {
		let (home, own) = home("own");
		assert!(resolve_in(&home, "docs/a.txt", &own).is_some());
		assert!(resolve_in(&home, "custom/b.txt", &own).is_some());
		for p in [
			".config/dev.pulsar.app",
			".config/dev.pulsar.app/config.json",
			"docs/../.config/dev.pulsar.app/config.json",
			"custom/data",
			"custom/data/identity.key",
		] {
			assert!(resolve_in(&home, p, &own).is_none(), "{p}");
			assert!(list_in(&home, p, &own).is_empty(), "{p}");
		}
		assert!(names(list_in(&home, ".config", &own)).is_empty());
		assert_eq!(names(list_in(&home, "custom", &own)), ["b.txt"]);
		assert!(is_own(Path::new("/home/a/DEV.Pulsar.App/config.json"), &own));
		// A data folder that does not exist blocks nothing.
		assert!(resolve_in(&home, "docs/a.txt", &home.join("none")).is_some());
		let _ = std::fs::remove_dir_all(&home);
	}

	#[cfg(unix)]
	#[test]
	fn links_to_own_folders_are_not_served() {
		use std::os::unix::fs::symlink;
		let (home, own) = home("links");
		symlink(&own, home.join("docs/l")).unwrap();
		symlink(own.join("identity.key"), home.join("docs/k")).unwrap();
		assert!(resolve_in(&home, "docs/l/identity.key", &own).is_none());
		assert!(resolve_in(&home, "docs/k", &own).is_none());
		assert!(list_in(&home, "docs/l", &own).is_empty());
		// The data dir itself given as a link.
		symlink(&own, home.join("link")).unwrap();
		assert!(resolve_in(&home, "custom/data/identity.key", &home.join("link")).is_none());
		let _ = std::fs::remove_dir_all(&home);
	}

	#[test]
	fn clients_save_into_ordinary_folders_only() {
		let (home, own) = home("write");
		for d in [".ssh", "AppData/Roaming/x", "Library/LaunchAgents", ".local/share/Steam/steamapps/common"] {
			std::fs::create_dir_all(home.join(d)).unwrap();
		}
		assert_eq!(writable_in(&home, "docs", &own), Some(home.join("docs")));
		assert!(writable_in(&home, ".local/share/Steam/steamapps/common", &own).is_some());
		for p in [
			"", ".", "docs/..", "..", "/", "docs/a.txt", "missing", ".ssh", "docs/../.ssh", "AppData/Roaming/x",
			"Library/LaunchAgents", "custom/data", ".config/dev.pulsar.app", ".local/share",
		] {
			assert_eq!(writable_in(&home, p, &own), None, "{p}");
		}
		#[cfg(unix)]
		{
			std::os::unix::fs::symlink(home.join(".ssh"), home.join("docs/keys")).unwrap();
			std::os::unix::fs::symlink("/tmp", home.join("docs/out")).unwrap();
			assert_eq!(writable_in(&home, "docs/keys", &own), None);
			assert_eq!(writable_in(&home, "docs/out", &own), None);
		}
		let _ = std::fs::remove_dir_all(&home);
	}

	#[test]
	fn an_update_stays_out_of_what_is_not_the_clients() {
		let (home, own) = home("update");
		let may = |folder: &Path, p: &str| updatable_in(folder, Some(&home), &home.join(p), &own);
		// Into a folder it has open: all of it, whether it exists or not, but nothing of Pulsar's.
		let docs = home.join("docs");
		assert!(may(&docs, "docs/Game") && may(&docs, "docs/Game/.git/config") && may(&docs, "docs/new/x"));
		assert!(!may(&docs, "docs/Dev.Pulsar.App/x") && !may(&docs, "custom/b.txt") && !may(&docs, ".ssh"));
		assert!(may(&home.join("custom"), "custom/b.txt") && !may(&home.join("custom"), "custom/data/new"));
		// Received files go to HOME itself: a folder of that name there is no ordinary one.
		for p in ["", ".ssh", ".SSH/authorized_keys", "AppData/Roaming/x", "APPDATA", "Library/LaunchAgents/a.plist", "custom/data"] {
			assert!(!may(&home, p), "{p}");
		}
		assert!(may(&home, "Game/data.pak") && may(&home, "Game/.git/config"));
		// To a folder above it: nothing outside HOME is a client's to change.
		let above = home.parent().unwrap();
		assert!(may(above, "Game/x") && !may(above, "../other/x") && !may(above, ".ssh/x"));
		assert!(!updatable_in(above, Some(&home), &above.join("other/x"), &own));
		// A folder the user picked in a hidden place is their choice.
		assert!(may(&home.join(".local/in"), ".local/in/Game/x"));
		let _ = std::fs::remove_dir_all(&home);
	}

	/// Without control both requests get the refusal reply; with it back they work again.
	#[tokio::test]
	async fn requests_need_control() {
		let (tx, mut rx) = tokio::sync::mpsc::channel(64);
		let on = Arc::new(AtomicBool::new(false));
		let on_ = on.clone();
		let mut fs = make_on_fs(tx, PathBuf::from("/nonexistent"), move || on_.load(Ordering::SeqCst));
		fs(DataMsg::FsList { path: String::new() });
		let Some(DataMsg::FsEntries { entries, .. }) = rx.recv().await else { panic!("no reply") };
		assert!(entries.len() == 1 && entries[0].sentinel, "the listing says why it is empty");
		// A file that could be served, when this HOME has one.
		let real = list_dir("", Path::new("/nonexistent")).into_iter().find(|e| !e.dir && e.size > 0);
		fs(DataMsg::FsGet { path: real.map_or("x".into(), |e| e.name) });
		let Some(DataMsg::FsEntries { path, entries }) = rx.recv().await else { panic!("no reply") };
		assert!(path.is_empty() && entries[0].sentinel);
		assert!(matches!(rx.recv().await, Some(DataMsg::FileBegin { size: 0, chunks: 1, .. })));
		assert!(matches!(rx.recv().await, Some(DataMsg::FileEnd { .. })));
		on.store(true, Ordering::SeqCst);
		let want = list_dir("", Path::new("/nonexistent")).len();
		fs(DataMsg::FsList { path: String::new() });
		let Some(DataMsg::FsEntries { entries, .. }) = rx.recv().await else { panic!("no reply") };
		assert_eq!(entries.is_empty(), want == 0);
		assert!(entries.iter().all(|e| e.name != no_control()[0].name));
	}

	/// A client from before the new transfers loses what comes too fast, and the whole file when
	/// its end overtakes a chunk.
	#[tokio::test]
	async fn an_old_client_gets_a_file_slowly_and_its_end_last() {
		let (home, _) = home("pace");
		let f = home.join("big");
		std::fs::write(&f, vec![1u8; CHUNK * 100]).unwrap();
		let (tx, mut rx) = tokio::sync::mpsc::channel(256);
		let start = std::time::Instant::now();
		let read = tokio::spawn(async move {
			let (mut chunks, mut last, mut end) = (0, start, None);
			while let Some(m) = rx.recv().await {
				match m {
					DataMsg::FileChunk { .. } => (chunks, last) = (chunks + 1, std::time::Instant::now()),
					DataMsg::FileEnd { .. } => end = Some(last.elapsed()),
					_ => {}
				}
			}
			(chunks, last - start, end)
		});
		assert!(stream_file(&tx, &f, &|| true).await.is_some());
		drop(tx);
		let (chunks, took, end) = read.await.unwrap();
		assert_eq!(chunks, 100);
		assert!(took >= BURST_TIME * 7, "{took:?}");
		assert!(end.unwrap() >= END_AFTER * 9 / 10, "{end:?}");
		let _ = std::fs::remove_dir_all(&home);
	}

	/// Losing control stops a transfer that is under way.
	#[tokio::test]
	async fn a_transfer_stops_when_control_is_taken() {
		let (home, _) = home("stop");
		let f = home.join("big");
		std::fs::write(&f, vec![1u8; CHUNK * 50]).unwrap();
		let (tx, mut rx) = tokio::sync::mpsc::channel(256);
		let asked = std::sync::atomic::AtomicU32::new(0);
		let sent = stream_file(&tx, &f, &|| asked.fetch_add(1, Ordering::SeqCst) < 3).await;
		assert!(sent.is_none());
		drop(tx);
		let mut chunks = 0;
		while let Some(m) = rx.recv().await {
			match m {
				DataMsg::FileChunk { .. } => chunks += 1,
				DataMsg::FileEnd { .. } => panic!("the transfer finished"),
				_ => {}
			}
		}
		assert_eq!(chunks, 3);
		let _ = std::fs::remove_dir_all(&home);
	}
}
