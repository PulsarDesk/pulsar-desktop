//! The Windows side of the driver setup. Decisions are in [`super::plan`].

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use pulsar_core::input::ds5::{attach, vhci_win};
use pulsar_core::input::vigem;
use windows_sys::core::{BOOL, GUID};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Registry::*;

use super::catalog::{Driver, Kind, ALL};
use super::files::{self, Arch, FileSet};
use super::plan::{self, BootDisk, Facts, Marker, Outcome, Package, Remove, Setup};
use super::{DriverStatus, Request};

/// The official usbip-win2 installer's uninstall key (Inno Setup AppId + `_is1`).
const OFFICIAL_USBIP: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{199505b0-b93d-4521-a8c7-897818e0205a}_is1";
/// How each driver's last setup ended, for the caller of an elevated run with several.
const RESULTS_KEY: &str = r"SOFTWARE\Pulsar\DriverSetup";
const SIGNER: &str = "Microsoft Windows Hardware Compatibility Publisher";

/// Device installs can wait for other hardware; after this the caller stops waiting.
const TOTAL_LIMIT: Duration = Duration::from_secs(360);
const PNPUTIL_LIMIT: Duration = Duration::from_secs(150);

fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
	use std::os::windows::ffi::OsStrExt;
	p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(b: &[u16]) -> String {
	let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
	String::from_utf16_lossy(&b[..n])
}

fn last_error() -> std::io::Error {
	std::io::Error::last_os_error()
}

// ── Log: kept in the registry next to the marker (admin-only to write, everyone reads) ──────

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn note(line: String) {
	tracing::info!("driver: {line}");
	LOG.lock().unwrap_or_else(|e| e.into_inner()).push(line);
}

macro_rules! note {
	($($a:tt)*) => { note(format!($($a)*)) };
}

/// The last lines about a driver, and the last errors, in Windows' device install log.
fn note_setupapi_lines(d: &Driver) {
	use std::io::{Read, Seek, SeekFrom};
	let Ok(mut f) = std::fs::File::open(windows_dir().join(r"INF\setupapi.dev.log")) else { return };
	let len = f.metadata().map(|m| m.len()).unwrap_or(0);
	let _ = f.seek(SeekFrom::Start(len.saturating_sub(48 * 1024)));
	let mut b = Vec::new();
	let _ = f.read_to_end(&mut b);
	let text = String::from_utf8_lossy(&b);
	let lines: Vec<&str> = text
		.lines()
		.filter(|l| l.starts_with('!') || d.log_words.iter().any(|w| l.contains(w)))
		.collect();
	for l in lines.iter().skip(lines.len().saturating_sub(25)) {
		note!("setupapi: {}", l.trim());
	}
}

// ── Registry ────────────────────────────────────────────────────────────────────────────────

struct Key(HKEY);
impl Drop for Key {
	fn drop(&mut self) {
		unsafe { RegCloseKey(self.0) };
	}
}

impl Key {
	fn open(path: &str) -> Option<Self> {
		let mut h: HKEY = std::ptr::null_mut();
		let r = unsafe {
			RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(path).as_ptr(), 0, KEY_READ | KEY_WOW64_64KEY, &mut h)
		};
		(r == 0).then_some(Self(h))
	}

	fn create(path: &str) -> std::io::Result<Self> {
		let mut h: HKEY = std::ptr::null_mut();
		let r = unsafe {
			RegCreateKeyExW(
				HKEY_LOCAL_MACHINE,
				wide(path).as_ptr(),
				0,
				std::ptr::null(),
				0,
				KEY_READ | KEY_WRITE | KEY_WOW64_64KEY,
				std::ptr::null(),
				&mut h,
				std::ptr::null_mut(),
			)
		};
		if r != 0 {
			return Err(std::io::Error::from_raw_os_error(r as i32));
		}
		Ok(Self(h))
	}

	fn raw(&self, name: &str) -> Option<(u32, Vec<u8>)> {
		let name = wide(name);
		let (mut ty, mut len) = (0u32, 0u32);
		unsafe {
			if RegQueryValueExW(self.0, name.as_ptr(), std::ptr::null(), &mut ty, std::ptr::null_mut(), &mut len) != 0 {
				return None;
			}
			let mut b = vec![0u8; len as usize];
			if RegQueryValueExW(self.0, name.as_ptr(), std::ptr::null(), &mut ty, b.as_mut_ptr(), &mut len) != 0 {
				return None;
			}
			b.truncate(len as usize);
			Some((ty, b))
		}
	}

	/// A REG_SZ or REG_MULTI_SZ value as its strings.
	fn strings(&self, name: &str) -> Vec<String> {
		let Some((ty, b)) = self.raw(name) else { return Vec::new() };
		if ty != REG_SZ && ty != REG_MULTI_SZ {
			return Vec::new();
		}
		let w: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
		w.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
	}

	fn subkeys(&self) -> Vec<String> {
		let mut out = Vec::new();
		for i in 0.. {
			// A key name has at most 255 characters.
			let mut name = [0u16; 256];
			let mut len = name.len() as u32;
			let r = unsafe {
				RegEnumKeyExW(
					self.0,
					i,
					name.as_mut_ptr(),
					&mut len,
					std::ptr::null(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
				)
			};
			if r != 0 {
				break;
			}
			out.push(String::from_utf16_lossy(&name[..len as usize]));
		}
		out
	}

	/// Every REG_SZ value's data.
	fn all_strings(&self) -> Vec<String> {
		let mut out = Vec::new();
		for i in 0.. {
			let mut name = vec![0u16; 16384];
			let mut len = name.len() as u32;
			let r = unsafe {
				RegEnumValueW(
					self.0,
					i,
					name.as_mut_ptr(),
					&mut len,
					std::ptr::null(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
				)
			};
			if r != 0 {
				break;
			}
			out.extend(self.string(&String::from_utf16_lossy(&name[..len as usize])));
		}
		out
	}

	fn string(&self, name: &str) -> Option<String> {
		self.strings(name).into_iter().next()
	}

	fn set(&self, name: &str, ty: u32, data: &[u16]) -> std::io::Result<()> {
		let r = unsafe {
			RegSetValueExW(self.0, wide(name).as_ptr(), 0, ty, data.as_ptr() as *const u8, (data.len() * 2) as u32)
		};
		if r != 0 {
			return Err(std::io::Error::from_raw_os_error(r as i32));
		}
		Ok(())
	}

	fn set_string(&self, name: &str, v: &str) -> std::io::Result<()> {
		self.set(name, REG_SZ, &wide(v))
	}

	fn set_strings(&self, name: &str, v: &[String]) -> std::io::Result<()> {
		let mut d: Vec<u16> = v.iter().filter(|s| !s.is_empty()).flat_map(|s| wide(s)).collect();
		d.push(0);
		self.set(name, REG_MULTI_SZ, &d)
	}

	fn delete(&self, name: &str) {
		unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) };
	}
}

