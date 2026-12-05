#!/usr/bin/env node
// Generate the release manifest and SHA256SUMS for a railgate release.
//
//   node scripts/gen-manifest.mjs <version> <assets-dir> [options]
//
// <assets-dir> must contain the five per-target archives and the Railway
// plugin bundle:
//
//   railgate-<version>-<target>.tar.gz   (or .zip for x86_64-pc-windows-msvc)
//   railgate-railway-<version>.js
//
// Writes <assets-dir>/manifest.json and <assets-dir>/SHA256SUMS. See
// docs/v2/UPGRADES.md for the manifest contract.

import { createHash } from "node:crypto";
import { createReadStream, existsSync, statSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const TARGETS = [
  "x86_64-unknown-linux-musl",
  "aarch64-unknown-linux-musl",
  "x86_64-apple-darwin",
  "aarch64-apple-darwin",
  "x86_64-pc-windows-msvc",
];

export const DEFAULT_BASE_URL = "https://github.com/codyde/railgate/releases/download";

export function archiveName(version, target) {
  const extension = target.includes("windows") ? "zip" : "tar.gz";
  return `railgate-${version}-${target}.${extension}`;
}

export function pluginName(version) {
  return `railgate-railway-${version}.js`;
}

export function sha256File(file) {
  return new Promise((resolve, reject) => {
    const hash = createHash("sha256");
    const stream = createReadStream(file);
    stream.on("error", reject);
    stream.on("data", (chunk) => hash.update(chunk));
    stream.on("end", () => resolve(hash.digest("hex")));
  });
}

export async function buildManifest({
  version,
  assetsDir,
  baseUrl = `${DEFAULT_BASE_URL}/v${version}`,
  protocol = 3,
  minRelayProtocol = 3,
}) {
  const names = TARGETS.map((target) => [target, archiveName(version, target)]);
  names.push(["railway-plugin", pluginName(version)]);

  const assets = {};
  const checksums = [];
  for (const [key, name] of names) {
    const file = path.join(assetsDir, name);
    if (!existsSync(file) || !statSync(file).isFile()) {
      throw new Error(`missing release asset: ${name}`);
    }
    const sha256 = await sha256File(file);
    assets[key] = { url: `${baseUrl}/${name}`, sha256 };
    checksums.push([name, sha256]);
  }

  checksums.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  const sums = checksums.map(([name, sha256]) => `${sha256}  ${name}`).join("\n") + "\n";

  return {
    manifest: {
      version,
      protocol,
      min_relay_protocol: minRelayProtocol,
      image: `ghcr.io/codyde/railgate-relay:${version}`,
      assets,
    },
    sums,
  };
}

function parseArgs(argv) {
  const positional = [];
  const options = { protocol: 3, minRelayProtocol: 3, out: undefined, baseUrl: undefined };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    const take = (name) => {
      const value = argv[index + 1];
      if (value === undefined) throw new Error(`${name} requires a value`);
      index += 1;
      return value;
    };
    if (arg === "--base-url") options.baseUrl = take(arg);
    else if (arg === "--out") options.out = take(arg);
    else if (arg === "--protocol") options.protocol = Number.parseInt(take(arg), 10);
    else if (arg === "--min-relay-protocol") options.minRelayProtocol = Number.parseInt(take(arg), 10);
    else if (arg.startsWith("-")) throw new Error(`unknown option: ${arg}`);
    else positional.push(arg);
  }
  return { positional, options };
}

async function main() {
  const { positional, options } = parseArgs(process.argv.slice(2));
  const [version, assetsDir] = positional;
  if (!version || !assetsDir) {
    console.error(
      "usage: node scripts/gen-manifest.mjs <version> <assets-dir> " +
        "[--base-url URL] [--out FILE] [--protocol N] [--min-relay-protocol N]"
    );
    process.exit(2);
  }
  if (!/^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$/.test(version)) {
    console.error(`invalid version: ${version}`);
    process.exit(2);
  }

  const { manifest, sums } = await buildManifest({
    version,
    assetsDir,
    baseUrl: options.baseUrl,
    protocol: options.protocol,
    minRelayProtocol: options.minRelayProtocol,
  });

  const out = options.out ?? path.join(assetsDir, "manifest.json");
  writeFileSync(out, `${JSON.stringify(manifest, null, 2)}\n`);
  writeFileSync(path.join(assetsDir, "SHA256SUMS"), sums);
  console.log(`wrote ${out}`);
  console.log(`wrote ${path.join(assetsDir, "SHA256SUMS")}`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main().catch((error) => {
    console.error(`gen-manifest: ${error.message}`);
    process.exit(1);
  });
}
