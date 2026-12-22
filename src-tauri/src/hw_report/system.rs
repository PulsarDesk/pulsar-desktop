//! What the hardware report says about this machine: OS, CPU, GPUs and drivers, displays,
//! session, package. Only the registry, sysfs / procfs and the display lists the app already
//! uses are read; no GPU device is opened. Never read: display names and serials, the machine's
//! name, model serials, windows, networks.
//!
//! The parsers take text or a directory, so they are tested on every OS; each OS uses only some.

#![allow(dead_code)]

use super::{Display, Gpu};
use std::path::Path;
use std::time::Duration;

/// How long a system query may take: a GPU driver that hangs must not hold the report.
const ANSWER_WITHIN: Duration = Duration::from_secs(4);

fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
	let (tx, rx) = std::sync::mpsc::channel();
	std::thread::Builder::new()
		.name("hw-report".into())
		.spawn(move || {
			let _ = tx.send(f());
		})
		.ok()?;
	rx.recv_timeout(ANSWER_WITHIN).ok()
}

pub(super) fn package() -> String {
	use crate::pkg_update::InstallKind;
	use tauri::utils::config::BundleType;
	if cfg!(target_os = "linux") {
		if std::env::var_os("APPIMAGE").is_some() || std::env::var_os("APPDIR").is_some() {
			return "AppImage".into();
		}
		match crate::pkg_update::install_kind() {
			InstallKind::Deb => return "deb package".into(),
			InstallKind::Rpm => return "rpm package".into(),
			_ => {}
		}
		if Path::new("/.flatpak-info").exists() {
			return "Flatpak".into();
		}
	}
	match tauri::utils::platform::bundle_type() {
		// macOS reports this for every binary, a bare one too.
		Some(BundleType::App | BundleType::Dmg) => "macOS app".into(),
		Some(BundleType::Nsis) => "Windows installer (NSIS)".into(),
		Some(BundleType::Msi) => "Windows installer (MSI)".into(),
		_ => "not packaged (development or manual build)".into(),
	}
}

// ---------------------------------------------------------------- operating system

pub(super) fn os() -> String {
	#[cfg(windows)]
	{
		use crate::library_scan::winreg::{dword, string, Hive};
		const KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
		let get = |v| string(Hive::Machine, KEY, v).unwrap_or_default();
		windows_name(&get("ProductName"), &get("DisplayVersion"), &get("CurrentBuildNumber"), dword(Hive::Machine, KEY, "UBR"))
	}
	#[cfg(target_os = "macos")]
	{
		format!("macOS {}", output("sw_vers", &["-productVersion"]).unwrap_or_default().trim())
	}
	#[cfg(target_os = "linux")]
	{
		let release = read("/etc/os-release").or_else(|| read("/usr/lib/os-release")).unwrap_or_default();
		let kernel = read("/proc/sys/kernel/osrelease").unwrap_or_default();
		format!("{}, kernel {}", os_release_name(&release).unwrap_or("Linux"), kernel.trim())
	}
}

/// `ProductName` still says "Windows 10" on Windows 11 (build 22000 and later).
fn windows_name(product: &str, display: &str, build: &str, ubr: Option<u32>) -> String {
	let mut name = if product.is_empty() { "Windows".to_string() } else { product.to_string() };
	if build.parse::<u32>().is_ok_and(|b| b >= 22000) {
		name = name.replacen("Windows 10", "Windows 11", 1);
	}
	let ubr = ubr.map(|u| format!(".{u}")).unwrap_or_default();
	let display = if display.is_empty() { String::new() } else { format!(" {display}") };
	format!("{name}{display}, build {build}{ubr}")
}

fn os_release_name(text: &str) -> Option<&str> {
	text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim().trim_matches(['"', '\'']))
}

// ---------------------------------------------------------------- CPU

