/** Public API: configuration plus the tug.agent.v1 controller. */

export {
  compileExcludes,
  configDirOf,
  configPaths,
  createProjectFromRegistry,
  defaultRemoteRoot,
  defaultWorkspaceName,
  initProjectConfig,
  loadConfig,
  loadConfigDocuments,
  loadHostRegistry,
  loadProjectConfig,
  saveConfigDocuments,
} from './config.js';
export type {
  ConfigDocuments,
  ConfigPaths,
  CreatedProject,
  CreateProjectFromRegistryOptions,
  ExcludeMatcher,
  HostConfig,
  HostRegistry,
  HostRegistryEntry,
  ProjectConfigFile,
  ProjectCreationDescriptor,
  SaveConfigOptions,
  Shell,
  WorkspaceConfig,
} from './config.js';
export { TugError, friendlyErrorMessage } from './errors.js';
export { hostViews, selectHost } from './hosts.js';
export type { HostQuery, HostView } from './hosts.js';
export { backgroundPinTtlMs, prepareBackgroundRun, runWorkspace, syncForRun } from './run.js';
export type { PreparedBackgroundRun, RunOperations, RunOptions, RunResult, RunSyncMode, RunSyncSummary, SyncRunResult } from './run.js';
export { PhaseTimings, RUN_PHASES, emitTimings, formatScanStats, formatTimings } from './timing.js';
export type { PhaseTimingSink, RunPhase, RunTimings } from './timing.js';
export {
  PROCESS_SCAN_SCRIPT,
  inspectProcesses,
  joinProcessScan,
  parseProcessScan,
  processScanArgv,
  replicaIdForPath,
  unavailableProcessReport,
} from './processes.js';
export type { ProcessMatch, ProcessReport, ProcessScan } from './processes.js';
export { emptyScanStats, mergeScanStats } from './protocol/workspace.js';
export type { ScanStats } from './protocol/workspace.js';
export { replicaState } from './status.js';
export type { ReplicaState, ReplicaStateInput, ReplicaTone } from './status.js';
export { AgentClient } from './protocol/client.js';
export type { AgentInfo, CollectOptions } from './protocol/client.js';
export { acquireClaim, processOwner } from './protocol/claim.js';
export type { ClaimOptions, ReplicaClaim } from './protocol/claim.js';
export { AgentError, exitCodeFor } from './protocol/errors.js';
export {
  artifactTarget,
  canonicalArtifactTarget,
  connectHost,
  connectProcess,
  connectSsh,
  execCommand,
  fetchArtifact,
  ensureReplica,
  inspectRecovery,
  listWorkspaces,
  localDigest,
  openWorkspace,
  openWorkspaceUnmanaged,
  ownershipDigest,
  pinManifest,
  poolStatus,
  recoverWorkspace,
  removeWorkspace,
  resolveReadReplica,
  startExecCommand,
  status,
  storeGc,
  syncWorkspace,
  unpinManifest,
} from './protocol/operations.js';
export type {
  AdminWorkspace,
  AdminWorkspaceList,
  AdminWorkspaceRemove,
  AdminWorkspaceReplica,
  ExecHandle,
  ExecOptions,
  ExecProgress,
  ExecResult,
  FetchOptions,
  FetchProgress,
  FetchResult,
  Host,
  MaterializedClaim,
  OwnershipEntry,
  PinInfo,
  RecoveryInfo,
  ReplicaInfo,
  ReplicaPoolInfo,
  StartExecResult,
  StoreGcResult,
  SyncOptions,
  SyncPolicy,
  SyncProgress,
  SyncSummary,
  SweepSkip,
  WorkspaceInfo,
} from './protocol/operations.js';
export {
  CONTROL,
  DATA,
  DATA_HEADER_BYTES,
  MAX_CONTROL,
  MAX_DATA,
  MAX_DATA_BYTES,
  FrameDecoder,
  decodeData,
  encodeControl,
  encodeData,
  encodeFrame,
} from './protocol/frame.js';
export type { DataHeader, Frame } from './protocol/frame.js';
export {
  IROH_CONNECT_TIMEOUT_MS,
  IROH_DEFAULT_RELAY,
  connectionOptionsFor,
  endpointFields,
  endpointIdentity,
  irohArgs,
  irohHelperPath,
  irohKeyPath,
  irohTransport,
  irohTransportPaths,
  openTransport,
  sshArgs,
  spawnTransport,
  sshTransport,
} from './protocol/transport.js';
export type {
  AgentTransport,
  HostTransport,
  IrohTransport,
  OpenTransportOptions,
  SshTarget,
  SshTransport,
} from './protocol/transport.js';
export { manifestDigest, scanWorkspace, sha256File } from './protocol/workspace.js';
export type { Entry, ScanOptions, ScannedWorkspace } from './protocol/workspace.js';
export {
  createFileScanCacheStore,
  decodeScanCache,
  encodeScanCache,
  identityOf,
  RACY_MARGIN_MS,
  sameIdentity,
  scanCacheFileName,
  storable,
} from './protocol/scan-cache.js';
export type {
  CacheLoad,
  CachedFile,
  FileIdentity,
  ScanCacheStore,
  ScanRoot,
} from './protocol/scan-cache.js';
