import { build } from "esbuild";
import { chmodSync, readFileSync } from "fs";
import { fileURLToPath } from "url";

const root = fileURLToPath(new URL(".", import.meta.url));
const pkg = JSON.parse(
  readFileSync(new URL("./package.json", import.meta.url), "utf8")
);

await build({
  entryPoints: [root + "src/main.ts"],
  bundle: true,
  platform: "node",
  format: "cjs",
  target: "node20",
  outfile: root + "dist/railgate-railway",
  define: {
    __RAILGATE_PLUGIN_VERSION__: JSON.stringify(pkg.version),
  },
});

chmodSync(root + "dist/railgate-railway", 0o755);
