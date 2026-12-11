import type {
  AckRunEventsResponse,
  AppError,
  CancelRequestResponse,
  CancelRunResponse,
  ClearHistoryResponse,
  CliCandidate,
  CliStatus,
  ConsentState,
  DirectoryLookupResponse,
  DirectoryResponse,
  ErrorCode,
  ExportHistoryResponse,
  FavoriteServer,
  FavoritesResponse,
  HistoryEntry,
  HistoryListResponse,
  ImportLegacyResponse,
  LegacyCandidate,
  ListNearbyResponse,
  MeasurementResult,
  OpenSessionResponse,
  OpenUrlResponse,
  Phase,
  ProbeCliResponse,
  RunEvent,
  RunEventPayload,
  RunStatusSnapshot,
  Server,
  ServerChoice,
  Settings,
  SettingsResponse,
  SetupLinkInfo,
  SetupState,
  StartRunResponse,
  Terminal,
} from "./wire.generated";

const ERROR_CODES = new Set<ErrorCode>([
  "consentRequired",
  "providerDisabled",
  "directoryDisabled",
  "cliMissing",
  "cliWrongPublisher",
  "cliUnsupported",
  "cliBlocked",
  "containmentUnavailable",
  "busy",
  "shuttingDown",
  "invalidInput",
  "spawnFailed",
  "startupTimeout",
  "stallTimeout",
  "runTimeout",
  "outputIncomplete",
  "protocolError",
  "serverMismatch",
  "serverUnavailable",
  "rateLimited",
  "networkUnavailable",
  "providerRejected",
  "directoryUnavailable",
  "directoryForbidden",
  "directoryInvalidResponse",
  "storageFailed",
  "exportFailed",
]);

