//! The app files inside this installer, written by `scripts/pack-setup.py` (its header
//! describes the layout): a list with hashes, then one xz stream with all files.
//!
//! [`Payload::open`] checks the whole package before the caller changes anything on the PC, so
//! a damaged download is refused while the old Pulsar still runs. Unpacking goes straight to
//! disk and needs about 17 MB of memory.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

const MAGIC: &[u8] = b"PULSARP1";
const HASH_LEN: usize = 32;

/// CI sets `PULSAR_SETUP_PAYLOAD`; a dev build embeds an empty placeholder instead.
static EMBEDDED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

pub fn embedded() -> &'static [u8] {
	EMBEDDED
}

#[derive(Debug, PartialEq)]
pub struct Entry {
	/// With `/`, below the install folder.
	pub path: String,
	size: u64,
	sha256: String,
}

#[derive(Debug)]
pub struct Payload<'a> {
	pub files: Vec<Entry>,
	xz: &'a [u8],
}

fn hex(hash: &[u8]) -> String {
	hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Only plain names below the install folder.
fn plain(path: &str) -> bool {
	!path.is_empty()
		&& !path.contains(['\\', ':'])
		&& Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

impl<'a> Payload<'a> {
	/// The list of files, when every byte of the package is as it was packed.
	pub fn open(data: &'a [u8]) -> Result<Self, String> {
		Self::parse(data).ok_or_else(|| {
			"this setup file is damaged or incomplete; download it again. Nothing was changed.".into()
		})
	}

	fn parse(data: &'a [u8]) -> Option<Self> {
		let (hash, rest) = data.strip_prefix(MAGIC)?.split_at_checked(HASH_LEN)?;
		if Sha256::digest(rest)[..] != *hash {
			return None;
		}
		let (len, rest) = rest.split_first_chunk::<4>()?;
		let (list, xz) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
		let list: Vec<serde_json::Value> = serde_json::from_slice(list).ok()?;
		let files = list
			.iter()
			.map(|f| {
				Some(Entry {
					path: f["path"].as_str().filter(|p| plain(p))?.into(),
					size: f["size"].as_u64()?,
					sha256: f["sha256"].as_str()?.into(),
				})
			})
			.collect::<Option<Vec<_>>>()?;
		Some(Self { files, xz })
	}

	/// Write every file below `dir`; `None` only reads and checks them. `done` hears about each
	/// finished file.
	pub fn unpack(&self, dir: Option<&Path>, mut done: impl FnMut(usize, &str)) -> Result<(), String> {
		let mut xz = lzma_rust2::XzReader::new(self.xz, false);
		let mut buf = vec![0u8; 256 * 1024];
		for (i, f) in self.files.iter().enumerate() {
			let mut out = match dir {
				Some(d) => Some(create(&d.join(f.path.split('/').collect::<PathBuf>()))?),
				None => None,
			};
			let mut hash = Sha256::new();
			let mut left = f.size;
			while left > 0 {
				let want = left.min(buf.len() as u64) as usize;
				let n = xz.read(&mut buf[..want]).map_err(|e| format!("{}: {e}", f.path))?;
				if n == 0 {
					return Err(format!("{}: the package ends too early", f.path));
				}
				hash.update(&buf[..n]);
				if let Some((file, path)) = &mut out {
					file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", path.display()))?;
				}
				left -= n as u64;
			}
			if hex(&hash.finalize()) != f.sha256 {
				return Err(format!("{}: wrong content after unpacking", f.path));
			}
			done(i, &f.path);
		}
		Ok(())
	}
}

fn create(path: &Path) -> Result<(std::fs::File, PathBuf), String> {
	let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
	if let Some(parent) = path.parent() {
		std::fs::create_dir_all(parent).map_err(|e| err(parent, e))?;
	}
	// The old program was ended a moment ago: Windows keeps its file locked until it is really gone,
	// and a virus scanner can hold a new file for a moment. Giving up would leave half an update.
	let start = std::time::Instant::now();
	loop {
		match std::fs::File::create(path) {
			Ok(file) => return Ok((file, path.to_path_buf())),
			Err(e) if locked(&e) && start.elapsed() < LOCK_WAIT => {
				std::thread::sleep(std::time::Duration::from_millis(100));
			}
			Err(e) => return Err(err(path, e)),
		}
	}
}

/// How long a file of the old install may stay locked.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// ERROR_ACCESS_DENIED (a program that still runs), ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION,
/// ERROR_USER_MAPPED_FILE.
fn locked(e: &std::io::Error) -> bool {
	cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The same layout as `pack-setup.py` writes.
	fn pack(files: &[(&str, &[u8])]) -> Vec<u8> {
		let list: Vec<_> = files
			.iter()
			.map(|(p, d)| serde_json::json!({ "path": p, "size": d.len(), "sha256": hex(&Sha256::digest(d)) }))
			.collect();
		let mut xz = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
		for (_, d) in files {
			xz.write_all(d).unwrap();
		}
		seal(&serde_json::to_vec(&list).unwrap(), &xz.finish().unwrap())
	}

	fn seal(list: &[u8], xz: &[u8]) -> Vec<u8> {
		let rest = [&(list.len() as u32).to_le_bytes()[..], list, xz].concat();
		[MAGIC, &Sha256::digest(&rest)[..], &rest].concat()
	}

	fn temp(name: &str) -> PathBuf {
		std::env::temp_dir().join(format!("pulsar-payload-{name}-{}", std::process::id()))
	}

	#[test]
	fn files_come_out_as_they_went_in() {
		let big: Vec<u8> = (0..700_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();
		let data = pack(&[("pulsar.exe", &big), ("resources/a/empty.txt", b""), ("resources/b.dll", b"dll")]);
		let p = Payload::open(&data).unwrap();
		let dir = temp("roundtrip");
		let mut seen = Vec::new();
		p.unpack(Some(&dir), |i, n| seen.push((i, n.to_string()))).unwrap();
		assert_eq!(std::fs::read(dir.join("pulsar.exe")).unwrap(), big);
		assert_eq!(std::fs::read(dir.join("resources").join("a").join("empty.txt")).unwrap(), b"");
		assert_eq!(std::fs::read(dir.join("resources").join("b.dll")).unwrap(), b"dll");
		assert_eq!(seen.last().unwrap(), &(2, "resources/b.dll".to_string()));
		// An update writes over a longer old file.
		std::fs::write(dir.join("resources").join("b.dll"), b"a longer old one").unwrap();
		p.unpack(Some(&dir), |_, _| {}).unwrap();
		assert_eq!(std::fs::read(dir.join("resources").join("b.dll")).unwrap(), b"dll");
		std::fs::remove_dir_all(&dir).unwrap();
	}

	/// An update right after the old Pulsar was ended.
	#[cfg(windows)]
	#[test]
	fn a_file_that_is_still_locked_is_waited_for() {
		use std::os::windows::fs::OpenOptionsExt;
		let data = pack(&[("pulsar.exe", b"new")]);
		let dir = temp("locked");
		std::fs::create_dir_all(&dir).unwrap();
		let exe = dir.join("pulsar.exe");
		std::fs::write(&exe, b"the old one").unwrap();
		let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&exe).unwrap();
		let release = std::thread::spawn(move || {
			std::thread::sleep(std::time::Duration::from_millis(400));
			drop(held);
		});
		Payload::open(&data).unwrap().unpack(Some(&dir), |_, _| {}).unwrap();
		release.join().unwrap();
		assert_eq!(std::fs::read(&exe).unwrap(), b"new");
		std::fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn a_changed_or_cut_off_package_is_refused_before_anything_is_written() {
		let data = pack(&[("pulsar.exe", b"exe"), ("x.txt", b"text")]);
		assert!(Payload::open(&data).is_ok());
		for at in 0..data.len() {
			let mut d = data.clone();
			d[at] ^= 1;
			assert!(Payload::open(&d).is_err(), "byte {at}");
			assert!(Payload::open(&data[..at]).is_err(), "cut at {at}");
		}
		assert!(Payload::open(b"").is_err());
		assert!(Payload::open(&[&data[..], b"x"].concat()).is_err());
	}

	#[test]
	fn a_list_that_does_not_fit_its_stream_is_an_error() {
		let mut xz = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
		xz.write_all(b"four").unwrap();
		let xz = xz.finish().unwrap();
		for (size, sha) in [(5, hex(&Sha256::digest(b"four"))), (4, hex(&Sha256::digest(b"else")))] {
			let list = serde_json::json!([{ "path": "a", "size": size, "sha256": sha }]).to_string();
			let data = seal(list.as_bytes(), &xz);
			assert!(Payload::open(&data).unwrap().unpack(None, |_, _| {}).is_err());
		}
	}

	#[test]
	fn only_names_below_the_install_folder() {
		for bad in ["", "/a", "../a", "a/../../b", r"a\b", "C:/a", "c:a", "."] {
			assert!(!plain(bad), "{bad}");
			assert!(Payload::open(&pack(&[(bad, b"x")])).is_err());
		}
		assert!(plain("resources/usbip/usbip2_ude.sys"));
	}

	/// With `PULSAR_TEST_PAYLOAD=<file from pack-setup.py>` and `PULSAR_TEST_FOLDER=<what went
	/// in>`: the real package, file by file.
	#[test]
	fn a_real_package() {
		let (Some(file), Some(folder)) =
			(std::env::var_os("PULSAR_TEST_PAYLOAD"), std::env::var_os("PULSAR_TEST_FOLDER"))
		else {
			return;
		};
		let data = std::fs::read(file).unwrap();
		let p = Payload::open(&data).unwrap();
		let dir = temp("real");
		p.unpack(Some(&dir), |_, _| {}).unwrap();
		for f in &p.files {
			let (a, b) = (std::fs::read(Path::new(&folder).join(&f.path)), std::fs::read(dir.join(&f.path)));
			assert!(a.unwrap() == b.unwrap(), "{}", f.path);
		}
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