pub(super) fn cpu() -> String {
	#[cfg(windows)]
	let (model, machine) = {
		use crate::library_scan::winreg::{string, Hive};
		(
			string(Hive::Machine, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString"),
			// The machine's own architecture, also for an emulated x64 app on ARM64.
			string(Hive::Machine, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment", "PROCESSOR_ARCHITECTURE"),
		)
	};
	#[cfg(target_os = "macos")]
	let (model, machine) = (
		output("sysctl", &["-n", "machdep.cpu.brand_string"]),
		// 1 on Apple silicon, also for an app under Rosetta.
		output("sysctl", &["-n", "hw.optional.arm64"]).filter(|v| v.trim() == "1").map(|_| "arm64".to_string()),
	);
	#[cfg(target_os = "linux")]
	let (model, machine) = (
		linux_cpu(
			&read("/proc/cpuinfo").unwrap_or_default(),
			&read("/proc/device-tree/model").unwrap_or_default(),
			&read("/proc/device-tree/compatible").unwrap_or_default(),
		),
		None::<String>,
	);
	cpu_line(model.as_deref().unwrap_or_default(), std::env::consts::ARCH, machine.as_deref())
}

fn arch(name: &str) -> &str {
	match name.trim().to_ascii_lowercase().as_str() {
		"amd64" | "x86_64" => "x86_64",
		"arm64" | "aarch64" => "aarch64",
		"x86" => "x86",
		_ => name.trim(),
	}
}

fn cpu_line(model: &str, app: &str, machine: Option<&str>) -> String {
	let model = if model.trim().is_empty() { "model unknown" } else { model.trim() };
	match machine.map(arch) {
		Some(m) if !m.is_empty() && m != arch(app) => format!("{model}, {m} (Pulsar runs as {} under emulation)", arch(app)),
		_ => format!("{model}, {}", arch(app)),
	}
}

/// x86 names the CPU in cpuinfo; an ARM board has its name and SoC in the device tree. Other
/// cpuinfo lines are left alone: some boards have a "Serial" line there.
fn linux_cpu(cpuinfo: &str, dt_model: &str, dt_compatible: &str) -> Option<String> {
	let model = cpuinfo
		.lines()
		.filter_map(|l| l.split_once(':'))
		.find(|(k, _)| k.trim() == "model name")
		.map(|(_, v)| v.trim().to_string());
	let nul = |s: &str| s.split('\0').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>();
	let board = nul(dt_model).into_iter().next();
	// Most specific first; the SoC is the last entry (`rockchip,rk3588`).
	let soc = nul(dt_compatible).pop();
	let device = match (board, soc) {
		(Some(b), Some(s)) => Some(format!("{b} ({s})")),
		(b, s) => b.or(s),
	};
	match (model, device) {
		(Some(m), Some(d)) => Some(format!("{m}, {d}")),
		(m, d) => m.or(d),
	}
}

// ---------------------------------------------------------------- GPUs

pub(super) fn gpus() -> Option<Vec<Gpu>> {
	#[cfg(windows)]
	{
		within(|| {
			let drivers = windows_drivers();
			pulsar_capture::gpu_adapters()
				.into_iter()
				.map(|a| Gpu {
					vendor: vendor_name(a.vendor_id),
					driver: windows_driver(&drivers, &a.name, a.vendor_id, a.device_id),
					name: a.name,
				})
				.collect()
		})
	}
	#[cfg(target_os = "macos")]
	{
		within(|| mac_gpus(&output("system_profiler", &["SPDisplaysDataType", "-json"]).unwrap_or_default()))
	}
	#[cfg(target_os = "linux")]
	{
		within(|| {
			let ids = read("/usr/share/hwdata/pci.ids").or_else(|| read("/usr/share/misc/pci.ids"));
			let nvidia = read("/proc/driver/nvidia/version");
			let mesa = mesa_version(
				["/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/lib64", "/usr/lib"].map(Path::new).as_slice(),
			);
			linux_gpus(Path::new("/sys/class/drm"), ids.as_deref(), nvidia.as_deref(), mesa.as_deref())
		})
	}
}

fn vendor_name(id: u32) -> String {
	match id {
		0x10de => "NVIDIA".into(),
		0x1002 | 0x1022 => "AMD".into(),
		0x8086 => "Intel".into(),
		// PCI id and ACPI id ("QCOM") of Qualcomm.
		0x5143 | 0x17cb | 0x4d4f_4351 => "Qualcomm".into(),
		0x106b => "Apple".into(),
		0x1af4 => "virtio (virtual machine)".into(),
		0x15ad => "VMware (virtual machine)".into(),
		0x1414 => "Microsoft (virtual machine)".into(),
		other => format!("vendor {other:04x}"),
	}
}

/// One display driver of the registry's display class.
struct WindowsDriver {
	name: String,
	/// Lower case, `pci\ven_10de&dev_249c…`.
	device: String,
	version: String,
}

#[cfg(windows)]
fn windows_drivers() -> Vec<WindowsDriver> {
	use crate::library_scan::winreg::{string, subkeys, Hive};
	const CLASS: &str = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
	subkeys(Hive::Machine, CLASS)
		.into_iter()
		.filter(|k| k.chars().all(|c| c.is_ascii_digit()))
		.filter_map(|k| {
			let get = |v| string(Hive::Machine, &format!(r"{CLASS}\{k}"), v);
			Some(WindowsDriver {
				version: get("DriverVersion")?,
				name: get("DriverDesc").unwrap_or_default(),
				device: get("MatchingDeviceId").unwrap_or_default().to_lowercase(),
			})
		})
		.collect()
}

/// The driver version of an adapter: by PCI id, else by name (Qualcomm devices are ACPI).
fn windows_driver(drivers: &[WindowsDriver], name: &str, vendor: u32, device: u32) -> String {
	let id = format!("ven_{vendor:04x}&dev_{device:04x}");
	let hit = drivers
		.iter()
		.find(|d| d.device.contains(&id) && d.name == name)
		.or_else(|| drivers.iter().find(|d| d.device.contains(&id)))
		.or_else(|| drivers.iter().find(|d| d.name == name));
	let Some(d) = hit else { return String::new() };
	match (vendor == 0x10de).then(|| nvidia_release(&d.version)).flatten() {
		Some(r) => format!("{} (NVIDIA {r})", d.version),
		None => d.version.clone(),
	}
}

/// `32.0.15.6094` → `560.94`: the release number NVIDIA uses is the last five digits.
fn nvidia_release(version: &str) -> Option<String> {
	let digits: String = version.split('.').skip(2).collect();
	let tail = digits.get(digits.len().checked_sub(5)?..)?;
	tail.chars().all(|c| c.is_ascii_digit()).then(|| format!("{}.{}", &tail[..3], &tail[3..]))
}

/// `system_profiler SPDisplaysDataType -json`. Only model, vendor and core count are read; the
/// same output lists the displays with their names and serial numbers.
fn mac_gpus(json: &str) -> Vec<Gpu> {
	let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
	let list = v["SPDisplaysDataType"].as_array().cloned().unwrap_or_default();
	list.iter()
		.map(|g| {
			let s = |k: &str| g[k].as_str().unwrap_or_default().to_string();
			let mut name = s("sppci_model");
			if !s("sppci_cores").is_empty() {
				name.push_str(&format!(" ({} cores)", s("sppci_cores")));
			}
			// `sppci_vendor_Apple`, or `Intel (0x8086)` on older Macs.
			let vendor = s("spdisplays_vendor");
			Gpu {
				name,
				vendor: vendor.trim_start_matches("sppci_vendor_").split(" (").next().unwrap_or_default().to_string(),
				driver: "part of macOS".into(),
			}
		})
		.collect()
}

/// The GPUs of a `/sys/class/drm`-shaped directory.
fn linux_gpus(root: &Path, pci_ids: Option<&str>, nvidia: Option<&str>, mesa: Option<&str>) -> Vec<Gpu> {
	let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
	let mut cards: Vec<(u32, std::path::PathBuf)> = rd
		.filter_map(|e| {
			let e = e.ok()?;
			// `card0`, not `card0-DP-1`.
			let idx = e.file_name().to_str()?.strip_prefix("card")?.parse().ok()?;
			Some((idx, e.path()))
		})
		.collect();
	cards.sort();
	cards
		.into_iter()
		.map(|(_, dir)| {
			let uevent = std::fs::read_to_string(dir.join("device/uevent")).unwrap_or_default();
			let get = |key: &str| {
				uevent.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::trim).unwrap_or_default().to_string()
			};
			let kernel = get("DRIVER");
			let pci = get("PCI_ID").to_lowercase();
			let ids = pci.split_once(':').and_then(|(v, d)| Some((u32::from_str_radix(v, 16).ok()?, d.to_string())));
			let (vendor, name) = match &ids {
				Some((v, d)) => {
					let known = pci_ids.and_then(|t| pci_device_name(t, *v, d));
					(vendor_name(*v), match known {
						Some(n) => format!("{n} [{pci}]"),
						None => format!("PCI {pci}"),
					})
				}
				// An SoC display controller / GPU: `rockchip,display-subsystem`.
				None => {
					let of = get("OF_COMPATIBLE_0");
					let vendor = of.split(',').next().unwrap_or_default().to_string();
					(vendor, if of.is_empty() { kernel.clone() } else { of })
				}
			};
			let mut driver = kernel.clone();
			if kernel == "nvidia" {
				if let Some(v) = nvidia.and_then(nvidia_linux_version) {
					driver = format!("nvidia {v}");
				}
			} else if let (false, Some(m)) = (kernel.is_empty(), mesa) {
				driver = format!("{kernel}, Mesa {m}");
			}
			Gpu { name, vendor, driver }
		})
		.collect()
}

/// `NVRM version: NVIDIA UNIX x86_64 Kernel Module  560.35.03  Fri Aug …` → `560.35.03`.
fn nvidia_linux_version(text: &str) -> Option<&str> {
	let line = text.lines().find(|l| l.starts_with("NVRM version:"))?;
	line.split_whitespace().find(|w| w.contains('.') && w.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// The device's name in a `pci.ids` file.
fn pci_device_name(ids: &str, vendor: u32, device: &str) -> Option<String> {
	let vendor = format!("{vendor:04x}  ");
	let mut lines = ids.lines().skip_while(|l| !l.starts_with(&vendor));
	lines.next()?;
	lines
		.take_while(|l| l.starts_with('\t') || l.starts_with('#') || l.is_empty())
		.find_map(|l| l.strip_prefix('\t')?.strip_prefix(device)?.strip_prefix("  "))
		.map(|n| n.trim().to_string())
}

/// Mesa from its library name (`libgallium-24.2.8-1ubuntu1.so`, Mesa 24.2 and later): asking GL
/// would mean opening the GPU.
fn mesa_version(dirs: &[&Path]) -> Option<String> {
	dirs.iter().find_map(|d| {
		std::fs::read_dir(d).ok()?.find_map(|e| {
			let name = e.ok()?.file_name().into_string().ok()?;
			let v = name.strip_prefix("libgallium-")?.strip_suffix(".so")?.to_string();
			v.starts_with(|c: char| c.is_ascii_digit()).then_some(v)
		})
	})
}

// ---------------------------------------------------------------- displays, session, capture

/// The monitors as the host lists them for a client, without their names.
pub(super) fn displays() -> Option<Vec<Display>> {
	within(|| {
		crate::process::host_displays()
			.into_iter()
			.map(|d| Display {
				width: d.width,
				height: d.height,
				hz: d.refresh_hz,
				primary: d.primary,
				// `DisplayInfo::hdr` is only filled on Windows.
				hdr: cfg!(windows).then_some(d.hdr),
			})
			.collect()
	})
}

pub(super) fn session() -> Option<String> {
	if !cfg!(target_os = "linux") {
		return None;
	}
	let env = |k: &str| std::env::var(k).unwrap_or_default();
	Some(session_line(
		&env("XDG_SESSION_TYPE"),
		!env("WAYLAND_DISPLAY").is_empty(),
		!env("DISPLAY").is_empty(),
		&env("XDG_CURRENT_DESKTOP"),
	))
}

fn session_line(kind: &str, wayland_socket: bool, x_display: bool, desktop: &str) -> String {
	let kind = match kind.to_ascii_lowercase().as_str() {
		"wayland" => "Wayland",
		"x11" => "X11",
		_ if wayland_socket => "Wayland",
		_ if x_display => "X11",
		_ => "no graphical session",
	};
	// `ubuntu:GNOME`, `KDE`, `Hyprland`: letters, digits and separators only.
	let desktop: String = desktop.chars().filter(|c| c.is_ascii_alphanumeric() || ":-_".contains(*c)).take(40).collect();
	format!("{kind}, desktop {}", if desktop.is_empty() { "unknown" } else { desktop.as_str() })
}

/// How this machine captures its screen, and on a hybrid Windows PC which path the app measured
/// as the fastest. `setting` = `StreamCfg::capture`.
pub(super) fn capture(setting: &str) -> Vec<String> {
	#[allow(unused_mut)]
	let mut out = vec![capture_line(std::env::consts::OS, on_wayland(), setting)];
	#[cfg(windows)]
	out.extend(pulsar_capture::measured_paths().iter().rev().take(3).map(|(on, winner)| format!("measured fastest: {winner} ({on})")));
	out
}

fn on_wayland() -> bool {
	#[cfg(target_os = "linux")]
	return pulsar_core::capture::is_wayland();
	#[cfg(not(target_os = "linux"))]
	false
}

fn capture_line(os: &str, wayland: bool, setting: &str) -> String {
	let path = match os {
		"windows" => "DXGI Desktop Duplication or Windows Graphics Capture",
		"macos" => "ScreenCaptureKit (AVFoundation with an installed ffmpeg otherwise)",
		_ if wayland => "desktop portal, PipeWire",
		_ => "X11 (ximagesrc or KMS, x11grab with an installed ffmpeg)",
	};
	// Only our own setting values.
	let known = ["x11grab", "kmsgrab", "gdigrab", "ddagrab", "avfoundation"];
	match known.iter().find(|k| **k == setting) {
		Some(s) => format!("{path}, set to {s}"),
		None => path.to_string(),
	}
}

// ---------------------------------------------------------------- helpers

#[cfg(target_os = "linux")]
fn read(path: &str) -> Option<String> {
	std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

#[cfg(target_os = "macos")]
fn output(program: &str, args: &[&str]) -> Option<String> {
	let out = std::process::Command::new(program).args(args).stderr(std::process::Stdio::null()).output().ok()?;
	out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod tests;
