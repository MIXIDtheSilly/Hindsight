#!/usr/bin/env node
// Builds the Hindsight installer for this computer's OS:
//
//   Windows  target/release/bundle/nsis/Hindsight_<version>_x64-setup.exe
//   macOS    target/release/bundle/dmg/Hindsight_<version>_<arch>.dmg
//   Linux    target/release/bundle/appimage/Hindsight_<version>_<arch>.AppImage
//
// It builds the daemon and the VS Code extension, puts them where the Tauri bundler picks
// them up (apps/desktop/src-tauri/binaries, git-ignored), then bundles the desktop app with
// them (tauri.installer.conf.json). Run it from anywhere:
//
//   node scripts/build-installer.mjs                 # the default bundle for this OS
//   node scripts/build-installer.mjs --bundles msi   # anything else is passed to `tauri build`
//   node scripts/build-installer.mjs --server http://localhost:8080   # sign in somewhere else
//
// With TAURI_SIGNING_PRIVATE_KEY set (release builds in CI), it also makes the signed files the
// app updates itself from (src/updates.rs): the installer's .sig on Windows and Linux, and
// Hindsight_<version>_<arch>.app.tar.gz with its .sig on macOS. Without it, no update files.
//
// The daemon in the installer signs people in at the hosted server (SERVER below), so the
// installer works on anyone's computer; a plain `cargo build` keeps using a local one.
//
// Needs Rust, Node 20+ and, on Linux, Tauri's system libraries (see .github/workflows/ci.yml).

import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

// Windows: a lowercase drive letter (`c:\`, as the VS Code terminal gives it) makes Node load
// SvelteKit twice, and two builds then overwrite each other's output: the page expects one
// build's scripts and gets the other's, and the dashboard stays white. Always use `C:\`.
const root = join(dirname(fileURLToPath(import.meta.url)), '..').replace(/^[a-z](?=:)/, (d) =>
  d.toUpperCase()
);
const desktop = join(root, 'apps', 'desktop');
const vscode = join(root, 'adapters', 'vscode');
const binaries = join(desktop, 'src-tauri', 'binaries');
const windows = process.platform === 'win32';
const exe = windows ? '.exe' : '';

/** The hosted server new sign-ins go to; `--server <url>` picks another. */
const SERVER = 'https://hindsight.hackclub.com';

/** The version used to package the extension before; `npx` fetches it once. */
const VSCE = '@vscode/vsce@3.2.1';

// Linux: an AppImage runs on any distribution. It mounts at a new temporary path each time,
// so the app runs a copy of its daemon from the data directory (supervisor.rs), keeping the
// tool hooks valid. `--bundles deb` or `--bundles rpm` still build a package.
const defaultBundles = { win32: 'nsis', darwin: 'app,dmg', linux: 'appimage' }[process.platform];

