import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const [distDir, root, astFile] = process.argv.slice(2);
if (!distDir || !root || !astFile) {
  process.stderr.write('usage: scan-runtime.mjs <distDir> <root> <ast.json>\n');
  process.exit(2);
}

const { scanWorkspace } = await import(pathToFileURL(path.join(distDir, 'protocol/workspace.js')).href);
const { compileMatcherAst } = await import(pathToFileURL(path.join(distDir, 'protocol/matcher.js')).href);
const ast = JSON.parse(fs.readFileSync(astFile, 'utf8'));
const scanned = await scanWorkspace(root, compileMatcherAst(ast));
process.stdout.write(JSON.stringify({
  digest: scanned.digest,
  entries: scanned.entries,
  source: scanned.source,
  specialModeCount: scanned.specialModeCount,
  blobs: [...scanned.blobs.keys()].sort(),
}));
