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
export { AgentClient } from './v1/client.js';
export type { AgentInfo, CollectOptions } from './v1/client.js';
export { acquireClaim, processOwner } from './v1/claim.js';
export type { ClaimOptions, ReplicaClaim } from './v1/claim.js';
export { AgentError, exitCodeFor } from './v1/errors.js';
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
} from './v1/operations.js';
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
} from './v1/operations.js';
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
} from './v1/frame.js';
export type { DataHeader, Frame } from './v1/frame.js';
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
} from './v1/transport.js';
export type {
  AgentTransport,
  HostTransport,
  IrohTransport,
  OpenTransportOptions,
  SshTarget,
  SshTransport,
} from './v1/transport.js';
export { manifestDigest, scanWorkspace, sha256File } from './v1/workspace.js';
export type { Entry, ScannedWorkspace } from './v1/workspace.js';
