/** Transport: one spawned process speaking the protocol over stdio. SSH and iroh are adapters. */

import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import fs from 'node:fs';
import { isIP } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { TugError } from '../errors.js';
import { irohBinOverride, sshPathOverride, stateDirOverride } from '../migrate.js';

export interface AgentTransport {
  readonly stdin: NodeJS.WritableStream;
  readonly stdout: NodeJS.ReadableStream;
  readonly stderr: NodeJS.ReadableStream;
  readonly pid?: number;
  kill(): void;
}

export interface SshTarget {
  readonly ssh: string;
  readonly port: number;
}

export interface SshTransport extends SshTarget {
  readonly kind: 'ssh';
}

/** One authenticated, encrypted, ordered byte stream per agent session; EOF ends the session. */
export interface IrohTransport {
  readonly kind: 'iroh';
  /** Lowercase iroh endpoint id: exactly 64 hexadecimal characters. */
  readonly nodeId: string;
  /** `n0` (default), `disabled` for direct-only, or an http(s) relay URL. */
  readonly relay?: 'n0' | 'disabled' | string;
  /** Direct UDP socket addresses, `ip:port` (IPv4 or bracketed IPv6). Routing hints only. */
  readonly addrs?: readonly string[];
}

export type HostTransport = SshTransport | IrohTransport;

export interface OpenTransportOptions {
  /** SSH only: the remote agent binary. */
  readonly agentPath?: string;
  readonly env?: Record<string, string>;
  readonly sshPath?: string;
  /** iroh only: resolved helper path; defaults to `TUG_IROH_BIN` or PATH. */
  readonly helperPath?: string;
  /** iroh only: resolved controller key path. */
  readonly keyPath?: string;
}

export const IROH_DEFAULT_RELAY = 'n0';
export const IROH_CONNECT_TIMEOUT_MS = 10_000;

export const IROH_NODE_ID = /^[0-9a-fA-F]{64}$/;

const IPV6_ADDR = /^\[([0-9a-fA-F:.]+)\]:(\d+)$/;

function irohUnavailable(message: string): TugError {
  return new TugError('config-invalid', `iroh transport unavailable: ${message}`);
}

function validPort(value: string): boolean {
  if (!/^\d+$/.test(value)) return false;
  const port = Number(value);
  return port >= 1 && port <= 65535;
}

export function normalizeIrohNodeId(value: string): string {
  if (!IROH_NODE_ID.test(value)) {
    throw new TugError('config-invalid', 'iroh node id must be exactly 64 hexadecimal characters');
  }
  return value.toLowerCase();
}

export function isIrohRelay(value: unknown): value is string {
  if (typeof value !== 'string') return false;
  if (value === 'n0' || value === 'disabled') return true;
  try {
    const url = new URL(value);
    return url.protocol === 'http:' || url.protocol === 'https:';
  } catch {
    return false;
  }
}

export function normalizeIrohRelay(value: string): string {
  if (!isIrohRelay(value)) {
    throw new TugError('config-invalid', `iroh relay ${JSON.stringify(value)} must be n0, disabled or an http(s) URL`);
  }
  return value;
}

export function isIrohAddr(value: unknown): value is string {
  if (typeof value !== 'string') return false;
  const bracketed = IPV6_ADDR.exec(value);
  if (bracketed) return isIP(bracketed[1] as string) === 6 && validPort(bracketed[2] as string);
  const separator = value.lastIndexOf(':');
  if (separator < 0) return false;
  const host = value.slice(0, separator);
  const port = value.slice(separator + 1);
  return isIP(host) === 4 && validPort(port);
}

export function normalizeIrohAddr(value: string): string {
  if (!isIrohAddr(value)) {
    throw new TugError('config-invalid', `iroh address ${JSON.stringify(value)} must be an ip:port literal (IPv4 or bracketed IPv6)`);
  }
  return value;
}

function homeOf(env: NodeJS.ProcessEnv): string {
  const home = env.HOME ?? env.USERPROFILE;
  if (home && path.isAbsolute(home)) return home;
  return os.homedir();
}

