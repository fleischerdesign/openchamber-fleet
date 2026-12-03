/** Local workspace scan and the manifest digest shared with the agent. */
import crypto from 'node:crypto';
import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { identityOf, sameIdentity, storable, } from './scan-cache.js';
/** Sum numeric scan counters; `cache`/`saved` take the last value that is not `off`. */
export function mergeScanStats(...values) {
    let scans = 0;
    let files = 0;
    let hashed = 0;
    let bytesHashed = 0;
    let walkMs = 0;
    let hashMs = 0;
    let hits = 0;
    let racy = 0;
    let unstable = 0;
    let clockSkew = 0;
    let verifyMismatches = 0;
    let loadMs = 0;
    let saveMs = 0;
    let cache = 'off';
    let saved = 'off';
    for (const value of values) {
        if (value === undefined)
            continue;
        scans += value.scans;
        files += value.files;
        hashed += value.hashed;
        bytesHashed += value.bytesHashed;
        walkMs += value.walkMs;
        hashMs += value.hashMs;
        hits += value.hits;
        racy += value.racy;
        unstable += value.unstable;
        clockSkew += value.clockSkew;
        verifyMismatches += value.verifyMismatches;
        loadMs += value.loadMs;
        saveMs += value.saveMs;
        if (value.cache !== 'off')
            cache = value.cache;
        if (value.saved !== 'off')
            saved = value.saved;
    }
    return {
        scans,
        files,
        hashed,
        bytesHashed,
        walkMs,
        hashMs,
        hits,
        racy,
        unstable,
        clockSkew,
        verifyMismatches,
        cache,
        saved,
        loadMs,
        saveMs,
    };
}
/** The counters of a run that scanned nothing (scratch, or `sync=never`). */
export function emptyScanStats() {
    return {
        scans: 0,
        files: 0,
        hashed: 0,
        bytesHashed: 0,
        walkMs: 0,
        hashMs: 0,
        hits: 0,
        racy: 0,
        unstable: 0,
        clockSkew: 0,
        verifyMismatches: 0,
        cache: 'off',
        saved: 'off',
        loadMs: 0,
        saveMs: 0,
    };
}
function compareNames(left, right) {
    return Buffer.compare(left, right);
}
function specialKind(stats) {
    if (stats.isFIFO())
        return 'fifo';
    if (stats.isSocket())
        return 'socket';
    if (stats.isCharacterDevice())
        return 'char-device';
    if (stats.isBlockDevice())
        return 'block-device';
    return undefined;
}
/** Error code for a cache status reason; cache failures are never thrown at the scan. */
function reasonOf(error) {
    const code = error?.code;
    return typeof code === 'string' ? code : 'error';
}
/** SHA-256 of the bytes read, plus the number of bytes actually consumed. */
function sha256FileCounted(file) {
    return new Promise((resolve, reject) => {
        const hash = crypto.createHash('sha256');
        const stream = fs.createReadStream(file);
        let bytes = 0;
        stream.on('data', (chunk) => {
            bytes += chunk.length;
            hash.update(chunk);
        });
        stream.on('error', reject);
        stream.on('end', () => resolve({ digest: `sha256:${hash.digest('hex')}`, bytes }));
    });
}
/** Callback `fstat` as a promise; `fs/promises` types do not expose it. */
function fstatAsync(fd) {
    return new Promise((resolve, reject) => {
        fs.fstat(fd, (error, stats) => (error ? reject(error) : resolve(stats)));
    });
}
/**
 * Hash a storable miss and prove the bytes came from the walked object.
 *
 * The scan owns the descriptor: it opens the path, `fstat`s that descriptor while the reads run,
 * and closes it only after both finish. Reading through a stream's short-lived `open` fd instead
 * loses the race under load — the stream can close it before the queued `fstat` is serviced, which
 * silently costs a cache entry on every such file. A failed or differing descriptor still means
 * the path was replaced after the walk's `lstat`: the read digest is emitted (exactly what an
 * uncached scan would read), but the entry is not stored. That check is cache-side, so it never
 * fails a scan.
 *
 * `buffer` is one allocation per scan, not per file: the walk is strictly sequential and
 * `Hash.update` consumes each chunk before the next read starts, so reuse cannot mix file
 * contents. A fresh 64 KiB buffer per file was measurable (about 300 ms at 20k files) because the
 * allocation and its garbage dominate a miss.
 */
