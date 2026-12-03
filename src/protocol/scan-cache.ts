/**
 * Advisory per-root digest cache for the controller's local scan.
 *
 * Pure format and identity logic plus one file-backed store; nothing here is wired into
 * `scanWorkspace` yet. The cache never contains agent state, never changes a manifest entry and is
 * never trusted beyond an exact `lstat` identity match from the same scan. A cache problem is
 * always a miss, never an error.
 *
 * On-disk format version 1: one header JSON line, then a payload JSON array of
 * `[path, dev, ino, mode, size, mtimeMs, ctimeMs, digest]` tuples sorted by UTF-8 path bytes.
 */

import crypto from 'node:crypto';
import fsp from 'node:fs/promises';
import type { FileHandle } from 'node:fs/promises';
import fs from 'node:fs';
import path from 'node:path';

/** Identity of a regular file from the walk's number-form `lstat`. */
export interface FileIdentity {
  readonly dev: number;
  readonly ino: number;
  readonly mode: number;
  readonly size: number;
  readonly mtimeMs: number;
  readonly ctimeMs: number;
}

/** A cached entry: an identity plus the SHA-256 of the file's bytes at that identity. */
export interface CachedFile extends FileIdentity {
  readonly digest: string;
}

/** The root a cache file belongs to, identified by bytes and the root directory's inode. */
export interface ScanRoot {
  readonly realpath: Buffer;
  readonly dev: number;
  readonly ino: number;
}

export type CacheLoad =
  | { readonly status: 'loaded'; readonly files: ReadonlyMap<string, CachedFile>; readonly writtenAtMs: number }
  | { readonly status: 'absent' }
  | { readonly status: 'discarded' | 'unavailable'; readonly reason: string };

/** Load and save never reject; every failure is a status. */
export interface ScanCacheStore {
  load(root: ScanRoot, nowMs: number): Promise<CacheLoad>;
  save(root: ScanRoot, writtenAtMs: number, files: ReadonlyMap<string, CachedFile>): Promise<string>;
}

/** Timestamp margin that makes a changed file's ctime/mtime distinguishable from a scan's start. */
export const RACY_MARGIN_MS = 3000;

const FORMAT = 'tug-scan-cache';
const VERSION = 1;
const MAX_FILE_BYTES = 256 * 1024 * 1024;
const LOAD_REFRESH_MS = 24 * 60 * 60 * 1000;
const TEMP_MAX_AGE_MS = 60 * 60 * 1000;
const CACHE_MAX_AGE_MS = 30 * 24 * 60 * 60 * 1000;
const MAX_CACHE_FILES = 256;
const DIGEST = /^sha256:[0-9a-f]{64}$/;
const CACHE_NAME = /^[0-9a-f]{32}\.cache$/;
const TEMP_NAME = /^\..+\.tmp-/;
const HEADER_KEYS = [
  'format',
  'version',
  'rootHex',
  'rootDev',
  'rootIno',
  'writtenAtMs',
  'racyMarginMs',
  'count',
  'payloadBytes',
  'payloadSha256',
] as const;

/** Identity of a regular file, or `null` when it must never be cached. */
export function identityOf(stats: fs.Stats): FileIdentity | null {
  if (!stats.isFile()) return null;
  if (!Number.isSafeInteger(stats.dev) || !Number.isSafeInteger(stats.ino) || !Number.isSafeInteger(stats.size)) {
    return null;
  }
  if (!Number.isSafeInteger(stats.mode) || !Number.isFinite(stats.mtimeMs) || !Number.isFinite(stats.ctimeMs)) {
    return null;
  }
  if (!(stats.ctimeMs > 0)) return null;
  return {
    dev: stats.dev,
    ino: stats.ino,
    mode: stats.mode,
    size: stats.size,
    mtimeMs: stats.mtimeMs,
    ctimeMs: stats.ctimeMs,
  };
}

/** Exact equality of every identity field; never a subset. */
export function sameIdentity(a: FileIdentity, b: FileIdentity): boolean {
  return a.dev === b.dev
    && a.ino === b.ino
    && a.mode === b.mode
    && a.size === b.size
    && a.mtimeMs === b.mtimeMs
    && a.ctimeMs === b.ctimeMs;
}