fn read_marker(d: &Driver) -> Option<Marker> {
	let k = Key::open(d.record)?;
	Some(Marker {
		version: k.string("Version")?,
		node: k.string("Node"),
		packages: k
			.strings("Packages")
			.iter()
			.filter_map(|p| {
				let (oem, sha256) = p.split_once('|')?;
				Some(Package { oem: oem.into(), sha256: sha256.into() })
			})
			.collect(),
	})
}

fn write_marker(d: &Driver, m: &Marker) -> std::io::Result<()> {
	let k = Key::create(d.record)?;
	k.set_string("Version", &m.version)?;
	match &m.node {
		Some(n) => k.set_string("Node", n)?,
		None => k.delete("Node"),
	}
	let p: Vec<String> = m.packages.iter().map(|p| format!("{}|{}", p.oem, p.sha256)).collect();
	k.set_strings("Packages", &p)
}

fn delete_marker(d: &Driver) {
	if let Ok(k) = Key::create(d.record) {
		for v in ["Version", "Node", "Packages"] {
			k.delete(v);
		}
	}
}

/// Write down how it ended, and this run's log lines.
fn save_log(d: &Driver, o: Outcome) {
	let lines = std::mem::take(&mut *LOG.lock().unwrap_or_else(|e| e.into_inner()));
	if let Ok(k) = Key::create(d.record) {
		let _ = k.set_strings("Log", &lines);
		let _ = k.set_string("LastOutcome", &format!("{o:?} ({})", o.code()));
	}
}

// ── What is on this PC ──────────────────────────────────────────────────────────────────────

fn windows_dir() -> PathBuf {
	use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
	let mut b = [0u16; 260];
	let n = unsafe { GetSystemWindowsDirectoryW(b.as_mut_ptr(), b.len() as u32) };
	if n == 0 || n as usize >= b.len() {
		return PathBuf::from(r"C:\Windows");
	}
	PathBuf::from(from_wide(&b))
}

fn native_arch() -> Option<Arch> {
	use windows_sys::Win32::System::SystemInformation::{IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64};
	use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
	let (mut process, mut native) = (0, 0);
	if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
		return None;
	}
	match native {
		IMAGE_FILE_MACHINE_AMD64 => Some(Arch::X64),
		IMAGE_FILE_MACHINE_ARM64 => Some(Arch::Arm64),
		_ => None,
	}
}

fn build() -> u32 {
	Key::open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
		.and_then(|k| k.string("CurrentBuildNumber"))
		.and_then(|s| s.parse().ok())
		.unwrap_or(0)
}

/// The kind of disk Windows runs from. A filter on every USB 3 hub is the last thing a Windows
/// on a USB disk needs: after installing it, one did not start any more (upstream issue #201).
fn boot_disk() -> BootDisk {
	use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
	use windows_sys::Win32::System::IO::DeviceIoControl;
	const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
	/// Offset of `BusType` in STORAGE_DEVICE_DESCRIPTOR.
	const BUS_TYPE: usize = 28;

	// "Windows To Go".
	if let Some((_, v)) =
		Key::open(r"SYSTEM\CurrentControlSet\Control").and_then(|k| k.raw("PortableOperatingSystem"))
	{
		if v.first().is_some_and(|&b| b != 0) {
			return BootDisk::Usb;
		}
	}
	let dir = windows_dir();
	let Some(drive) = dir.to_str().and_then(|s| s.get(..2)).filter(|d| d.ends_with(':')) else {
		return BootDisk::Unknown;
	};
	unsafe {
		let h = CreateFileW(
			wide(&format!(r"\\.\{drive}")).as_ptr(),
			0,
			FILE_SHARE_READ | FILE_SHARE_WRITE,
			std::ptr::null(),
			OPEN_EXISTING,
			0,
			std::ptr::null_mut(),
		);
		if h == INVALID_HANDLE_VALUE {
			return BootDisk::Unknown;
		}
		// STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery }.
		let query = [0u32; 3];
		let mut out = [0u8; 1024];
		let mut n = 0u32;
		let ok = DeviceIoControl(
			h,
			IOCTL_STORAGE_QUERY_PROPERTY,
			query.as_ptr() as *const c_void,
			std::mem::size_of_val(&query) as u32,
			out.as_mut_ptr() as *mut c_void,
			out.len() as u32,
			&mut n,
			std::ptr::null_mut(),
		);
		CloseHandle(h);
		if ok == 0 || (n as usize) < BUS_TYPE + 4 {
			return BootDisk::Unknown;
		}
		match out[BUS_TYPE] {
			7 => BootDisk::Usb,
			// 0: the disk's driver does not say. 15: Windows runs from a .vhdx, which can be
			// on any disk.
			0 | 15 => BootDisk::Unknown,
			_ => BootDisk::Internal,
		}
	}
}

// ── What differs between the drivers ────────────────────────────────────────────────────────

/// The driver's official product is installed.
fn official(d: &Driver) -> bool {
	match d.kind {
		Kind::Usbip => {
			Key::open(OFFICIAL_USBIP).is_some()
				|| std::env::var_os("ProgramFiles")
					.is_some_and(|p| Path::new(&p).join(r"USBip\usbip.exe").is_file())
		}
		// Each release has another product code, so by name.
		Kind::Vigem => installed_programs().iter().any(|n| plan::is_official_vigem(n)),
	}
}

/// The engine can make a virtual pad right now, with whichever driver is there.
fn works(d: &Driver) -> bool {
	match d.kind {
		Kind::Usbip => attach::available(),
		Kind::Vigem => vigem::bus_answers(),
	}
}

/// The driver itself answers (after installing it).
fn answers(d: &Driver) -> bool {
	match d.kind {
		Kind::Usbip => matches!(vhci_win::probe(), vhci_win::Probe::Ready(_)),
		Kind::Vigem => vigem::bus_answers(),
	}
}

