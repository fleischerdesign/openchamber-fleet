/** Local workspace scan and the manifest digest shared with the agent. */

import crypto from 'node:crypto';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import type { ExcludeMatcher } from '../config.js';
import type { PhaseTimingSink } from '../timing.js';

export interface Entry {
  path: string;
  type: 'file' | 'dir' | 'symlink';
  mode: string;
  size: number;
  mtimeMs: number;
  digest?: string;
  link?: string;
}

export interface ScannedWorkspace {
  entries: Entry[];
  blobs: Map<string, string>;
  digest: string;
  /**
   * Entries whose scanned `st_mode` carried setuid, setgid or sticky bits. Those bits are outside
   * the identity mode (`mode & 0o777`), so they are dropped from the manifest; the count keeps the
   * fact visible for reporting.
   */
  specialModeCount: number;
  /** Report-only facts about paths the manifest cannot represent. */
  source: SourceReport;
  /** Work this scan actually did; `scans` is 1 per real walk of the tree. */
  stats: ScanStats;
}

/**
 * Minimal scan counters for measurement. Every scan reports one; a run that reuses a prepared scan
 * keeps its counters, so a regression to two walks is visible as `scans: 2`.
 */
export interface ScanStats {
  readonly scans: number;
  /** Regular files in the resulting manifest. */
  readonly files: number;
  /** Regular files whose content was hashed in this scan. */
  readonly hashed: number;
  readonly bytesHashed: number;
  readonly walkMs: number;
  readonly hashMs: number;
}

/** Sum scan counters; a run aggregates the prepared scan and any scan the sync had to do itself. */
export function mergeScanStats(...values: readonly (ScanStats | undefined)[]): ScanStats {
  const total: { -readonly [K in keyof ScanStats]: number } = {
    scans: 0,
    files: 0,
    hashed: 0,
    bytesHashed: 0,
    walkMs: 0,
    hashMs: 0,
  };
  for (const value of values) {
    if (value === undefined) continue;
    total.scans += value.scans;
    total.files += value.files;
    total.hashed += value.hashed;
    total.bytesHashed += value.bytesHashed;
    total.walkMs += value.walkMs;
    total.hashMs += value.hashMs;
  }
  return total;
}

/** The counters of a run that scanned nothing (scratch, or `sync=never`). */
export function emptyScanStats(): ScanStats {
  return { scans: 0, files: 0, hashed: 0, bytesHashed: 0, walkMs: 0, hashMs: 0 };
}

export type UnrepresentableKind =
  | 'fifo'
  | 'socket'
  | 'char-device'
  | 'block-device'
  | 'non-utf8';

export interface SourceReport {
  /** Final manifest entry count. */
  entries: number;
  specialModeBits: {
    count: number;
    /** At most 20 paths, sorted by path bytes. */
    sample: string[];
  };
  unrepresentable: {
    count: number;
    /** At most 20 entries, sorted by raw path bytes. A non-UTF-8 path is `hex:<bytes>`. */
    sample: { path: string; kind: UnrepresentableKind }[];
  };
}

function compareNames(left: Buffer, right: Buffer): number {
  return Buffer.compare(left, right);
}

function specialKind(stats: fs.Stats): UnrepresentableKind | undefined {
  if (stats.isFIFO()) return 'fifo';
  if (stats.isSocket()) return 'socket';
  if (stats.isCharacterDevice()) return 'char-device';
  if (stats.isBlockDevice()) return 'block-device';
  return undefined;
}

/**
 * Scan a local tree into manifest entries.
 *
 * `timings` is observational only: when present, the walk (readdir/lstat/readlink) and the file
 * hashing are reported separately so a slow scan can be attributed without changing the result.
 */