function isObj(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function isStr(v: unknown): v is string {
  return typeof v === "string";
}

function isBool(v: unknown): v is boolean {
  return typeof v === "boolean";
}

function isSafeInt(v: unknown): v is number {
  return typeof v === "number" && Number.isSafeInteger(v) && v >= 0;
}

function isFiniteNum(v: unknown): v is number {
  return typeof v === "number" && Number.isFinite(v);
}

function isNullableStr(v: unknown): v is string | null {
  return v === null || typeof v === "string";
}

function isNullableFiniteNum(v: unknown): v is number | null {
  return v === null || (typeof v === "number" && Number.isFinite(v));
}

function isNullableSafeInt(v: unknown): v is number | null {
  return v === null || isSafeInt(v);
}

function fail(msg: string): never {
  throw new Error(`Wire decode error: ${msg}`);
}

export function decodeServer(raw: unknown): Server {
  if (!isObj(raw)) fail("Server must be object");
  if (!isStr(raw.id)) fail("Server.id must be string");
  if (!isNullableStr(raw.name)) fail("Server.name must be string|null");
  if (!isNullableStr(raw.city)) fail("Server.city must be string|null");
  if (!isNullableStr(raw.country)) fail("Server.country must be string|null");
  if (!isNullableFiniteNum(raw.distanceKm)) fail("Server.distanceKm must be number|null");
  return {
    id: raw.id,
    name: raw.name,
    city: raw.city,
    country: raw.country,
    distanceKm: raw.distanceKm,
  };
}

export function decodeServerChoice(raw: unknown): ServerChoice {
  if (!isObj(raw) || !isStr(raw.kind)) fail("ServerChoice must have kind");
  switch (raw.kind) {
    case "automatic":
      return { kind: "automatic" };
    case "nearby":
    case "directory":
    case "manualVerified":
    case "manualUnverified":
      if (!isStr(raw.serverId)) fail("ServerChoice.serverId must be string");
      return { kind: raw.kind, serverId: raw.serverId };
    default:
      fail(`unknown ServerChoice.kind ${raw.kind}`);
  }
}

function decodePhase(raw: unknown): Phase {
  if (raw === "ping" || raw === "download" || raw === "upload") return raw;
  fail("invalid Phase");
}

export function decodeAppError(raw: unknown): AppError {
  if (!isObj(raw)) fail("AppError must be object");
  if (!isStr(raw.code) || !ERROR_CODES.has(raw.code as ErrorCode)) {
    fail("invalid AppError.code");
  }
  if (!isBool(raw.retryable)) fail("AppError.retryable must be boolean");
  if (!isNullableStr(raw.detail)) fail("AppError.detail must be string|null");
  if (!isNullableSafeInt(raw.retryAfterMs)) {
    fail("AppError.retryAfterMs must be safe int|null");
  }
  return {
    code: raw.code as ErrorCode,
    retryable: raw.retryable,
    detail: raw.detail,
    retryAfterMs: raw.retryAfterMs,
  };
}

export function decodeMeasurementResult(raw: unknown): MeasurementResult {
  if (!isObj(raw)) fail("MeasurementResult must be object");
  if (!isStr(raw.runId) || !isStr(raw.timestamp)) fail("MeasurementResult IDs/timestamp");
  if (
    !isFiniteNum(raw.downloadMbps) ||
    !isFiniteNum(raw.uploadMbps) ||
    !isFiniteNum(raw.idleLatencyMs)
  ) {
    fail("MeasurementResult core metrics must be finite numbers");
  }
  if (
    !isNullableFiniteNum(raw.jitterMs) ||
    !isNullableFiniteNum(raw.downloadLatencyMs) ||
    !isNullableFiniteNum(raw.uploadLatencyMs) ||
    !isNullableFiniteNum(raw.packetLossPct)
  ) {
    fail("MeasurementResult optional metrics invalid");
  }
  const server = raw.server === null ? null : decodeServer(raw.server);
  if (!isNullableStr(raw.isp) || !isNullableStr(raw.resultUrl)) {
    fail("MeasurementResult metadata invalid");
  }
  return {
    runId: raw.runId,
    timestamp: raw.timestamp,
    downloadMbps: raw.downloadMbps,
    uploadMbps: raw.uploadMbps,
    idleLatencyMs: raw.idleLatencyMs,
    jitterMs: raw.jitterMs,
    downloadLatencyMs: raw.downloadLatencyMs,
    uploadLatencyMs: raw.uploadLatencyMs,
    packetLossPct: raw.packetLossPct,
    server,
    isp: raw.isp,
    resultUrl: raw.resultUrl,
  };
}

export function decodeTerminal(raw: unknown): Terminal {
  if (!isObj(raw) || !isStr(raw.kind)) fail("Terminal must have kind");
  switch (raw.kind) {
    case "succeeded": {
      const result = decodeMeasurementResult(raw.result);
      if (raw.history !== "saved" && raw.history !== "disabled" && raw.history !== "failed") {
        fail("Terminal.history invalid");
      }
      return { kind: "succeeded", result, history: raw.history };
    }
    case "cancelled": {
      if (raw.reason !== "user" && raw.reason !== "shutdown" && raw.reason !== "detached") {
        fail("Terminal.reason invalid");
      }
      return { kind: "cancelled", reason: raw.reason };
    }
    case "failed":
      return { kind: "failed", error: decodeAppError(raw.error) };
    default:
      fail("unknown Terminal.kind");
  }
}

export function decodeRunEvent(raw: unknown): RunEvent {
  if (!isObj(raw)) fail("RunEvent must be object");
  if (raw.schemaVersion !== 1) fail("RunEvent.schemaVersion must be 1");
  if (!isStr(raw.requestId) || !isStr(raw.runId)) fail("RunEvent IDs must be strings");
  if (!isSafeInt(raw.seq) || !isSafeInt(raw.elapsedMs)) {
    fail("RunEvent seq/elapsedMs must be safe integers");
  }
  if (!isObj(raw.event) || !isStr(raw.event.kind)) fail("RunEvent.event invalid");
  const ev = raw.event;
  let payload: RunEventPayload;
  switch (ev.kind) {
    case "started":
      payload = { kind: "started", choice: decodeServerChoice(ev.choice) };
      break;
    case "server":
      if (!isNullableStr(ev.isp)) fail("server.isp invalid");
      payload = {
        kind: "server",
        server: ev.server === null ? null : decodeServer(ev.server),
        isp: ev.isp,
      };
      break;
    case "phase":
      payload = { kind: "phase", phase: decodePhase(ev.phase) };
      break;
    case "ping":
      if (!isFiniteNum(ev.latencyMs) || !isNullableFiniteNum(ev.jitterMs)) {
        fail("ping payload invalid");
      }
      payload = { kind: "ping", latencyMs: ev.latencyMs, jitterMs: ev.jitterMs };
      break;
    case "sample":
      if (ev.phase !== "download" && ev.phase !== "upload") fail("sample.phase invalid");
      if (
        !isFiniteNum(ev.mbps) ||
        !isNullableFiniteNum(ev.progress) ||
        !isNullableFiniteNum(ev.loadedLatencyMs)
      ) {
        fail("sample metrics invalid");
      }
      payload = {
        kind: "sample",
        phase: ev.phase,
        mbps: ev.mbps,
        progress: ev.progress,
        loadedLatencyMs: ev.loadedLatencyMs,
      };
      break;
    case "terminal":
      payload = { kind: "terminal", outcome: decodeTerminal(ev.outcome) };
      break;
    default:
      fail(`unknown RunEventPayload.kind ${ev.kind}`);
  }
  return {
    schemaVersion: 1,
    requestId: raw.requestId,
    runId: raw.runId,
    seq: raw.seq,
    elapsedMs: raw.elapsedMs,
    event: payload,
  };
}

export function decodeOpenSessionResponse(raw: unknown): OpenSessionResponse {
  if (!isObj(raw) || !isStr(raw.sessionToken) || !isStr(raw.appVersion) || !isStr(raw.platform)) {
    fail("OpenSessionResponse invalid");
  }
  return {
    sessionToken: raw.sessionToken,
    appVersion: raw.appVersion,
    platform: raw.platform,
  };
}

function decodeConsentState(raw: unknown): ConsentState {
  if (!isObj(raw)) fail("ConsentState must be object");
  if (
    !isBool(raw.accepted) ||
    !isStr(raw.provider) ||
    !isSafeInt(raw.revision) ||
    !isNullableStr(raw.acceptedAtUtc) ||
    !isBool(raw.needsRefresh)
  ) {
    fail("ConsentState fields invalid");
  }
  return {
    accepted: raw.accepted,
    provider: raw.provider,
    revision: raw.revision,
    acceptedAtUtc: raw.acceptedAtUtc,
    needsRefresh: raw.needsRefresh,
  };
}

function decodeCliCandidate(raw: unknown): CliCandidate {
  if (!isObj(raw) || !isStr(raw.path) || !isSafeInt(raw.fileSize)) {
    fail("CliCandidate invalid");
  }
  if (
    raw.source !== "approved" &&
    raw.source !== "pathEnv" &&
    raw.source !== "platformLocation" &&
    raw.source !== "userSelected"
  ) {
    fail("CliCandidate.source invalid");
  }
  return { path: raw.path, source: raw.source, fileSize: raw.fileSize };
}

function decodeCliStatus(raw: unknown): CliStatus {
  if (!isObj(raw) || !isStr(raw.status)) fail("CliStatus invalid");
  const validStatuses = [
    "unconfigured",
    "candidatePendingApproval",
    "approvedUnprobed",
    "ready",
    "missing",
    "unsupported",
    "wrongPublisher",
    "blocked",
  ];
  if (!validStatuses.includes(raw.status)) fail("CliStatus.status invalid");
  if (
    !isNullableStr(raw.approvedPath) ||
    !isNullableStr(raw.resolvedPath) ||
    !isNullableStr(raw.version) ||
    !Array.isArray(raw.detectedCandidates)
  ) {
    fail("CliStatus fields invalid");
  }
  return {
    status: raw.status as CliStatus["status"],
    approvedPath: raw.approvedPath,
    resolvedPath: raw.resolvedPath,
    detectedCandidates: raw.detectedCandidates.map(decodeCliCandidate),
    version: raw.version,
    lastError: raw.lastError === null ? null : decodeAppError(raw.lastError),
  };
}

function decodeSetupLinkInfo(raw: unknown): SetupLinkInfo {
  if (!isObj(raw) || !isStr(raw.id) || !isStr(raw.host)) fail("SetupLinkInfo invalid");
  if (
    raw.id !== "cliDownload" &&
    raw.id !== "eula" &&
    raw.id !== "terms" &&
    raw.id !== "privacy"
  ) {
    fail("SetupLinkInfo.id invalid");
  }
  return { id: raw.id, host: raw.host };
}

function decodeLegacyCandidate(raw: unknown): LegacyCandidate {
  if (!isObj(raw) || !isStr(raw.path) || !isBool(raw.exists)) fail("LegacyCandidate invalid");
  if (raw.kind !== "settings" && raw.kind !== "history") fail("LegacyCandidate.kind invalid");
  return { kind: raw.kind, path: raw.path, exists: raw.exists };
}

export function decodeSetupState(raw: unknown): SetupState {
  if (!isObj(raw) || !isStr(raw.requestId)) fail("SetupState invalid");
  if (
    !isBool(raw.providerEnabled) ||
    !isBool(raw.directoryEnabled) ||
    !Array.isArray(raw.setupLinks) ||
    !Array.isArray(raw.legacyCandidates)
  ) {
    fail("SetupState fields invalid");
  }
  return {
    requestId: raw.requestId,
    consent: decodeConsentState(raw.consent),
    cli: decodeCliStatus(raw.cli),
    providerEnabled: raw.providerEnabled,
    directoryEnabled: raw.directoryEnabled,
    setupLinks: raw.setupLinks.map(decodeSetupLinkInfo),
    legacyCandidates: raw.legacyCandidates.map(decodeLegacyCandidate),
  };
}

export function decodeProbeCliResponse(raw: unknown): ProbeCliResponse {
  if (!isObj(raw) || !isStr(raw.requestId)) fail("ProbeCliResponse invalid");
  return { requestId: raw.requestId, cli: decodeCliStatus(raw.cli) };
}

export function decodeListNearbyResponse(raw: unknown): ListNearbyResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !Array.isArray(raw.servers)) {
    fail("ListNearbyResponse invalid");
  }
  return { requestId: raw.requestId, servers: raw.servers.map(decodeServer) };
}

