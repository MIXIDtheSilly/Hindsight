// Blume draws the logo on its generated link-preview cards at a fixed 32px, which leaves Byte
// a speck in the corner, and it has no setting for it. Bump the constant in node_modules before
// each build. Fails loudly if a Blume update moves the line, so it can't silently stop applying.
import { readFileSync, rmSync, writeFileSync } from "node:fs";

const HEIGHT = 64;
const file = new URL("./node_modules/blume/src/og/card.ts", import.meta.url);
const source = readFileSync(file, "utf8");
const line = /const MARK_HEIGHT = \d+;/u;

if (!line.test(source)) {
  console.error("patch-og: MARK_HEIGHT not found in blume/src/og/card.ts; update patch-og.mjs");
  process.exit(1);
}
const patched = source.replace(line, `const MARK_HEIGHT = ${HEIGHT};`);
if (patched !== source) {
  writeFileSync(file, patched);
  // Blume's card cache key doesn't cover this constant, so cards cached at the old size would stick.
  rmSync(new URL("./node_modules/.cache/blume/og/", import.meta.url), { recursive: true, force: true });
}
