//! The couch's network panel: what this computer is online over, in detail — the adapter
//! (and whether it is a USB one), the negotiated link speed, on Wi-Fi the network, its
//! generation (Wi-Fi 4-7, 6E), band, channel, signal and rates — and the round trip to the
//! router (the local link's own latency, apart from the internet's).
//!
//! - **Windows:** `GetAdaptersAddresses` (via `mobile_link::default_adapter`) + the WLAN API
//!   (`WlanQueryInterface` current connection; the BSS entry's centre frequency for the band);
//!   `IcmpSendEcho` to the gateway (no admin needed).
//! - **Linux:** `/sys/class/net` + `iw dev <if> link` (or `/proc/net/wireless` for the signal
//!   when `iw` is missing); `ping -c 1` to the gateway.
//! - **macOS:** `ifconfig` media + `system_profiler SPAirPortDataType -json` (slow: cached);
//!   `ping -c 1` to the gateway.
//!
//! Best effort, never an error: what can't be read is left out.

use std::sync::Mutex;
use std::time::Instant;

use crate::mobile_link::{default_adapter, NetLink, RouteAdapter};

#[derive(serde::Serialize, Clone, Debug, Default)]
pub(crate) struct WifiInfo {
	ssid: Option<String>,
	/// Wi-Fi generation: 4 (n), 5 (ac), 6 (ax; 6E on 6 GHz), 7 (be).
	gen: Option<u8>,
	/// "2.4", "5" or "6" (GHz).
	band: Option<String>,
	channel: Option<u32>,
	/// Signal, 0-100 %.
	signal: Option<u8>,
	rx_mbps: Option<u32>,
	tx_mbps: Option<u32>,
}

#[derive(serde::Serialize, Clone, Debug)]
pub(crate) struct NetDetail {
	kind: NetLink,
	adapter: String,
	usb: bool,
	link_mbps: Option<u32>,
	gateway: Option<String>,
	wifi: Option<WifiInfo>,
}

impl NetDetail {
	/// On Wi-Fi, and the band ("2.4", "5", "6") when it is known.
	pub(crate) fn wifi_band(&self) -> (bool, Option<&str>) {
		(matches!(self.kind, NetLink::Wifi), self.wifi.as_ref().and_then(|w| w.band.as_deref()))
	}
}

/// The last route seen, for the pings (re-read with each `network_detail`).
static GATEWAY: Mutex<Option<std::net::Ipv4Addr>> = Mutex::new(None);

fn kind_of(a: &RouteAdapter) -> NetLink {
	if a.mobile {
		NetLink::Mobile
	} else if a.wifi {
		NetLink::Wifi
	} else {
		NetLink::Wired
	}
}

/// MHz → (band, channel).
pub(crate) fn band_of(mhz: u32) -> (String, Option<u32>) {
	match mhz {
		2484 => ("2.4".into(), Some(14)),
		2400..=2500 => ("2.4".into(), Some((mhz - 2407) / 5)),
		5000..=5924 => ("5".into(), Some((mhz - 5000) / 5)),
		5925..=7125 => ("6".into(), Some((mhz - 5950) / 5)),
		_ => (String::new(), None),
	}
}

/// dBm → 0-100 % (the usual -100 … -50 dBm scale). (Windows reports a percentage itself.)
#[cfg_attr(windows, allow(dead_code))]
fn dbm_pct(dbm: i32) -> u8 {
	(2 * (dbm + 100)).clamp(0, 100) as u8
}

/// `network_detail`: the default route's adapter, link speed, Wi-Fi details and gateway.
#[tauri::command]
pub(crate) async fn network_detail() -> Option<NetDetail> {
	tokio::task::spawn_blocking(|| {
		let a = default_adapter()?;
		*GATEWAY.lock().unwrap_or_else(|e| e.into_inner()) = a.gateway;
		let wifi = if a.wifi { imp::wifi(&a.dev) } else { None };
		Some(NetDetail {
			kind: kind_of(&a),
			adapter: a.desc.clone(),
			usb: a.usb,
			link_mbps: a.link_mbps,
			gateway: a.gateway.map(|g| g.to_string()),
			wifi,
		})
	})
	.await
	.ok()
	.flatten()
}

