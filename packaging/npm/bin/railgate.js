#!/usr/bin/env node
// railgate v2 npm launcher.
//
// Resolves the platform-specific package from optionalDependencies and execs
// the native binary with inherited stdio, forwarding the exit code and
// termination signals. If a Railway plugin bundle ships inside this package,
// point the plugin host at it when the user has not configured a directory.

import { spawn } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);

const PLATFORM_PACKAGES = {
  "linux-x64": "@railgate/cli-linux-x64",
  "linux-arm64": "@railgate/cli-linux-arm64",
  "darwin-x64": "@railgate/cli-darwin-x64",
  "darwin-arm64": "@railgate/cli-darwin-arm64",
  "win32-x64": "@railgate/cli-win32-x64",
};

function fail(message) {
  process.stderr.write(`railgate: ${message}\n`);
  process.exit(1);
}

const platformKey = `${process.platform}-${process.arch}`;
const packageName = PLATFORM_PACKAGES[platformKey];

if (!packageName) {
  fail(
    `unsupported platform ${platformKey}. Supported: ${Object.keys(
      PLATFORM_PACKAGES
    ).join(", ")}.`
  );
}

const binaryName = process.platform === "win32" ? "railgate.exe" : "railgate";

let binaryPath;
try {
  const packageJsonPath = require.resolve(`${packageName}/package.json`);
  binaryPath = path.join(path.dirname(packageJsonPath), "bin", binaryName);
} catch {
  fail(
    `missing optional dependency ${packageName}. ` +
      `Reinstall with optional dependencies enabled (for example, ` +
      `\`npm install railgate\` without --omit=optional).`
  );
}

if (!existsSync(binaryPath) || !statSync(binaryPath).isFile()) {
  fail(`binary not found at ${binaryPath}; the ${packageName} install is incomplete.`);
}

// The package bundles the Railway hosting plugin so `railgate setup` works
// without a global plugin install. Respect an explicit user setting.
const packageRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const bundledPluginDir = path.join(packageRoot, "plugins");
if (
  !process.env.RAILGATE_PLUGIN_DIR &&
  existsSync(path.join(bundledPluginDir, "railgate-railway"))
) {
  process.env.RAILGATE_PLUGIN_DIR = bundledPluginDir;
}

const child = spawn(binaryPath, process.argv.slice(2), {
  stdio: "inherit",
  env: process.env,
  windowsHide: false,
});

child.on("error", (error) => {
  fail(`failed to execute ${binaryPath}: ${error.message}`);
});

for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(signal, () => {
    if (child.exitCode === null && !child.killed) {
      child.kill(signal);
    }
  });
}

child.on("exit", (code, signal) => {
  if (signal) {
    // Match the child's fate (and its 128+n style shell status).
    process.removeAllListeners(signal);
    process.kill(process.pid, signal);
    return;
  }
  process.exit(code ?? 1);
});
