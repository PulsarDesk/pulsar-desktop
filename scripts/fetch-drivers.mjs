// Fetch the Windows driver payloads Pulsar bundles + auto-installs:
//   • Interception   (keyboard capture under ASTER) — interception.dll + installer
//   • ViGEmBus       (virtual Xbox gamepad on the host)        — installer
//   • usbip-win2     (virtual wired DualSense on the host: a virtual USB host controller
//     that attaches pulsar-core's loopback USB/IP server) — the signed inf/sys/cat of its
//     two drivers, taken out of the official installer (unpack-usbip.py, needs Python 3),
//     for the TARGET arch only (x64 or arm64; kernel drivers must match the native arch)
//   • Virtual-Audio-Driver (sinkless render endpoint we redirect to so the host
//     can stream its audio while staying SILENT, Sunshine-style) — signed
//     inf/sys/cat, plus nefconw to create the device node + install the driver; x64 only,
//     like Interception
//
// Run once before `tauri build` (CI runs it
// automatically) so a dev clone needs no manual driver download. Files land in
// src-tauri/resources/ (git-ignored, except the small committed interception.dll
// fallback). No-op on non-Windows hosts.
//
// Licensing: Interception is LGPL-3.0 for non-commercial use with explicit
// redistribution rights for the driver + installer (fine for GPLv3 Pulsar).
// ViGEmBus is BSD-3-Clause. Virtual-Audio-Driver is MIT + MS-PL (signed by the
// SignPath Foundation); nefcon (NefCon) is BSD-3-Clause. usbip-win2 is BSD-2-Clause
// (its notice ships as resources/usbip/LICENSE-usbip-win2.txt). All redistributable.
//
// Usage: bun scripts/fetch-drivers.mjs [--arch x64|arm64]
//   --arch picks the per-arch payloads (usbip-win2); default = this machine's arch.
//   CI passes the matrix's `--arch arm64` (fetch_args) for the cross-built ARM64 job.
// See desktop-app/CLAUDE.md → "Windows drivers".

import { mkdir, writeFile, access, rm, readdir, copyFile, readFile } from 'node:fs/promises';
import { createHash } from 'node:crypto';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn } from 'node:child_process';
import { tmpdir } from 'node:os';

const here = dirname(fileURLToPath(import.meta.url));
const resDir = join(here, '..', 'src-tauri', 'resources');
const interceptionDir = join(resDir, 'interception');
const vadDir = join(resDir, 'virtual-audio-driver');
const nefconDir = join(resDir, 'nefcon');
const usbipDir = join(resDir, 'usbip');

// Pinned release assets (bump deliberately; all are signed / from signed sources).
const INTERCEPTION_ZIP =
	'https://github.com/oblitum/Interception/releases/download/v1.0.1/Interception.zip';
const VIGEMBUS_EXE =
	'https://github.com/ViGEm/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe';
// Virtual-Audio-Driver: latest SIGNED release (SignPath Foundation cert).
// Zip layout: "Virtual Audio Driver/{VirtualAudioDriver.inf,VirtualAudioDriver.sys,virtualaudiodriver.cat}"
// (filenames bundled verbatim so the signed .cat keeps matching the .sys/.inf).
const VAD_ZIP =
	'https://github.com/VirtualDrivers/Virtual-Audio-Driver/releases/download/25.7.14/Virtual.Audio.Driver.Signed.-.25.7.14.zip';
// nefcon (NefCon) — creates the ROOT\VirtualAudioDriver device node + installs the
// INF silently. Zip layout: "{x64,ARM64,x86}/nefconw.exe".
const NEFCON_ZIP =
	'https://github.com/nefarius/nefcon/releases/download/v1.17.40/nefcon_v1.17.40.zip';

// usbip-win2 (github.com/vadimgrn/usbip-win2): installer URL + sha256 per arch and the
// sha256 of each driver file inside. The app has the same list
// (src-tauri/src/usbip_driver/files.rs; a test compares the two).
const USBIP = JSON.parse(await readFile(join(here, 'usbip-win2.json'), 'utf8'));
const USBIP_LICENSE = 'LICENSE-usbip-win2.txt';

