/** Routes background work to the detached supervisor when it is available. */

import type { HostConfig, WorkspaceConfig } from '../config.js';
import { AgentError } from '../protocol/errors.js';
import { connectSsh, unpinManifest } from '../protocol/operations.js';
import {
  InProcessJobRegistry,
  connectOptionsOf,
  type JobExecutor,
  type StartJobInput,
} from './in-process-jobs.js';
import { SupervisedJobRegistry, type SupervisedJobOptions } from './supervised.js';
import type { PluginContext, StoredJob } from './types.js';

export interface BackgroundJobsOptions {
  readonly inProcess?: InProcessJobRegistry;
  readonly supervised?: SupervisedJobRegistry;
  readonly supervisedOptions?: SupervisedJobOptions;
  readonly executor?: JobExecutor;
  /** Connection used only to release a preparatory manifest pin; tests inject it. */
  readonly connect?: typeof connectSsh;
  readonly warn?: (message: string) => void;
}

export class BackgroundJobs {
  private readonly inProcess: InProcessJobRegistry;
  private readonly supervised: SupervisedJobRegistry;
  private readonly connect: typeof connectSsh;
  private readonly warn: (message: string) => void;
  private readonly deletion = new AbortController();

  constructor(
    private readonly ctx: PluginContext,
    agentPath: string,
    options: BackgroundJobsOptions = {},
  ) {
    this.inProcess = options.inProcess ?? new InProcessJobRegistry(ctx, agentPath, options.executor);
    this.supervised = options.supervised ?? new SupervisedJobRegistry(ctx, options.supervisedOptions);
    this.connect = options.connect ?? connectSsh;
    this.warn = options.warn ?? ((message) => console.warn(message));
  }

  async start(input: StartJobInput): Promise<StoredJob> {
    let detached: StoredJob | null;
    try {
      detached = await this.supervised.start(input);
    } catch (error) {
      // The pin belongs to the controller path that will not run now; the caller
      // still sees the original supervisor error.
      await this.releasePin(input);
      throw error;
    }
    if (detached) return detached;
    // The runtime-bound path claims immediately, so the preparatory pin is no
    // longer needed; an in-process job never waits in a detached queue.
    await this.releasePin(input);
    return this.inProcess.start(input);
  }

  private async releasePin(input: StartJobInput): Promise<void> {
    if (input.pinId === undefined) return;
    try {
      const client = await this.connect(input.host, connectOptionsOf(input));
      try {
        await unpinManifest(client, { workspaceId: input.config.name, pinId: input.pinId });
      } finally {
        client.close();
      }
    } catch (error) {
      // Best effort: the pin expires on its own and must not change the job outcome.
      const reason = error instanceof Error ? error.message : String(error);
      this.warn(`[openchamber-fleet] unpin ${input.pinId} failed for ${input.host.alias}: ${reason}`);
    }
  }

  async status(jobId: string, sessionID: string): Promise<StoredJob | null> {
    const detached = await this.supervised.status(jobId, sessionID);
    if (detached) return detached;
    return this.inProcess.status(jobId, sessionID).catch((error: unknown) => {
      if (error instanceof AgentError && error.code === 'OPERATION_UNKNOWN') return null;
      throw error;
    });
  }

  async list(sessionID: string): Promise<StoredJob[]> {
    const [detached, inProcess] = await Promise.all([
      this.supervised.list(sessionID),
      this.inProcess.list(sessionID),
    ]);
    const merged = new Map<string, StoredJob>();
    for (const record of [...inProcess, ...detached]) merged.set(record.key, record);
    return [...merged.values()].sort((left, right) => right.startedAt - left.startedAt).slice(0, 50);
  }

  async cancel(jobId: string, sessionID: string): Promise<StoredJob> {
    const detached = await this.supervised.status(jobId, sessionID);
    if (detached?.supervised === true) {
      const cancelled = await this.supervised.cancel(jobId, sessionID);
      if (cancelled) return cancelled;
    }
    return this.inProcess.cancel(jobId, sessionID);
  }

  async cancelSession(sessionID: string): Promise<void> {
    await this.supervised.cancelSession(sessionID);
    await this.inProcess.cancelSession(sessionID);
  }

  async recoverInterrupted(): Promise<void> {
    await this.inProcess.recoverInterrupted();
    await this.supervised.recover();
  }

  watchSessionDeletion(): void {
    if (!this.ctx.event) return;
    void (async () => {
      try {
        for await (const event of this.ctx.event!.subscribe({ types: ['session.deleted'], signal: this.deletion.signal })) {
          const sessionID = event.data?.sessionID;
          if (typeof sessionID === 'string') await this.cancelSession(sessionID);
        }
      } catch {
        // Normal plugin cleanup aborts the subscription.
      }
    })();
  }

  async cleanup(): Promise<void> {
    this.deletion.abort();
    await this.inProcess.cleanup();
    this.supervised.cleanup();
  }
}
