import { build } from "esbuild";
import { mkdir, copyFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const dist = path.join(root, "dist");
await mkdir(dist, { recursive: true });

const common = {
  entryPoints: [path.join(root, "src/index.mjs")],
  bundle: true,
  platform: "node",
  target: "node18",
  logLevel: "info",
};

await build({
  ...common,
  format: "esm",
  outfile: path.join(dist, "index.mjs"),
});

await build({
  ...common,
  format: "cjs",
  outfile: path.join(dist, "index.cjs"),
});

await copyFile(path.join(root, "src/index.d.ts"), path.join(dist, "index.d.ts"));
