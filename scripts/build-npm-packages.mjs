#!/usr/bin/env node
// Single-package npm distribution for the native slopgate engine.
//
// One package `slopgate` ships every platform's prebuilt Rust binary under
// vendor/<platform>-<arch>/. npm delivers them all; bin/slopgate picks the one
// matching the host at runtime. No per-platform packages, no optionalDependencies.
//
// Because each binary is built natively (no cross-compilation), CI builds the
// five targets on five runners, each staging its binary and recording its sha256;
// a final job collects them all into vendor/, verifies them and publishes the
// single package.
//
// Usage (driven by .github/workflows/release.yml, also runnable locally):
//   node scripts/build-npm-packages.mjs --stage <key>
//       Copy target/<triple>/release/<bin> -> vendor/<key>/<bin> for one host.
//       Run on the matching native runner after `cargo build --release --target`.
//   node scripts/build-npm-packages.mjs --sha256 <key>
//       Print the sha256 of the binary staged for one host.
//   node scripts/build-npm-packages.mjs --verify
//       Require vendor/ to hold exactly the binaries of all hosts, each with the
//       sha256 that the JSON object in $EXPECTED_SHA256 gives for its key.
//   node scripts/build-npm-packages.mjs --set-version <x.y.z>
//       Rewrite root package.json version (called once before publish).
//   node scripts/build-npm-packages.mjs --list-matrix
//       Print the GitHub Actions build matrix (JSON).
//
// No third-party deps; node >=18.

import { createHash } from 'node:crypto';
import { mkdirSync, copyFileSync, writeFileSync, readFileSync, readdirSync, lstatSync, existsSync, chmodSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join, sep } from 'node:path';
import { spawnSync } from 'node:child_process';

const REPO = join(dirname(fileURLToPath(import.meta.url)), '..');

// One entry per supported host. `key` = vendor dir = node `<platform>-<arch>`
// (matches bin/slopgate's lookup). `target` = Rust triple; `runner` = native
// GitHub runner (no cross-compilation — each binary built on its own OS/arch).
const PLATFORMS = [
  { key: 'linux-x64',    target: 'x86_64-unknown-linux-gnu',  exe: false, runner: 'ubuntu-latest' },
  { key: 'linux-arm64',  target: 'aarch64-unknown-linux-gnu', exe: false, runner: 'ubuntu-24.04-arm' },
  { key: 'darwin-x64',   target: 'x86_64-apple-darwin',       exe: false, runner: 'macos-15-intel' },
  { key: 'darwin-arm64', target: 'aarch64-apple-darwin',      exe: false, runner: 'macos-15' },
  { key: 'win32-x64',    target: 'x86_64-pc-windows-msvc',    exe: true,  runner: 'windows-latest' },
];

const binName = (p) => (p.exe ? 'slopgate-rs.exe' : 'slopgate-rs');

function arg(name) {
  const i = process.argv.indexOf(name);
  return i !== -1 ? process.argv[i + 1] : undefined;
}

// Copy one freshly-built target binary into vendor/<key>/.
function stage(key) {
  const p = PLATFORMS.find((x) => x.key === key);
  if (!p) {
    console.error(`error: unknown platform "${key}". known: ${PLATFORMS.map((x) => x.key).join(', ')}`);
    process.exit(1);
  }
  const bin = binName(p);
  const src = join(REPO, 'target', p.target, 'release', bin);
  if (!existsSync(src)) {
    console.error(`error: binary not found: ${src}\n  build first: cargo build --release --target ${p.target} -p slopgate-rs`);
    process.exit(1);
  }
  const outDir = join(REPO, 'vendor', p.key);
  mkdirSync(outDir, { recursive: true });
  const dest = join(outDir, bin);
  copyFileSync(src, dest);
  if (!p.exe) chmodSync(dest, 0o755);
  console.log(`staged vendor/${p.key}/${bin}`);
}

function smoke(key) {
  const p = PLATFORMS.find((x) => x.key === key);
  if (!p) {
    console.error(`error: unknown platform "${key}". known: ${PLATFORMS.map((x) => x.key).join(', ')}`);
    process.exit(1);
  }
  const bin = join(REPO, 'vendor', p.key, binName(p));
  if (!existsSync(bin)) {
    console.error(`error: staged binary not found: ${bin}`);
    process.exit(1);
  }
  const result = spawnSync(bin, ['--version'], { stdio: 'inherit' });
  if (result.error) {
    console.error(`error: staged binary failed to execute: ${result.error.message}`);
    process.exit(1);
  }
  process.exit(result.status ?? 1);
}

const sha256 = (file) => createHash('sha256').update(readFileSync(file)).digest('hex');

function printSha256(key) {
  const p = PLATFORMS.find((x) => x.key === key);
  if (!p) {
    console.error(`error: unknown platform "${key}". known: ${PLATFORMS.map((x) => x.key).join(', ')}`);
    process.exit(1);
  }
  console.log(sha256(join(REPO, 'vendor', p.key, binName(p))));
}

function verify() {
  const expected = JSON.parse(process.env.EXPECTED_SHA256 || '{}');
  const vendor = join(REPO, 'vendor');
  const wanted = PLATFORMS.map((p) => `${p.key}/${binName(p)}`);
  const found = existsSync(vendor)
    ? readdirSync(vendor, { recursive: true })
      .filter((path) => !lstatSync(join(vendor, path)).isDirectory())
      .map((path) => path.split(sep).join('/'))
    : [];
  const problems = [
    ...wanted.filter((path) => !found.includes(path)).map((path) => `missing: vendor/${path}`),
    ...found.filter((path) => !wanted.includes(path)).map((path) => `unexpected: vendor/${path}`),
  ];
  for (const p of PLATFORMS) {
    const path = `${p.key}/${binName(p)}`;
    if (!found.includes(path)) continue;
    const file = join(vendor, path);
    const actual = lstatSync(file).isFile() ? sha256(file) : 'not a regular file';
    if (actual === expected[p.key]) console.log(`verified vendor/${path} ${actual}`);
    else problems.push(`checksum mismatch: vendor/${path} is ${actual}, build recorded ${expected[p.key] || 'nothing'}`);
  }
  if (problems.length) {
    for (const problem of problems) console.error(`error: ${problem}`);
    process.exit(1);
  }
}

function setVersion(version) {
  if (!version || !/^\d+\.\d+\.\d+/.test(version)) {
    console.error('error: --set-version <x.y.z> required');
    process.exit(1);
  }
  const file = join(REPO, 'package.json');
  const json = JSON.parse(readFileSync(file, 'utf8'));
  json.version = version;
  writeFileSync(file, JSON.stringify(json, null, 2) + '\n');
  console.log(`set root package.json version -> ${version}`);
}

const cmd = process.argv[2];
if (cmd === '--stage') {
  stage(arg('--stage'));
} else if (cmd === '--set-version') {
  setVersion(arg('--set-version'));
} else if (cmd === '--list-matrix') {
  console.log(JSON.stringify({ include: PLATFORMS }));
} else if (cmd === '--smoke') {
  smoke(arg('--smoke'));
} else if (cmd === '--sha256') {
  printSha256(arg('--sha256'));
} else if (cmd === '--verify') {
  verify();
} else {
  console.error('usage: build-npm-packages.mjs (--stage <key> | --smoke <key> | --sha256 <key> | --verify | --set-version <x.y.z> | --list-matrix)');
  process.exit(1);
}
