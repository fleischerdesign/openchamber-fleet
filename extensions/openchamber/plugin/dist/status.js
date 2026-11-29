/** Human-readable replica state shared by the plugin card and the status section. */
function formatPoolBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0)
        return '0 B';
    const units = [
        ['TB', 1024 ** 4],
        ['GB', 1024 ** 3],
        ['MB', 1024 ** 2],
        ['KB', 1024],
    ];
    for (const [unit, size] of units) {
        if (bytes >= size) {
            const value = bytes / size;
            return `${value.toFixed(1).replace(/\.0$/, '')} ${unit}`;
        }
    }
    return `${bytes} B`;
}
/** Summarize a replica list for status lines; an unsupported agent keeps every pool field empty. */
export function poolSummary(input) {
    if (!input.supported || input.pool === null) {
        return {
            supported: false,
            total: 0,
            held: 0,
            label: '',
            maxReplicas: null,
            idleMs: null,
            replicas: [],
            store: null,
        };
    }
    const replicas = input.pool.replicas.map((replica) => ({ ...replica }));
    const held = replicas.filter((replica) => replica.state === 'HELD' || replica.state === 'SYNCING').length;
    const store = { ...input.pool.store };
    return {
        supported: true,
        total: replicas.length,
        held,
        label: `${replicas.length} replica${replicas.length === 1 ? '' : 's'} · ${held} held · ${formatPoolBytes(store.bytes)} store`,
        maxReplicas: input.pool.maxReplicas,
        idleMs: input.pool.idleMs,
        replicas,
        store,
    };
}
export function replicaState(input) {
    if (input.recovery === true) {
        return {
            label: 'Recovery needed',
            tone: 'error',
            nextStep: 'Run fleet_recover before the next sync.',
            tooltip: 'The last sync was interrupted; open Fleet recovery before syncing again.',
        };
    }
    if (input.state === 'UNMANAGED') {
        return {
            label: 'Unmanaged',
            tone: 'warning',
            nextStep: 'Adopt the existing root explicitly, or choose a different root.',
            tooltip: 'The remote root exists but is not managed by Fleet; a normal sync refuses to overwrite it.',
        };
    }
    if (!input.generation || input.generation <= 0) {
        return {
            label: 'Not synced',
            tone: 'warning',
            nextStep: 'Run fleet_sync plan, then apply.',
            tooltip: 'No replica has been synced yet.',
        };
    }
    return {
        label: 'Ready',
        tone: 'success',
        nextStep: 'No action needed.',
        tooltip: 'Workspace replica is ready. Local changes may still need a sync.',
    };
}
//# sourceMappingURL=status.js.map