/** Public API: configuration plus the fleet.agent.v1 controller. */

export {
  compileExcludes,
  configDirOf,
  configPaths,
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
  ExcludeMatcher,
  HostConfig,
  HostRegistry,
  HostRegistryEntry,
  ProjectConfigFile,
  SaveConfigOptions,
  Shell,
  WorkspaceConfig,
} from './config.js';
export { FleetError, friendlyErrorMessage } from './errors.js';
export { hostViews, selectHost } from './hosts.js';
export type { HostQuery, HostView } from './hosts.js';
export { backgroundPinTtlMs, prepareBackgroundRun, runWorkspace, syncForRun } from './run.js';
export type { PreparedBackgroundRun, RunOperations, RunOptions, RunResult, RunSyncMode, RunSyncSummary, SyncRunResult } from './run.js';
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
export type { Entry, ScannedWorkspace } from './protocol/workspace.js';