/// Pads plugged in, `None` when the driver does not answer. `ours`: our device's id.
fn attached(d: &Driver, ours: Option<&str>) -> Option<usize> {
	match d.kind {
		Kind::Usbip => {
			let path = format!(
				r"\\?\{}#{{b4030c06-dc5f-4fcc-87eb-e5515a0935c0}}",
				ours?.replace('\\', "#")
			);
			vhci_win::imported(&path).ok().map(|l| l.len())
		}
		// Of every bus: Windows does not say which one a program talks to.
		Kind::Vigem => Some(vigem::pads_connected()),
	}
}

/// The display names in Windows' list of installed programs, for all users.
fn installed_programs() -> Vec<String> {
	[r"SOFTWARE", r"SOFTWARE\WOW6432Node"]
		.iter()
		.flat_map(|root| {
			let path = format!(r"{root}\Microsoft\Windows\CurrentVersion\Uninstall");
			let names = Key::open(&path).map(|k| k.subkeys()).unwrap_or_default();
			names.into_iter().filter_map(move |n| Key::open(&format!(r"{path}\{n}"))?.string("DisplayName"))
		})
		.collect()
}

/// The version of the driver a device runs with.
fn driver_version(devinst: u32) -> Option<String> {
	let mut b = [0u16; 128];
	let mut len = std::mem::size_of_val(&b) as u32;
	let r = unsafe {
		CM_Get_DevNode_Registry_PropertyW(
			devinst,
			CM_DRP_DRIVER,
			std::ptr::null_mut(),
			b.as_mut_ptr().cast(),
			&mut len,
			0,
		)
	};
	if r != CR_SUCCESS {
		return None;
	}
	Key::open(&format!(r"SYSTEM\CurrentControlSet\Control\Class\{}", from_wide(&b)))?.string("DriverVersion")
}

/// The program path in a Windows Firewall rule for a `pulsar.exe`, lower case.
fn pulsar_in_rule(rule: &str) -> Option<String> {
	rule.split('|')
		.find_map(|f| f.strip_prefix("App="))
		.map(str::to_lowercase)
		.filter(|p| p.ends_with(r"\pulsar.exe"))
}

/// Another installed Pulsar needs the driver too. Every install has a firewall rule with its
/// path (firewall.rs), and any user may read those; another user's folder they may not, so only
/// "not found" counts as gone.
fn other_pulsar() -> bool {
	let me = std::env::current_exe().unwrap_or_default().to_string_lossy().to_lowercase();
	let mut all: Vec<String> = Key::open(
		r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\FirewallRules",
	)
	.map(|k| k.all_strings().iter().filter_map(|r| pulsar_in_rule(r)).collect())
	.unwrap_or_default();
	if let Some(p) = std::env::var_os("ProgramFiles") {
		all.push(Path::new(&p).join(r"Pulsar\pulsar.exe").to_string_lossy().to_lowercase());
	}
	all.iter().any(|p| {
		*p != me && !matches!(std::fs::metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
	})
}

struct DevList(HDEVINFO);
impl Drop for DevList {
	fn drop(&mut self) {
		unsafe { SetupDiDestroyDeviceInfoList(self.0) };
	}
}

fn devinfo() -> SP_DEVINFO_DATA {
	let mut d: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
	d.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
	d
}

fn instance_id(list: &DevList, dev: &SP_DEVINFO_DATA) -> Option<String> {
	let mut id = [0u16; 512];
	let ok = unsafe {
		SetupDiGetDeviceInstanceIdW(list.0, dev, id.as_mut_ptr(), id.len() as u32, std::ptr::null_mut())
	};
	(ok != 0).then(|| from_wide(&id))
}

/// Every device of this driver, present or not, `(instance id, devinst)`.
fn nodes(d: &Driver) -> Vec<(String, u32)> {
	let mut out = Vec::new();
	unsafe {
		let l = SetupDiGetClassDevsW(std::ptr::null(), wide("ROOT").as_ptr(), std::ptr::null_mut(), DIGCF_ALLCLASSES);
		if l == INVALID_HANDLE_VALUE as HDEVINFO {
			return out;
		}
		let l = DevList(l);
		for i in 0.. {
			let mut dev = devinfo();
			if SetupDiEnumDeviceInfo(l.0, i, &mut dev) == 0 {
				break;
			}
			let mut b = [0u8; 1024];
			let mut need = 0u32;
			if SetupDiGetDeviceRegistryPropertyW(
				l.0,
				&dev,
				SPDRP_HARDWAREID,
				std::ptr::null_mut(),
				b.as_mut_ptr(),
				b.len() as u32,
				&mut need,
			) == 0
			{
				continue;
			}
			let ids: Vec<u16> = b[..(need as usize).min(b.len())]
				.as_chunks::<2>()
				.0
				.iter()
				.map(|c| u16::from_le_bytes(*c))
				.collect();
			let ids = String::from_utf16_lossy(&ids);
			let same = |id: &str| d.hardware_ids.iter().any(|h| h.eq_ignore_ascii_case(id));
			if ids.split('\0').any(same) {
				if let Some(id) = instance_id(&l, &dev) {
					out.push((id, dev.DevInst));
				}
			}
		}
	}
	out
}

/// The problem code Windows shows for a device, 0 = none.
fn device_problem(devinst: u32) -> u32 {
	let (mut status, mut problem) = (0, 0);
	let known = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) == CR_SUCCESS };
	if known && status & DN_HAS_PROBLEM != 0 {
		problem
	} else {
		0
	}
}

/// Windows says this device works only after a restart.
fn needs_restart(devinst: u32) -> bool {
	let (mut status, mut problem) = (0, 0);
	let known = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) == CR_SUCCESS };
	known
		&& (status & DN_NEED_RESTART != 0
			|| (status & DN_HAS_PROBLEM != 0 && problem == CM_PROB_NEED_RESTART))
}

fn bundled(d: &Driver) -> PathBuf {
	std::env::current_exe()
		.ok()
		.and_then(|e| e.parent().map(Path::to_path_buf))
		.unwrap_or_default()
		.join("resources")
		.join(d.id)
}

/// The ids of this driver's devices, and of other programs' devices that do the same job. HP
/// ships a changed ViGEmBus with a hardware id of its own; the driver refuses a second bus.
fn devices(d: &Driver) -> Vec<String> {
	let mut ids: Vec<String> = nodes(d).into_iter().map(|n| n.0).collect();
	if d.kind == Kind::Vigem {
		for b in vigem::buses() {
			if !ids.iter().any(|i| i.eq_ignore_ascii_case(&b)) {
				ids.push(b);
			}
		}
	}
	ids
}

