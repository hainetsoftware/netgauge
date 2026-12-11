import { GaugeModel } from "../gauge/controller";
import { PingPresentation, type Clock, type TransferSampleInput } from "../gauge/pingPresentation";
import { ProgressTimeline } from "../gauge/timeline";
import type { DecodedInvokeError } from "../ipc/decode";
import type {
  HistoryCommitStatus,
  Phase,
  RunEvent,
  RunStatusSnapshot,
  Server,
  ServerChoice,
} from "../ipc/wire.generated";

export const RESULT_REVEAL_DELAY_MS = 330;

export type UiRunPhase = "idle" | "ping" | "download" | "upload" | "done" | "cancelled" | "error";
export type PrimaryActionState = "start" | "cancel" | "stopping" | "repeat";
export type ContextSlotMode = "selector" | "details";

export interface RunViewSnapshot {
  readonly runId: string | null;
  readonly choice: ServerChoice | null;
  readonly uiPhase: UiRunPhase;
  readonly buttonState: PrimaryActionState;
  readonly slotMode: ContextSlotMode;
  readonly headlineDownloadMbps: number | null;
  readonly headlineUploadMbps: number | null;
  readonly liveDownloadMbps: number | null;
  readonly liveUploadMbps: number | null;
  readonly idleLatencyMs: number | null;
  readonly downloadLatencyMs: number | null;
  readonly uploadLatencyMs: number | null;
  readonly jitterMs: number | null;
  readonly packetLossPct: number | null;
  readonly server: Server | null;
  readonly isp: string | null;
  readonly resultUrl: string | null;
  readonly resultActionVisible: boolean;
  readonly clearActionVisible: boolean;
  readonly historyStatus: HistoryCommitStatus | null;
  readonly lastError: DecodedInvokeError | null;
  readonly announcementKey: UiRunPhase;
}

export class RunController {
  public readonly gauge = new GaugeModel();
  public readonly progress = new ProgressTimeline();
  private pingPresentation: PingPresentation;
  private revealTimer: number | null = null;
  private reducedMotion = false;
  private stopping = false;
  private acceptedStarted = false;

  private runId: string | null = null;
  private choice: ServerChoice | null = null;
  private uiPhase: UiRunPhase = "idle";
  private buttonState: PrimaryActionState = "start";
  private slotMode: ContextSlotMode = "selector";
  private headlineDownloadMbps: number | null = null;
  private headlineUploadMbps: number | null = null;
  private liveDownloadMbps: number | null = null;
  private liveUploadMbps: number | null = null;
  private idleLatencyMs: number | null = null;
  private downloadLatencyMs: number | null = null;
  private uploadLatencyMs: number | null = null;
  private jitterMs: number | null = null;
  private packetLossPct: number | null = null;
  private server: Server | null = null;
  private isp: string | null = null;
  private resultUrl: string | null = null;
  private resultActionVisible = false;
  private clearActionVisible = false;
  private historyStatus: HistoryCommitStatus | null = null;
  private lastError: DecodedInvokeError | null = null;

  private listeners = new Set<() => void>();

