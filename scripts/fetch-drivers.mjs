// Fetch the Windows driver payloads Pulsar bundles + auto-installs:
//   • Interception   (keyboard capture under ASTER, x64 only) — interception.dll + installer
//   • ViGEmBus       (virtual Xbox 360 / DualShock 4 pads on the host) — the signed
//     inf/sys/cat, committed in drivers/vigembus (unpack-vigembus.py says where they are
//     from); copied for the TARGET arch, nothing is downloaded
//   • usbip-win2     (virtual wired DualSense on the host: a virtual USB host controller
//     that attaches pulsar-core's loopback USB/IP server) — the signed inf/sys/cat of its
//     two drivers, taken out of the official installer (unpack-usbip.py, needs Python 3),
//     for the TARGET arch only (x64 or arm64; kernel drivers must match the native arch)
//
// Run once before `tauri build` (CI runs it
// automatically) so a dev clone needs no manual driver download. Files land in
// src-tauri/resources/ (git-ignored, except the small committed interception.dll
// fallback). No-op on non-Windows hosts.
//
// Licensing: Interception is LGPL-3.0 for non-commercial use with explicit
// redistribution rights for the driver + installer (fine for GPLv3 Pulsar).
// ViGEmBus is BSD-3-Clause with parts of Microsoft's DMF, MIT (both notices ship as
// resources/vigem/LICENSE-ViGEmBus.txt). usbip-win2 is BSD-2-Clause
// (its notice ships as resources/usbip/LICENSE-usbip-win2.txt). All redistributable.
//
// Usage: bun scripts/fetch-drivers.mjs [--arch x64|arm64]
//   --arch picks the per-arch payloads; default = this machine's arch.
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
const usbipDir = join(resDir, 'usbip');
const vigemDir = join(resDir, 'vigem');

// Pinned release assets (bump deliberately; all are signed / from signed sources).
const INTERCEPTION_ZIP =
	'https://github.com/oblitum/Interception/releases/download/v1.0.1/Interception.zip';

// usbip-win2 (github.com/vadimgrn/usbip-win2): installer URL + sha256 per arch and the
// sha256 of each driver file inside; vigembus.json is the same for ViGEmBus. The app has the
// same lists (src-tauri/src/driver_setup/catalog.rs; a test compares them).
const USBIP = JSON.parse(await readFile(join(here, 'usbip-win2.json'), 'utf8'));
const VIGEM = JSON.parse(await readFile(join(here, 'vigembus.json'), 'utf8'));
const isLicense = (f) => f.startsWith('LICENSE-');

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
// `dir` holds exactly `files` (name -> sha256).
async function complete(dir, files) {
	for (const [f, hash] of Object.entries(files)) {
		const p = join(dir, f);
		if (!(await exists(p)) || (await sha256(p)) !== hash) return false;
	}
	return true;
}

// Delete another arch's or an older version's files; the notice is committed there.
async function clearOthers(dir, files) {
	await mkdir(dir, { recursive: true });
	for (const f of await readdir(dir)) {
		if (!isLicense(f) && !(f in files)) await rm(join(dir, f), { force: true });
	}
}

async function copyVigem(arch) {
	const { files } = VIGEM[arch];
	await clearOthers(vigemDir, files);
	for (const f of Object.keys(files)) {
		await copyFile(join(here, '..', 'drivers', 'vigembus', arch, f), join(vigemDir, f));
	}
	if (!(await complete(vigemDir, files))) {
		throw new Error(`ViGEmBus ${arch}: a file in drivers/vigembus is not the signed original`);
	}
	process.stdout.write(`ViGEmBus ${VIGEM.version} ${arch}: copied, sha256 ok\n`);
}

async function fetchUsbip(arch) {
	const { installer, sha256: want, files } = USBIP[arch];
	await clearOthers(usbipDir, files);
	if (await complete(usbipDir, files)) {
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
	if (!(await complete(usbipDir, files))) throw new Error(`usbip-win2 ${arch}: files missing after unpacking`);
}

async function main() {
	if (process.platform !== 'win32') {
		process.stdout.write('fetch-drivers: non-Windows host — skipping.\n');
		return;
	}
	const arch = targetArch();
	// Interception exists for x64 only; the ARM64 package is without it
	// (tauri.windows-arm64.conf.json).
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
	}

	// Virtual Xbox 360 and DualShock 4 on the host (pulsar_core::input::vigem).
	await copyVigem(arch);
	// Virtual wired DualSense on the host (pulsar_core::input::ds5::attach).
	await fetchUsbip(arch);

	process.stdout.write('fetch-drivers: done.\n');
}

main().catch((e) => {
	console.error('fetch-drivers failed:', e.message);
	process.exit(1);
});