/// The devices of `d` without a driver, see [`plan::leftover`].
fn leftovers(d: &Driver, official: bool) -> Vec<String> {
	nodes(d)
		.into_iter()
		.filter(|(id, n)| plan::leftover(d.is_ours(id), official, driver_version(*n).is_some(), needs_restart(*n)))
		.map(|n| n.0)
		.collect()
}

fn facts(d: &'static Driver) -> Facts {
	let official = official(d);
	let mut f = Facts {
		driver: d,
		files: files::identify(d, &bundled(d)),
		native: native_arch(),
		build: build(),
		boot: boot_disk(),
		official,
		nodes: devices(d),
		leftovers: leftovers(d, official),
		marker: read_marker(d),
		attached: None,
		works: works(d),
		other_pulsar: other_pulsar(),
	};
	f.nodes.retain(|n| !f.leftovers.contains(n));
	f.attached = attached(d, f.our_node());
	f
}

/// `oemNN.inf` of the package whose INF has this hash, if Windows has it. Windows keeps an
/// unchanged copy of every added INF under that name.
fn find_package(sha: &str) -> Option<String> {
	std::fs::read_dir(windows_dir().join("INF")).ok()?.flatten().find_map(|e| {
		let name = e.file_name().to_string_lossy().to_lowercase();
		if !name.starts_with("oem") || !name.ends_with(".inf") || e.metadata().ok()?.len() > 64 * 1024 {
			return None;
		}
		let d = std::fs::read(e.path()).ok()?;
		(files::sha256(&d) == sha).then_some(name)
	})
}

/// The package still is what the marker says.
fn package_is_ours(p: &Package) -> bool {
	let plain = p.oem.starts_with("oem") && p.oem.ends_with(".inf") && !p.oem.contains(['\\', '/']);
	plain
		&& std::fs::read(windows_dir().join("INF").join(&p.oem))
			.is_ok_and(|d| files::sha256(&d) == p.sha256)
}

// ── Checking the files ──────────────────────────────────────────────────────────────────────

/// A copy of the driver files only administrators can change. The per-user install folder is
/// writable for the user; without the copy a file could be swapped after the check.
struct Staged(PathBuf);

impl Staged {
	fn new(d: &Driver, from: &Path) -> std::io::Result<Self> {
		use windows_sys::Win32::Security::Authorization::{
			ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
		};
		use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
		use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
		let t = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map(|d| d.as_nanos())
			.unwrap_or(0);
		let dir = windows_dir()
			.join("Temp")
			.join(format!("pulsar-{}-{}-{t}", d.id, std::process::id()));
		unsafe {
			let mut sd = std::ptr::null_mut();
			if ConvertStringSecurityDescriptorToSecurityDescriptorW(
				wide("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)").as_ptr(),
				SDDL_REVISION_1,
				&mut sd,
				std::ptr::null_mut(),
			) == 0
			{
				return Err(last_error());
			}
			let sa = SECURITY_ATTRIBUTES {
				nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
				lpSecurityDescriptor: sd,
				bInheritHandle: 0,
			};
			// Fails when the folder exists, so nobody can have prepared it.
			let ok = CreateDirectoryW(wide_path(&dir).as_ptr(), &sa);
			let e = last_error();
			LocalFree(sd as _);
			if ok == 0 {
				return Err(e);
			}
		}
		let s = Self(dir);
		for (name, ..) in d.files {
			// Read and write, not `copy`: the copy must not bring its own permissions.
			std::fs::write(s.0.join(name), std::fs::read(from.join(name))?)?;
		}
		Ok(s)
	}
}

impl Drop for Staged {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

/// The name on a file's valid Authenticode signature. No network access.
fn signer(file: &Path) -> Result<String, String> {
	use windows_sys::Win32::Security::Cryptography::{CertGetNameStringW, CERT_NAME_SIMPLE_DISPLAY_TYPE};
	use windows_sys::Win32::Security::WinTrust::*;
	unsafe {
		let path = wide_path(file);
		let mut fi: WINTRUST_FILE_INFO = std::mem::zeroed();
		fi.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
		fi.pcwszFilePath = path.as_ptr();
		let mut d: WINTRUST_DATA = std::mem::zeroed();
		d.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
		d.dwUIChoice = WTD_UI_NONE;
		d.fdwRevocationChecks = WTD_REVOKE_NONE;
		d.dwUnionChoice = WTD_CHOICE_FILE;
		d.Anonymous.pFile = &mut fi;
		d.dwStateAction = WTD_STATEACTION_VERIFY;
		d.dwProvFlags = WTD_CACHE_ONLY_URL_RETRIEVAL;
		let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
		let no_window = INVALID_HANDLE_VALUE as HWND;
		let r = WinVerifyTrust(no_window, &mut action, &mut d as *mut _ as *mut c_void);
		let name = if r != 0 {
			Err(format!("signature 0x{:08X}", r as u32))
		} else {
			let prov = WTHelperProvDataFromStateData(d.hWVTStateData);
			let sgnr = if prov.is_null() {
				std::ptr::null_mut()
			} else {
				WTHelperGetProvSignerFromChain(prov, 0, 0, 0)
			};
			let cert = if sgnr.is_null() {
				std::ptr::null_mut()
			} else {
				WTHelperGetProvCertFromChain(sgnr, 0)
			};
			if cert.is_null() {
				Err("no signer".into())
			} else {
				let mut b = [0u16; 256];
				CertGetNameStringW(
					(*cert).pCert,
					CERT_NAME_SIMPLE_DISPLAY_TYPE,
					0,
					std::ptr::null(),
					b.as_mut_ptr(),
					b.len() as u32,
				);
				Ok(from_wide(&b))
			}
		};
		d.dwStateAction = WTD_STATEACTION_CLOSE;
		WinVerifyTrust(no_window, &mut action, &mut d as *mut _ as *mut c_void);
		name
	}
}

/// All files are the pinned ones for this PC and Microsoft signed the catalogs. (The
/// catalogs hold the hashes of the other files; the arm64 `.sys` files carry no signature of
/// their own. Windows checks catalog and files again when it takes a package.)
fn check(d: &Driver, dir: &Path) -> Result<(), String> {
	match (files::identify(d, dir), native_arch()) {
		(FileSet::Complete(a), Some(n)) if a == n => {}
		(s, n) => return Err(format!("driver files: {s:?}, this PC: {n:?}")),
	}
	for c in d.catalogs {
		let s = signer(&dir.join(c))?;
		if s != SIGNER {
			return Err(format!("{c} is signed by {s:?}"));
		}
	}
	Ok(())
}

// ── Changing things ─────────────────────────────────────────────────────────────────────────

/// Run Windows' pnputil; whether a restart is needed.
fn pnputil(args: &[&str]) -> Result<bool, String> {
	let exe = windows_dir().join(r"System32\pnputil.exe");
	let mut c = std::process::Command::new(exe);
	c.args(args)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null());
	crate::process::no_window(&mut c);
	let t = Instant::now();
	let mut child = c.spawn().map_err(|e| format!("pnputil: {e}"))?;
	let status = loop {
		match child.try_wait() {
			Ok(Some(s)) => break s,
			Ok(None) if t.elapsed() < PNPUTIL_LIMIT => std::thread::sleep(Duration::from_millis(50)),
			// Not killed: Windows' own installer process goes on either way.
			_ => return Err(format!("pnputil {} did not finish", args.join(" "))),
		}
	};
	let code = status.code().unwrap_or(-1);
	note!("pnputil {} -> {code} in {} ms", args.join(" "), t.elapsed().as_millis());
	pnputil_result(code).ok_or_else(|| format!("pnputil {} failed ({code})", args.join(" ")))
}