export function decodeDirectoryResponse(raw: unknown): DirectoryResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !Array.isArray(raw.servers)) {
    fail("DirectoryResponse invalid");
  }
  if (raw.status !== "ok" && raw.status !== "empty" && raw.status !== "notFound") {
    fail("DirectoryResponse.status invalid");
  }
  return {
    requestId: raw.requestId,
    servers: raw.servers.map(decodeServer),
    status: raw.status,
  };
}

export function decodeDirectoryLookupResponse(raw: unknown): DirectoryLookupResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isBool(raw.found)) {
    fail("DirectoryLookupResponse invalid");
  }
  return {
    requestId: raw.requestId,
    found: raw.found,
    server: raw.server === null ? null : decodeServer(raw.server),
  };
}

export function decodeCancelRequestResponse(raw: unknown): CancelRequestResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isBool(raw.cancelled)) {
    fail("CancelRequestResponse invalid");
  }
  return { requestId: raw.requestId, cancelled: raw.cancelled };
}

export function decodeStartRunResponse(raw: unknown): StartRunResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isStr(raw.runId)) {
    fail("StartRunResponse invalid");
  }
  return {
    requestId: raw.requestId,
    runId: raw.runId,
    choice: decodeServerChoice(raw.choice),
  };
}

export function decodeAckRunEventsResponse(raw: unknown): AckRunEventsResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isStr(raw.runId) || !isSafeInt(raw.ackedSeq)) {
    fail("AckRunEventsResponse invalid");
  }
  return { requestId: raw.requestId, runId: raw.runId, ackedSeq: raw.ackedSeq };
}