/**
 * Whether a miss at this identity may be stored: both timestamps must be strictly older than the
 * scan start minus the racy margin. Equality is racy and is not stored.
 */
export function storable(id: FileIdentity | null, scanStartMs: number): boolean {
  if (id === null) return false;
  const cutoff = scanStartMs - RACY_MARGIN_MS;
  return id.ctimeMs < cutoff && id.mtimeMs < cutoff;
}

function sha256Hex(bytes: Buffer): string {
  return crypto.createHash('sha256').update(bytes).digest('hex');
}

/** SHA-256 over a versioned namespace and the root's real path bytes, truncated to 32 hex chars. */
export function scanCacheFileName(root: ScanRoot): string {
  const hash = crypto.createHash('sha256');
  hash.update('tug-scan-cache\0');
  hash.update(root.realpath);
  return `${hash.digest('hex').slice(0, 32)}.cache`;
}

function encodableIdentity(value: FileIdentity): boolean {
  return Number.isSafeInteger(value.dev)
    && value.dev >= 0
    && Number.isSafeInteger(value.ino)
    && value.ino >= 0
    && Number.isSafeInteger(value.mode)
    && value.mode >= 0
    && Number.isSafeInteger(value.size)
    && value.size >= 0
    && Number.isFinite(value.mtimeMs)
    && Number.isFinite(value.ctimeMs);
}

/** Encode a cache file. Input taken from `identityOf` is always encodable; anything else throws. */
export function encodeScanCache(
  root: ScanRoot,
  writtenAtMs: number,
  files: ReadonlyMap<string, CachedFile>,
): Buffer {
  const tuples: [string, number, number, number, number, number, number, string][] = [];
  for (const [entryPath, file] of files) {
    if (typeof entryPath !== 'string' || !encodableIdentity(file) || !DIGEST.test(file.digest)) {
      throw new Error(`scan cache entry ${JSON.stringify(entryPath)} is not encodable`);
    }
    tuples.push([
      entryPath,
      file.dev,
      file.ino,
      file.mode,
      file.size,
      file.mtimeMs,
      file.ctimeMs,
      file.digest,
    ]);
  }
  tuples.sort((left, right) => Buffer.compare(Buffer.from(left[0], 'utf8'), Buffer.from(right[0], 'utf8')));
  const payload = Buffer.from(JSON.stringify(tuples), 'utf8');
  const header = JSON.stringify({
    format: FORMAT,
    version: VERSION,
    rootHex: root.realpath.toString('hex'),
    rootDev: root.dev,
    rootIno: root.ino,
    writtenAtMs,
    racyMarginMs: RACY_MARGIN_MS,
    count: tuples.length,
    payloadBytes: payload.length,
    payloadSha256: sha256Hex(payload),
  });
  return Buffer.concat([Buffer.from(`${header}\n`, 'utf8'), payload]);
}