/// pnputil's exit codes: `Some(restart needed)`, or `None` for a failure.
fn pnputil_result(code: i32) -> Option<bool> {
	match code {
		// 259 ERROR_NO_MORE_ITEMS: the package is there, no device needed a change.
		0 | 259 => Some(false),
		// 3010 ERROR_SUCCESS_REBOOT_REQUIRED, 1641 ERROR_SUCCESS_REBOOT_INITIATED (only with
		// /reboot, which we never pass).
		3010 | 1641 => Some(true),
		_ => None,
	}
}

/// Register a new device for the driver; its instance id.
fn create_node(driver: &Driver) -> Result<String, String> {
	let class = GUID::from_u128(driver.class);
	unsafe {
		let l = SetupDiCreateDeviceInfoList(&class, std::ptr::null_mut());
		if l == INVALID_HANDLE_VALUE as HDEVINFO {
			return Err(format!("device list: {}", last_error()));
		}
		let l = DevList(l);
		let mut d = devinfo();
		// The name part of `ROOT\<name>\nnnn`.
		if SetupDiCreateDeviceInfoW(
			l.0,
			wide(driver.node_name).as_ptr(),
			&class,
			std::ptr::null(),
			std::ptr::null_mut(),
			DICD_GENERATE_ID,
			&mut d,
		) == 0
		{
			return Err(format!("creating the device: {}", last_error()));
		}
		let mut ids = wide(driver.hardware_ids[0]);
		ids.push(0); // REG_MULTI_SZ
		if SetupDiSetDeviceRegistryPropertyW(
			l.0,
			&mut d,
			SPDRP_HARDWAREID,
			ids.as_ptr() as *const u8,
			(ids.len() * 2) as u32,
		) == 0
		{
			return Err(format!("the device's hardware id: {}", last_error()));
		}
		if SetupDiCallClassInstaller(DIF_REGISTERDEVICE, l.0, &d) == 0 {
			return Err(format!("registering the device: {}", last_error()));
		}
		match instance_id(&l, &d) {
			Some(id) => Ok(id),
			None => {
				SetupDiCallClassInstaller(DIF_REMOVE, l.0, &d);
				Err("the new device has no id".into())
			}
		}
	}
}

/// Put our package's driver on every device with our hardware id. (`plan::setup` gets here only
/// when there is no other one than ours.)
fn update_driver(d: &Driver, inf: &Path) -> Result<bool, String> {
	let mut reboot: BOOL = 0;
	let ok = unsafe {
		UpdateDriverForPlugAndPlayDevicesW(
			std::ptr::null_mut(),
			wide(d.hardware_ids[0]).as_ptr(),
			wide_path(inf).as_ptr(),
			INSTALLFLAG_FORCE,
			&mut reboot,
		)
	};
	if ok == 0 {
		return Err(format!("starting the driver: {}", last_error()));
	}
	Ok(reboot != 0)
}

/// Remove one device; whether a restart is needed. Only a device of this driver is accepted.
fn remove_node(driver: &Driver, id: &str) -> Result<bool, String> {
	if !nodes(driver).iter().any(|n| n.0.eq_ignore_ascii_case(id)) {
		return Ok(false);
	}
	unsafe {
		let l = SetupDiCreateDeviceInfoList(std::ptr::null(), std::ptr::null_mut());
		if l == INVALID_HANDLE_VALUE as HDEVINFO {
			return Err(format!("device list: {}", last_error()));
		}
		let l = DevList(l);
		let mut d = devinfo();
		let mut reboot: BOOL = 0;
		if SetupDiOpenDeviceInfoW(l.0, wide(id).as_ptr(), std::ptr::null_mut(), 0, &mut d) == 0
			|| DiUninstallDevice(std::ptr::null_mut(), l.0, &d, 0, &mut reboot) == 0
		{
			return Err(format!("removing {id}: {}", last_error()));
		}
		note!("removed device {id}, restart {}", reboot != 0);
		Ok(reboot != 0)
	}
}

fn install(f: &Facts) -> Outcome {
	let d = f.driver;
	let staged = match Staged::new(d, &bundled(d)) {
		Ok(s) => s,
		Err(e) => {
			note!("copying the driver files: {e}");
			return Outcome::Failed;
		}
	};
	if let Err(e) = check(d, &staged.0) {
		note!("{e}");
		return Outcome::BadFiles;
	}
	// Before the driver comes: Windows would put it on these as well, and only one can work.
	for id in &f.leftovers {
		if let Err(e) = remove_node(d, id) {
			note!("a device without a driver stays: {e}");
		}
	}
	match install_checked(f, &staged.0) {
		Ok(restart) => {
			if restart {
				return Outcome::RestartNeeded;
			}
			// The device starts within a second or two.
			let deadline = Instant::now() + Duration::from_secs(15);
			while Instant::now() < deadline {
				if answers(d) {
					note!("the driver answers");
					return Outcome::Done;
				}
				std::thread::sleep(Duration::from_millis(250));
			}
			let problem = nodes(d).iter().find(|n| d.is_ours(&n.0)).map_or(0, |n| device_problem(n.1));
			note!("installed, but the driver does not answer (device problem {problem})");
			note_setupapi_lines(d);
			plan::silent_driver(problem)
		}
		Err(e) => {
			note!("{e}");
			note_setupapi_lines(d);
			Outcome::Failed
		}
	}
}