/// `gateway_ping`: one echo to the router, milliseconds; `None` = no answer in 1 s / no
/// gateway.
#[tauri::command]
pub(crate) async fn gateway_ping() -> Option<f32> {
	tokio::task::spawn_blocking(|| {
		// Copy it out first: a guard in the `match` head would live through the arms, and the
		// `None` arm locks again (std Mutex = self-deadlock, `network_detail` then waits too).
		let cached = *GATEWAY.lock().unwrap_or_else(|e| e.into_inner());
		let gw = match cached {
			Some(g) => g,
			None => {
				let g = default_adapter()?.gateway?;
				*GATEWAY.lock().unwrap_or_else(|e| e.into_inner()) = Some(g);
				g
			}
		};
		imp::ping(gw)
	})
	.await
	.ok()
	.flatten()
}

#[cfg(windows)]
mod imp {
	use super::*;
	use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
	use windows_sys::Win32::NetworkManagement::IpHelper::{IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho, ICMP_ECHO_REPLY};
	use windows_sys::Win32::NetworkManagement::WiFi::*;

	fn guid_str(g: &windows_sys::core::GUID) -> String {
		format!(
			"{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
			g.data1, g.data2, g.data3, g.data4[0], g.data4[1], g.data4[2], g.data4[3], g.data4[4], g.data4[5], g.data4[6], g.data4[7]
		)
	}

	pub(super) fn wifi(dev: &str) -> Option<WifiInfo> {
		let mut ver = 0u32;
		let mut h: HANDLE = std::ptr::null_mut();
		// SAFETY: plain out-params; the handle is closed below.
		if unsafe { WlanOpenHandle(2, std::ptr::null(), &mut ver, &mut h) } != 0 {
			return None;
		}
		let out = (|| {
			let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
			// SAFETY: the API allocates the list; freed with WlanFreeMemory below.
			if unsafe { WlanEnumInterfaces(h, std::ptr::null(), &mut list) } != 0 || list.is_null() {
				return None;
			}
			// SAFETY: `dwNumberOfItems` entries follow inline.
			let ifs = unsafe {
				std::slice::from_raw_parts((*list).InterfaceInfo.as_ptr(), (*list).dwNumberOfItems as usize).to_vec()
			};
			unsafe { WlanFreeMemory(list as *const _) };
			let pick = ifs
				.iter()
				.find(|i| guid_str(&i.InterfaceGuid).eq_ignore_ascii_case(dev))
				.or_else(|| ifs.iter().find(|i| i.isState == wlan_interface_state_connected))?;
			let guid = pick.InterfaceGuid;
			let mut size = 0u32;
			let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
			// SAFETY: out-params; `data` is a WLAN_CONNECTION_ATTRIBUTES the API allocates.
			let rc = unsafe {
				WlanQueryInterface(h, &guid, wlan_intf_opcode_current_connection, std::ptr::null(), &mut size, &mut data, std::ptr::null_mut())
			};
			if rc != 0 || data.is_null() {
				return None;
			}
			let conn = unsafe { *(data as *const WLAN_CONNECTION_ATTRIBUTES) };
			unsafe { WlanFreeMemory(data) };
			let assoc = conn.wlanAssociationAttributes;
			let ssid_len = (assoc.dot11Ssid.uSSIDLength as usize).min(32);
			let ssid = String::from_utf8_lossy(&assoc.dot11Ssid.ucSSID[..ssid_len]).into_owned();
			let phy = assoc.dot11PhyType;
			let gen = [(dot11_phy_type_eht, 7), (dot11_phy_type_he, 6), (dot11_phy_type_vht, 5), (dot11_phy_type_ht, 4)]
				.iter()
				.find(|(p, _)| *p == phy)
				.map(|(_, g)| *g);
			// The band: the connected BSS's centre frequency.
			let mut band = None;
			let mut channel = None;
			let mut bss: *mut WLAN_BSS_LIST = std::ptr::null_mut();
			// SAFETY: out-param list the API allocates; freed below.
			let rc = unsafe {
				// No SSID filter: with one, `bSecurityEnabled` must match the network's security
				// too (0 listed only open networks). Filtered by SSID below.
				WlanGetNetworkBssList(h, &guid, std::ptr::null(), dot11_BSS_type_any, 0, std::ptr::null(), &mut bss)
			};
			if rc == 0 && !bss.is_null() {
				let entries = unsafe {
					std::slice::from_raw_parts((*bss).wlanBssEntries.as_ptr(), (*bss).dwNumberOfItems as usize)
				};
				// The connected BSS; else (a multi-link Wi-Fi 7 association reports another
				// BSSID, a stale scan) the strongest one of this network.
				let hit = entries
					.iter()
					.find(|e| e.dot11Bssid == assoc.dot11Bssid)
					.or_else(|| {
						let ours = |e: &&WLAN_BSS_ENTRY| {
							e.dot11Ssid.uSSIDLength == assoc.dot11Ssid.uSSIDLength
								&& e.dot11Ssid.ucSSID[..ssid_len] == assoc.dot11Ssid.ucSSID[..ssid_len]
						};
						entries.iter().filter(ours).max_by_key(|e| e.lRssi)
					});
				if let Some(e) = hit {
					let (b, c) = band_of(e.ulChCenterFrequency / 1000);
					if !b.is_empty() {
						band = Some(b);
						channel = c;
					}
				}
				unsafe { WlanFreeMemory(bss as *const _) };
			}
			Some(WifiInfo {
				ssid: (!ssid.is_empty()).then_some(ssid),
				gen,
				band,
				channel,
				signal: Some(assoc.wlanSignalQuality.min(100) as u8),
				rx_mbps: (assoc.ulRxRate > 0).then_some(assoc.ulRxRate / 1000),
				tx_mbps: (assoc.ulTxRate > 0).then_some(assoc.ulTxRate / 1000),
			})
		})();
		// SAFETY: the handle opened above.
		unsafe { WlanCloseHandle(h, std::ptr::null()) };
		out
	}

