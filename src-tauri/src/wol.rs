//! Wake-on-LAN for PC hosts (Windows / Linux / macOS): a host sends a trusted client its MAC as
//! [`DataMsg::WakeInfo`](pulsar_core::service::DataMsg::WakeInfo) with `credential` 0 and
//! `port` [`WOL_PORT`] (a PlayStation sends its Remote Play credential instead); the client keeps
//! it (`wake_store.rs`) and sends the magic packet before connecting to that host, or from the
//! couch's "Wake" action on an offline device.
//!
//! The magic packet (6 × 0xFF, then the MAC 16 times) goes to the LAN broadcast, the host's last
//! known LAN address and that address's /24 broadcast, on UDP 9. It wakes a computer whose
//! adapter has "Wake on Magic Packet" on (BIOS/UEFI + driver; mostly wired Ethernet — Wi-Fi
//! wake works only on some machines, from sleep). Nothing here can verify that; the connect just
//! retries for a while (`play.rs`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// The usual Wake-on-LAN port ("discard").
pub(crate) const WOL_PORT: u16 = 9;

/// `aa:bb:cc:dd:ee:ff` / `aa-bb-…` → the 6 bytes.
pub(crate) fn parse_mac(mac: &str) -> Option<[u8; 6]> {
	let parts: Vec<&str> = mac.split([':', '-']).collect();
	if parts.len() != 6 {
		return None;
	}
	let mut out = [0u8; 6];
	for (o, p) in out.iter_mut().zip(parts) {
		*o = u8::from_str_radix(p, 16).ok()?;
	}
	(out != [0; 6]).then_some(out)
}

/// The 102-byte magic packet for `mac`.
pub(crate) fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
	let mut p = vec![0xFF; 6];
	for _ in 0..16 {
		p.extend_from_slice(&mac);
	}
	p
}

/// Send the magic packet for `mac` (see the module doc for where). `Ok` when at least one send
/// went out.
pub(crate) fn send_magic(mac: &str, last_ip: Option<IpAddr>, port: u16) -> std::io::Result<()> {
	let mac = parse_mac(mac).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad MAC"))?;
	let pkt = magic_packet(mac);
	let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
	sock.set_broadcast(true)?;
	let port = if port == 0 { WOL_PORT } else { port };
	let mut dests = vec![SocketAddr::from((Ipv4Addr::BROADCAST, port))];
	if let Some(IpAddr::V4(ip)) = last_ip {
		let o = ip.octets();
		dests.push(SocketAddr::from((ip, port)));
		dests.push(SocketAddr::from((Ipv4Addr::new(o[0], o[1], o[2], 255), port)));
	}
	let mut sent = false;
	let mut last_err = None;
	for d in dests {
		// Twice: a single UDP datagram on a busy Wi-Fi hop can get lost.
		for _ in 0..2 {
			match sock.send_to(&pkt, d) {
				Ok(_) => sent = true,
				Err(e) => last_err = Some(e),
			}
		}
	}
	if sent {
		Ok(())
	} else {
		Err(last_err.unwrap_or_else(|| std::io::Error::other("no destination")))
	}
}

/// What this computer tells a trusted client so it can be woken later: its default-route MAC.
pub(crate) fn host_wake_info() -> Option<pulsar_core::service::DataMsg> {
	let mac = crate::mobile_link::route_mac()?;
	Some(pulsar_core::service::DataMsg::WakeInfo { mac, credential: 0, port: WOL_PORT })
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn mac_and_packet() {
		assert_eq!(parse_mac("a4:83:E7:12:34:56"), Some([0xa4, 0x83, 0xe7, 0x12, 0x34, 0x56]));
		assert_eq!(parse_mac("a4-83-e7-12-34-56"), Some([0xa4, 0x83, 0xe7, 0x12, 0x34, 0x56]));
		assert_eq!(parse_mac("00:00:00:00:00:00"), None);
		assert_eq!(parse_mac("a4:83:e7:12:34"), None);
		let p = magic_packet([1, 2, 3, 4, 5, 6]);
		assert_eq!(p.len(), 102);
		assert_eq!(&p[..6], &[0xFF; 6]);
		assert_eq!(&p[96..], &[1, 2, 3, 4, 5, 6]);
	}

	#[test]
	fn this_machine_has_a_route_mac() {
		// Informational: print what a host would send (no assert — CI may have no default route).
		println!("route mac: {:?}", crate::mobile_link::route_mac());
	}
}
