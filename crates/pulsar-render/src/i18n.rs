//! The renderer is a separate process. The app passes the UI language via
//! --lang and missing strings fall back to English.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

static TR_JSON: &str = include_str!("../lang/tr.json");
static EN_JSON: &str = include_str!("../lang/en.json");
static ZH_JSON: &str = include_str!("../lang/zh.json");

static LANGUAGE: AtomicU8 = AtomicU8::new(0);
const EN: u8 = 0;
const TR: u8 = 1;
const ZH: u8 = 2;

pub fn set_language(code: &str) {
	let language = match code {
		"zh" => ZH,
		code if code.starts_with("tr") => TR,
		_ => EN,
	};
	LANGUAGE.store(language, Ordering::Relaxed);
}

pub fn is_chinese() -> bool {
	LANGUAGE.load(Ordering::Relaxed) == ZH
}

fn parse(json: &'static str) -> HashMap<&'static str, &'static str> {
	let v: serde_json::Value = serde_json::from_str(json).expect("lang json is valid");
	let obj = v.as_object().expect("lang json is an object");
	obj.iter()
		.filter_map(|(k, v)| {
			let s = v.as_str()?;
			// Leak once at startup: the catalogs are small, static-for-life tables.
			Some((
				&*Box::leak(k.clone().into_boxed_str()),
				&*Box::leak(s.to_string().into_boxed_str()),
			))
		})
		.collect()
}

fn tr() -> &'static HashMap<&'static str, &'static str> {
	static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
	T.get_or_init(|| parse(TR_JSON))
}

fn en() -> &'static HashMap<&'static str, &'static str> {
	static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
	T.get_or_init(|| parse(EN_JSON))
}

fn zh() -> &'static HashMap<&'static str, &'static str> {
	static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
	T.get_or_init(|| parse(ZH_JSON))
}

/// Look up a string in the active language, then English.
pub fn t(key: &str) -> &'static str {
	let local = match LANGUAGE.load(Ordering::Relaxed) {
		ZH => zh().get(key),
		TR => tr().get(key),
		_ => None,
	};
	if let Some(s) = local {
		return s;
	}
	if let Some(s) = en().get(key) {
		return s;
	}
	// Visible-but-safe fallback for a missing key.
	Box::leak(key.to_string().into_boxed_str())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn chinese_covers_the_overlay() {
		for key in en().keys() {
			assert!(zh().contains_key(key), "missing zh translation for {key}");
		}
	}
}