	pub(super) fn ping(gw: std::net::Ipv4Addr) -> Option<f32> {
		// SAFETY: closed below.
		let h = unsafe { IcmpCreateFile() };
		if h == INVALID_HANDLE_VALUE || h.is_null() {
			return None;
		}
		let payload = [0x50u8; 32];
		let mut reply = vec![0u8; std::mem::size_of::<ICMP_ECHO_REPLY>() + payload.len() + 8];
		let t = Instant::now();
		// SAFETY: buffers sized as IcmpSendEcho requires (a reply + the payload + 8).
		let n = unsafe {
			IcmpSendEcho(
				h,
				u32::from_ne_bytes(gw.octets()),
				payload.as_ptr() as *const _,
				payload.len() as u16,
				std::ptr::null(),
				reply.as_mut_ptr() as *mut _,
				reply.len() as u32,
				1000,
			)
		};
		let elapsed = t.elapsed();
		unsafe { IcmpCloseHandle(h) };
		if n == 0 {
			return None;
		}
		// SAFETY: the API wrote an ICMP_ECHO_REPLY at the start of `reply`.
		let r = unsafe { std::ptr::read_unaligned(reply.as_ptr() as *const ICMP_ECHO_REPLY) };
		// Status 0 = IP_SUCCESS. The reply's RoundTripTime is whole ms; the call's own time has
		// sub-ms resolution (a LAN router answers in 1-3 ms).
		(r.Status == 0).then(|| elapsed.as_secs_f32() * 1000.0)
	}
}

#[cfg(unix)]
fn ping_cmd(args: &[&str]) -> Option<f32> {
	let t = Instant::now();
	let out = std::process::Command::new("ping").args(args).env("LC_ALL", "C").output().ok()?;
	if !out.status.success() {
		return None;
	}
	let txt = String::from_utf8_lossy(&out.stdout);
	let ms = txt.split("time=").nth(1).and_then(|r| r.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?.parse().ok());
	ms.or_else(|| Some(t.elapsed().as_secs_f32() * 1000.0))
}