export async function scanWorkspace(
  root: string,
  excludes: ExcludeMatcher,
  timings?: PhaseTimingSink,
): Promise<ScannedWorkspace> {
  const entries: Entry[] = [];
  const blobs = new Map<string, string>();
  let specialModeCount = 0;
  const specialModePaths: string[] = [];
  const unrepresentable: { path: string; kind: UnrepresentableKind; sortKey: Buffer }[] = [];

  let walkMs = 0;
  let hashMs = 0;
  let bytesHashed = 0;
  const measured = async <T>(phase: 'scanWalk' | 'scanHash', work: () => Promise<T>): Promise<T> => {
    const started = performance.now();
    try {
      return await work();
    } finally {
      const elapsed = performance.now() - started;
      if (phase === 'scanWalk') walkMs += elapsed;
      else hashMs += elapsed;
      timings?.add(phase, elapsed);
    }
  };

  const visit = async (relative: string): Promise<void> => {
    const directory = relative === '' ? root : path.join(root, relative);
    // Buffer names keep a non-UTF-8 name addressable: decoding first would turn it into U+FFFD and
    // the following lstat would fail with ENOENT instead of reporting the entry.
    const children = await measured('scanWalk', () => fsp.readdir(directory, { encoding: 'buffer' }));
    children.sort(compareNames);
    for (const child of children) {
      const rawName = child;
      const name = rawName.toString('utf8');
      const rawRelative = relative === ''
        ? rawName
        : Buffer.concat([Buffer.from(relative + '/', 'utf8'), rawName]);
      if (!Buffer.from(name, 'utf8').equals(rawName)) {
        // Report by bytes and skip: a decoded replacement character is not a path.
        unrepresentable.push({
          path: `hex:${rawRelative.toString('hex')}`,
          kind: 'non-utf8',
          sortKey: rawRelative,
        });
        continue;
      }
      const childRelative = relative === '' ? name : `${relative}/${name}`;
      const absolute = path.join(root, childRelative);
      const stats = await measured('scanWalk', () => fsp.lstat(absolute));
      const isDir = stats.isDirectory();
      if (excludes.matches(childRelative, isDir)) continue;
      // 0o7000 bits are outside the identity mode; a 4755 file is replicated as 0755.
      if ((stats.mode & 0o7000) !== 0) {
        specialModeCount += 1;
        specialModePaths.push(childRelative);
      }
      const special = specialKind(stats);
      if (special) {
        // Sockets, FIFOs and devices stay out of the manifest; the report makes them visible.
        unrepresentable.push({
          path: childRelative,
          kind: special,
          sortKey: Buffer.from(childRelative, 'utf8'),
        });
        continue;
      }
      if (stats.isSymbolicLink()) {
        entries.push({
          path: childRelative,
          type: 'symlink',
          mode: '0777',
          size: 0,
          mtimeMs: Math.trunc(stats.mtimeMs),
          link: await measured('scanWalk', () => fsp.readlink(absolute)),
        });
      } else if (isDir) {
        entries.push({
          path: childRelative,
          type: 'dir',
          mode: modeOf(stats.mode),
          size: 0,
          mtimeMs: Math.trunc(stats.mtimeMs),
        });
        await visit(childRelative);
      } else if (stats.isFile()) {
        const digest = await measured('scanHash', () => sha256File(absolute));
        bytesHashed += stats.size;
        entries.push({
          path: childRelative,
          type: 'file',
          mode: modeOf(stats.mode),
          size: stats.size,
          mtimeMs: Math.trunc(stats.mtimeMs),
          digest,
        });
        blobs.set(digest, absolute);
      }
    }
  };

  await visit('');
  specialModePaths.sort((left, right) =>
    Buffer.compare(Buffer.from(left, 'utf8'), Buffer.from(right, 'utf8')));
  unrepresentable.sort((left, right) => Buffer.compare(left.sortKey, right.sortKey));
  const files = entries.reduce((count, entry) => entry.type === 'file' ? count + 1 : count, 0);
  return {
    entries,
    blobs,
    digest: manifestDigest(entries),
    specialModeCount,
    source: {
      entries: entries.length,
      specialModeBits: {
        count: specialModePaths.length,
        sample: specialModePaths.slice(0, 20),
      },
      unrepresentable: {
        count: unrepresentable.length,
        sample: unrepresentable.slice(0, 20).map(({ path: entryPath, kind }) => ({ path: entryPath, kind })),
      },
    },
    stats: {
      scans: 1,
      files,
      hashed: files,
      bytesHashed,
      walkMs,
      hashMs,
    },
  };
}

/** Identity mode: permission bits only. Setuid, setgid and sticky are not part of a file's identity. */
function modeOf(mode: number): string {
  return (mode & 0o777).toString(8).padStart(4, '0');
}

export function sha256File(file: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    const stream = fs.createReadStream(file);
    stream.on('data', (chunk) => hash.update(chunk));
    stream.on('error', reject);
    stream.on('end', () => resolve(`sha256:${hash.digest('hex')}`));
  });
}

export function manifestDigest(entries: readonly Entry[]): string {
  const hash = crypto.createHash('sha256');
  // The agent sorts entries by path bytes before hashing. Scan order is pre-order DFS
  // (dir `a`, `a/x`, then `a.txt`), which differs whenever a directory has a sibling
  // whose name shares its prefix. Sort a copy so the controller and agent agree.
  const ordered = [...entries].sort((left, right) =>
    Buffer.compare(Buffer.from(left.path, 'utf8'), Buffer.from(right.path, 'utf8')));
  for (const entry of ordered) {
    hash.update([
      entry.type,
      entry.path,
      entry.mode,
      String(entry.size),
      String(entry.mtimeMs),
      entry.digest ?? '',
      entry.link ?? '',
    ].join('\0'));
    hash.update('\n');
  }
  return `sha256:${hash.digest('hex')}`;
}
