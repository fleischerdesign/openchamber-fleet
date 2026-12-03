/**
 * Concurrency helper: scan one root with the cache in a tight loop while another process mutates
 * it. Every published cache file must decode whole; a scan never fails because of the cache.
 *
 * usage: scan-cache-concurrent.mjs <moduleRoot> <root> <cacheDir> <durationMs>
 */
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const [moduleRoot, root, cacheDir, durationMs] = process.argv.slice(2);
if (!moduleRoot || !root || !cacheDir || !durationMs) {
  process.stderr.write('usage: scan-cache-concurrent.mjs <moduleRoot> <root> <cacheDir> <durationMs>\n');
  process.exit(2);
}

const { scanWorkspace } = await import(pathToFileURL(path.join(moduleRoot, 'protocol/workspace.js')).href);
const { createFileScanCacheStore, decodeScanCache, scanCacheFileName } = await import(
  pathToFileURL(path.join(moduleRoot, 'protocol/scan-cache.js')).href
);

const now = Date.now() + 10 * 60_000;
const clock = () => now;
const real = fs.realpathSync(root, { encoding: 'buffer' });
const stats = fs.statSync(real);
const scanRoot = { realpath: real, dev: stats.dev, ino: stats.ino };
const cacheFile = path.join(cacheDir, scanCacheFileName(scanRoot));
const deadline = Date.now() + Number(durationMs);
let scans = 0;

while (Date.now() < deadline) {
  const scanned = await scanWorkspace(root, { matches: () => false }, undefined, {
    cache: createFileScanCacheStore(cacheDir),
    clock,
  });
  scans += 1;
  if (scanned.stats.scans !== 1) process.exit(3);
  // Another writer may replace the file between save and read; rename publishes only complete
  // files, so whatever is read now must decode.
  const decoded = decodeScanCache(fs.readFileSync(cacheFile), scanRoot, now);
  if (decoded.status !== 'loaded') {
    process.stderr.write(`cache did not decode: ${JSON.stringify(decoded)}\n`);
    process.exit(2);
  }
}
process.stdout.write(JSON.stringify({ scans }));
