// Downloads the pinned 7-Zip build for one target into src-tauri/binaries/.
//   node scripts/fetch-sidecars.mjs [--target <triple>] [--check]
// Nothing is unpacked unless the archive matches the SHA-256 in sidecars.lock.json.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const outDir = join(root, 'src-tauri', 'binaries');
const args = process.argv.slice(2);
const check = args.includes('--check');

function fail(message) {
  console.error(`fetch-sidecars: ${message}`);
  process.exit(1);
}

function hostTarget() {
  // Tauri sets TAURI_ENV_TARGET_TRIPLE for its before-build hooks, including cross builds.
  if (process.env.TAURI_ENV_TARGET_TRIPLE) return process.env.TAURI_ENV_TARGET_TRIPLE;
  const triples = {
    'linux-x64': 'x86_64-unknown-linux-gnu',
    'darwin-x64': 'x86_64-apple-darwin',
    'darwin-arm64': 'aarch64-apple-darwin',
    'win32-x64': 'x86_64-pc-windows-msvc'
  };
  return triples[`${process.platform}-${process.arch}`] ?? `${process.platform}-${process.arch}`;
}

const at = args.indexOf('--target');
const target = at >= 0 ? args[at + 1] : hostTarget();
const lock = JSON.parse(readFileSync(join(root, 'sidecars.lock.json'), 'utf8'))['7zz'];
const pin = lock.targets[target] ?? fail(`no pinned sidecar for target '${target}'`);
const sha256 = data => createHash('sha256').update(data).digest('hex');
// Records what was installed, so --check can detect a changed or damaged file.
const stampPath = join(outDir, `.${target}.json`);

function installed() {
  if (!existsSync(stampPath)) return false;
  const stamp = JSON.parse(readFileSync(stampPath, 'utf8'));
  return stamp.archive === pin.sha256 && Object.values(pin.files).every(name => {
    const path = join(outDir, name);
    return existsSync(path) && sha256(readFileSync(path)) === stamp.files[name];
  });
}

if (installed()) {
  console.log(`fetch-sidecars: 7-Zip ${lock.version} for ${target} is present and intact`);
  process.exit(0);
}
if (check) fail(`sidecar for ${target} is missing or does not match the lock file`);

async function download(url) {
  for (let attempt = 1; ; attempt += 1) {
    try {
      const response = await fetch(url);
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return Buffer.from(await response.arrayBuffer());
    } catch (error) {
      if (attempt === 3) fail(`could not download ${url}: ${error.message}`);
      await new Promise(resolve => setTimeout(resolve, 2000 * attempt));
    }
  }
}

function find(dir, name) {
  for (const item of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, item.name);
    if (item.isDirectory()) {
      const found = find(path, name);
      if (found) return found;
    } else if (item.name === name || item.name === `_${name}`) {
      return path;
    }
  }
  return null;
}

const data = await download(pin.url);
const actual = sha256(data);
if (actual !== pin.sha256) fail(`SHA-256 mismatch for ${pin.url}\n  expected ${pin.sha256}\n  actual   ${actual}`);

const work = mkdtempSync(join(tmpdir(), 'arkhive-sidecar-'));
try {
  const archive = join(work, basename(pin.url));
  const unpacked = join(work, 'out');
  mkdirSync(unpacked);
  writeFileSync(archive, data);
  if (archive.endsWith('.msi')) {
    // An administrative install only unpacks the files; it changes nothing on the machine.
    if (process.platform === 'win32') execFileSync('msiexec', ['/a', `"${archive}"`, '/qn', `TARGETDIR="${unpacked}"`], { stdio: 'inherit', windowsVerbatimArguments: true });
    else execFileSync('7zz', ['x', '-y', `-o${unpacked}`, archive], { stdio: 'ignore' });
  } else {
    execFileSync('tar', ['-xf', archive, '-C', unpacked]);
  }
  mkdirSync(outDir, { recursive: true });
  const files = {};
  for (const [from, to] of Object.entries(pin.files)) {
    const source = find(unpacked, from) ?? fail(`'${from}' is not in ${pin.url}`);
    const destination = join(outDir, to);
    copyFileSync(source, destination);
    chmodSync(destination, 0o755);
    files[to] = sha256(readFileSync(destination));
  }
  writeFileSync(stampPath, JSON.stringify({ archive: pin.sha256, files }, null, 2));
  console.log(`fetch-sidecars: installed 7-Zip ${lock.version} for ${target}`);
} finally {
  rmSync(work, { recursive: true, force: true });
}