#[cfg(target_os = "linux")]
mod imp {
	use super::*;

	/// `iw dev <dev> link` → the Wi-Fi details; `/proc/net/wireless` for the signal without `iw`.
	pub(super) fn wifi(dev: &str) -> Option<WifiInfo> {
		let mut w = WifiInfo::default();
		let iw = ["/usr/sbin/iw", "/sbin/iw", "iw"]
			.iter()
			.find_map(|exe| std::process::Command::new(exe).args(["dev", dev, "link"]).output().ok().filter(|o| o.status.success()));
		if let Some(o) = iw {
			parse_iw(&String::from_utf8_lossy(&o.stdout), &mut w);
		}
		if w.signal.is_none() {
			// "wlan0: 0000   54.  -56.  -256 …": link quality out of 70.
			if let Ok(t) = std::fs::read_to_string("/proc/net/wireless") {
				if let Some(l) = t.lines().find(|l| l.trim_start().starts_with(&format!("{dev}:"))) {
					let q: Option<f32> = l.split_whitespace().nth(2).and_then(|v| v.trim_end_matches('.').parse().ok());
					w.signal = q.map(|q| ((q / 70.0) * 100.0).clamp(0.0, 100.0) as u8);
				}
			}
		}
		Some(w)
	}

	pub(super) fn parse_iw(txt: &str, w: &mut WifiInfo) {
		for l in txt.lines().map(str::trim) {
			if let Some(v) = l.strip_prefix("SSID:") {
				w.ssid = Some(v.trim().to_string());
			} else if let Some(v) = l.strip_prefix("freq:") {
				if let Ok(f) = v.trim().parse::<f32>() {
					let (b, c) = band_of(f as u32);
					if !b.is_empty() {
						w.band = Some(b);
						w.channel = c;
					}
				}
			} else if let Some(v) = l.strip_prefix("signal:") {
				w.signal = v.split_whitespace().next().and_then(|d| d.parse::<i32>().ok()).map(dbm_pct);
			} else if let Some(v) = l.strip_prefix("rx bitrate:").or_else(|| l.strip_prefix("tx bitrate:")) {
				let mbps = v.split_whitespace().next().and_then(|r| r.parse::<f32>().ok()).map(|r| r as u32);
				if l.starts_with("rx") {
					w.rx_mbps = mbps;
				} else {
					w.tx_mbps = mbps;
				}
				let gen = if v.contains("EHT-") {
					Some(7)
				} else if v.contains("HE-") {
					Some(6)
				} else if v.contains("VHT-") {
					Some(5)
				} else if v.contains("MCS") {
					Some(4)
				} else {
					None
				};
				if gen > w.gen {
					w.gen = gen;
				}
			}
		}
	}

	pub(super) fn ping(gw: std::net::Ipv4Addr) -> Option<f32> {
		ping_cmd(&["-n", "-c", "1", "-W", "1", &gw.to_string()])
	}
}

#[cfg(target_os = "macos")]
mod imp {
	use super::*;

	use std::time::Duration;

	/// `system_profiler` takes a second or two: reuse a read for 20 s.
	static CACHE: Mutex<Option<(Instant, String, Option<WifiInfo>)>> = Mutex::new(None);

	pub(super) fn wifi(dev: &str) -> Option<WifiInfo> {
		let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
		if let Some((at, d, w)) = c.as_ref() {
			if d == dev && at.elapsed() < Duration::from_secs(20) {
				return w.clone();
			}
		}
		let w = read(dev);
		*c = Some((Instant::now(), dev.to_string(), w.clone()));
		w
	}