function targetArch() {
	const i = process.argv.indexOf('--arch');
	const a = i >= 0 ? process.argv[i + 1] : process.arch;
	if (a === 'arm64' || a === 'aarch64') return 'arm64';
	if (a === 'x64' || a === 'x86_64' || a === 'amd64') return 'x64';
	throw new Error(`unsupported --arch ${a} (x64 | arm64)`);
}

async function sha256(p) {
	return createHash('sha256').update(await readFile(p)).digest('hex');
}

async function exists(p) {
	try {
		await access(p);
		return true;
	} catch {
		return false;
	}
}

async function download(url, dest) {
	process.stdout.write(`fetch ${url}\n`);
	const res = await fetch(url, { redirect: 'follow' });
	if (!res.ok) throw new Error(`${res.status} ${res.statusText} for ${url}`);
	const buf = Buffer.from(await res.arrayBuffer());
	await mkdir(dirname(dest), { recursive: true });
	await writeFile(dest, buf);
	process.stdout.write(`  -> ${dest} (${buf.length} bytes)\n`);
}

// Some shells (e.g. Steam) leak env vars containing NUL bytes, which node's
// spawn rejects. Build a clean copy that drops any such values.
function cleanEnv() {
	const out = {};
	for (const [k, v] of Object.entries(process.env)) {
		if (typeof v === 'string' && !v.includes('\x00')) out[k] = v;
	}
	return out;
}

function run(cmd, args) {
	return new Promise((resolve, reject) => {
		const p = spawn(cmd, args, { stdio: 'inherit', env: cleanEnv() });
		p.on('error', reject);
		p.on('exit', (code) =>
			code === 0 ? resolve() : reject(new Error(`${cmd} exited ${code}`))
		);
	});
}

// Extract a .zip into destDir (Windows-only script).
// Windows: the system bsdtar (System32\tar.exe, Windows 10 1803+) reads zips. Not
// Expand-Archive: on the windows-11-arm runner Windows PowerShell 5.1 loads PowerShell 7's
// Archive module, which calls an ExtractToDirectory overload .NET Framework lacks, and the
// failure is non-terminating: exit 0 with an empty folder. Not a bare `tar` either: Git's
// GNU tar can come first in PATH and does not read zips.
const WIN_TAR = join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe');
async function unzip(zip, destDir) {
	await mkdir(destDir, { recursive: true });
	await run(WIN_TAR, ['-xf', zip, '-C', destDir]);
}

// Pull the Virtual-Audio-Driver signed inf/sys/cat into resources/virtual-audio-driver/.
// The NSIS hook + the redirect code expect a FLAT folder of those three files.
async function fetchVirtualAudioDriver() {
	const inf = join(vadDir, 'VirtualAudioDriver.inf');
	if (await exists(inf)) return; // idempotent: already extracted.

	const work = join(tmpdir(), `pulsar-vad-${Date.now()}`);
	await mkdir(work, { recursive: true });
	try {
		const zip = join(work, 'vad.zip');
		await download(VAD_ZIP, zip);
		await unzip(zip, work);

		// Zip nests the payload under "Virtual Audio Driver/"; flatten it.
		const inner = join(work, 'Virtual Audio Driver');
		const srcDir = (await exists(inner)) ? inner : work;
		await mkdir(vadDir, { recursive: true });
		for (const f of await readdir(srcDir)) {
			if (/\.(inf|sys|cat)$/i.test(f)) {
				await copyFile(join(srcDir, f), join(vadDir, f));
				process.stdout.write(`  -> ${join(vadDir, f)}\n`);
			}
		}
		if (!(await exists(inf)))
			throw new Error('VirtualAudioDriver.inf not found in extracted zip');
	} finally {
		await rm(work, { recursive: true, force: true });
	}
}

// Pull nefconw.exe into resources/nefcon/x64/: it only installs the x64 audio driver.
async function fetchNefcon() {
	const dest = join(nefconDir, 'x64', 'nefconw.exe');
	if (await exists(dest)) return; // idempotent.

	const work = join(tmpdir(), `pulsar-nefcon-${Date.now()}`);
	await mkdir(work, { recursive: true });
	try {
		const zip = join(work, 'nefcon.zip');
		await download(NEFCON_ZIP, zip);
		await unzip(zip, work);
		const src = join(work, 'x64', 'nefconw.exe');
		if (!(await exists(src))) throw new Error('x64/nefconw.exe not found in extracted zip');
		await mkdir(dirname(dest), { recursive: true });
		await copyFile(src, dest);
		process.stdout.write(`  -> ${dest}\n`);
	} finally {
		await rm(work, { recursive: true, force: true });
	}
}