  constructor(private readonly clock: Clock) {
    this.pingPresentation = new PingPresentation(
      this.clock,
      (sample) => this.applyReleasedTransferSample(sample),
      this.reducedMotion
    );
  }

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  }

  private emit(): void {
    for (const fn of this.listeners) {
      fn();
    }
  }

  setReducedMotion(enabled: boolean): void {
    if (this.reducedMotion === enabled) return;
    this.reducedMotion = enabled;
    this.cancelTimers();
    this.pingPresentation.cancel();
    this.gauge.setReducedMotion(enabled);
    this.progress.setReducedMotion(enabled);
    this.pingPresentation = new PingPresentation(
      this.clock,
      (sample) => this.applyReleasedTransferSample(sample),
      enabled
    );
    if (enabled && this.uiPhase === "done" && this.resultUrl !== null && !this.resultActionVisible) {
      this.resultActionVisible = true;
    }
    this.emit();
  }

  private activateAcceptedStart(runId: string, choice: ServerChoice, nowMs: number): void {
    this.runId = runId;
    this.choice = choice;
    if (
      this.acceptedStarted ||
      this.stopping ||
      this.uiPhase === "done" ||
      this.uiPhase === "cancelled" ||
      this.uiPhase === "error"
    ) {
      return;
    }
    this.acceptedStarted = true;
    this.uiPhase = "ping";
    this.gauge.setPhase("ping", nowMs);
    this.progress.setPhase("ping", nowMs);
    this.pingPresentation.start();
  }

  reconcileStartedRun(runId: string, choice: ServerChoice): void {
    if (this.runId === null || !this.acceptedStarted) {
      this.activateAcceptedStart(runId, choice, this.clock.nowMs());
      this.emit();
    }
  }

  snapshot(): RunViewSnapshot {
    return {
      runId: this.runId,
      choice: this.choice,
      uiPhase: this.uiPhase,
      buttonState: this.buttonState,
      slotMode: this.slotMode,
      headlineDownloadMbps: this.headlineDownloadMbps,
      headlineUploadMbps: this.headlineUploadMbps,
      liveDownloadMbps: this.liveDownloadMbps,
      liveUploadMbps: this.liveUploadMbps,
      idleLatencyMs: this.idleLatencyMs,
      downloadLatencyMs: this.downloadLatencyMs,
      uploadLatencyMs: this.uploadLatencyMs,
      jitterMs: this.jitterMs,
      packetLossPct: this.packetLossPct,
      server: this.server,
      isp: this.isp,
      resultUrl: this.resultUrl,
      resultActionVisible: this.resultActionVisible,
      clearActionVisible: this.clearActionVisible,
      historyStatus: this.historyStatus,
      lastError: this.lastError,
      announcementKey: this.uiPhase,
    };
  }

  beginNewRun(choice: ServerChoice): void {
    const now = this.clock.nowMs();
    this.cancelTimers();
    this.pingPresentation.cancel();
    this.progress.reset();
    this.gauge.reset(now);

    this.stopping = false;
    this.acceptedStarted = false;
    this.runId = null;
    this.choice = choice;
    this.uiPhase = "idle";
    this.buttonState = "cancel";
    this.slotMode = "details";
    this.headlineDownloadMbps = null;
    this.headlineUploadMbps = null;
    this.liveDownloadMbps = null;
    this.liveUploadMbps = null;
    this.idleLatencyMs = null;
    this.downloadLatencyMs = null;
    this.uploadLatencyMs = null;
    this.jitterMs = null;
    this.packetLossPct = null;
    this.server = null;
    this.isp = null;
    this.resultUrl = null;
    this.resultActionVisible = false;
    this.clearActionVisible = false;
    this.historyStatus = null;
    this.lastError = null;

    this.emit();
  }

  markStopping(): void {
    if (this.buttonState === "cancel") {
      const now = this.clock.nowMs();
      this.stopping = true;
      this.buttonState = "stopping";
      this.cancelTimers();
      this.pingPresentation.cancel();
      this.gauge.setPhase("cancel", now);
      this.progress.setPhase("cancel", now);
      this.emit();
    }
  }

  clearResults(): void {
    const now = this.clock.nowMs();
    this.stopping = false;
    this.cancelTimers();
    this.pingPresentation.cancel();
    this.progress.reset();
    this.gauge.reset(now);

    this.stopping = false;
    this.acceptedStarted = false;
    this.runId = null;
    this.choice = null;
    this.uiPhase = "idle";
    this.buttonState = "start";
    this.slotMode = "selector";
    this.headlineDownloadMbps = null;
    this.headlineUploadMbps = null;
    this.liveDownloadMbps = null;
    this.liveUploadMbps = null;
    this.idleLatencyMs = null;
    this.downloadLatencyMs = null;
    this.uploadLatencyMs = null;
    this.jitterMs = null;
    this.packetLossPct = null;
    this.server = null;
    this.isp = null;
    this.resultUrl = null;
    this.resultActionVisible = false;
    this.clearActionVisible = false;
    this.historyStatus = null;
    this.lastError = null;
    this.emit();
  }

  handleRunEvent(ev: RunEvent): void {
    const now = this.clock.nowMs();
    const payload = ev.event;
    if (this.stopping && payload.kind !== "terminal") {
      return;
    }
    switch (payload.kind) {
      case "started":
        this.activateAcceptedStart(ev.runId, payload.choice, now);
        break;
      case "server":
        this.server = payload.server;
        this.isp = payload.isp;
        break;
      case "phase":
        if (payload.phase === "ping") {
          if (!this.acceptedStarted) {
            this.activateAcceptedStart(ev.runId, this.choice ?? { kind: "automatic" }, now);
          } else if (this.uiPhase !== "ping") {
            this.uiPhase = "ping";
            this.gauge.setPhase("ping", now);
            this.progress.setPhase("ping", now);
          }
        } else if (payload.phase === "download" || payload.phase === "upload") {
          // Transfer phase transitions flow through pingPresentation if still holding ping
          if (!this.pingPresentation.isActive) {
            this.transitionTransferPhase(payload.phase, now);
          }
        }
        break;
      case "ping":
        this.idleLatencyMs = payload.latencyMs;
        if (payload.jitterMs !== null) {
          this.jitterMs = payload.jitterMs;
        }
        this.gauge.setPingValue(payload.latencyMs, now);
        this.pingPresentation.notePingValue();
        break;
      case "sample": {
        const sample: TransferSampleInput = {
          phase: payload.phase,
          mbps: payload.mbps,
          progress: payload.progress,
          loadedLatencyMs: payload.loadedLatencyMs,
          sourceElapsedMs: ev.elapsedMs,
        };
        if (sample.phase === "download") {
          this.liveDownloadMbps = sample.mbps;
          if (sample.loadedLatencyMs !== null) {
            this.downloadLatencyMs = sample.loadedLatencyMs;
          }
        } else {
          this.liveUploadMbps = sample.mbps;
          if (sample.loadedLatencyMs !== null) {
            this.uploadLatencyMs = sample.loadedLatencyMs;
          }
        }
        if (!this.pingPresentation.deferTransfer(sample)) {
          this.applyReleasedTransferSample(sample);
        }
        break;
      }
      case "terminal":
        this.applyTerminalOutcome(payload.outcome, now);
        break;
    }
    this.emit();
  }

  applyRecoveredSnapshot(snap: RunStatusSnapshot): void {
    if (
      snap.terminal === null &&
      (this.stopping ||
        this.uiPhase === "done" ||
        this.uiPhase === "cancelled" ||
        this.uiPhase === "error")
    ) {
      return;
    }
    const now = this.clock.nowMs();
    this.cancelTimers();
    this.pingPresentation.cancel();

    this.runId = snap.runId;
    this.choice = snap.choice;
    this.server = snap.server;
    this.isp = snap.isp;
    this.idleLatencyMs = snap.idleLatencyMs;
    this.jitterMs = snap.jitterMs;
    this.liveDownloadMbps = snap.downloadMbps;
    this.liveUploadMbps = snap.uploadMbps;
    this.downloadLatencyMs = snap.downloadLatencyMs;
    this.uploadLatencyMs = snap.uploadLatencyMs;

    if (snap.terminal !== null) {
      this.acceptedStarted = true;
      this.applyTerminalOutcome(snap.terminal, now);
    } else if (snap.phase === null || snap.phase === "ping") {
      this.slotMode = "details";
      if (snap.stopping) {
        this.acceptedStarted = true;
        this.stopping = true;
        this.uiPhase = "ping";
        this.buttonState = "stopping";
        this.gauge.setPhase("cancel", now);
        this.progress.setPhase("cancel", now);
      } else {
        this.buttonState = "cancel";
        if (snap.runId !== null) {
          this.activateAcceptedStart(snap.runId, snap.choice ?? this.choice ?? { kind: "automatic" }, now);
        }
        if (snap.idleLatencyMs !== null) {
          this.gauge.setPingValue(snap.idleLatencyMs, now);
          this.pingPresentation.notePingValue();
        }
      }
    } else {
      this.acceptedStarted = true;
      this.uiPhase = snap.phase;
      this.buttonState = snap.stopping ? "stopping" : "cancel";
      this.slotMode = "details";
      this.gauge.setPhase(snap.phase, now);
      this.progress.setPhase(snap.phase, now);
      if (snap.phase === "download" && snap.downloadMbps !== null) {
        this.gauge.setTarget(snap.downloadMbps, now);
        if (snap.downloadProgress !== null) {
          this.progress.setFraction(snap.downloadProgress, now, "download");
        }
      } else if (snap.phase === "upload") {
        this.headlineDownloadMbps = snap.downloadMbps;
        if (snap.uploadMbps !== null) {
          this.gauge.setTarget(snap.uploadMbps, now);
        }
        if (snap.uploadProgress !== null) {
          this.progress.setFraction(snap.uploadProgress, now, "upload");
        }
      }
    }
    this.emit();
  }

  handleInvokeStartFailure(err: DecodedInvokeError): void {
    const now = this.clock.nowMs();
    this.cancelTimers();
    this.pingPresentation.cancel();
    this.acceptedStarted = false;
    this.gauge.setPhase("cancel", now);
    this.progress.setPhase("cancel", now);
    this.uiPhase = "error";
    this.buttonState = "start";
    this.slotMode = "selector";
    this.lastError = err;
    this.emit();
  }

  private applyReleasedTransferSample(sample: TransferSampleInput): void {
    const now = this.clock.nowMs();
    this.transitionTransferPhase(sample.phase, now);

    this.gauge.setTarget(sample.mbps, now);
    if (sample.progress !== null) {
      this.progress.setFraction(sample.progress, now, sample.phase);
    }
    this.emit();
  }

  private transitionTransferPhase(phase: "download" | "upload", nowMs: number): void {
    if (this.uiPhase !== phase) {
      if (this.uiPhase === "download" && phase === "upload" && this.liveDownloadMbps !== null) {
        // Commit headline download throughput at phase threshold.
        this.headlineDownloadMbps = this.liveDownloadMbps;
      }
      this.uiPhase = phase;
      this.gauge.setPhase(phase, nowMs);
      this.progress.setPhase(phase, nowMs);
    }
  }

  private applyTerminalOutcome(
    outcome: Extract<RunEvent["event"], { kind: "terminal" }>["outcome"],
    nowMs: number
  ): void {
    if (outcome.kind === "succeeded") {
      // Flush at most the last queued buffered transfer before applying final result.
      this.pingPresentation.flushOnSuccess();

      const res = outcome.result;
      this.headlineDownloadMbps = res.downloadMbps;
      this.headlineUploadMbps = res.uploadMbps;
      this.liveDownloadMbps = res.downloadMbps;
      this.liveUploadMbps = res.uploadMbps;
      this.idleLatencyMs = res.idleLatencyMs;
      this.jitterMs = res.jitterMs;
      this.downloadLatencyMs = res.downloadLatencyMs ?? this.downloadLatencyMs;
      this.uploadLatencyMs = res.uploadLatencyMs ?? this.uploadLatencyMs;
      this.packetLossPct = res.packetLossPct;
      if (res.server !== null) this.server = res.server;
      if (res.isp !== null) this.isp = res.isp;
      this.resultUrl = res.resultUrl;
      this.historyStatus = outcome.history;

      // Ensure ordered passes on bottom bar even if fast test skipped intermediate samples.
      const phases: readonly Phase[] = ["ping", "download", "upload"];
      for (const p of phases) {
        this.progress.setPhase(p, nowMs);
      }
      this.progress.setPhase("done", nowMs);
      this.gauge.setPhase("done", nowMs);

      this.uiPhase = "done";
      this.buttonState = "repeat";
      this.slotMode = "details";
      this.clearActionVisible = true;
      this.lastError = null;

      if (res.resultUrl !== null) {
        if (this.reducedMotion) {
          this.resultActionVisible = true;
        } else {
          this.revealTimer = this.clock.setTimeout(() => {
            this.revealTimer = null;
            if (this.uiPhase === "done" && this.resultUrl !== null) {
              this.resultActionVisible = true;
              this.emit();
            }
          }, RESULT_REVEAL_DELAY_MS);
        }
      }
      return;
    }

    // Cancelled or failed clears backlog immediately and never simulates success.
    this.pingPresentation.cancel();
    this.progress.setPhase("cancel", nowMs);
    this.gauge.setPhase("cancel", nowMs);
    this.slotMode = "selector";
    this.clearActionVisible = false;
    this.resultActionVisible = false;

    if (outcome.kind === "cancelled") {
      this.uiPhase = "cancelled";
      this.buttonState = "start";
      this.lastError = null;
    } else {
      this.uiPhase = "error";
      this.buttonState = "start";
      this.lastError = { kind: "app", error: outcome.error };
    }
  }

  private cancelTimers(): void {
    if (this.revealTimer !== null) {
      this.clock.clearTimeout(this.revealTimer);
      this.revealTimer = null;
    }
  }
}