export function decodeCancelRunResponse(raw: unknown): CancelRunResponse {
  if (
    !isObj(raw) ||
    !isStr(raw.requestId) ||
    !isStr(raw.runId) ||
    !isBool(raw.accepted) ||
    !isBool(raw.alreadyTerminal)
  ) {
    fail("CancelRunResponse invalid");
  }
  return {
    requestId: raw.requestId,
    runId: raw.runId,
    accepted: raw.accepted,
    alreadyTerminal: raw.alreadyTerminal,
  };
}

export function decodeRunStatusSnapshot(raw: unknown): RunStatusSnapshot {
  if (!isObj(raw) || !isStr(raw.requestId)) fail("RunStatusSnapshot invalid");
  const validStates = ["idle", "accepted", "spawning", "running", "resolving", "terminal"];
  if (!isStr(raw.state) || !validStates.includes(raw.state)) fail("RunStatusSnapshot.state invalid");
  if (
    !isNullableStr(raw.runId) ||
    !isNullableStr(raw.startRequestId) ||
    !isBool(raw.stopping) ||
    !isSafeInt(raw.lastSeq) ||
    !isSafeInt(raw.elapsedMs) ||
    !isNullableStr(raw.isp) ||
    !isNullableFiniteNum(raw.idleLatencyMs) ||
    !isNullableFiniteNum(raw.jitterMs) ||
    !isNullableFiniteNum(raw.downloadMbps) ||
    !isNullableFiniteNum(raw.downloadProgress) ||
    !isNullableFiniteNum(raw.downloadLatencyMs) ||
    !isNullableFiniteNum(raw.uploadMbps) ||
    !isNullableFiniteNum(raw.uploadProgress) ||
    !isNullableFiniteNum(raw.uploadLatencyMs)
  ) {
    fail("RunStatusSnapshot fields invalid");
  }
  return {
    requestId: raw.requestId,
    runId: raw.runId,
    startRequestId: raw.startRequestId,
    choice: raw.choice === null ? null : decodeServerChoice(raw.choice),
    state: raw.state as RunStatusSnapshot["state"],
    stopping: raw.stopping,
    lastSeq: raw.lastSeq,
    elapsedMs: raw.elapsedMs,
    phase: raw.phase === null ? null : decodePhase(raw.phase),
    server: raw.server === null ? null : decodeServer(raw.server),
    isp: raw.isp,
    idleLatencyMs: raw.idleLatencyMs,
    jitterMs: raw.jitterMs,
    downloadMbps: raw.downloadMbps,
    downloadProgress: raw.downloadProgress,
    downloadLatencyMs: raw.downloadLatencyMs,
    uploadMbps: raw.uploadMbps,
    uploadProgress: raw.uploadProgress,
    uploadLatencyMs: raw.uploadLatencyMs,
    terminal: raw.terminal === null ? null : decodeTerminal(raw.terminal),
  };
}

