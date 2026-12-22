//! Takes personal data out of the hardware report: user and host name, home and other paths,
//! network addresses, Pulsar IDs, serial numbers. The report never collects these; this is for
//! the text it does not control (driver and tool messages, names in the registry or sysfs).
//! In doubt it removes too much: a lost word costs a question, a leaked one cannot be undone.

use regex::{Captures, Regex};
use std::sync::OnceLock;

/// Stands for the home directory between the first replacement and the path rule.
const HOME: char = '\u{1}';

/// Account / host names that are also words of hardware and system names. They stay in a
/// [`Scrubber::field`] ("Orange Pi 5B", "Ubuntu 24.04", "Apple M3 Max"), which holds no text
/// about the user, and are removed from a [`Scrubber::message`] like any other name.
const COMMON: &[&str] = &[
	"admin", "air", "amd", "android", "apple", "arc", "arch", "archlinux", "bazzite", "cachyos", "core", "debian", "deck",
	"desktop", "elite", "fedora", "gaming", "geforce", "gpu", "home", "intel", "iris", "laptop", "linux", "mac", "manjaro", "max", "mini",
	"mint", "nixos", "nvidia", "opensuse", "orange", "orangepi", "pc", "pi", "plus", "pro", "pulsar", "qualcomm", "radeon",
	"raspberry", "raspberrypi", "rockchip", "ryzen", "server", "snapdragon", "steamdeck", "super", "system", "titan", "ubuntu",
	"ultra", "user", "windows", "workstation",
];

/// What the rules put in: a name that is one of these words ("user", "mac") must not match there.
const TAGS: &[&str] = &["user", "host", "path", "url", "account", "id", "mac", "ip", "removed"];

pub(super) struct Scrubber {
	/// Home directories, longest first.
	homes: Vec<Regex>,
	names: Vec<Name>,
}

struct Name {
	rule: Regex,
	tag: &'static str,
	/// One of [`COMMON`].
	common: bool,
}

struct Rules {
	url: Regex,
	path: Regex,
	account: Regex,
	uuid: Regex,
	mac: Regex,
	ipv6: Regex,
	ipv4: Regex,
	id: Regex,
	domain: Regex,
	serial: Regex,
	device_node: Regex,
	library: Regex,
	user_dir: Regex,
}

fn rules() -> &'static Rules {
	static R: OnceLock<Rules> = OnceLock::new();
	R.get_or_init(|| {
		let re = |s: &str| Regex::new(s).expect("scrub rule");
		Rules {
			url: re(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s"'<>]+"#),
			// The start of a path and all that could belong to it (spaces included, see
			// `scrub_paths`): drive letter, `\\server\share`, `/unix`, or the home marker.
			path: re(concat!(
				// The home directory is one wherever it stands (`-I/home/…`).
				r#"(?i)(\x01[^"<>|:;*?]*)"#,
				r#"|(?:^|[^\w.<>/\\~-])([a-z]:[\\/][^"<>|:*?]*"#,
				r#"|\\\\[^"<>|:*?]+"#,
				r#"|/[\w.@\x01][^"<>|:;*?]*"#,
				r#"|~[/\\][^"<>|:;*?]*)"#
			)),
			account: re(r"[\w.+-]+@[A-Za-z][\w.-]*"),
			uuid: re(r"(?i)\{?\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b\}?"),
			mac: re(r"(?i)\b[0-9a-f]{2}(?:[:-][0-9a-f]{2}){5}\b"),
			ipv6: re(concat!(
				r"(?i)(^|[^\w:.])\[?(?:(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}",
				r"|(?:[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*)?::(?:[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*)?)(?:%\w+)?(?:\]:\d+)?($|[^\w:])"
			)),
			ipv4: re(r"\b(?:(?:25[0-5]|2[0-4]\d|1?\d?\d)\.){3}(?:25[0-5]|2[0-4]\d|1?\d?\d)\b(?::\d+)?"),
			// A Pulsar ID, `123456789`, `123 456 789` or `peer-123456789`; `-542398533` is an ffmpeg
			// error code.
			id: re(r"(^|[^\w.-]|[^\W\d]-|_)\d{3}[ -]?\d{3}[ -]?\d{3}($|[^\w.]|\.(?:$|\D))"),
			domain: re(
				r"(?i)\b[a-z0-9][\w-]*(?:\.[\w-]+)*\.(?:com|net|org|io|dev|app|me|tr|ru|kz|cn|de|eu|uk|local|lan|home|internal|localdomain)\b(?::\d+)?",
			),
			serial: re(r"(?i)\b(serial(?:[ _-]?(?:number|no\.?))?|s/n)\b\s*[:=#]?\s*\S+"),
			device_node: re(r"^/dev/(?:dri/(?:renderD|card)\d+|nvidia(?:\d+|ctl|-uvm|-modeset)?|video\d+|mpp_service|rga)$"),
			library: re(r"(?i)^[\w.+-]+\.(?:dll|dylib|sys|so(?:\.\d+)*)$"),
			user_dir: re(r"(?i)(?:^|[\\/])(?:users|home|documents and settings)[\\/]$"),
		}
	})
}