// Python 3 for unpack-usbip.py (LZMA is in its standard library). `python` first: it is what
// the GitHub runners have; on a PC without Python the name can be a Microsoft Store stub that
// exits with an error, so each candidate is tried.
async function python(args) {
	for (const cmd of [process.env.PYTHON, 'python', 'python3', 'py'].filter(Boolean)) {
		const works = await new Promise((resolve) => {
			const p = spawn(cmd, ['-I', '-c', 'import lzma'], { stdio: 'ignore', env: cleanEnv() });
			p.on('error', () => resolve(false));
			p.on('exit', (code) => resolve(code === 0));
		});
		if (works) return run(cmd, ['-I', ...args]);
	}
	throw new Error('unpacking usbip-win2 needs Python 3 (set PYTHON to its path)');
}

// Put the usbip-win2 driver files for the target arch into resources/usbip/ (listed one by
// one in tauri.windows.conf.json). Files of the other arch, or an installer an older version
// of this script left there, are removed. Every file is checked against its pinned hash.
async function fetchUsbip(arch) {
	const { installer, sha256: want, files } = USBIP[arch];
	await mkdir(usbipDir, { recursive: true });
	for (const f of await readdir(usbipDir)) {
		if (f !== USBIP_LICENSE && !(f in files)) await rm(join(usbipDir, f), { force: true });
	}
	const complete = async () => {
		for (const [f, hash] of Object.entries(files)) {
			const p = join(usbipDir, f);
			if (!(await exists(p)) || (await sha256(p)) !== hash) return false;
		}
		return true;
	};
	if (await complete()) {
		process.stdout.write(`usbip-win2 ${USBIP.version} ${arch}: present, sha256 ok\n`);
		return;
	}
	const work = join(tmpdir(), `pulsar-usbip-${Date.now()}`);
	try {
		const exe = join(work, 'installer.bin');
		await download(installer, exe);
		const got = await sha256(exe);
		if (got !== want) throw new Error(`usbip-win2 ${arch} sha256 mismatch: got ${got}, want ${want}`);
		await python([join(here, 'unpack-usbip.py'), arch, exe, usbipDir]);
	} finally {
		await rm(work, { recursive: true, force: true });
	}
	if (!(await complete())) throw new Error(`usbip-win2 ${arch}: files missing after unpacking`);
}

async function main() {
	if (process.platform !== 'win32') {
		process.stdout.write('fetch-drivers: non-Windows host — skipping.\n');
		return;
	}
	const vigem = join(resDir, 'ViGEmBus_Setup.exe');
	if (!(await exists(vigem))) {
		await download(VIGEMBUS_EXE, vigem);
	}

	const arch = targetArch();
	// The ARM64 package has neither (tauri.windows-arm64.conf.json): Interception and the audio
	// driver exist for x64 only, and nefconw is here to install the audio driver.
	if (arch === 'x64') {
		await mkdir(interceptionDir, { recursive: true });

		// interception.dll ships committed as a fallback; only fetch the full release
		// (which carries the command-line installer the NSIS hook runs) if missing.
		const interceptionZip = join(interceptionDir, 'Interception.zip');
		if (!(await exists(interceptionZip))) {
			await download(INTERCEPTION_ZIP, interceptionZip);
			process.stdout.write(
				'  note: extract command-line-installer\\install-interception.exe + library\\x64\\interception.dll\n'
			);
		}

		// Virtual sink for Sunshine-style host-silent audio (redirect default endpoint
		// here, capture ITS loopback, restore on teardown — never mute the real one).
		await fetchVirtualAudioDriver();
		await fetchNefcon();
	}

	// Virtual wired DualSense on the host (pulsar_core::input::ds5::attach).
	await fetchUsbip(arch);

	process.stdout.write('fetch-drivers: done.\n');
}

main().catch((e) => {
	console.error('fetch-drivers failed:', e.message);
	process.exit(1);
});
