/**
 * Runtime-conformance helper: scan the fixture with the advisory cache and print the result and
 * counters. The clock is far ahead so every just-created fixture file is storable.
 */
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const [moduleRoot, root, astFile, cacheDir] = process.argv.slice(2);
if (!moduleRoot || !root || !astFile || !cacheDir) {
  process.stderr.write('usage: scan-cache-runtime.mjs <moduleRoot> <root> <ast.json> <cacheDir>\n');
  process.exit(2);
}

const { scanWorkspace } = await import(pathToFileURL(path.join(moduleRoot, 'protocol/workspace.js')).href);
const { createFileScanCacheStore } = await import(pathToFileURL(path.join(moduleRoot, 'protocol/scan-cache.js')).href);
const { compileMatcherAst } = await import(pathToFileURL(path.join(moduleRoot, 'protocol/matcher.js')).href);
const ast = JSON.parse(fs.readFileSync(astFile, 'utf8'));
const now = Date.now() + 10 * 60_000;
const scanned = await scanWorkspace(root, compileMatcherAst(ast), undefined, {
  cache: createFileScanCacheStore(cacheDir),
  clock: () => now,
});
process.stdout.write(JSON.stringify({
  digest: scanned.digest,
  entries: scanned.entries,
  source: scanned.source,
  specialModeCount: scanned.specialModeCount,
  blobs: [...scanned.blobs.keys()].sort(),
  stats: scanned.stats,
}));
