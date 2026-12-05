#!/usr/bin/env node
// Build and stage the railgate v2 npm packages.
//
//   node packaging/npm/build.mjs <version> <artifacts-dir> [platform-dir]
//
// With no platform argument all five platform packages are staged. Pass one
// platform directory (e.g. linux-x64) for a local single-platform test.
//
// <artifacts-dir> must contain one directory per Rust target:
//
//   x86_64-unknown-linux-musl/railgate
//   aarch64-unknown-linux-musl/railgate
//   x86_64-apple-darwin/railgate
//   aarch64-apple-darwin/railgate
//   x86_64-pc-windows-msvc/railgate.exe
//
// Tarballs are written to <artifacts-dir>/npm/*.tgz. The staging tree lives in
// <artifacts-dir>/npm/stage and is safe to delete.

import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const templateRoot = fileURLToPath(new URL(".", import.meta.url));
const repoRoot = path.resolve(templateRoot, "../..");

const [version, artifactsArg, platformFilter] = process.argv.slice(2);
if (!version || !artifactsArg) {
  console.error("usage: node packaging/npm/build.mjs <version> <artifacts-dir>");
  process.exit(2);
}
if (!/^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$/.test(version)) {
  console.error(`invalid version: ${version}`);
  process.exit(2);
}

const artifactsDir = path.resolve(artifactsArg);
const outDir = path.join(artifactsDir, "npm");
const stageDir = path.join(outDir, "stage");

const PLATFORMS = [
  { dir: "linux-x64", rustTarget: "x86_64-unknown-linux-musl", binary: "railgate" },
  { dir: "linux-arm64", rustTarget: "aarch64-unknown-linux-musl", binary: "railgate" },
  { dir: "darwin-x64", rustTarget: "x86_64-apple-darwin", binary: "railgate" },
  { dir: "darwin-arm64", rustTarget: "aarch64-apple-darwin", binary: "railgate" },
  { dir: "win32-x64", rustTarget: "x86_64-pc-windows-msvc", binary: "railgate.exe" },
];

function mustReadJson(file) {
  return JSON.parse(readFileSync(file, "utf8"));
}

function writeJson(file, value) {
  writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function ensureExecutable(file) {
  if (file.endsWith(".exe")) return;
  chmodSync(file, 0o755);
}

rmSync(outDir, { recursive: true, force: true });
mkdirSync(path.join(outDir, "stage"), { recursive: true });

// --- wrapper package -------------------------------------------------------
const wrapperDir = path.join(stageDir, "railgate");
mkdirSync(path.join(wrapperDir, "bin"), { recursive: true });
copyFileSync(path.join(templateRoot, "bin/railgate.js"), path.join(wrapperDir, "bin/railgate.js"));
chmodSync(path.join(wrapperDir, "bin/railgate.js"), 0o755);

const wrapperPkg = mustReadJson(path.join(templateRoot, "package.json"));
wrapperPkg.version = version;
for (const name of Object.keys(wrapperPkg.optionalDependencies ?? {})) {
  wrapperPkg.optionalDependencies[name] = version;
}
writeJson(path.join(wrapperDir, "package.json"), wrapperPkg);

// Copy the README if present; npm includes it automatically.
const wrapperReadme = path.join(templateRoot, "README.md");
if (existsSync(wrapperReadme)) {
  copyFileSync(wrapperReadme, path.join(wrapperDir, "README.md"));
}
const license = path.join(repoRoot, "LICENSE");
if (existsSync(license)) {
  copyFileSync(license, path.join(wrapperDir, "LICENSE"));
}

// Bundle the Railway plugin at <wrapper>/plugins/railgate-railway so the
// launcher can set RAILGATE_PLUGIN_DIR for `railgate setup`.
const pluginSource = path.join(repoRoot, "plugins/railway/dist/railgate-railway");
const pluginDestDir = path.join(wrapperDir, "plugins");
const pluginDest = path.join(pluginDestDir, "railgate-railway");
if (!existsSync(pluginSource)) {
  console.error(
    `missing ${path.relative(repoRoot, pluginSource)}; run ` +
      `\`npm run build --workspace=@railgate/railway\` first.`
  );
  process.exit(1);
}
mkdirSync(pluginDestDir, { recursive: true });
// The wrapper package is ESM ("type": "module"), but the Railway plugin bundle
// is CommonJS. A nested package.json keeps Node from treating the extensionless
// plugin as ESM (`require is not defined`).
writeJson(path.join(pluginDestDir, "package.json"), { type: "commonjs" });
let pluginBundle = readFileSync(pluginSource, "utf8");
if (!pluginBundle.startsWith("#!")) {
  pluginBundle = `#!/usr/bin/env node\n${pluginBundle}`;
}
writeFileSync(pluginDest, pluginBundle);
chmodSync(pluginDest, 0o755);

// --- platform packages -----------------------------------------------------
const selectedPlatforms = platformFilter
  ? PLATFORMS.filter((platform) => platform.dir === platformFilter)
  : PLATFORMS;
if (selectedPlatforms.length === 0) {
  console.error(
    `unknown platform directory: ${platformFilter}. Expected one of: ${PLATFORMS.map(
      (platform) => platform.dir
    ).join(", ")}`
  );
  process.exit(2);
}

for (const platform of selectedPlatforms) {
  const platformTemplate = path.join(templateRoot, "platforms", platform.dir);
  const platformPkg = mustReadJson(path.join(platformTemplate, "package.json"));
  platformPkg.version = version;

  const platformStage = path.join(stageDir, platform.dir);
  mkdirSync(path.join(platformStage, "bin"), { recursive: true });
  writeJson(path.join(platformStage, "package.json"), platformPkg);
  if (existsSync(license)) {
    copyFileSync(license, path.join(platformStage, "LICENSE"));
  }

  const sourceBinary = path.join(artifactsDir, platform.rustTarget, platform.binary);
  if (!existsSync(sourceBinary)) {
    console.error(`missing binary: ${sourceBinary}`);
    process.exit(1);
  }
  const destBinary = path.join(platformStage, "bin", platform.binary);
  copyFileSync(sourceBinary, destBinary);
  ensureExecutable(destBinary);
  console.log(
    `staged ${platformPkg.name}@${version} <- ${path.relative(artifactsDir, sourceBinary)}`
  );
}

// --- npm pack --------------------------------------------------------------
const packages = [
  ...selectedPlatforms.map((platform) => path.join(stageDir, platform.dir)),
  wrapperDir,
];

for (const packageDir of packages) {
  const result = spawnSync(
    process.platform === "win32" ? "npm.cmd" : "npm",
    ["pack", "--pack-destination", outDir, "--json"],
    { cwd: packageDir, encoding: "utf8" }
  );
  if (result.status !== 0) {
    console.error(result.stderr || result.stdout);
    process.exit(result.status ?? 1);
  }
}

const tarballs = readdirSync(outDir)
  .filter((name) => name.endsWith(".tgz"))
  .sort();
for (const name of tarballs) {
  const size = statSync(path.join(outDir, name)).size;
  console.log(`${name}  ${(size / 1024 / 1024).toFixed(1)} MiB`);
}
console.log(`\n${tarballs.length} tarballs written to ${outDir}`);