function isExecutableFile(file: string): boolean {
  try {
    fs.accessSync(file, fs.constants.X_OK);
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

/** `TUG_IROH_BIN` (relative to cwd) or `tug-iroh` on PATH. Never falls back to SSH. */
export function irohHelperPath(env: NodeJS.ProcessEnv = process.env, cwd: string = process.cwd()): string {
  const override = irohBinOverride(env);
  if (override !== undefined && override.length > 0) {
    const resolved = path.resolve(cwd, override);
    if (!isExecutableFile(resolved)) {
      throw irohUnavailable(`${resolved} is not an executable file`);
    }
    return resolved;
  }
  for (const directory of (env.PATH ?? '').split(path.delimiter)) {
    if (directory.length === 0) continue;
    const candidate = path.join(directory, 'tug-iroh');
    if (isExecutableFile(candidate)) return candidate;
  }
  throw irohUnavailable('tug-iroh was not found in PATH; set TUG_IROH_BIN to its path');
}

/** `TUG_IROH_KEY` (relative to cwd) or `<state root>/iroh.key`. */
export function irohKeyPath(env: NodeJS.ProcessEnv = process.env, cwd: string = process.cwd()): string {
  const override = env.TUG_IROH_KEY;
  if (override !== undefined && override.length > 0) return path.resolve(cwd, override);
  const overrideRoot = stateDirOverride(env);
  // Match `configuredStateRoot`: a relative override is ignored, never resolved against cwd.
  const stateRoot = overrideRoot !== undefined && path.isAbsolute(overrideRoot)
    ? path.resolve(overrideRoot)
    : path.join(homeOf(env), '.local', 'state', 'openchamber-tug');
  return path.join(stateRoot, 'iroh.key');
}

export function irohTransportPaths(
  env: NodeJS.ProcessEnv = process.env,
  cwd: string = process.cwd(),
): { helperPath: string; keyPath: string } {
  return { helperPath: irohHelperPath(env, cwd), keyPath: irohKeyPath(env, cwd) };
}

/** Connection options for one live host; the SSH agent path or the resolved iroh paths. */
export function connectionOptionsFor(
  transport: HostTransport,
  agentPath: string,
  env: NodeJS.ProcessEnv = process.env,
  cwd: string = process.cwd(),
): OpenTransportOptions {
  if (transport.kind === 'ssh') return { agentPath };
  return irohTransportPaths(env, cwd);
}

const SAFE_AGENT_PATH = /^[A-Za-z0-9._/+-]+$/;

export function sshArgs(host: SshTarget, agentPath: string): string[] {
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

/**
 * The frozen helper command line:
 * `connect --node <id> --key <path> [--relay <...>] [--addr <ip:port>]... --connect-timeout-ms 10000`.
 */
export function irohArgs(transport: IrohTransport, keyPath: string): string[] {
  if (!path.isAbsolute(keyPath)) {
    throw new TugError('config-invalid', `iroh key path ${JSON.stringify(keyPath)} must be absolute`);
  }
  const relay = transport.relay === undefined ? IROH_DEFAULT_RELAY : normalizeIrohRelay(transport.relay);
  const args = [
    'connect',
    '--node', normalizeIrohNodeId(transport.nodeId),
    '--key', keyPath,
    '--relay', relay,
  ];
  for (const addr of transport.addrs ?? []) {
    args.push('--addr', normalizeIrohAddr(addr));
  }
  args.push('--connect-timeout-ms', String(IROH_CONNECT_TIMEOUT_MS));
  return args;
}

function unsupportedTransport(transport: HostTransport): never {
  // Each switch below has an arm per adapter; a second adapter must add one rather than fall
  // through to this error.
  throw new Error(`unsupported host transport ${JSON.stringify((transport as { kind?: string }).kind)}`);
}

/** Plan tokens and supervisor admission bind this identity; endpoint-bound approvals carry it too. */
export function endpointIdentity(transport: HostTransport): string {
  switch (transport.kind) {
    case 'ssh':
      return `${transport.ssh}:${transport.port}`;
    case 'iroh':
      return `iroh:${transport.nodeId.toLowerCase()}`;
    default:
      return unsupportedTransport(transport);
  }
}

/**
 * The endpoint fields in on-disk key order; the only way a host becomes `{ssh, port}` or
 * `{transport: {...}}` again. Relay and direct addresses are kept as routing hints.
 */
export function endpointFields(
  transport: HostTransport,
): { ssh: string; port: number } | { transport: IrohTransport } {
  switch (transport.kind) {
    case 'ssh':
      return { ssh: transport.ssh, port: transport.port };
    case 'iroh':
      return {
        transport: {
          kind: 'iroh',
          nodeId: transport.nodeId.toLowerCase(),
          ...(transport.relay === undefined ? {} : { relay: transport.relay }),
          ...(transport.addrs === undefined ? {} : { addrs: [...transport.addrs] }),
        },
      };
    default:
      return unsupportedTransport(transport);
  }
}

export function spawnTransport(command: string, args: readonly string[], env?: NodeJS.ProcessEnv): AgentTransport {
  const child: ChildProcessWithoutNullStreams = spawn(command, [...args], {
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
      try { child.kill('SIGTERM'); } catch { /* already gone */ }
      setTimeout(() => {
        try { child.kill('SIGKILL'); } catch { /* already gone */ }
      }, 2000).unref();
    },
  };
}

export function sshTransport(
  host: SshTarget,
  agentPath: string,
  env?: Record<string, string>,
  sshPath?: string,
): AgentTransport {
  return spawnTransport(
    sshPath ?? sshPathOverride() ?? 'ssh',
    sshArgs(host, agentPath),
    env === undefined ? process.env : { ...process.env, ...env },
  );
}

export function irohTransport(
  transport: IrohTransport,
  helperPath: string,
  keyPath: string,
  env?: Record<string, string>,
): AgentTransport {
  return spawnTransport(
    helperPath,
    irohArgs(transport, keyPath),
    env === undefined ? process.env : { ...process.env, ...env },
  );
}

/** Open the one byte stream for a host transport. A new adapter is a new switch arm here. */
export function openTransport(transport: HostTransport, options: OpenTransportOptions): AgentTransport {
  switch (transport.kind) {
    case 'ssh': {
      if (options.agentPath === undefined || options.agentPath.length === 0) {
        throw new Error('ssh transport needs an agent path');
      }
      return sshTransport(transport, options.agentPath, options.env, options.sshPath);
    }
    case 'iroh': {
      const helperPath = options.helperPath ?? irohHelperPath();
      const keyPath = options.keyPath ?? irohKeyPath();
      return irohTransport(transport, helperPath, keyPath, options.env);
    }
    default:
      return unsupportedTransport(transport);
  }
}
