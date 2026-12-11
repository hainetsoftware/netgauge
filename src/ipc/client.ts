import { Channel, invoke } from "@tauri-apps/api/core";
import {
  decodeAckRunEventsResponse,
  decodeCancelRequestResponse,
  decodeCancelRunResponse,
  decodeClearHistoryResponse,
  decodeDirectoryLookupResponse,
  decodeDirectoryResponse,
  decodeExportHistoryResponse,
  decodeFavoritesResponse,
  decodeHistoryListResponse,
  decodeImportLegacyResponse,
  decodeListNearbyResponse,
  decodeOpenSessionResponse,
  decodeOpenUrlResponse,
  decodeProbeCliResponse,
  decodeRunEvent,
  decodeRunStatusSnapshot,
  decodeSettingsResponse,
  decodeSetupState,
  decodeStartRunResponse,
  parseInvokeError,
  type DecodedInvokeError,
} from "./decode";
import type {
  CancelRequestResponse,
  CancelRunResponse,
  ClearHistoryResponse,
  DirectoryLookupResponse,
  DirectoryResponse,
  ExportFormat,
  ExportHistoryResponse,
  FavoritesResponse,
  FavoriteSource,
  FavoriteVerification,
  HistoryListResponse,
  HistorySortField,
  ImportLegacyResponse,
  LegacyImportMode,
  ListNearbyResponse,
  OpenSessionResponse,
  OpenUrlResponse,
  ProbeCliResponse,
  RunEvent,
  RunStatusSnapshot,
  ServerChoice,
  SettingsPatch,
  SettingsResponse,
  SetupLinkId,
  SetupState,
  SortDirection,
  StartRunResponse,
} from "./wire.generated";

export interface InvokeTransport {
  invoke<T>(cmd: string, args: Record<string, unknown>): Promise<T>;
  createChannel<T>(): Channel<T>;
}

const DEFAULT_TRANSPORT: InvokeTransport = {
  invoke: (cmd, args) => invoke(cmd, args),
  createChannel: <T>() => new Channel<T>(),
};

