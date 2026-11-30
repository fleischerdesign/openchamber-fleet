/** Liveness checks for the detached supervisor, shared by the plugin and the service. */
import os from 'node:os';
import { HEARTBEAT_STALE_MS, SUPERVISOR_PROTOCOL, } from './protocol.js';
const BOOT_TOLERANCE_MS = 10_000;
const CLOCK_SKEW_MS = 5_000;
export function currentBootTime(now = Date.now()) {
    return Math.round(now - os.uptime() * 1000);
}
export function sameBoot(left, right) {
    return Number.isFinite(left) && Number.isFinite(right) && Math.abs(left - right) <= BOOT_TOLERANCE_MS;
}
export function pidAlive(pid) {
    if (!Number.isInteger(pid) || pid <= 0)
        return false;
    try {
        process.kill(pid, 0);
        return true;
    }
    catch (error) {
        return error.code === 'EPERM';
    }
}
/** Any live supervisor, including protocol 1, which this build must coexist with. */
export function supervisorAlive(record, now = Date.now()) {
    if (!record || (record.protocol !== 1 && record.protocol !== SUPERVISOR_PROTOCOL))
        return false;
    if (!sameBoot(record.bootTime, currentBootTime(now)))
        return false;
    if (record.updatedAt > now + CLOCK_SKEW_MS)
        return false;
    if (now - record.updatedAt > HEARTBEAT_STALE_MS)
        return false;
    return pidAlive(record.pid);
}
/** A supervisor this build may submit work to. */
export function supervisorHealthy(record, now = Date.now()) {
    return record !== null && record.protocol === SUPERVISOR_PROTOCOL && supervisorAlive(record, now);
}
export function readHealthySupervisor(store, now = Date.now()) {
    const record = store.readSupervisor();
    return supervisorHealthy(record, now) ? record : null;
}
export function readLiveSupervisor(store, now = Date.now()) {
    const record = store.readSupervisor();
    return supervisorAlive(record, now) ? record : null;
}
/** Decide whether a healthy supervisor can serve this build, must wait, or may be retired. */
export function supervisorVersionDecision(record, version) {
    if (!record)
        return 'start';
    if (record.protocol !== SUPERVISOR_PROTOCOL)
        return 'defer';
    if (record.draining === true)
        return 'defer';
    if (record.version === version)
        return 'reuse';
    return (record.activeJobs ?? 0) > 0 ? 'defer' : 'replace';
}
/** A lock without discovery is a supervisor that is still starting; do not spawn a second. */
export function lockActive(lock, now = Date.now()) {
    if (!lock || (lock.protocol !== 1 && lock.protocol !== SUPERVISOR_PROTOCOL))
        return false;
    if (!sameBoot(lock.bootTime, currentBootTime(now)))
        return false;
    return pidAlive(lock.pid);
}
//# sourceMappingURL=health.js.map