function quote(arg) {
  return /[\s"]/.test(arg) ? `"${arg.replace(/"/g, '\\"')}"` : arg;
}

/** Run a command, inheriting the terminal; stop on failure. `npm` and `npx` are `.cmd`
 *  scripts on Windows, which only start through a shell. */
function run(cmd, args, cwd = root, capture = false) {
  const line = [cmd, ...args].map(quote).join(' ');
  if (!capture) console.log(`\n> ${line}  (in ${cwd})`);
  const r = spawnSync(line, {
    cwd,
    shell: true,
    stdio: capture ? ['ignore', 'pipe', 'inherit'] : 'inherit',
    encoding: 'utf8'
  });
  if (r.status !== 0) {
    console.error(`\n${line} failed (exit ${r.status ?? r.signal})`);
    process.exit(1);
  }
  return r.stdout;
}

const host = /^host: (.+)$/m.exec(run('rustc', ['-vV'], root, true))?.[1]?.trim();
if (!host) {
  console.error('could not read the target triple from `rustc -vV`');
  process.exit(1);
}
mkdirSync(binaries, { recursive: true });

// `--server <url>` is ours; everything else goes to `tauri build`.
const args = process.argv.slice(2);
const at = args.indexOf('--server');
const server = (at >= 0 ? args.splice(at, 2)[1] : SERVER)?.replace(/\/+$/, '');
if (!server || !/^https?:\/\//.test(server)) {
  console.error('--server needs a URL, like https://hindsight.example.com');
  process.exit(1);
}

// 1. The daemon, named the way Tauri's `externalBin` expects: hindsight-daemon-<triple>. It
// reads the server at compile time (`config.rs`), and cargo rebuilds when that changes.
process.env.HINDSIGHT_DEFAULT_SERVER_URL = server;
console.log(`\nNew sign-ins go to ${server}`);
run('cargo', ['build', '-p', 'hindsight-daemon', '--release', '--locked']);
copyFileSync(
  join(root, 'target', 'release', `hindsight-daemon${exe}`),
  join(binaries, `hindsight-daemon-${host}${exe}`)
);

// 2. The VS Code extension, installed into VS Code and Cursor by `hindsight-daemon connect`.
run('npm', ['ci'], vscode);
run('npm', ['run', 'compile'], vscode);
run(
  'npx',
  ['--yes', VSCE, 'package', '--skip-license', '--out', join('..', '..', 'apps', 'desktop', 'src-tauri', 'binaries', 'hindsight-vscode.vsix')],
  vscode
);

// 3. The app and its installer. `tauri build` builds the frontend itself.
if (!existsSync(join(desktop, 'node_modules'))) run('npm', ['ci'], desktop);
const extra = args;
const bundles = extra.includes('--bundles') || extra.includes('-b') ? [] : ['--bundles', defaultBundles];
const configs = ['--config', join('src-tauri', 'tauri.installer.conf.json')];
const signed = Boolean(process.env.TAURI_SIGNING_PRIVATE_KEY);
if (signed) {
  const updater = join(binaries, 'updater.conf.json');
  writeFileSync(updater, JSON.stringify({ bundle: { createUpdaterArtifacts: true } }));
  configs.push('--config', updater);
  console.log('\nSigning the update files (TAURI_SIGNING_PRIVATE_KEY is set)');
}
run('npx', ['tauri', 'build', ...configs, ...bundles, ...extra], desktop);

// macOS names its update Hindsight.app.tar.gz on both processors; name it like the .dmg, so
// the Apple Silicon and Intel ones can sit side by side in a release.
const macos = join(root, 'target', 'release', 'bundle', 'macos');
if (signed && existsSync(join(macos, 'Hindsight.app.tar.gz'))) {
  const { version } = JSON.parse(readFileSync(join(desktop, 'src-tauri', 'tauri.conf.json'), 'utf8'));
  const arch = { arm64: 'aarch64', x64: 'x64' }[process.arch] ?? process.arch;
  for (const ext of ['', '.sig']) {
    renameSync(join(macos, `Hindsight.app.tar.gz${ext}`), join(macos, `Hindsight_${version}_${arch}.app.tar.gz${ext}`));
  }
}

// The page and its scripts must come from the same frontend build (see `root` above), or
// the installed app shows a blank window.
const page = readFileSync(join(desktop, 'build', 'index.html'), 'utf8');
const pageId = /__sveltekit_[a-z0-9]+/.exec(page)?.[0];
const chunks = join(desktop, 'build', '_app', 'immutable', 'chunks');
const scriptIds = new Set(
  readdirSync(chunks).flatMap((f) => readFileSync(join(chunks, f), 'utf8').match(/__sveltekit_[a-z0-9]+/g) ?? [])
);
if (!pageId || scriptIds.size !== 1 || !scriptIds.has(pageId)) {
  console.error(
    `\nThe dashboard build is inconsistent (page ${pageId}, scripts ${[...scriptIds].join(', ')}): ` +
      'the installed app would show a blank window. Run this script again from a path that ' +
      'starts with an uppercase drive letter.'
  );
  process.exit(1);
}

console.log(`\nDone. The installer is in ${join(root, 'target', 'release', 'bundle')}`);