export function createRequestId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `req-${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

export interface ActiveRunCallbacks {
  onEvent(event: RunEvent): void;
  onRecoveredSnapshot(snapshot: RunStatusSnapshot): void;
  onTerminal(): void;
  onError(err: DecodedInvokeError): void;
}

export class IpcClient {
  private sessionToken: string | null = null;
  private runGeneration = 0;
  private activeRunId: string | null = null;
  private activeRequestId: string | null = null;
  private lastSeenSeq = 0;
  private terminalObserved = false;
  private ackInFlight = false;
  private pendingAckSeq = 0;
  private recoveringGap = false;
  private lastRunActivityMs = 0;
  private watchdogTimer: ReturnType<typeof setInterval> | null = null;

  constructor(private readonly transport: InvokeTransport = DEFAULT_TRANSPORT) {}

  get currentSessionToken(): string | null {
    return this.sessionToken;
  }

  get currentRunId(): string | null {
    return this.activeRunId;
  }

  private requireSession(): string {
    if (!this.sessionToken) {
      throw new Error("Session is not initialized");
    }
    return this.sessionToken;
  }

  async openSession(): Promise<OpenSessionResponse> {
    const raw = await this.call("open_session", {
      request: { previousSessionToken: this.sessionToken },
    });
    const res = decodeOpenSessionResponse(raw);
    this.stopWatchdog();
    this.runGeneration += 1;
    this.sessionToken = res.sessionToken;
    this.activeRunId = null;
    this.activeRequestId = null;
    this.lastSeenSeq = 0;
    this.terminalObserved = false;
    return res;
  }

  async getSetup(requestId = createRequestId()): Promise<SetupState> {
    const raw = await this.call("get_setup", {
      request: { sessionToken: this.requireSession(), requestId },
    });
    return decodeSetupState(raw);
  }

  async setConsent(accepted: boolean, requestId = createRequestId()): Promise<SetupState> {
    const raw = await this.call("set_consent", {
      request: { sessionToken: this.requireSession(), requestId, accepted },
    });
    return decodeSetupState(raw);
  }

  async chooseCli(requestId = createRequestId()): Promise<SetupState> {
    const raw = await this.call("choose_cli", {
      request: { sessionToken: this.requireSession(), requestId },
    });
    return decodeSetupState(raw);
  }

  async probeCli(approvePath: string | null, requestId = createRequestId()): Promise<ProbeCliResponse> {
    const raw = await this.call("probe_cli", {
      request: { sessionToken: this.requireSession(), requestId, approvePath },
    });
    return decodeProbeCliResponse(raw);
  }

  async listNearby(requestId = createRequestId()): Promise<ListNearbyResponse> {
    const raw = await this.call("list_nearby", {
      request: { sessionToken: this.requireSession(), requestId },
    });
    return decodeListNearbyResponse(raw);
  }

  async searchDirectory(query: string, requestId = createRequestId()): Promise<DirectoryResponse> {
    const raw = await this.call("search_directory", {
      request: { sessionToken: this.requireSession(), requestId, query },
    });
    return decodeDirectoryResponse(raw);
  }

  async lookupServer(serverId: string, requestId = createRequestId()): Promise<DirectoryLookupResponse> {
    const raw = await this.call("lookup_server", {
      request: { sessionToken: this.requireSession(), requestId, serverId },
    });
    return decodeDirectoryLookupResponse(raw);
  }

  async cancelRequest(targetRequestId: string, requestId = createRequestId()): Promise<CancelRequestResponse> {
    const raw = await this.call("cancel_request", {
      request: { sessionToken: this.requireSession(), requestId, targetRequestId },
    });
    return decodeCancelRequestResponse(raw);
  }

  async startRun(
    choice: ServerChoice,
    callbacks: ActiveRunCallbacks,
    requestId = createRequestId()
  ): Promise<StartRunResponse> {
    const sessionToken = this.requireSession();
    const channel = this.transport.createChannel<unknown>();

    this.stopWatchdog();
    this.runGeneration += 1;
    const expectedGen = this.runGeneration;
    this.activeRequestId = requestId;
    this.activeRunId = null;
    this.lastSeenSeq = 0;
    this.terminalObserved = false;
    this.ackInFlight = false;
    this.pendingAckSeq = 0;
    this.recoveringGap = false;
    this.lastRunActivityMs = Date.now();

    const earlyEvents: RunEvent[] = [];

    const handleDecodedEvent = (ev: RunEvent) => {
      if (this.runGeneration !== expectedGen || ev.requestId !== this.activeRequestId) {
        return;
      }
      if (this.activeRunId === null) {
        if (ev.event.kind === "started") {
          // Reconcile runId when `started` arrives before invoke resolution.
          this.activeRunId = ev.runId;
        } else {
          earlyEvents.push(ev);
          return;
        }
      }
      if (ev.runId !== this.activeRunId || this.terminalObserved) {
        return;
      }
      if (ev.seq <= this.lastSeenSeq) {
        // Duplicate or stale sequence ignored.
        return;
      }
      if (ev.seq > this.lastSeenSeq + 1) {
        // Forward gap: recover authoritative snapshot from backend before resuming.
        void this.recoverFromGap(callbacks, expectedGen, ev.runId, requestId);
        return;
      }

      this.lastSeenSeq = ev.seq;
      this.lastRunActivityMs = Date.now();
      callbacks.onEvent(ev);
      this.scheduleAck(expectedGen, ev.runId, requestId, ev.seq);

      if (ev.event.kind === "terminal") {
        this.terminalObserved = true;
        this.stopWatchdog();
        callbacks.onTerminal();
      }
    };

    channel.onmessage = (raw: unknown) => {
      if (this.runGeneration !== expectedGen) return;
      try {
        const ev = decodeRunEvent(raw);
        handleDecodedEvent(ev);
      } catch (err) {
        callbacks.onError(parseInvokeError(err));
        if (this.activeRunId) {
          void this.recoverFromGap(callbacks, expectedGen, this.activeRunId, requestId);
        }
      }
    };

    try {
      const raw = await this.call("start_run", {
        request: { sessionToken, requestId, choice },
        onEvent: channel,
      });
      const res = decodeStartRunResponse(raw);
      if (this.runGeneration === expectedGen && this.activeRequestId === res.requestId) {
        this.activeRunId = res.runId;
        this.lastRunActivityMs = Date.now();
        while (earlyEvents.length > 0) {
          const buffered = earlyEvents.shift()!;
          handleDecodedEvent(buffered);
        }
        if (!this.terminalObserved) {
          this.startWatchdog(callbacks, expectedGen, res.runId, requestId);
        }
      }
      return res;
    } catch (err) {
      // Recover an uncertain start by querying status if requestId and generation matched.
      const decoded = parseInvokeError(err);
      if (decoded.kind === "transport" && this.runGeneration === expectedGen) {
        try {
          const snap = await this.getRunStatus(null);
          if (
            this.runGeneration === expectedGen &&
            !this.terminalObserved &&
            snap.startRequestId === requestId &&
            snap.runId !== null
          ) {
            this.activeRunId = snap.runId;
            this.lastSeenSeq = snap.lastSeq;
            this.lastRunActivityMs = Date.now();
            callbacks.onRecoveredSnapshot(snap);
            if (snap.terminal !== null) {
              this.terminalObserved = true;
              this.stopWatchdog();
              callbacks.onTerminal();
            } else {
              if (snap.lastSeq > 0) {
                this.scheduleAck(expectedGen, snap.runId, requestId, snap.lastSeq);
              }
              this.startWatchdog(callbacks, expectedGen, snap.runId, requestId);
            }
            return { requestId, runId: snap.runId, choice: snap.choice ?? choice };
          }
        } catch {
          // Ignore recovery failure and rethrow original error
        }
      }
      if (this.runGeneration === expectedGen && this.activeRequestId === requestId && this.activeRunId === null) {
        this.activeRequestId = null;
      }
      this.stopWatchdog();
      throw decoded;
    }
  }

  private startWatchdog(
    callbacks: ActiveRunCallbacks,
    expectedGen: number,
    expectedRunId: string,
    expectedStartRequestId: string
  ): void {
    this.stopWatchdog();
    this.watchdogTimer = setInterval(() => {
      if (
        this.runGeneration !== expectedGen ||
        this.activeRunId !== expectedRunId ||
        this.terminalObserved
      ) {
        this.stopWatchdog();
        return;
      }
      if (Date.now() - this.lastRunActivityMs >= 2000) {
        void this.recoverFromGap(callbacks, expectedGen, expectedRunId, expectedStartRequestId);
      }
    }, 2000);
  }

  private stopWatchdog(): void {
    if (this.watchdogTimer !== null) {
      clearInterval(this.watchdogTimer);
      this.watchdogTimer = null;
    }
  }

  private scheduleAck(
    expectedGen: number,
    runId: string,
    startRequestId: string,
    seq: number
  ): void {
    if (seq > this.pendingAckSeq) {
      this.pendingAckSeq = seq;
    }
    if (this.ackInFlight) return;
    this.ackInFlight = true;
    void this.flushAckLoop(expectedGen, runId, startRequestId);
  }

  private async flushAckLoop(
    expectedGen: number,
    runId: string,
    startRequestId: string
  ): Promise<void> {
    try {
      while (
        this.runGeneration === expectedGen &&
        this.activeRunId === runId &&
        this.activeRequestId === startRequestId &&
        !this.terminalObserved &&
        this.pendingAckSeq > 0
      ) {
        const targetSeq = this.pendingAckSeq;
        this.pendingAckSeq = 0;
        const raw = await this.call("ack_run_events", {
          request: {
            sessionToken: this.requireSession(),
            requestId: createRequestId(),
            startRequestId,
            runId,
            seq: targetSeq,
          },
        });
        decodeAckRunEventsResponse(raw);
        if (this.pendingAckSeq <= targetSeq) {
          break;
        }
      }
    } catch {
      // Recovery watchdog reconciles progress if ACK fails persistently.
    } finally {
      this.ackInFlight = false;
    }
  }

  private async recoverFromGap(
    callbacks: ActiveRunCallbacks,
    expectedGen: number,
    expectedRunId: string,
    expectedStartRequestId: string
  ): Promise<void> {
    if (
      this.recoveringGap ||
      this.runGeneration !== expectedGen ||
      this.activeRunId !== expectedRunId ||
      this.terminalObserved
    ) {
      return;
    }
    this.recoveringGap = true;
    try {
      const snap = await this.getRunStatus(expectedRunId);
      if (
        this.runGeneration !== expectedGen ||
        this.activeRunId !== expectedRunId ||
        snap.runId !== expectedRunId ||
        this.terminalObserved
      ) {
        return;
      }
      if (snap.terminal === null && snap.lastSeq <= this.lastSeenSeq) {
        // Stale non-terminal status cannot overwrite or rewind newer state.
        return;
      }
      this.lastRunActivityMs = Date.now();
      if (snap.lastSeq > this.lastSeenSeq) {
        this.lastSeenSeq = snap.lastSeq;
      }
      if (snap.terminal !== null) {
        this.terminalObserved = true;
        this.stopWatchdog();
      }
      callbacks.onRecoveredSnapshot(snap);
      if (snap.terminal !== null) {
        callbacks.onTerminal();
      } else if (snap.lastSeq > 0) {
        this.scheduleAck(expectedGen, expectedRunId, expectedStartRequestId, snap.lastSeq);
      }
    } catch (err) {
      if (this.runGeneration === expectedGen && !this.terminalObserved) {
        callbacks.onError(parseInvokeError(err));
      }
    } finally {
      this.recoveringGap = false;
    }
  }

  async cancelRun(
    runId: string,
    startRequestId: string | null = this.activeRequestId,
    requestId = createRequestId()
  ): Promise<CancelRunResponse> {
    if (!startRequestId) {
      throw parseInvokeError(new Error("Missing startRequestId for cancelRun"));
    }
    const raw = await this.call("cancel_run", {
      request: { sessionToken: this.requireSession(), requestId, startRequestId, runId },
    });
    return decodeCancelRunResponse(raw);
  }

  async getRunStatus(
    runId: string | null,
    requestId = createRequestId()
  ): Promise<RunStatusSnapshot> {
    const raw = await this.call("get_run_status", {
      request: { sessionToken: this.requireSession(), requestId, runId },
    });
    return decodeRunStatusSnapshot(raw);
  }

  async getSettings(requestId = createRequestId()): Promise<SettingsResponse> {
    const raw = await this.call("get_settings", {
      request: { sessionToken: this.requireSession(), requestId },
    });
    return decodeSettingsResponse(raw);
  }

  async updateSettings(
    patch: SettingsPatch,
    requestId = createRequestId()
  ): Promise<SettingsResponse> {
    const raw = await this.call("update_settings", {
      request: { sessionToken: this.requireSession(), requestId, patch },
    });
    return decodeSettingsResponse(raw);
  }

  async listHistory(
    sortBy: HistorySortField,
    sortDirection: SortDirection,
    requestId = createRequestId()
  ): Promise<HistoryListResponse> {
    const raw = await this.call("list_history", {
      request: {
        sessionToken: this.requireSession(),
        requestId,
        sortBy,
        sortDirection,
      },
    });
    return decodeHistoryListResponse(raw);
  }

  async clearHistory(confirmed: boolean, requestId = createRequestId()): Promise<ClearHistoryResponse> {
    const raw = await this.call("clear_history", {
      request: { sessionToken: this.requireSession(), requestId, confirmed },
    });
    return decodeClearHistoryResponse(raw);
  }

  async importLegacy(
    mode: LegacyImportMode,
    requestId = createRequestId()
  ): Promise<ImportLegacyResponse> {
    const raw = await this.call("import_legacy", {
      request: { sessionToken: this.requireSession(), requestId, mode },
    });
    return decodeImportLegacyResponse(raw);
  }

  async listFavorites(requestId = createRequestId()): Promise<FavoritesResponse> {
    const raw = await this.call("list_favorites", {
      request: { sessionToken: this.requireSession(), requestId },
    });
    return decodeFavoritesResponse(raw);
  }

  async setFavorite(params: {
    serverId: string;
    favorite: boolean;
    serverName: string | null;
    serverCity: string | null;
    serverCountry: string | null;
    source: FavoriteSource | null;
    verification: FavoriteVerification | null;
  }, requestId = createRequestId()): Promise<FavoritesResponse> {
    const raw = await this.call("set_favorite", {
      request: {
        sessionToken: this.requireSession(),
        requestId,
        ...params,
      },
    });
    return decodeFavoritesResponse(raw);
  }

  async exportHistory(
    format: ExportFormat,
    confirmed: boolean,
    requestId = createRequestId()
  ): Promise<ExportHistoryResponse> {
    const raw = await this.call("export_history", {
      request: { sessionToken: this.requireSession(), requestId, format, confirmed },
    });
    return decodeExportHistoryResponse(raw);
  }

  async openResult(runId: string, requestId = createRequestId()): Promise<OpenUrlResponse> {
    const raw = await this.call("open_result", {
      request: { sessionToken: this.requireSession(), requestId, runId },
    });
    return decodeOpenUrlResponse(raw);
  }

  async openSetupLink(linkId: SetupLinkId, requestId = createRequestId()): Promise<OpenUrlResponse> {
    const raw = await this.call("open_setup_link", {
      request: { sessionToken: this.requireSession(), requestId, linkId },
    });
    return decodeOpenUrlResponse(raw);
  }

  private async call(cmd: string, args: Record<string, unknown>): Promise<unknown> {
    try {
      return await this.transport.invoke(cmd, args);
    } catch (err) {
      throw parseInvokeError(err);
    }
  }
}
