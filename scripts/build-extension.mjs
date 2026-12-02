import { build } from 'esbuild';
import fs from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const extension = path.join(root, 'extensions/openchamber');

// The state migration is the only module that may name the pre-0.16 product. Keep it as the
// shared plugin/dist/migrate.js instead of inlining its strings into every extension bundle.
const externalMigration = {
  name: 'external-migration',
  setup(build) {
    build.onResolve({ filter: /(^|\/)migrate\.js$/ }, (args) => {
      if (!args.importer.includes(`${path.sep}src${path.sep}`)) return undefined;
      return { path: '../plugin/dist/migrate.js', external: true };
    });
  },
};

await fs.rm(path.join(extension, 'plugin/dist'), { recursive: true, force: true });
await fs.rm(path.join(extension, 'panel/main.js'), { force: true });
await fs.rm(path.join(extension, 'service/main.js'), { force: true });
await fs.rm(path.join(extension, 'supervisor/main.js'), { force: true });

await build({
  entryPoints: [path.join(extension, 'src/panel.ts')],
  outfile: path.join(extension, 'panel/main.js'),
  bundle: true,
  format: 'iife',
  platform: 'browser',
  target: 'es2022',
  minify: true,
  legalComments: 'none',
});

await build({
  entryPoints: [path.join(extension, 'src/service.ts')],
  plugins: [externalMigration],
  outfile: path.join(extension, 'service/main.js'),
  bundle: true,
  format: 'esm',
  platform: 'node',
  target: 'node22',
  minify: true,
  legalComments: 'none',
});

await fs.mkdir(path.join(extension, 'supervisor'), { recursive: true });
await build({
  entryPoints: [path.join(extension, 'src/supervisor.ts')],
  plugins: [externalMigration],
  outfile: path.join(extension, 'supervisor/main.js'),
  bundle: true,
  format: 'esm',
  platform: 'node',
  target: 'node22',
  minify: true,
  legalComments: 'none',
});

await fs.mkdir(path.join(extension, 'plugin'), { recursive: true });
await fs.cp(path.join(root, 'dist'), path.join(extension, 'plugin/dist'), {
  recursive: true,
  filter: (source) => !source.endsWith('.d.ts') && !source.endsWith('.d.ts.map') && !source.endsWith('.js.map'),
});

async function chmodTree(directory, fileMode, dirMode) {
  await fs.chmod(directory, dirMode);
  for (const entry of await fs.readdir(directory, { withFileTypes: true })) {
    const target = path.join(directory, entry.name);
    if (entry.isDirectory()) await chmodTree(target, fileMode, dirMode);
    else await fs.chmod(target, fileMode);
  }
}

for (const file of [
  path.join(extension, 'panel/index.html'),
  path.join(extension, 'panel/main.js'),
  path.join(extension, 'service/main.js'),
  path.join(extension, 'supervisor/main.js'),
  path.join(extension, 'package.json'),
  path.join(extension, 'plugin/package.json'),
]) {
  await fs.chmod(file, 0o644);
}
await chmodTree(path.join(extension, 'plugin/dist'), 0o644, 0o755);

console.log('built OpenChamber extension at extensions/openchamber');
