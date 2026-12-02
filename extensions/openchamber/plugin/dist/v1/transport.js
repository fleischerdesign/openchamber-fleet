/** Transport: one spawned process speaking the protocol over stdio. SSH is one adapter. */
import { spawn } from 'node:child_process';
const SAFE_AGENT_PATH = /^[A-Za-z0-9._/+-]+$/;
export function sshArgs(host, agentPath) {
    if (!SAFE_AGENT_PATH.test(agentPath)) {
        throw new Error(`agent path ${JSON.stringify(agentPath)} contains characters that are unsafe over SSH`);
    }
    return [
        '-T',
        '-o', 'BatchMode=yes',
        '-o', 'StrictHostKeyChecking=yes',
        '-o', 'ConnectTimeout=10',
        '-o', 'ServerAliveInterval=15',
        '-o', 'ServerAliveCountMax=4',
        '-p', String(host.port),
        host.ssh,
        agentPath,
        'stdio',
    ];
}
function unsupportedTransport(transport) {
    // Each switch below has an arm per adapter; a second adapter must add one rather than fall
    // through to this error.
    throw new Error(`unsupported host transport ${JSON.stringify(transport.kind)}`);
}
/** Plan tokens and supervisor admission bind this identity; endpoint-bound approvals carry it too. */
export function endpointIdentity(transport) {
    switch (transport.kind) {
        case 'ssh':
            return `${transport.ssh}:${transport.port}`;
        default:
            return unsupportedTransport(transport);
    }
}
/** The endpoint fields in on-disk key order; the only way a host becomes `{ssh, port}` again. */
export function endpointFields(transport) {
    switch (transport.kind) {
        case 'ssh':
            return { ssh: transport.ssh, port: transport.port };
        default:
            return unsupportedTransport(transport);
    }
}
export function spawnTransport(command, args, env) {
    const child = spawn(command, [...args], {
        stdio: ['pipe', 'pipe', 'pipe'],
        env: env ?? process.env,
    });
    child.on('error', () => {
        // The client observes a closed stream and reports it with context.
    });
    return {
        stdin: child.stdin,
        stdout: child.stdout,
        stderr: child.stderr,
        pid: child.pid,
        kill: () => {
            try {
                child.kill('SIGTERM');
            }
            catch { /* already gone */ }
            setTimeout(() => {
                try {
                    child.kill('SIGKILL');
                }
                catch { /* already gone */ }
            }, 2000).unref();
        },
    };
}
export function sshTransport(host, agentPath, env, sshPath) {
    return spawnTransport(sshPath ?? process.env.FLEET_SSH_PATH ?? 'ssh', sshArgs(host, agentPath), env === undefined ? process.env : { ...process.env, ...env });
}
/** Open the one byte stream for a host transport. A new adapter is a new switch arm here. */
export function openTransport(transport, options) {
    switch (transport.kind) {
        case 'ssh':
            return sshTransport(transport, options.agentPath, options.env, options.sshPath);
        default:
            return unsupportedTransport(transport);
    }
}
//# sourceMappingURL=transport.js.map