use super::*;

#[test]
fn windows_names() {
	assert_eq!(windows_name("Windows 10 Pro", "24H2", "26100", Some(2605)), "Windows 11 Pro 24H2, build 26100.2605");
	assert_eq!(windows_name("Windows 10 Home", "22H2", "19045", None), "Windows 10 Home 22H2, build 19045");
}

#[test]
fn os_release() {
	let t = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
	assert_eq!(os_release_name(t), Some("Ubuntu 24.04.1 LTS"));
	assert_eq!(os_release_name("ID=x\n"), None);
}

/// A board's cpuinfo has a serial number: it must never be picked up.
#[test]
fn an_arm_board_without_its_serial() {
	let cpuinfo = "processor\t: 0\nBogoMIPS\t: 48.00\nCPU part\t: 0xd05\n\nSerial\t\t: 1a2b3c4d5e6f7a8b\n";
	let got = linux_cpu(cpuinfo, "Orange Pi 5B\0", "xunlong,orangepi-5b\0rockchip,rk3588s\0").unwrap();
	assert_eq!(got, "Orange Pi 5B (rockchip,rk3588s)");
}

#[test]
fn cpu_lines() {
	assert_eq!(linux_cpu("model name\t: AMD Ryzen 5 5600X\n", "", "").as_deref(), Some("AMD Ryzen 5 5600X"));
	assert_eq!(cpu_line("Apple M3", "aarch64", Some("arm64")), "Apple M3, aarch64");
	assert_eq!(cpu_line("Snapdragon X", "x86_64", Some("ARM64")), "Snapdragon X, aarch64 (Pulsar runs as x86_64 under emulation)");
	assert_eq!(cpu_line("", "x86_64", None), "model unknown, x86_64");
}

#[test]
fn nvidia_release_numbers() {
	assert_eq!(nvidia_release("32.0.15.6094").as_deref(), Some("560.94"));
	assert_eq!(nvidia_release("31.0.15.5222").as_deref(), Some("552.22"));
	assert_eq!(nvidia_release("1.2"), None);
	let proc = "NVRM version: NVIDIA UNIX x86_64 Kernel Module  560.35.03  Fri Aug 16 21:39:15 UTC 2024\nGCC version:  gcc 13.2.0\n";
	assert_eq!(nvidia_linux_version(proc), Some("560.35.03"));
}

#[test]
fn windows_drivers_match_by_id_then_name() {
	let d = |name: &str, device: &str, version: &str| WindowsDriver { name: name.into(), device: device.into(), version: version.into() };
	let list = [
		d("AMD Radeon(TM) Graphics", r"pci\ven_1002&dev_1638&subsys_1", "31.0.21921.1000"),
		d("NVIDIA GeForce RTX 3060", r"pci\ven_10de&dev_2520", "32.0.15.6094"),
		d("Qualcomm(R) Adreno(TM) X1-45 GPU", r"acpi\qcom0c36", "31.0.112.0"),
	];
	assert_eq!(windows_driver(&list, "NVIDIA GeForce RTX 3060", 0x10de, 0x2520), "32.0.15.6094 (NVIDIA 560.94)");
	assert_eq!(windows_driver(&list, "renamed", 0x1002, 0x1638), "31.0.21921.1000");
	assert_eq!(windows_driver(&list, "Qualcomm(R) Adreno(TM) X1-45 GPU", 0x4d4f_4351, 0x36), "31.0.112.0");
	assert_eq!(windows_driver(&list, "other", 1, 2), "");
}

/// The same output carries the displays with name and serial number.
#[test]
fn mac_gpus_leave_the_displays_out() {
	let json = r#"{"SPDisplaysDataType":[{"_name":"Apple M3 Max","sppci_model":"Apple M3 Max","sppci_cores":"40",
		"spdisplays_vendor":"sppci_vendor_Apple","spdisplays_ndrvs":[{"_name":"Zeynep's Display","_spdisplays_display-serial-number":"PF3XYZ99"}]}]}"#;
	let got = mac_gpus(json);
	assert_eq!(got, [Gpu { name: "Apple M3 Max (40 cores)".into(), vendor: "Apple".into(), driver: "part of macOS".into() }]);
	assert!(mac_gpus("").is_empty());
}

#[test]
fn linux_gpus_from_sysfs() {
	let root = std::env::temp_dir().join(format!("pulsar-hwreport-{}", std::process::id()));
	let card = |name: &str, uevent: &str| {
		let d = root.join(name).join("device");
		std::fs::create_dir_all(&d).unwrap();
		std::fs::write(d.join("uevent"), uevent).unwrap();
	};
	card("card0", "DRIVER=amdgpu\nPCI_CLASS=30000\nPCI_ID=1002:1638\n");
	card("card1", "DRIVER=nvidia\nPCI_ID=10DE:2520\n");
	card("card2", "DRIVER=rockchip-drm\nOF_NAME=display-subsystem\nOF_COMPATIBLE_0=rockchip,display-subsystem\n");
	std::fs::create_dir_all(root.join("card0-DP-1")).unwrap();
	std::fs::create_dir_all(root.join("renderD128")).unwrap();
	let ids = "# c\n1002  AMD/ATI\n\t1638  Cezanne\n\t\t1043 1 Sub\n10de  NVIDIA Corporation\n\t1638  wrong\n";
	let got = linux_gpus(&root, Some(ids), Some("NVRM version: x Kernel Module  560.35.03  Fri\n"), Some("24.2.8"));
	let _ = std::fs::remove_dir_all(&root);
	let g = |name: &str, vendor: &str, driver: &str| Gpu { name: name.into(), vendor: vendor.into(), driver: driver.into() };
	assert_eq!(
		got,
		[
			g("Cezanne [1002:1638]", "AMD", "amdgpu, Mesa 24.2.8"),
			g("PCI 10de:2520", "NVIDIA", "nvidia 560.35.03"),
			g("rockchip,display-subsystem", "rockchip", "rockchip-drm, Mesa 24.2.8"),
		]
	);
}

#[test]
fn session_and_capture_lines() {
	assert_eq!(session_line("wayland", true, true, "ubuntu:GNOME"), "Wayland, desktop ubuntu:GNOME");
	assert_eq!(session_line("tty", false, true, "KDE"), "X11, desktop KDE");
	assert_eq!(session_line("", false, false, ""), "no graphical session, desktop unknown");
	assert_eq!(capture_line("linux", true, "auto"), "desktop portal, PipeWire");
	assert_eq!(capture_line("linux", false, "x11grab"), "X11 (ximagesrc or KMS, x11grab with an installed ffmpeg), set to x11grab");
	assert_eq!(capture_line("windows", false, "/home/x"), "DXGI Desktop Duplication or Windows Graphics Capture");
}

#[test]
fn mesa_from_its_library_name() {
	let dir = std::env::temp_dir().join(format!("pulsar-hwreport-mesa-{}", std::process::id()));
	std::fs::create_dir_all(&dir).unwrap();
	std::fs::write(dir.join("libgallium_dri.so"), "").unwrap();
	assert_eq!(mesa_version(&[&dir]), None);
	std::fs::write(dir.join("libgallium-24.2.8-1ubuntu1.so"), "").unwrap();
	let got = mesa_version(&[Path::new("/no/such/dir"), &dir]);
	let _ = std::fs::remove_dir_all(&dir);
	assert_eq!(got.as_deref(), Some("24.2.8-1ubuntu1"));
}
