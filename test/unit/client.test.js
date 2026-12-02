import assert from 'node:assert/strict';
import { PassThrough } from 'node:stream';
import { describe, test } from 'node:test';
import { AgentClient } from '../../dist/protocol/client.js';
import { CONTROL, DATA, FrameDecoder, decodeData, encodeControl } from '../../dist/protocol/frame.js';

function fakeTransport(maxData, minor = 3, capabilities = {
  'workspace.replicas@1': 1,
  'workspace.policy@1': 1,
  'workspace.invariant@1': 1,
}) {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  const frames = [];
  const decoder = new FrameDecoder();
  stdin.on('data', (chunk) => {
    for (const frame of decoder.feed(chunk)) {
      if (frame.kind === DATA) {
        frames.push(decodeData(frame.payload));
        continue;
      }
      if (frame.kind !== CONTROL) continue;
      const message = JSON.parse(frame.payload.toString('utf8'));
      if (message.method === 'session.initialize') {
        stdout.write(encodeControl({
          jsonrpc: '2.0',
          id: message.id,
          result: {
            protocol: { major: 1, minor },
            agent: { version: 'test', installationId: 'test', os: 'linux', arch: 'x64' },
            capabilities,
            limits: { maxControl: 1024 * 1024, maxData, maxStreams: 4 },
          },
        }));
      } else if (message.method === 'stream.end') {
        stdout.write(encodeControl({ jsonrpc: '2.0', id: message.id, result: { ok: true } }));
      } else if (message.method === 'test.error') {
        stdout.write(encodeControl({
          jsonrpc: '2.0',
          id: message.id,
          error: {
            code: 'REPLICA_POOL_EXHAUSTED',
            message: 'all replicas are claimed',
            retryable: true,
            data: { holders: [{ replicaId: 0, owner: 'other' }], maxReplicas: 1 },
          },
        }));
      }
    }
  });
  return {
    stdin,
    stdout,
    stderr,
    frames,
    kill() {
      stdin.destroy();
      stdout.destroy();
      stderr.destroy();
    },
  };
}

describe('protocol minor', () => {
  test('refuses an agent whose minor is not exactly 3', async () => {
    for (const minor of [0, 1, 2, 4]) {
      const transport = fakeTransport(4096, minor);
      await assert.rejects(
        AgentClient.connect(transport),
        (error) => error.code === 'UNSUPPORTED_PROTOCOL',
      );
      transport.kill();
    }
  });

  test('refuses a 1.3 agent without the one-contract capabilities, with no reconnect', async () => {
    let spawns = 0;
    const transport = fakeTransport(4096, 3, {
      'workspace.replicas@1': 1,
      'workspace.policy@1': 1,
    });
    await assert.rejects(
      AgentClient.connect({
        ...transport,
        kill() { spawns += 1; transport.kill(); },
      }),
      (error) => error.code === 'UNSUPPORTED_CAPABILITY',
    );
    assert.equal(spawns, 1, 'one connection, no fallback');
  });
});

describe('agent error details', () => {
  test('keeps structured error data and retryability', async () => {
    const transport = fakeTransport(4096);
    const client = await AgentClient.connect(transport);
    try {
      await assert.rejects(client.request('test.error', {}), (error) => {
        assert.equal(error.code, 'REPLICA_POOL_EXHAUSTED');
        assert.equal(error.retryable, true);
        assert.equal(error.details.maxReplicas, 1);
        assert.equal(error.details.holders[0].replicaId, 0);
        return true;
      });
    } finally {
      client.close();
    }
  });
});

describe('negotiated data limit', () => {
  test('upload chunks at the smaller advertised maxData', async () => {
    const transport = fakeTransport(4096);
    const client = await AgentClient.connect(transport);
    try {
      const payload = Buffer.alloc(20_000, 0x61);
      await client.upload(1, payload);
      assert.ok(transport.frames.length > 1);
      assert.ok(transport.frames.every((frame) => frame.bytes.length <= 4096 - 12));
      assert.deepEqual(Buffer.concat(transport.frames.map((frame) => frame.bytes)), payload);
    } finally {
      client.close();
    }
  });

  test('a maxData that cannot carry the stream header is refused', async () => {
    const transport = fakeTransport(12);
    try {
      await assert.rejects(
        AgentClient.connect(transport),
        /cannot carry a stream header/,
      );
    } finally {
      transport.kill();
    }
  });
});
describe('transport diagnostics', () => {
  test('a transport that ends during initialize reports sanitized stderr', async () => {
    const stdin = new PassThrough();
    const stdout = new PassThrough();
    const stderr = new PassThrough();
    stdin.on('data', () => {
      stderr.write('\u001b[31mssh: connect to host 10.0.0.9 port 22: Connection timed out\u001b[0m\r\n');
      setImmediate(() => stdout.end());
    });
    const transport = {
      stdin,
      stdout,
      stderr,
      kill() {
        stdin.destroy();
        stdout.destroy();
        stderr.destroy();
      },
    };
    await assert.rejects(AgentClient.connect(transport), (error) => {
      assert.equal(error.code, 'INVALID_FRAME');
      assert.match(error.message, /agent connection failed: ssh: connect to host 10\.0\.0\.9 port 22: Connection timed out/);
      assert.doesNotMatch(error.message, /\u001b|\r/);
      return true;
    });
  });
});