/// The steps of the official installer, in its order. Whether a restart is needed.
fn install_checked(f: &Facts, dir: &Path) -> Result<bool, String> {
	let d = f.driver;
	let old = f.marker.clone().unwrap_or_default();
	let infs: Vec<&str> = d.packages().collect();
	let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
	let sha = |n: &str| f.native.and_then(|a| d.pinned(n, a)).unwrap_or("").to_string();

	// 1. Hand the packages to Windows. It checks the signature here, before any device is
	//    touched, so a refusal costs nothing.
	let mut m = Marker { version: d.version.into(), node: f.our_node().map(str::to_string), packages: vec![] };
	let before: Vec<Option<String>> = infs.iter().map(|n| find_package(&sha(n))).collect();
	let mut added = Vec::new();
	for (n, before) in infs.iter().zip(&before) {
		if let Err(e) = pnputil(&["/add-driver", &path(n)]) {
			for p in &added {
				if let Err(e) = delete_package(p) {
					note!("{e}");
				}
			}
			return Err(e);
		}
		let Some(oem) = find_package(&sha(n)) else {
			continue;
		};
		let p = Package { oem, sha256: sha(n) };
		match before {
			None => {
				added.push(p.clone());
				m.packages.push(p);
			}
			Some(_) if old.packages.contains(&p) => m.packages.push(p),
			Some(_) => note!("{n} was there before ({}), it stays when Pulsar goes", p.oem),
		}
	}
	// Written before each next step, so that a crash leaves nothing unknown behind.
	let stale: Vec<Package> = old.packages.iter().filter(|p| !m.packages.contains(p)).cloned().collect();
	let save = |m: &Marker| {
		let mut all = m.clone();
		all.packages.extend(stale.iter().cloned());
		write_marker(d, &all).map_err(|e| format!("writing the record: {e}"))
	};
	save(&m)?;

	// 2. A filter goes on every USB 3 hub; Windows restarts the hubs, so mouse and keyboard can
	//    pause for a moment.
	let filter = match d.usb_filter {
		Some(inf) => pnputil(&["/add-driver", &path(inf), "/install"])?,
		None => false,
	};
	let mut restart = false;

	// 3. The device.
	let created = match f.our_node() {
		Some(_) => None,
		None => {
			let id = create_node(d)?;
			note!("created device {id}");
			m.node = Some(id.clone());
			if let Err(e) = save(&m) {
				let _ = remove_node(d, &id);
				return Err(e);
			}
			Some(id)
		}
	};
	let new = created.is_some();
	match update_driver(d, &dir.join(d.device)) {
		Ok(r) => restart |= r,
		Err(e) => {
			// Take the dead device away again. The packages stay (removing the filter would
			// restart the hubs once more); the next try or the uninstall finds them.
			if let Some(id) = created {
				if remove_node(d, &id).is_ok() {
					m.node = None;
					let _ = save(&m);
				}
			}
			return Err(e);
		}
	}
	// An old package that does not go stays in the record, for the next setup or removal.
	for p in stale.iter() {
		match delete_package(p) {
			Ok(r) => restart |= r,
			Err(e) => {
				note!("{e}");
				m.packages.push(p.clone());
			}
		}
	}
	write_marker(d, &m).map_err(|e| format!("writing the record: {e}"))?;
	restart |= nodes(d)
		.iter()
		.any(|n| m.node.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(&n.0)) && needs_restart(n.1));
	if filter && !restart {
		note!("a USB hub was in use and gets the filter at the next start");
	}
	Ok(plan::install_needs_restart(filter, restart, new))
}

/// Delete a package Pulsar added, from Windows and from the devices that use it; whether a
/// restart is needed. Never forced: a package in use stays, and that is an error.
fn delete_package(p: &Package) -> Result<bool, String> {
	if !package_is_ours(p) {
		return Ok(false);
	}
	pnputil(&["/delete-driver", &p.oem, "/uninstall"])
}

/// Two ViGEmBus devices: only one works at a time. With ours gone, start the other one, so that
/// nobody is left without a bus. Whether it answers.
fn wake_the_other(d: &Driver) -> bool {
	for (id, _) in nodes(d) {
		if answers(d) {
			break;
		}
		let r = restart_node(&id);
		note!("restarting {id}: {r:?}");
	}
	let deadline = Instant::now() + Duration::from_secs(10);
	while !answers(d) {
		if Instant::now() > deadline {
			note!("the other device does not answer");
			return false;
		}
		std::thread::sleep(Duration::from_millis(250));
	}
	true
}

fn restart_node(id: &str) -> Result<(), String> {
	unsafe {
		let l = SetupDiCreateDeviceInfoList(std::ptr::null(), std::ptr::null_mut());
		if l == INVALID_HANDLE_VALUE as HDEVINFO {
			return Err(format!("device list: {}", last_error()));
		}
		let l = DevList(l);
		let mut dev = devinfo();
		let p = SP_PROPCHANGE_PARAMS {
			ClassInstallHeader: SP_CLASSINSTALL_HEADER {
				cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
				InstallFunction: DIF_PROPERTYCHANGE,
			},
			StateChange: DICS_PROPCHANGE,
			Scope: DICS_FLAG_CONFIGSPECIFIC,
			HwProfile: 0,
		};
		if SetupDiOpenDeviceInfoW(l.0, wide(id).as_ptr(), std::ptr::null_mut(), 0, &mut dev) == 0
			|| SetupDiSetClassInstallParamsW(
				l.0,
				&dev,
				&p.ClassInstallHeader,
				size_of::<SP_PROPCHANGE_PARAMS>() as u32,
			) == 0 || SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, l.0, &dev) == 0
		{
			return Err(last_error().to_string());
		}
		Ok(())
	}
}

fn remove_our_node(d: &Driver, id: &str) -> Outcome {
	match remove_node(d, id) {
		Ok(restart) => {
			if let Some(mut m) = read_marker(d) {
				m.node = None;
				if let Err(e) = write_marker(d, &m) {
					note!("writing the record: {e}");
				}
			}
			if restart || (!d.alone && !wake_the_other(d)) {
				Outcome::RestartNeeded
			} else {
				Outcome::Done
			}
		}
		Err(e) => {
			note!("{e}");
			Outcome::Failed
		}
	}
}

