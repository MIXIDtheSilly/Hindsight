// Writes the winget manifests for one release of the Windows installer, for a pull request to
// microsoft/winget-pkgs (see RELEASING.md).
//
//   node scripts/winget-manifests.mjs <tag> <installer.exe> [out-dir]
//
// The installer must be the one attached to the GitHub Release of <tag>: winget downloads it
// from the release and checks it against the SHA-256 written here.

import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, join } from 'node:path';

const [tag, installer, outRoot = join('target', 'winget')] = process.argv.slice(2);
if (!tag || !installer) {
  console.error('usage: node scripts/winget-manifests.mjs <tag> <installer.exe> [out-dir]');
  process.exit(2);
}

const REPO = 'https://github.com/MIXIDtheSilly/Hindsight';
const ID = 'mixid_mbb.Hindsight';
const MANIFEST_VERSION = '1.6.0';
const version = tag.replace(/^v/, '');
const sha256 = createHash('sha256').update(readFileSync(installer)).digest('hex').toUpperCase();
const url = `${REPO}/releases/download/${tag}/${encodeURIComponent(basename(installer))}`;
const today = new Date().toISOString().slice(0, 10);

const head = (type) =>
  `# yaml-language-server: $schema=https://aka.ms/winget-manifest.${type}.${MANIFEST_VERSION}.schema.json\n` +
  `PackageIdentifier: ${ID}\nPackageVersion: ${version}\n`;
const foot = (type) => `ManifestType: ${type}\nManifestVersion: ${MANIFEST_VERSION}\n`;

const files = {
  [`${ID}.yaml`]: head('version') + 'DefaultLocale: en-US\n' + foot('version'),

  // Tauri's NSIS installer: per user, `/S` for silent, and it registers itself under
  // Uninstall\Hindsight (the product name), which winget uses to see it's installed.
  [`${ID}.installer.yaml`]:
    head('installer') +
    `InstallerType: nullsoft
Scope: user
InstallModes:
- interactive
- silent
UpgradeBehavior: install
ProductCode: Hindsight
ReleaseDate: ${today}
Installers:
- Architecture: x64
  InstallerUrl: ${url}
  InstallerSha256: ${sha256}
` +
    foot('installer'),

  [`${ID}.locale.en-US.yaml`]:
    head('defaultLocale') +
    `PackageLocale: en-US
Publisher: mixid_mbb
PublisherUrl: https://github.com/MIXIDtheSilly
PublisherSupportUrl: ${REPO}/issues
Author: mixid_mbb
PackageName: Hindsight
PackageUrl: https://hindsight.hackclub.com
License: AGPL-3.0-only
LicenseUrl: ${REPO}/blob/main/LICENSE
Copyright: © 2026 mixid_mbb
ShortDescription: Attention-based time tracker for hand coding and AI-assisted work
Description: An open-source time tracker that counts both hand coding and AI-assisted work, and only while you are paying attention. Byte, a small desktop cat, now and then asks one short question about what your agent is doing; answering keeps the clock running.
Moniker: hindsight
Tags:
- time-tracker
- time-tracking
- productivity
- coding
- ai
ReleaseNotesUrl: ${REPO}/releases/tag/${tag}
` +
    foot('defaultLocale'),
};

// winget-pkgs keeps each version at manifests/<first letter>/<Publisher>/<Package>/<version>/.
const dir = join(outRoot, 'manifests', ID[0].toLowerCase(), ...ID.split('.'), version);
mkdirSync(dir, { recursive: true });
for (const [name, text] of Object.entries(files)) writeFileSync(join(dir, name), text);
console.log(`winget manifests for ${ID} ${version} in ${dir}`);
