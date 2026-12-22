//! One small JPEG of the host's screen for the built-in "Desktop" game card
//! (`process::desktop_thumb_data_url`), grabbed natively:
//!
//! * Windows: GDI `StretchBlt` of the primary monitor straight into a 480-px-wide DIB (HALFTONE).
//! * Linux X11: `XGetImage` of the root window, downscaled with `image`. Wayland: none (the
//!   caller skips it — there is no portal-free screenshot).
//! * macOS: the system `screencapture` + `sips` tools (main display, 480 px wide).
//!
//! Every path is bounded and returns `None` on any failure; the card then shows its icon.

/// Thumbnail width in pixels.
pub const WIDTH: u32 = 480;

/// The JPEG bytes, or `None`.
pub fn grab_jpeg() -> Option<Vec<u8>> {
	#[cfg(windows)]
	{
		let (w, h, rgb) = win::grab()?;
		encode(w, h, rgb)
	}
	#[cfg(all(unix, not(target_os = "macos")))]
	{
		let (w, h, rgb) = x11grab::grab()?;
		encode(w, h, rgb)
	}
	#[cfg(target_os = "macos")]
	{
		mac::grab()
	}
}

/// RGB8 → downscaled (to [`WIDTH`]) JPEG.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn encode(w: u32, h: u32, rgb: Vec<u8>) -> Option<Vec<u8>> {
	let mut img = image::RgbImage::from_raw(w, h, rgb)?;
	if w > WIDTH {
		let th = (h as u64 * WIDTH as u64 / w as u64).max(1) as u32;
		img = image::imageops::resize(&img, WIDTH, th, image::imageops::FilterType::Triangle);
	}
	let mut out = Vec::new();
	let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 70);
	img.write_with_encoder(enc).ok()?;
	Some(out)
}

#[cfg(windows)]
mod win {
	use windows_sys::Win32::Graphics::Gdi::*;
	use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

	/// The primary monitor scaled to [`super::WIDTH`] wide: (w, h, RGB8).
	pub fn grab() -> Option<(u32, u32, Vec<u8>)> {
		// SAFETY: plain GDI; every handle created here is released before returning, and the DIB
		// bits are read only while the DIB is alive.
		unsafe {
			let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
			if sw <= 0 || sh <= 0 {
				return None;
			}
			let tw = (super::WIDTH as i32).min(sw);
			let th = ((sh as i64 * tw as i64 / sw as i64) as i32).max(1);
			let screen = GetDC(std::ptr::null_mut());
			if screen.is_null() {
				return None;
			}
			let mem = CreateCompatibleDC(screen);
			let mut bmi: BITMAPINFO = std::mem::zeroed();
			bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
			bmi.bmiHeader.biWidth = tw;
			bmi.bmiHeader.biHeight = -th; // top-down
			bmi.bmiHeader.biPlanes = 1;
			bmi.bmiHeader.biBitCount = 32;
			bmi.bmiHeader.biCompression = BI_RGB;
			let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
			let dib = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
			let mut out = None;
			if !mem.is_null() && !dib.is_null() && !bits.is_null() {
				let old = SelectObject(mem, dib);
				SetStretchBltMode(mem, HALFTONE);
				SetBrushOrgEx(mem, 0, 0, std::ptr::null_mut());
				if StretchBlt(mem, 0, 0, tw, th, screen, 0, 0, sw, sh, SRCCOPY | CAPTUREBLT) != 0 {
					GdiFlush();
					let px = std::slice::from_raw_parts(bits as *const u8, (tw * th * 4) as usize);
					let rgb: Vec<u8> = px.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
					out = Some((tw as u32, th as u32, rgb));
				}
				SelectObject(mem, old);
			}
			if !dib.is_null() {
				DeleteObject(dib);
			}
			if !mem.is_null() {
				DeleteDC(mem);
			}
			ReleaseDC(std::ptr::null_mut(), screen);
			out
		}
	}
}

#[cfg(all(unix, not(target_os = "macos")))]
mod x11grab {
	use x11::xlib;