async function sha256FileStable(file, expected, buffer) {
    const handle = await fsp.open(file, 'r');
    try {
        // Attach the catch immediately: an unverifiable descriptor is an unstable entry, not an error.
        const descriptor = fstatAsync(handle.fd).catch(() => null);
        const hash = crypto.createHash('sha256');
        let bytes = 0;
        for (;;) {
            const read = await handle.read(buffer, 0, buffer.length, null);
            if (read.bytesRead === 0)
                break;
            bytes += read.bytesRead;
            hash.update(buffer.subarray(0, read.bytesRead));
        }
        const digest = `sha256:${hash.digest('hex')}`;
        const stats = await descriptor;
        return {
            digest,
            bytes,
            stable: stats !== null
                && stats.dev === expected.dev
                && stats.ino === expected.ino
                && stats.ctimeMs === expected.ctimeMs,
        };
    }
    finally {
        await handle.close().catch(() => { });
    }
}
/**
 * Scan a local tree into manifest entries.
 *
 * `timings` is observational only: when present, the walk (readdir/lstat/readlink) and the file
 * hashing are reported separately so a slow scan can be attributed without changing the result.
 *
 * `options` adds the advisory digest cache. Without it the scan performs exactly the uncached
 * syscalls and returns the same entries, digest and blobs. Every manifest field except `digest`
 * always comes from this walk's `lstat`; a cached digest is used only when the identity matches.
 */
