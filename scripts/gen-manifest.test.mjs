import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  archiveName,
  buildManifest,
  pluginName,
  sha256File,
  TARGETS,
} from "./gen-manifest.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));

function fixtureDir(t) {
  const dir = path.join(here, `.tmp-manifest-${process.pid}-${t.name.replace(/\W+/g, "-")}`);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function writeAssets(dir, version) {
  const contents = {};
  for (const target of TARGETS) {
    const name = archiveName(version, target);
    contents[name] = `archive:${target}`;
    writeFileSync(path.join(dir, name), contents[name]);
  }
  const plugin = pluginName(version);
  contents[plugin] = "console.log('railway');\n";
  writeFileSync(path.join(dir, plugin), contents[plugin]);
  return contents;
}

test("archive names follow the contract", () => {
  assert.equal(archiveName("1.2.3", "x86_64-unknown-linux-musl"), "railgate-1.2.3-x86_64-unknown-linux-musl.tar.gz");
  assert.equal(archiveName("1.2.3", "x86_64-pc-windows-msvc"), "railgate-1.2.3-x86_64-pc-windows-msvc.zip");
  assert.equal(pluginName("1.2.3"), "railgate-railway-1.2.3.js");
});

test("buildManifest hashes every asset and builds download URLs", async (t) => {
  const version = "0.7.0-alpha.2";
  const dir = fixtureDir(t);
  const contents = writeAssets(dir, version);

  const { manifest, sums } = await buildManifest({ version, assetsDir: dir });

  assert.equal(manifest.version, version);
  assert.equal(manifest.protocol, 3);
  assert.equal(manifest.min_relay_protocol, 3);
  assert.equal(manifest.image, `ghcr.io/codyde/railgate-relay:${version}`);
  assert.deepEqual(Object.keys(manifest.assets), [...TARGETS, "railway-plugin"]);

  for (const [name, body] of Object.entries(contents)) {
    const digest = createHash("sha256").update(body).digest("hex");
    const entry = Object.entries(manifest.assets).find(([, asset]) => asset.url.endsWith(`/${name}`));
    assert.ok(entry, `manifest asset for ${name}`);
    assert.equal(entry[1].sha256, digest);
    assert.match(entry[1].url, new RegExp(`/releases/download/v${version.replaceAll(".", "\\.")}/${name.replaceAll(".", "\\.")}$`));
  }

  const expectedSums = Object.entries(contents)
    .map(([name, body]) => [name, createHash("sha256").update(body).digest("hex")])
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([name, digest]) => `${digest}  ${name}`);
  assert.deepEqual(sums.trim().split("\n"), expectedSums);
});

test("missing assets fail loudly", async (t) => {
  const version = "1.0.0";
  const dir = fixtureDir(t);
  writeAssets(dir, version);
  rmSync(path.join(dir, archiveName(version, TARGETS[0])));

  await assert.rejects(
    buildManifest({ version, assetsDir: dir }),
    /missing release asset: railgate-1\.0\.0-x86_64-unknown-linux-musl\.tar\.gz/
  );
});

test("sha256File matches node crypto", async (t) => {
  const dir = fixtureDir(t);
  const file = path.join(dir, "x");
  writeFileSync(file, "hello");
  assert.equal(await sha256File(file), createHash("sha256").update("hello").digest("hex"));
});
