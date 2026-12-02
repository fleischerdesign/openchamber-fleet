#!/usr/bin/env node
/** Stub `fleet-iroh` helper: bridges one stdio session to a local `fleet-agent`. */

import { spawn } from 'node:child_process';
import fs from 'node:fs';

const args = process.argv.slice(2);
if (args[0] !== 'connect') {
  process.stderr.write('fleet-iroh: usage: expected `connect`\n');
  process.exit(2);
}

function option(name) {
  const index = args.indexOf(`--${name}`);
  return index < 0 ? undefined : args[index + 1];
}

const nodeId = option('node');
const keyPath = option('key');
if (typeof nodeId !== 'string' || !/^[0-9a-f]{64}$/.test(nodeId) || typeof keyPath !== 'string') {
  process.stderr.write('fleet-iroh: config: missing or invalid --node or --key\n');
  process.exit(3);
}

if (process.env.FLEET_IROH_STUB_ARGV) {
  fs.writeFileSync(process.env.FLEET_IROH_STUB_ARGV, `${JSON.stringify(args)}\n`);
}

const failure = process.env.FLEET_IROH_STUB_FAIL;
if (failure) {
  const separator = failure.indexOf(':');
  const slug = separator < 0 ? failure : failure.slice(0, separator);
  const code = separator < 0 ? 1 : Number(failure.slice(separator + 1));
  // Exit only after the pipe has accepted the diagnostic; a timer races the controller's read.
  process.stderr.write(`fleet-iroh: ${slug}: stub failure\n`, () => {
    process.exit(Number.isInteger(code) && code > 0 ? code : 1);
  });
} else {
  startAgent();
}

function startAgent() {
  const agent = process.env.FLEET_AGENT_BIN;
  if (!agent) {
    process.stderr.write('fleet-iroh: agent-unavailable: FLEET_AGENT_BIN is not set\n');
    process.exit(7);
  }

  const child = spawn(agent, ['stdio'], { stdio: 'inherit' });
  for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP']) {
    process.on(signal, () => {
      try { child.kill(signal); } catch { /* already gone */ }
    });
  }
  child.on('error', () => {
    process.stderr.write('fleet-iroh: agent-unavailable: could not start FLEET_AGENT_BIN\n');
    process.exit(7);
  });
  child.on('exit', (code, signal) => {
    process.exit(signal === null ? code ?? 1 : 128);
  });
}