export async function scanWorkspace(root, excludes, timings, options) {
    const entries = [];
    const blobs = new Map();
    let specialModeCount = 0;
    const specialModePaths = [];
    const unrepresentable = [];
    const cache = options?.cache;
    const clock = options?.clock ?? Date.now;
    const verify = options?.verify === true && cache !== undefined;
    let cacheStatus = 'off';
    let savedStatus = 'off';
    let loadMs = 0;
    let saveMs = 0;
    let scanRoot;
    let scanStartMs;
    let loaded = new Map();
    let loadedSize = 0;
    let hits = 0;
    let racy = 0;
    let unstable = 0;
    let verifyMismatches = 0;
    let clockSkew = 0;
    let hashed = 0;
    let maxCtimeMs = 0;
    // One read buffer for every storable miss in this scan; see sha256FileStable.
    const hashBuffer = cache === undefined ? undefined : Buffer.allocUnsafe(64 * 1024);
    const hitEntries = new Map();
    const missEntries = new Map();
    // One load per scan, before the walk. Every failure is a status, never an error.
    if (cache !== undefined) {
        const started = performance.now();
        try {
            const start = clock();
            if (!Number.isFinite(start)) {
                throw Object.assign(new Error('clock'), { code: 'clock' });
            }
            scanStartMs = start;
            const realRoot = await fsp.realpath(root, { encoding: 'buffer' });
            const rootStats = await fsp.stat(realRoot);
            if (!rootStats.isDirectory()) {
                cacheStatus = 'unavailable:root';
            }
            else if (!Number.isSafeInteger(rootStats.dev) || !Number.isSafeInteger(rootStats.ino)) {
                cacheStatus = 'unavailable:root-identity';
            }
            else {
                scanRoot = { realpath: realRoot, dev: rootStats.dev, ino: rootStats.ino };
            }
        }
        catch (error) {
            cacheStatus = `unavailable:${reasonOf(error)}`;
        }
        if (cacheStatus === 'off' && scanRoot !== undefined && scanStartMs !== undefined) {
            try {
                const result = await cache.load(scanRoot, scanStartMs);
                if (result === null || typeof result !== 'object' || typeof result.status !== 'string') {
                    cacheStatus = 'unavailable:invalid';
                }
                else if (result.status === 'loaded') {
                    if (result.files instanceof Map) {
                        loaded = result.files;
                        loadedSize = result.files.size;
                        cacheStatus = 'loaded';
                    }
                    else {
                        cacheStatus = 'unavailable:invalid';
                    }
                }
                else if (result.status === 'absent') {
                    cacheStatus = 'absent';
                }
                else if (result.status === 'discarded' && typeof result.reason === 'string') {
                    cacheStatus = `discarded:${result.reason}`;
                }
                else if (result.status === 'unavailable' && typeof result.reason === 'string') {
                    cacheStatus = `unavailable:${result.reason}`;
                }
                else {
                    cacheStatus = 'unavailable:invalid';
                }
            }
            catch (error) {
                cacheStatus = `unavailable:${reasonOf(error)}`;
            }
        }
        loadMs = performance.now() - started;
        timings?.add('scanCacheLoad', loadMs);
    }
    let walkMs = 0;
    let hashMs = 0;
    let bytesHashed = 0;
    const measured = async (phase, work) => {
        const started = performance.now();
        try {
            return await work();
        }
        finally {
            const elapsed = performance.now() - started;
            if (phase === 'scanWalk')
                walkMs += elapsed;
            else
                hashMs += elapsed;
            timings?.add(phase, elapsed);
        }
    };
    const visit = async (relative) => {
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
            if (excludes.matches(childRelative, isDir))
                continue;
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
            }
            else if (isDir) {
                entries.push({
                    path: childRelative,
                    type: 'dir',
                    mode: modeOf(stats.mode),
                    size: 0,
                    mtimeMs: Math.trunc(stats.mtimeMs),
                });
                await visit(childRelative);
            }
            else if (stats.isFile()) {
                const active = scanRoot !== undefined && scanStartMs !== undefined;
                const identity = active ? identityOf(stats) : null;
                if (active)
                    maxCtimeMs = Math.max(maxCtimeMs, stats.ctimeMs);
                const cached = identity === null ? undefined : loaded.get(childRelative);
                const isHit = identity !== null && cached !== undefined && sameIdentity(cached, identity);
                let digest;
                if (isHit && identity !== null && cached !== undefined) {
                    hits += 1;
                    if (verify) {
                        const read = await measured('scanHash', () => sha256FileCounted(absolute));
                        hashed += 1;
                        bytesHashed += read.bytes;
                        digest = read.digest;
                        if (read.digest === cached.digest) {
                            hitEntries.set(childRelative, { ...identity, digest: read.digest });
                        }
                        else {
                            verifyMismatches += 1;
                            if (scanStartMs !== undefined && storable(identity, scanStartMs)) {
                                hitEntries.set(childRelative, { ...identity, digest: read.digest });
                            }
                        }
                    }
                    else {
                        digest = cached.digest;
                        hitEntries.set(childRelative, { ...identity, digest });
                    }
                }
                else if (scanRoot !== undefined
                    && scanStartMs !== undefined
                    && hashBuffer !== undefined
                    && identity !== null
                    && storable(identity, scanStartMs)) {
                    const read = await measured('scanHash', () => sha256FileStable(absolute, identity, hashBuffer));
                    hashed += 1;
                    bytesHashed += read.bytes;
                    digest = read.digest;
                    if (read.stable) {
                        missEntries.set(childRelative, { ...identity, digest });
                    }
                    else {
                        unstable += 1;
                    }
                }
                else {
                    const read = await measured('scanHash', () => sha256FileCounted(absolute));
                    hashed += 1;
                    bytesHashed += read.bytes;
                    digest = read.digest;
                    if (cache !== undefined && identity !== null)
                        racy += 1;
                }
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
    specialModePaths.sort((left, right) => Buffer.compare(Buffer.from(left, 'utf8'), Buffer.from(right, 'utf8')));
    unrepresentable.sort((left, right) => Buffer.compare(left.sortKey, right.sortKey));
    // Save after a successful walk. Clock skew suppresses new entries; hits are kept.
    if (cache !== undefined) {
        if (scanRoot === undefined || scanStartMs === undefined) {
            savedStatus = 'skipped:no-root';
        }
        else {
            try {
                if (maxCtimeMs > clock() + 1000)
                    clockSkew = 1;
            }
            catch {
                // An unusable clock cannot prove skew; keep the scan's result unchanged.
            }
            const noStoredMiss = clockSkew === 1 || missEntries.size === 0;
            const unchanged = cacheStatus === 'loaded'
                && noStoredMiss
                && hits === loadedSize
                && verifyMismatches === 0;
            if (unchanged) {
                savedStatus = 'unchanged';
            }
            else {
                const savedSet = new Map(hitEntries);
                if (clockSkew === 0) {
                    for (const [entryPath, value] of missEntries)
                        savedSet.set(entryPath, value);
                }
                const started = performance.now();
                try {
                    const result = await cache.save(scanRoot, scanStartMs, savedSet);
                    savedStatus = typeof result === 'string' ? result : 'failed:invalid';
                }
                catch (error) {
                    savedStatus = `failed:${reasonOf(error)}`;
                }
                saveMs = performance.now() - started;
                timings?.add('scanCacheSave', saveMs);
            }
        }
    }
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
            hashed,
            bytesHashed,
            walkMs,
            hashMs,
            hits,
            racy,
            unstable,
            clockSkew,
            verifyMismatches,
            cache: cacheStatus,
            saved: savedStatus,
            loadMs,
            saveMs,
        },
    };
}
/** Identity mode: permission bits only. Setuid, setgid and sticky are not part of a file's identity. */
function modeOf(mode) {
    return (mode & 0o777).toString(8).padStart(4, '0');
}
export function sha256File(file) {
    return new Promise((resolve, reject) => {
        const hash = crypto.createHash('sha256');
        const stream = fs.createReadStream(file);
        stream.on('data', (chunk) => hash.update(chunk));
        stream.on('error', reject);
        stream.on('end', () => resolve(`sha256:${hash.digest('hex')}`));
    });
}
export function manifestDigest(entries) {
    const hash = crypto.createHash('sha256');
    // The agent sorts entries by path bytes before hashing. Scan order is pre-order DFS
    // (dir `a`, `a/x`, then `a.txt`), which differs whenever a directory has a sibling
    // whose name shares its prefix. Sort a copy so the controller and agent agree.
    const ordered = [...entries].sort((left, right) => Buffer.compare(Buffer.from(left.path, 'utf8'), Buffer.from(right.path, 'utf8')));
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
//# sourceMappingURL=workspace.js.map