function decodeSettings(raw: unknown): Settings {
  if (!isObj(raw)) fail("Settings must be object");
  if (
    !isBool(raw.plainUi) ||
    !isBool(raw.accentColors) ||
    !isBool(raw.autoRange) ||
    !isBool(raw.keepHistory) ||
    !isNullableStr(raw.lastAutoServer)
  ) {
    fail("Settings boolean/label fields invalid");
  }
  if (raw.measurementDecimals !== 0 && raw.measurementDecimals !== 1 && raw.measurementDecimals !== 2) {
    fail("Settings.measurementDecimals invalid");
  }
  if (raw.colorScheme !== "system" && raw.colorScheme !== "light" && raw.colorScheme !== "dark") {
    fail("Settings.colorScheme invalid");
  }
  if (raw.language !== "system" && raw.language !== "en" && raw.language !== "it") {
    fail("Settings.language invalid");
  }
  return {
    plainUi: raw.plainUi,
    accentColors: raw.accentColors,
    autoRange: raw.autoRange,
    measurementDecimals: raw.measurementDecimals,
    colorScheme: raw.colorScheme,
    keepHistory: raw.keepHistory,
    language: raw.language,
    lastAutoServer: raw.lastAutoServer,
  };
}

export function decodeSettingsResponse(raw: unknown): SettingsResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isObj(raw.runtimeOverrides)) {
    fail("SettingsResponse invalid");
  }
  const ov = raw.runtimeOverrides;
  if (
    !(ov.plainUi === null || isBool(ov.plainUi)) ||
    !(ov.accentColors === null || isBool(ov.accentColors))
  ) {
    fail("SettingsResponse.runtimeOverrides invalid");
  }
  return {
    requestId: raw.requestId,
    settings: decodeSettings(raw.settings),
    runtimeOverrides: { plainUi: ov.plainUi, accentColors: ov.accentColors },
  };
}