impl Scrubber {
	/// `homes` / `users` / `hosts`: what to remove by value. Order and duplicates do not matter.
	pub(super) fn new(homes: &[String], users: &[String], hosts: &[String]) -> Self {
		let mut homes: Vec<&str> =
			homes.iter().map(|h| h.trim().trim_end_matches(['/', '\\'])).filter(|h| h.chars().count() > 1).collect();
		homes.sort_by_key(|h| std::cmp::Reverse(h.len()));
		homes.dedup();
		let home_dirs: Vec<String> = homes.iter().filter_map(|h| h.rsplit(['/', '\\']).next()).map(str::to_string).collect();
		let homes = homes
			.into_iter()
			.filter_map(|h| {
				// Tools print either separator.
				let parts: Vec<String> = h.split(['/', '\\']).map(regex::escape).collect();
				Regex::new(&format!(r"(?i){}($|[^\w.-])", parts.join(r"[/\\]+"))).ok()
			})
			.collect();
		let mut names: Vec<(String, &'static str)> = Vec::new();
		let mut add = |full: &str, tag: &'static str, min: usize| {
			let n = lower(full.trim());
			if n.chars().count() >= min && !names.iter().any(|x| x.0 == n) {
				names.push((n, tag));
			}
		};
		for u in users {
			// `DOMAIN\user`, `user@domain`, "First Last": the whole and each part.
			add(u, "<user>", 2);
			for part in u.split([' ', '\\', '@', '.', '_']) {
				add(part, "<user>", 3);
			}
		}
		for h in &home_dirs {
			// A home directory keeps its first name when the account is renamed.
			add(h, "<user>", 3);
		}
		for h in hosts {
			let h = h.trim();
			add(h, "<host>", 2);
			// `relay.example.org:21116`, `machine.lan`.
			let host = h.rsplit_once(':').map_or(h, |(a, _)| a);
			add(host, "<host>", 2);
			if !host.starts_with(|c: char| c.is_ascii_digit()) {
				add(host.split('.').next().unwrap_or(""), "<host>", 4);
			}
		}
		// Longest first, so a part never breaks up the whole.
		names.sort_by_key(|n| std::cmp::Reverse(n.0.len()));
		let names = names
			.into_iter()
			.filter_map(|(n, tag)| {
				let rule = format!(r"(?i)(^|[^\p{{L}}\p{{N}}]){}($|[^\p{{L}}\p{{N}}])", name_pattern(&n));
				Some(Name { rule: Regex::new(&rule).ok()?, tag, common: COMMON.contains(&n.as_str()) })
			})
			.collect();
		Self { homes, names }
	}

	/// With this machine's own names. `hosts`: more names to remove (relay, device name).
	pub(super) fn for_this_machine(hosts: &[String]) -> Self {
		let env = |keys: &[&str]| keys.iter().filter_map(|k| std::env::var(k).ok()).collect::<Vec<_>>();
		let mut users = env(&["USERNAME", "USER", "LOGNAME", "SUDO_USER"]);
		users.push(pulsar_core::discovery::os_display_name());
		let mut hosts = hosts.to_vec();
		hosts.extend(env(&["COMPUTERNAME", "HOSTNAME", "USERDOMAIN"]));
		hosts.extend(crate::util::machine_hostname());
		Self::new(&env(&["USERPROFILE", "HOME"]), &users, &hosts)
	}

	/// A value the app read itself (GPU name, driver version, OS). Four-part versions look like
	/// IPv4 addresses, so the address and ID rules do not apply here.
	pub(super) fn field(&self, text: &str) -> String {
		self.clean(text, false)
	}

	/// Text a driver or a tool wrote: every rule applies.
	pub(super) fn message(&self, text: &str) -> String {
		self.clean(text, true)
	}

