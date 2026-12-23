// Points the updater at the channel of the branch that is built (build-only edit, not committed).
import { readFileSync, writeFileSync } from 'node:fs';

const file = 'src-tauri/tauri.conf.json';
const conf = JSON.parse(readFileSync(file, 'utf8'));
const channel =
	process.env.GITHUB_REF_NAME === 'dev'
		? 'updater-dev/latest-dev.json'
		: 'updater-latest/latest.json';
conf.plugins.updater.endpoints = [
	`https://github.com/${process.env.GITHUB_REPOSITORY}/releases/download/${channel}`
];
writeFileSync(file, JSON.stringify(conf, null, 2));
console.log('endpoint ->', conf.plugins.updater.endpoints[0]);