function decodeHistoryEntry(raw: unknown): HistoryEntry {
  if (!isObj(raw)) fail("HistoryEntry must be object");
  if (
    !isStr(raw.runId) ||
    !isStr(raw.provider) ||
    !isStr(raw.timestampUtc) ||
    !isStr(raw.ingestedAtUtc) ||
    !isNullableFiniteNum(raw.downloadMbps) ||
    !isNullableFiniteNum(raw.uploadMbps) ||
    !isNullableFiniteNum(raw.idleLatencyMs) ||
    !isNullableFiniteNum(raw.jitterMs) ||
    !isNullableFiniteNum(raw.downloadLatencyMs) ||
    !isNullableFiniteNum(raw.uploadLatencyMs) ||
    !isNullableFiniteNum(raw.packetLossPct) ||
    !isNullableStr(raw.serverId) ||
    !isNullableStr(raw.serverName) ||
    !isNullableStr(raw.serverCity) ||
    !isNullableStr(raw.serverCountry) ||
    !isNullableStr(raw.legacyServerLabel) ||
    !isNullableStr(raw.isp) ||
    !isNullableStr(raw.resultHost) ||
    !isBool(raw.hasResultUrl)
  ) {
    fail("HistoryEntry fields invalid");
  }
  return {
    runId: raw.runId,
    provider: raw.provider,
    timestampUtc: raw.timestampUtc,
    ingestedAtUtc: raw.ingestedAtUtc,
    downloadMbps: raw.downloadMbps,
    uploadMbps: raw.uploadMbps,
    idleLatencyMs: raw.idleLatencyMs,
    jitterMs: raw.jitterMs,
    downloadLatencyMs: raw.downloadLatencyMs,
    uploadLatencyMs: raw.uploadLatencyMs,
    packetLossPct: raw.packetLossPct,
    serverId: raw.serverId,
    serverName: raw.serverName,
    serverCity: raw.serverCity,
    serverCountry: raw.serverCountry,
    legacyServerLabel: raw.legacyServerLabel,
    isp: raw.isp,
    resultHost: raw.resultHost,
    hasResultUrl: raw.hasResultUrl,
  };
}

export function decodeHistoryListResponse(raw: unknown): HistoryListResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !Array.isArray(raw.entries)) {
    fail("HistoryListResponse invalid");
  }
  return { requestId: raw.requestId, entries: raw.entries.map(decodeHistoryEntry) };
}

export function decodeClearHistoryResponse(raw: unknown): ClearHistoryResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isSafeInt(raw.clearedCount)) {
    fail("ClearHistoryResponse invalid");
  }
  return { requestId: raw.requestId, clearedCount: raw.clearedCount };
}