function discarded(reason: string): CacheLoad {
  return { status: 'discarded', reason };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isSafeCount(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

function safePath(value: unknown): value is string {
  if (typeof value !== 'string' || value.length === 0) return false;
  if (value.includes('\0') || value.startsWith('/')) return false;
  // The walk only produces names that decode from UTF-8; reject a lone surrogate that cannot have
  // come from a real path.
  if (Buffer.from(value, 'utf8').toString('utf8') !== value) return false;
  for (const segment of value.split('/')) {
    if (segment === '' || segment === '.' || segment === '..') return false;
  }
  return true;
}

function decodeTuple(value: unknown): CachedFile | null {
  if (!Array.isArray(value) || value.length !== 8) return null;
  const [entryPath, dev, ino, mode, size, mtimeMs, ctimeMs, digest] = value as unknown[];
  if (!safePath(entryPath)) return null;
  if (!isSafeCount(dev) || !isSafeCount(ino) || !isSafeCount(mode) || !isSafeCount(size)) return null;
  if (typeof mtimeMs !== 'number' || !Number.isFinite(mtimeMs)) return null;
  if (typeof ctimeMs !== 'number' || !Number.isFinite(ctimeMs)) return null;
  if (typeof digest !== 'string' || !DIGEST.test(digest)) return null;
  return { dev, ino, mode, size, mtimeMs, ctimeMs, digest };
}

/**
 * Decode and validate one cache file. Never throws: any malformed, torn, foreign or future file is
 * discarded whole. No partial trust.
 */
export function decodeScanCache(bytes: Buffer, root: ScanRoot, nowMs: number): CacheLoad {
  if (!Buffer.isBuffer(bytes)) return discarded('not-buffer');
  if (bytes.length > MAX_FILE_BYTES) return discarded('too-large');
  const newline = bytes.indexOf(0x0a);
  if (newline < 0) return discarded('header');
  let header: unknown;
  try {
    header = JSON.parse(bytes.subarray(0, newline).toString('utf8'));
  } catch {
    return discarded('header');
  }
  if (!isRecord(header)) return discarded('header');
  const keys = Object.keys(header);
  if (keys.length !== HEADER_KEYS.length || !HEADER_KEYS.every((key) => Object.hasOwn(header, key))) {
    return discarded('header');
  }
  if (header.format !== FORMAT || header.version !== VERSION) return discarded('header');
  if (header.racyMarginMs !== RACY_MARGIN_MS) return discarded('header');
  if (header.rootHex !== root.realpath.toString('hex')) return discarded('root');
  if (header.rootDev !== root.dev || header.rootIno !== root.ino) return discarded('root');
  if (typeof header.writtenAtMs !== 'number' || !Number.isFinite(header.writtenAtMs)) {
    return discarded('header');
  }
  const writtenAtMs = header.writtenAtMs;
  if (writtenAtMs > nowMs + 1000) return discarded('future');
  if (!isSafeCount(header.count)) return discarded('header');
  if (!isSafeCount(header.payloadBytes)) return discarded('header');
  if (typeof header.payloadSha256 !== 'string' || !/^[0-9a-f]{64}$/.test(header.payloadSha256)) {
    return discarded('header');
  }
  const payload = bytes.subarray(newline + 1);
  if (payload.length !== header.payloadBytes) return discarded('torn');
  if (sha256Hex(payload) !== header.payloadSha256) return discarded('torn');
  let tuples: unknown;
  try {
    tuples = JSON.parse(payload.toString('utf8'));
  } catch {
    return discarded('payload');
  }
  if (!Array.isArray(tuples) || tuples.length !== header.count) return discarded('payload');
  const files = new Map<string, CachedFile>();
  let previous: Buffer | undefined;
  for (const tuple of tuples) {
    const file = decodeTuple(tuple);
    if (file === null) return discarded('payload');
    const entryPath = (tuple as unknown[])[0] as string;
    const entryBytes = Buffer.from(entryPath, 'utf8');
    if (previous !== undefined && Buffer.compare(previous, entryBytes) >= 0) {
      return discarded('payload');
    }
    previous = entryBytes;
    files.set(entryPath, file);
  }
  return { status: 'loaded', files, writtenAtMs };
}

function errorCode(error: unknown): string {
  const code = (error as NodeJS.ErrnoException | null)?.code;
  return typeof code === 'string' ? code : 'error';
}

/** A local failure with a stable code for the `discarded:<reason>` / `failed:<code>` status. */
function stateError(reason: string): Error {
  const error = new Error(reason);
  (error as NodeJS.ErrnoException).code = reason;
  return error;
}

/**
 * File-backed store. The directory is private (`0700`, current user, never a symlink); the cache
 * file is read with `O_NOFOLLOW`, must be a regular owner-only file and is replaced atomically by
 * rename. Load and save never throw; save also performs GC.
 */
export function createFileScanCacheStore(directory: string): ScanCacheStore {
  /** The bytes this store most recently loaded, used to avoid rewriting an identical set. */
  let loadedBytes: { target: string; bytes: Buffer } | undefined;

  async function ensureDirectory(): Promise<void> {
    await fsp.mkdir(directory, { recursive: true, mode: 0o700 });
    const stats = await fsp.lstat(directory);
    if (!stats.isDirectory() || stats.isSymbolicLink()) throw stateError('directory');
    if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
      throw stateError('directory-owner');
    }
    await fsp.chmod(directory, 0o700);
  }

  async function gc(justWritten: string): Promise<void> {
    try {
      const now = Date.now();
      const entries = await fsp.readdir(directory);
      const candidates: { file: string; mtimeMs: number }[] = [];
      for (const name of entries) {
        const file = path.join(directory, name);
        if (TEMP_NAME.test(name)) {
          const stats = await fsp.lstat(file).catch(() => null);
          if (stats?.isFile() && now - stats.mtimeMs > TEMP_MAX_AGE_MS) {
            await fsp.rm(file, { force: true }).catch(() => {});
          }
          continue;
        }
        if (!CACHE_NAME.test(name)) continue;
        const stats = await fsp.lstat(file).catch(() => null);
        if (!stats?.isFile()) continue;
        if (now - stats.mtimeMs > CACHE_MAX_AGE_MS) {
          if (file !== justWritten) await fsp.rm(file, { force: true }).catch(() => {});
          continue;
        }
        candidates.push({ file, mtimeMs: stats.mtimeMs });
      }
      if (candidates.length > MAX_CACHE_FILES) {
        candidates.sort((left, right) =>
          left.mtimeMs === right.mtimeMs ? left.file.localeCompare(right.file) : left.mtimeMs - right.mtimeMs);
        let excess = candidates.length - MAX_CACHE_FILES;
        for (const candidate of candidates) {
          if (excess <= 0) break;
          if (candidate.file === justWritten) continue;
          await fsp.rm(candidate.file, { force: true }).catch(() => {});
          excess -= 1;
        }
      }
    } catch {
      // GC is best effort and never part of a scan's outcome.
    }
  }

  return {
    async load(root, nowMs) {
      loadedBytes = undefined;
      let handle: FileHandle | undefined;
      try {
        await ensureDirectory();
        const target = path.join(directory, scanCacheFileName(root));
        try {
          handle = await fsp.open(target, fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW ?? 0));
        } catch (error) {
          const code = errorCode(error);
          if (code === 'ENOENT') return { status: 'absent' };
          if (code === 'ELOOP') return { status: 'discarded', reason: 'symlink' };
          return { status: 'discarded', reason: code };
        }
        const stats = await handle.stat();
        if (!stats.isFile()) return { status: 'discarded', reason: 'not-file' };
        if (typeof process.getuid === 'function' && stats.uid !== process.getuid()) {
          return { status: 'discarded', reason: 'owner' };
        }
        if ((stats.mode & 0o077) !== 0) return { status: 'discarded', reason: 'permissions' };
        if (stats.size > MAX_FILE_BYTES) return { status: 'discarded', reason: 'too-large' };
        const bytes = await handle.readFile();
        const result = decodeScanCache(bytes, root, nowMs);
        if (result.status === 'loaded') {
          loadedBytes = { target, bytes };
          if (nowMs - stats.mtimeMs > LOAD_REFRESH_MS) {
            try {
              const now = new Date(nowMs);
              await handle.utimes(now, now);
            } catch {
              // Refreshing an in-use cache is best effort.
            }
          }
        }
        return result;
      } catch (error) {
        return { status: 'unavailable', reason: errorCode(error) };
      } finally {
        await handle?.close().catch(() => {});
      }
    },

    async save(root, writtenAtMs, files) {
      const target = path.join(directory, scanCacheFileName(root));
      let temporary: string | undefined;
      try {
        await ensureDirectory();
        const bytes = encodeScanCache(root, writtenAtMs, files);
        if (loadedBytes !== undefined && loadedBytes.target === target && loadedBytes.bytes.equals(bytes)) {
          await gc(target);
          return 'unchanged';
        }
        if (bytes.length > MAX_FILE_BYTES) {
          await gc(target);
          return 'skipped:too-large';
        }
        temporary = path.join(
          directory,
          `.${path.basename(target)}.tmp-${process.pid}-${crypto.randomBytes(8).toString('hex')}`,
        );
        const handle = await fsp.open(
          temporary,
          fs.constants.O_CREAT | fs.constants.O_EXCL | fs.constants.O_WRONLY | (fs.constants.O_NOFOLLOW ?? 0),
          0o600,
        );
        try {
          await handle.writeFile(bytes);
        } finally {
          await handle.close();
        }
        await fsp.rename(temporary, target);
        temporary = undefined;
        loadedBytes = { target, bytes };
        await gc(target);
        return 'written';
      } catch (error) {
        if (temporary !== undefined) await fsp.rm(temporary, { force: true }).catch(() => {});
        return `failed:${errorCode(error)}`;
      }
    },
  };
}