	fn read(dev: &str) -> Option<WifiInfo> {
		let out = std::process::Command::new("/usr/sbin/system_profiler")
			.args(["SPAirPortDataType", "-json"])
			.output()
			.ok()?;
		let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
		let ifs = v["SPAirPortDataType"][0]["spairport_airport_interfaces"].as_array()?;
		let i = ifs.iter().find(|i| i["_name"] == dev).or_else(|| ifs.first())?;
		let n = &i["spairport_current_network_information"];
		if n.is_null() {
			return None;
		}
		let mut w = WifiInfo {
			// Newer macOS redacts the name without location permission.
			ssid: n["_name"].as_str().filter(|s| !s.contains("redacted")).map(str::to_string),
			..Default::default()
		};
		// "149 (5GHz, 80MHz)" (a string) or a bare number.
		let ch = n["spairport_network_channel"].as_str().map(str::to_string).or_else(|| n["spairport_network_channel"].as_u64().map(|c| c.to_string()));
		if let Some(ch) = ch {
			w.channel = ch.split_whitespace().next().and_then(|c| c.parse().ok());
			w.band = if ch.contains("6GHz") {
				Some("6".into())
			} else if ch.contains("5GHz") {
				Some("5".into())
			} else if ch.contains("2GHz") || ch.contains("2.4GHz") {
				Some("2.4".into())
			} else {
				None
			};
		}
		let phy = n["spairport_network_phymode"].as_str().unwrap_or_default();
		w.gen = if phy.contains("be") {
			Some(7)
		} else if phy.contains("ax") {
			Some(6)
		} else if phy.contains("ac") {
			Some(5)
		} else if phy.contains('n') {
			Some(4)
		} else {
			None
		};
		w.tx_mbps = n["spairport_network_rate"].as_u64().map(|r| r as u32);
		// "-55 dBm / -92 dBm"
		w.signal = n["spairport_signal_noise"]
			.as_str()
			.and_then(|s| s.split_whitespace().next()?.parse::<i32>().ok())
			.map(dbm_pct);
		Some(w)
	}

	pub(super) fn ping(gw: std::net::Ipv4Addr) -> Option<f32> {
		ping_cmd(&["-n", "-c", "1", "-t", "1", &gw.to_string()])
	}
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod imp {
	use super::*;
	pub(super) fn wifi(_dev: &str) -> Option<WifiInfo> {
		None
	}
	pub(super) fn ping(_gw: std::net::Ipv4Addr) -> Option<f32> {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The first ping finds the gateway itself (empty cache) and must not hang on the cache
	/// lock; the detail call after it must not either.
	#[test]
	fn ping_then_detail_do_not_hang() {
		*GATEWAY.lock().unwrap() = None;
		let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
		let (tx, rx) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			rt.block_on(async {
				gateway_ping().await;
				network_detail().await;
			});
			let _ = tx.send(());
		});
		assert!(rx.recv_timeout(std::time::Duration::from_secs(15)).is_ok(), "gateway_ping / network_detail hung");
	}

	#[test]
	fn bands_and_channels() {
		assert_eq!(band_of(2412), ("2.4".into(), Some(1)));
		assert_eq!(band_of(5180), ("5".into(), Some(36)));
		assert_eq!(band_of(5955), ("6".into(), Some(1)));
		assert_eq!(dbm_pct(-55), 90);
		assert_eq!(dbm_pct(-120), 0);
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn iw_link_is_parsed() {
		let txt = "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n\tSSID: Home\n\tfreq: 5180.0\n\tsignal: -58 dBm\n\trx bitrate: 1200.9 MBit/s 80MHz HE-MCS 11 HE-NSS 2\n\ttx bitrate: 864.8 MBit/s 80MHz HE-MCS 8 HE-NSS 2\n";
		let mut w = WifiInfo::default();
		imp::parse_iw(txt, &mut w);
		assert_eq!(w.ssid.as_deref(), Some("Home"));
		assert_eq!((w.band.as_deref(), w.channel, w.gen), (Some("5"), Some(36), Some(6)));
		assert_eq!((w.rx_mbps, w.tx_mbps, w.signal), (Some(1200), Some(864), Some(84)));
	}

	#[test]
	fn detail_answers_on_this_machine() {
		// Never panics; whatever this machine has (`--nocapture` shows it).
		let a = default_adapter();
		println!("adapter: {a:?}");
		if let Some(a) = a {
			if a.wifi {
				println!("wifi: {:?}", imp::wifi(&a.dev));
			}
			if let Some(g) = a.gateway {
				println!("ping {g}: {:?}", imp::ping(g));
			}
		}
	}
}