export function decodeImportLegacyResponse(raw: unknown): ImportLegacyResponse {
  if (
    !isObj(raw) ||
    !isStr(raw.requestId) ||
    !isSafeInt(raw.importedRows) ||
    !isSafeInt(raw.skippedRows) ||
    !isSafeInt(raw.duplicateRows) ||
    !isBool(raw.importedSettings) ||
    !Array.isArray(raw.invalidFiles) ||
    !Array.isArray(raw.warnings) ||
    !raw.invalidFiles.every(isStr) ||
    !raw.warnings.every(isStr)
  ) {
    fail("ImportLegacyResponse invalid");
  }
  return {
    requestId: raw.requestId,
    importedRows: raw.importedRows,
    skippedRows: raw.skippedRows,
    duplicateRows: raw.duplicateRows,
    importedSettings: raw.importedSettings,
    invalidFiles: raw.invalidFiles,
    warnings: raw.warnings,
  };
}

function decodeFavoriteServer(raw: unknown): FavoriteServer {
  if (!isObj(raw)) fail("FavoriteServer must be object");
  if (
    !isStr(raw.provider) ||
    !isStr(raw.serverId) ||
    !isNullableStr(raw.serverName) ||
    !isNullableStr(raw.serverCity) ||
    !isNullableStr(raw.serverCountry) ||
    !isStr(raw.createdAtUtc) ||
    !isStr(raw.updatedAtUtc)
  ) {
    fail("FavoriteServer fields invalid");
  }
  if (
    raw.source !== "nearby" &&
    raw.source !== "directory" &&
    raw.source !== "manualVerified" &&
    raw.source !== "manualUnverified"
  ) {
    fail("FavoriteServer.source invalid");
  }
  if (raw.verification !== "listed" && raw.verification !== "verified" && raw.verification !== "unverified") {
    fail("FavoriteServer.verification invalid");
  }
  return {
    provider: raw.provider,
    serverId: raw.serverId,
    serverName: raw.serverName,
    serverCity: raw.serverCity,
    serverCountry: raw.serverCountry,
    source: raw.source,
    verification: raw.verification,
    createdAtUtc: raw.createdAtUtc,
    updatedAtUtc: raw.updatedAtUtc,
  };
}

export function decodeFavoritesResponse(raw: unknown): FavoritesResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !Array.isArray(raw.favorites)) {
    fail("FavoritesResponse invalid");
  }
  return { requestId: raw.requestId, favorites: raw.favorites.map(decodeFavoriteServer) };
}

export function decodeExportHistoryResponse(raw: unknown): ExportHistoryResponse {
  if (
    !isObj(raw) ||
    !isStr(raw.requestId) ||
    !isSafeInt(raw.exportedRows) ||
    !isBool(raw.cancelled)
  ) {
    fail("ExportHistoryResponse invalid");
  }
  return {
    requestId: raw.requestId,
    exportedRows: raw.exportedRows,
    cancelled: raw.cancelled,
  };
}

export function decodeOpenUrlResponse(raw: unknown): OpenUrlResponse {
  if (!isObj(raw) || !isStr(raw.requestId) || !isBool(raw.opened)) {
    fail("OpenUrlResponse invalid");
  }
  return { requestId: raw.requestId, opened: raw.opened };
}

export type DecodedInvokeError =
  | { kind: "app"; error: AppError }
  | { kind: "transport"; message: string };

export function parseInvokeError(err: unknown): DecodedInvokeError {
  try {
    if (isObj(err) && isStr(err.code)) {
      return { kind: "app", error: decodeAppError(err) };
    }
    if (typeof err === "string") {
      const parsed: unknown = JSON.parse(err);
      return { kind: "app", error: decodeAppError(parsed) };
    }
  } catch {
    // Fallback to typed transport failure below
  }
  const msg = err instanceof Error ? err.message : typeof err === "string" ? err : "IPC invoke failed";
  return { kind: "transport", message: msg };
}