	/// The X root window: (w, h, RGB8) at full size.
	pub fn grab() -> Option<(u32, u32, Vec<u8>)> {
		// SAFETY: Xlib on a private connection opened and closed here; the image is read only
		// within its reported geometry and destroyed before the connection closes.
		unsafe {
			let dpy = xlib::XOpenDisplay(std::ptr::null());
			if dpy.is_null() {
				return None;
			}
			let root = xlib::XDefaultRootWindow(dpy);
			let mut attrs: xlib::XWindowAttributes = std::mem::zeroed();
			let mut out = None;
			if xlib::XGetWindowAttributes(dpy, root, &mut attrs) != 0 && attrs.width > 0 && attrs.height > 0 {
				let img = xlib::XGetImage(dpy, root, 0, 0, attrs.width as u32, attrs.height as u32, xlib::XAllPlanes(), xlib::ZPixmap);
				if !img.is_null() {
					let im = &*img;
					if im.bits_per_pixel == 32 && !im.data.is_null() {
						let (w, h) = (im.width as usize, im.height as usize);
						let bpl = im.bytes_per_line as usize;
						let data = std::slice::from_raw_parts(im.data as *const u8, bpl * h);
						// The top 8 bits of each channel (a 30-bit screen has 10-bit ones).
						let shift = |m: std::os::raw::c_ulong| {
							let m = m as u32;
							(32 - m.leading_zeros()).saturating_sub(8).max(if m == 0 { 0 } else { m.trailing_zeros() })
						};
						let (rs, gs, bs) = (shift(im.red_mask), shift(im.green_mask), shift(im.blue_mask));
						let big = im.byte_order == xlib::MSBFirst;
						let mut rgb = Vec::with_capacity(w * h * 3);
						for y in 0..h {
							for x in 0..w {
								let i = y * bpl + x * 4;
								let b4 = [data[i], data[i + 1], data[i + 2], data[i + 3]];
								let p = if big { u32::from_be_bytes(b4) } else { u32::from_le_bytes(b4) };
								rgb.extend_from_slice(&[(p >> rs) as u8, (p >> gs) as u8, (p >> bs) as u8]);
							}
						}
						out = Some((w as u32, h as u32, rgb));
					}
					xlib::XDestroyImage(img);
				}
			}
			xlib::XCloseDisplay(dpy);
			out
		}
	}
}

#[cfg(target_os = "macos")]
mod mac {
	use std::process::{Command, Stdio};
	use std::time::{Duration, Instant};

	/// Run `cmd` until `deadline`; killed past it.
	fn run(mut cmd: Command, deadline: Instant) -> bool {
		cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
		let Ok(mut child) = cmd.spawn() else { return false };
		loop {
			match child.try_wait() {
				Ok(Some(st)) => return st.success(),
				Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
				_ => {
					let _ = child.kill();
					let _ = child.wait();
					return false;
				}
			}
		}
	}

	/// `screencapture` (main display, no sound) → `sips` downscale; both ship with macOS.
	pub fn grab() -> Option<Vec<u8>> {
		let deadline = Instant::now() + Duration::from_secs(2);
		let tmp = std::env::temp_dir().join(format!("pulsar-desk-thumb-{}.jpg", std::process::id()));
		let mut sc = Command::new("/usr/sbin/screencapture");
		sc.args(["-x", "-m", "-t", "jpg"]).arg(&tmp);
		let mut out = None;
		if run(sc, deadline) {
			let mut sips = Command::new("/usr/bin/sips");
			sips.args(["--resampleWidth", &super::WIDTH.to_string(), "-s", "formatOptions", "70"]).arg(&tmp);
			if run(sips, deadline) {
				out = std::fs::read(&tmp).ok().filter(|b| b.starts_with(&[0xFF, 0xD8]));
			}
		}
		let _ = std::fs::remove_file(&tmp);
		out
	}
}

#[cfg(test)]
mod tests {
	/// On a machine with a desktop the grab is a JPEG at most [`super::WIDTH`] wide; headless
	/// runners get `None` (not a failure).
	#[test]
	fn grab_is_a_small_jpeg_or_none() {
		match super::grab_jpeg() {
			Some(j) => {
				assert!(j.starts_with(&[0xFF, 0xD8]), "JPEG");
				let img = image::load_from_memory(&j).unwrap();
				assert!(img.width() <= super::WIDTH && img.width() > 0);
				eprintln!("thumbnail {}x{}, {} bytes", img.width(), img.height(), j.len());
			}
			None => eprintln!("no desktop to grab here"),
		}
	}
}