fn remove_all(f: &Facts) -> Outcome {
	let d = f.driver;
	let m = f.marker.clone().unwrap_or_default();
	let (mut restart, mut refused) = (false, false);
	if let Some(id) = f.our_node() {
		match remove_node(d, id) {
			Ok(r) => restart |= r,
			Err(e) => {
				note!("{e}");
				note_setupapi_lines(d);
				return Outcome::Failed;
			}
		}
	}
	for p in &m.packages {
		match delete_package(p) {
			Ok(r) => restart |= r,
			Err(e) => {
				note!("{e}");
				refused = true;
			}
		}
	}
	let left: Vec<Package> = m.packages.iter().filter(|p| package_is_ours(p)).cloned().collect();
	let o = plan::removed(!left.is_empty(), refused, restart);
	if left.is_empty() {
		delete_marker(d);
	} else {
		note!("still in Windows: {left:?}");
		let _ = write_marker(d, &Marker { node: None, packages: left, ..m });
		if o == Outcome::Failed {
			note_setupapi_lines(d);
		}
	}
	o
}

/// Only one setup at a time on this PC (two installers, or "Repair" during an update),
/// whichever driver it is for.
struct Lock(HANDLE);

impl Lock {
	fn take() -> Option<Self> {
		use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
		let h = unsafe { CreateMutexW(std::ptr::null(), 0, wide(r"Global\PulsarUsbipSetup").as_ptr()) };
		if h.is_null() {
			return None;
		}
		let r = unsafe { WaitForSingleObject(h, 0) };
		if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
			return Some(Self(h));
		}
		unsafe { CloseHandle(h) };
		None
	}
}

impl Drop for Lock {
	fn drop(&mut self) {
		unsafe {
			windows_sys::Win32::System::Threading::ReleaseMutex(self.0);
			CloseHandle(self.0);
		}
	}
}

/// Decide, and act unless `check_only`.
fn run(d: &'static Driver, Request { remove, check_only, repair, ignore_installs }: Request) -> Outcome {
	let _lock = if check_only {
		None
	} else {
		match Lock::take() {
			Some(l) => Some(l),
			None => return Outcome::Busy,
		}
	};
	let mut f = facts(d);
	f.other_pulsar &= !ignore_installs;
	// Pulsar was closed a moment ago: give the driver time to notice its pad is gone.
	let t = Instant::now();
	while remove && f.attached.unwrap_or(0) > 0 && t.elapsed() < Duration::from_secs(5) {
		std::thread::sleep(Duration::from_millis(250));
		f.attached = attached(d, f.our_node());
	}
	if remove && !check_only && f.attached.unwrap_or(0) > 0 {
		// Pads a killed Pulsar left plugged in (never those of a running one).
		pulsar_core::input::pad_cleanup::startup();
		f.attached = attached(d, f.our_node());
	}
	type Act = Box<dyn FnOnce(&Facts) -> Outcome>;
	let act: Act = if remove {
		match plan::remove(&f) {
			Remove::Nothing => return Outcome::Nothing,
			Remove::Keep(o) => return o,
			Remove::OurNode(id) => Box::new(move |_| remove_our_node(d, &id)),
			Remove::All => Box::new(remove_all),
		}
	} else {
		match plan::setup(&f, repair) {
			Setup::Nothing => return Outcome::Nothing,
			Setup::Refuse(o) => return o,
			Setup::RemoveOurNode(id) => Box::new(move |_| remove_our_node(d, &id)),
			Setup::Install | Setup::Again => Box::new(install),
		}
	};
	if check_only {
		return Outcome::WouldAct;
	}
	if !crate::shared_mode::is_elevated() {
		return Outcome::NotElevated;
	}
	note!("{} {f:?}", if remove { "remove" } else { "setup" });
	let o = act(&f);
	note!("result: {o:?}");
	save_log(d, o);
	o
}

/// Set up or remove one driver; the exit code. `run_id`: write the code down for the caller.
pub(super) fn cli(d: &'static Driver, request: Request, run_id: Option<u32>) -> i32 {
	let (tx, rx) = std::sync::mpsc::channel();
	std::thread::spawn(move || {
		let _ = tx.send(run(d, request));
	});
	let o = match rx.recv_timeout(TOTAL_LIMIT) {
		Ok(o) => o,
		Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
			note!("gave up after {} s", TOTAL_LIMIT.as_secs());
			save_log(d, Outcome::Timeout);
			Outcome::Timeout
		}
		Err(_) => Outcome::Failed,
	};
	if let Some(id) = run_id.filter(|_| crate::shared_mode::is_elevated()) {
		if let Ok(k) = Key::create(RESULTS_KEY) {
			let _ = k.set_string(d.id, &format!("{id}:{}", o.code()));
		}
	}
	o.code()
}

pub(super) fn startup() {
	for d in ALL {
		let Some(k) = Key::open(d.record) else { continue };
		if let Some(o) = k.string("LastOutcome") {
			tracing::info!("driver {}: last setup: {o}", d.id);
		}
		drop(k);
		if d.alone && read_marker(d).is_some() && official(d) {
			// Locked before looking: a setup that runs now changes what there is to see.
			let Some(_lock) = Lock::take() else { return };
			if let Setup::RemoveOurNode(id) = plan::setup(&facts(d), false) {
				note!("the official {d:?} is installed next to ours; removing our device {id}");
				save_log(d, remove_our_node(d, &id));
			}
		}
	}
}

pub(super) fn status(d: &'static Driver) -> DriverStatus {
	let blocked = |reason: String| DriverStatus { state: "blocked", reason: Some(reason) };
	if works(d) {
		// Somebody's old ViGEmBus. Not ours to update, but its DualShock 4 lacks a button.
		let old = |v: String| plan::older(&v, vigem::FULL_DS4_VERSION);
		if d.kind == Kind::Vigem && nodes(d).iter().filter_map(|n| driver_version(n.1)).any(old) {
			return blocked("vigem.out.oldDriver".into());
		}
		return DriverStatus::OK;
	}
	let f = facts(d);
	let pending = nodes(d)
		.iter()
		.any(|n| f.our_node().is_some_and(|o| o.eq_ignore_ascii_case(&n.0)) && needs_restart(n.1));
	if pending {
		return blocked(Outcome::RestartNeeded.text_key(d));
	}
	match plan::setup(&f, true) {
		Setup::Refuse(o) => blocked(o.text_key(d)),
		Setup::Nothing => DriverStatus::OK,
		_ => DriverStatus { state: "repair", reason: None },
	}
}

