//! Linux: the few synchronous D-Bus calls of the app, over zbus (whose own blocking API ended with
//! version 5). Only for plain threads: `zbus::block_on` must not run on a tokio worker. Its runtime
//! is multi-threaded (`tokio-multithread`), so a connection keeps reading between the calls.

use zbus::{block_on, MatchRule, Message, MessageStream};

/// A connection whose calls wait for the answer. Dropping it leaves the bus.
pub(crate) struct Connection(zbus::Connection);

impl Connection {
	pub(crate) fn session() -> zbus::Result<Self> {
		block_on(zbus::Connection::session()).map(Self)
	}

	pub(crate) fn system() -> zbus::Result<Self> {
		block_on(zbus::Connection::system()).map(Self)
	}

	pub(crate) fn call_method<B>(
		&self,
		dest: Option<&str>,
		path: &str,
		iface: Option<&str>,
		method: &str,
		body: &B,
	) -> zbus::Result<Message>
	where
		B: serde::Serialize + zbus::wire::DynamicType,
	{
		block_on(self.0.call_method(dest, path, iface, method, body))
	}

	/// The messages that match `rule`, one after the other; ends with the connection.
	pub(crate) fn matching(&self, rule: MatchRule<'static>, queue: usize) -> zbus::Result<Messages> {
		let queue = std::num::NonZeroUsize::new(queue);
		block_on(MessageStream::for_match_rule(rule, &self.0, queue)).map(Messages)
	}
}

pub(crate) struct Messages(MessageStream);

impl Iterator for Messages {
	type Item = zbus::Result<Message>;

	fn next(&mut self) -> Option<Self::Item> {
		block_on(futures_util::StreamExt::next(&mut self.0))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Needs a session bus (`dbus-run-session -- cargo test ...`); without one there is nothing to
	/// test.
	#[test]
	fn a_call_is_answered_and_a_signal_arrives() {
		let (Ok(a), Ok(b)) = (Connection::session(), Connection::session()) else { return };
		let bus = "org.freedesktop.DBus";
		let id = a.call_method(Some(bus), "/org/freedesktop/DBus", Some(bus), "GetId", &()).unwrap();
		assert!(!id.body().deserialize::<String>().unwrap().is_empty());
		assert!(a.call_method(Some(bus), "/org/freedesktop/DBus", Some(bus), "NoSuch", &()).is_err());

		let rule = MatchRule::builder()
			.msg_type(zbus::message::Type::Signal)
			.interface("org.gnome.ScreenSaver")
			.member("ActiveChanged")
			.build()
			.unwrap();
		let mut signals = a.matching(rule, 16).unwrap();
		// Sent while nobody waits on `a`: its connection is read in the background.
		for on in [true, false] {
			block_on(b.0.emit_signal(None::<&str>, "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver", "ActiveChanged", &on)).unwrap();
		}
		for on in [true, false] {
			assert_eq!(signals.next().unwrap().unwrap().body().deserialize::<bool>().unwrap(), on);
		}
	}
}
