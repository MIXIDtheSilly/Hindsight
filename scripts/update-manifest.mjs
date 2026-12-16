#!/usr/bin/env node
// Writes latest.json, which every installed app reads to update itself (src-tauri/src/updates.rs,
// `plugins.updater` in tauri.conf.json), for one release:
//
//   node scripts/update-manifest.mjs <tag> <dir>
//
// <dir> holds the release's files as release-names.mjs names them, each update with the .sig
// made next to it. latest.json carries the signatures, so the .sig files needn't go up. latest.json is written into <dir>, to go up with the rest. The apps read it
// from the newest published release, so a draft reaches nobody until it's published.

import { existsSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const [tag, dir] = process.argv.slice(2);
if (!tag || !dir) {
  console.error('usage: node scripts/update-manifest.mjs <tag> <dir>');
  process.exit(2);
}

const REPO = 'https://github.com/hackclub/Hindsight';

/** The updater's name for each platform, by the end of the file it installs from. */
const PLATFORMS = [
  [/-Windows-Setup\.exe$/, 'windows-x86_64'],
  [/-Windows-ARM64-Setup\.exe$/, 'windows-aarch64'],
  [/-macOS-Apple-Silicon-update\.tar\.gz$/, 'darwin-aarch64'],
  [/-macOS-Intel-update\.tar\.gz$/, 'darwin-x86_64'],
  [/-Linux-x64\.AppImage$/, 'linux-x86_64'],
  [/-Linux-ARM64\.AppImage$/, 'linux-aarch64']
];

const platforms = {};
for (const file of readdirSync(dir).sort()) {
  const platform = PLATFORMS.find(([end]) => end.test(file))?.[1];
  if (!platform) continue;
  const sig = join(dir, `${file}.sig`);
  if (!existsSync(sig)) {
    console.error(`${file} has no ${file}.sig: was TAURI_SIGNING_PRIVATE_KEY set for its build?`);
    process.exit(1);
  }
  if (platforms[platform]) {
    console.error(`two updates for ${platform}: ${platforms[platform].file} and ${file}`);
    process.exit(1);
  }
  platforms[platform] = {
    file,
    signature: readFileSync(sig, 'utf8').trim(),
    url: `${REPO}/releases/download/${tag}/${encodeURIComponent(file)}`
  };
}

if (Object.keys(platforms).length === 0) {
  console.error(`no updates in ${dir}`);
  process.exit(1);
}

const version = tag.replace(/^v/, '');
const manifest = {
  version,
  notes: `Hindsight ${version}`,
  pub_date: new Date().toISOString(),
  platforms: Object.fromEntries(
    Object.entries(platforms).map(([p, { signature, url }]) => [p, { signature, url }])
  )
};
writeFileSync(join(dir, 'latest.json'), JSON.stringify(manifest, null, 2) + '\n');
for (const [p, { file }] of Object.entries(platforms)) console.log(`${p.padEnd(16)} ${file}`);