pub(super) fn print_status(d: &'static Driver) {
	let f = facts(d);
	println!("{f:#?}");
	if d.kind == Kind::Usbip {
		println!("engine: {:?}", attach::method(None));
	}
	for (id, devinst) in nodes(d) {
		println!("{id}: driver {}", driver_version(devinst).unwrap_or_default());
	}
	println!("setup would: {:?}", plan::setup(&f, false));
	println!("repair would: {:?}", plan::setup(&f, true));
	println!("remove would: {:?}", plan::remove(&f));
	for n in d.packages() {
		// The same INF can belong to both architectures.
		let mut found: Vec<String> = [Arch::X64, Arch::Arm64]
			.into_iter()
			.filter_map(|a| d.pinned(n, a).and_then(find_package))
			.collect();
		found.dedup();
		for oem in found {
			println!("in Windows: {n} as {oem}");
		}
	}
	if let Some(k) = Key::open(d.record) {
		println!("last outcome: {:?}", k.string("LastOutcome"));
		for l in k.strings("Log") {
			println!("  {l}");
		}
	}
}

/// Run `pulsar.exe --<driver>-setup --repair` with admin rights and wait for it.
pub(super) fn repair_elevated(d: &Driver) -> Outcome {
	use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
	use windows_sys::Win32::UI::Shell::{
		ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
	};
	let Ok(exe) = std::env::current_exe() else { return Outcome::Failed };
	let args = [format!("--{}-setup", d.id), "--repair".into()];
	if crate::shared_mode::is_elevated() {
		return match std::process::Command::new(exe).args(&args).status() {
			Ok(s) => Outcome::from_code(s.code().unwrap_or(-1)),
			Err(e) => {
				tracing::warn!("driver: repair: {e}");
				Outcome::Failed
			}
		};
	}
	let (verb, file, params) = (wide("runas"), wide_path(&exe), wide(&args.join(" ")));
	unsafe {
		let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
		i.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
		i.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
		i.lpVerb = verb.as_ptr();
		i.lpFile = file.as_ptr();
		i.lpParameters = params.as_ptr();
		if ShellExecuteExW(&mut i) == 0 {
			let e = GetLastError();
			tracing::warn!("driver: repair not started: {e}");
			return if e == ERROR_CANCELLED {
				Outcome::NotElevated
			} else {
				Outcome::Failed
			};
		}
		if i.hProcess.is_null() {
			return Outcome::Failed;
		}
		let limit = (TOTAL_LIMIT + Duration::from_secs(20)).as_millis() as u32;
		let mut code = 0u32;
		let done = WaitForSingleObject(i.hProcess, limit) == WAIT_OBJECT_0
			&& GetExitCodeProcess(i.hProcess, &mut code) != 0;
		CloseHandle(i.hProcess);
		if done {
			Outcome::from_code(code as i32)
		} else {
			Outcome::Timeout
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::catalog::{USBIP, VIGEM};
	use super::*;

	#[test]
	fn pnputil_exit_codes() {
		assert_eq!(pnputil_result(0), Some(false));
		assert_eq!(pnputil_result(259), Some(false));
		assert_eq!(pnputil_result(3010), Some(true));
		for bad in [1, 2, 5, 87, -1, 0xE000_0247u32 as i32] {
			assert_eq!(pnputil_result(bad), None);
		}
	}

	/// Reads only, on whatever PC this runs.
	#[test]
	fn the_facts_of_this_pc() {
		for d in ALL {
			let f = facts(d);
			eprintln!("{f:#?}");
			assert!(f.native.is_some());
			assert!(f.build >= 10240);
			if f.official {
				// Whatever else is true, an official install is never installed over or removed.
				assert!(!matches!(plan::setup(&f, false), Setup::Install | Setup::Again));
				assert_ne!(plan::remove(&f), Remove::All);
			}
		}
	}

	#[test]
	fn a_name_that_is_not_a_package_is_never_deleted() {
		for oem in ["usb.inf", r"..\oem1.inf", "oem1.sys", ""] {
			assert!(!package_is_ours(&Package { oem: oem.into(), sha256: files::sha256(b"") }));
		}
		// A real name with another content (Windows reused the number).
		assert!(!package_is_ours(&Package { oem: "oem1.inf".into(), sha256: files::sha256(b"x") }));
	}

	#[test]
	fn another_install_is_seen_in_its_firewall_rule() {
		assert_eq!(
			pulsar_in_rule(r"v2.33|Action=Allow|Active=TRUE|Dir=In|App=C:\Users\B\Pulsar\Pulsar.exe|Name=Pulsar (pulsar.exe)|"),
			Some(r"c:\users\b\pulsar\pulsar.exe".into())
		);
		assert_eq!(pulsar_in_rule(r"v2.33|Dir=In|App=C:\Pulsar\pulsar-render.exe|"), None);
		assert_eq!(pulsar_in_rule("v2.33|Dir=In|Name=x|"), None);
	}

	#[test]
	fn an_unsigned_file_has_no_signer() {
		let p = std::env::temp_dir().join(format!("pulsar-unsigned-{}.cat", std::process::id()));
		std::fs::write(&p, b"nothing").unwrap();
		assert!(signer(&p).is_err());
		std::fs::remove_file(&p).unwrap();
	}

	/// Microsoft's signature on the real catalogs, and a changed one is refused. usbip-win2's:
	/// with `PULSAR_USBIP_FILES=<folder with x64 and arm64>`.
	#[test]
	fn the_real_catalogs_are_signed_by_microsoft() {
		let usbip = std::env::var_os("PULSAR_USBIP_FILES");
		let vigem = concat!(env!("CARGO_MANIFEST_DIR"), "/../drivers/vigembus");
		for (d, root) in [(&USBIP, usbip), (&VIGEM, Some(vigem.into()))] {
			let Some(root) = root else { continue };
			for a in ["x64", "arm64"] {
				let dir = Path::new(&root).join(a);
				for c in d.catalogs {
					assert_eq!(signer(&dir.join(c)).as_deref(), Ok(SIGNER), "{a} {c}");
				}
				let mut b = std::fs::read(dir.join(d.catalogs[0])).unwrap();
				let mid = b.len() / 3;
				b[mid] ^= 1;
				let p = std::env::temp_dir()
					.join(format!("pulsar-changed-{}-{a}-{}.cat", d.id, std::process::id()));
				std::fs::write(&p, &b).unwrap();
				assert!(signer(&p).is_err());
				std::fs::remove_file(&p).unwrap();
			}
			let native = if native_arch() == Some(Arch::Arm64) { "arm64" } else { "x64" };
			let other = if native == "x64" { "arm64" } else { "x64" };
			assert_eq!(check(d, &Path::new(&root).join(native)), Ok(()));
			assert!(check(d, &Path::new(&root).join(other)).is_err());
		}
	}
}