	fn clean(&self, text: &str, message: bool) -> String {
		let r = rules();
		// One line, no control characters (terminal codes, our own marker).
		let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
		let mut t = flat.split_whitespace().collect::<Vec<_>>().join(" ");
		// Windows' long form of a path.
		t = t.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", "");
		t = r.url.replace_all(&t, "<url>").into_owned();
		for h in &self.homes {
			t = repeat(t, |t| h.replace_all(t, |c: &Captures| format!("{HOME}{}", &c[1])).into_owned());
		}
		t = scrub_paths(&t);
		t = r.account.replace_all(&t, "<account>").into_owned();
		t = r.uuid.replace_all(&t, "<id>").into_owned();
		t = r.mac.replace_all(&t, "<mac>").into_owned();
		t = r.serial.replace_all(&t, "$1 <removed>").into_owned();
		if message {
			t = repeat(t, |t| r.ipv6.replace_all(t, "$1<ip>$2").into_owned());
			t = r.ipv4.replace_all(&t, "<ip>").into_owned();
			t = r.domain.replace_all(&t, "<host>").into_owned();
			t = repeat(t, |t| r.id.replace_all(t, "$1<id>$2").into_owned());
		}
		for n in self.names.iter().filter(|n| message || !n.common) {
			t = repeat(t, |t| {
				let put = |c: &Captures| {
					let (before, after) = (&c[1], &c[2]);
					let word = &c[0][before.len()..c[0].len() - after.len()];
					if before == "<" && after == ">" && TAGS.contains(&word) {
						return c[0].to_string();
					}
					format!("{before}{}{after}", n.tag)
				};
				n.rule.replace_all(t, put).into_owned()
			});
		}
		t
	}
}

/// Lower case with the four Turkish i's as one letter: "İnci" has no simple case folding, so
/// `(?i)` alone would let a name with it through.
fn lower(s: &str) -> String {
	s.to_lowercase().replace("i\u{307}", "i").replace('ı', "i")
}

/// The pattern of a name from [`lower`].
fn name_pattern(n: &str) -> String {
	regex::escape(n).replace('i', r"(?:i\x{307}|[iıİ])")
}

/// Apply `f` until nothing changes: a match also takes the character around it, which may be the
/// start of the next one. Bounded, though every rule replaces its match by text it cannot match.
fn repeat(mut t: String, f: impl Fn(&str) -> String) -> String {
	for _ in 0..8 {
		let next = f(&t);
		if next == t {
			break;
		}
		t = next;
	}
	t
}

/// Every path becomes `<path>`. A library keeps its file name (`<path>/nvEncodeAPI64.dll`), a
/// GPU device node stays whole: both name the driver, not the user.
fn scrub_paths(t: &str) -> String {
	const TAIL: [char; 6] = [',', '.', ')', ']', ';', '\''];
	let r = rules();
	let mut out = String::with_capacity(t.len());
	let mut at = 0;
	while let Some(c) = r.path.captures(&t[at..]) {
		let m = c.get(1).or(c.get(2)).expect("one of the two groups matched");
		out.push_str(&t[at..at + m.start()]);
		let run = m.as_str();
		// A separator after a space starts another path.
		let run = &run[..run.match_indices(' ').find(|(i, _)| run[i + 1..].starts_with(['/', '\\', '~', HOME])).map_or(run.len(), |(i, _)| i)];
		let first = run.split(' ').next().unwrap_or(run).trim_end_matches(TAIL);
		if r.device_node.is_match(first) {
			out.push_str(first);
			at += m.start() + first.len();
			continue;
		}
		// Directory names may hold spaces: the path runs to its last separator, and from there
		// to the next space.
		let dir = run.rfind(['/', '\\']).map_or(0, |i| i + 1);
		let last = run[dir..].split(' ').next().unwrap_or("").trim_end_matches(TAIL);
		// `C:\Users\John Doe`: no way to tell where the name ends.
		let in_user_dir = r.user_dir.is_match(&run[..dir]);
		let end = if in_user_dir { run.len() } else { dir + last.len() };
		out.push_str("<path>");
		if !in_user_dir && r.library.is_match(last) {
			out.push('/');
			out.push_str(last);
		}
		// The marker alone is one character; never stand still.
		at += m.start() + end.max(run.chars().next().map_or(1, char::len_utf8));
	}
	out.push_str(&t[at..]);
	out.replace(HOME, "<path>")
}
