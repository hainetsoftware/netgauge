export const PING_PHASE_MINIMUM_MS = 1800;
export const PING_RESULT_HOLD_MS = 350;
export const CATCH_UP_INTERVAL_MS = 60;
export const MAX_BUFFERED_TRANSFERS = 64;
export const RAMP_STABILITY_SAMPLES = 4;
export const RAMP_STABILITY_RATIO = 0.9;
export const RAMP_MINIMUM_MS = 450;
export const RAMP_MAXIMUM_MS = 1200;

export interface Clock {
  nowMs(): number;
  setTimeout(fn: () => void, delayMs: number): number;
  clearTimeout(handle: number): void;
}

export interface TransferSampleInput {
  readonly phase: "download" | "upload";
  readonly mbps: number;
  readonly progress: number | null;
  readonly loadedLatencyMs: number | null;
  readonly sourceElapsedMs?: number;
}

interface BufferedTransfer {
  readonly sample: TransferSampleInput;
  readonly receivedAt: number;
  readonly preserveTiming: boolean;
}

export class TransferRamp {
  private startedAt: number | null = null;
  private bandwidths: number[] = [];
  private complete = false;

  reset(): void {
    this.startedAt = null;
    this.bandwidths = [];
    this.complete = false;
  }

  preserveTiming(sample: TransferSampleInput, receivedAt: number): boolean {
    if (this.complete || sample.phase !== "download") {
      this.complete = true;
      return false;
    }

    if (this.startedAt === null) {
      this.startedAt = receivedAt;
    }
    if (Number.isFinite(sample.mbps) && sample.mbps > 0) {
      this.bandwidths.push(sample.mbps);
      if (this.bandwidths.length > RAMP_STABILITY_SAMPLES) {
        this.bandwidths.shift();
      }
    }

    const elapsed = receivedAt - this.startedAt;
    const preserve = true;
    if (elapsed >= RAMP_MAXIMUM_MS) {
      this.complete = true;
    } else if (elapsed >= RAMP_MINIMUM_MS && this.isStable()) {
      this.complete = true;
    }
    return preserve;
  }

  private isStable(): boolean {
    if (this.bandwidths.length < RAMP_STABILITY_SAMPLES) {
      return false;
    }
    const maxVal = Math.max(...this.bandwidths);
    const minVal = Math.min(...this.bandwidths);
    return maxVal > 0 && minVal / maxVal >= RAMP_STABILITY_RATIO;
  }
}

export class PingPresentation {
  private active = false;
  private replaying = false;
  private readableUntil = 0;
  private buffer: BufferedTransfer[] = [];
  private ramp = new TransferRamp();
  private releaseTimer: number | null = null;
  private replayTimer: number | null = null;

  constructor(
    private readonly clock: Clock,
    private readonly releaseTransfer: (sample: TransferSampleInput) => void,
    private readonly reducedMotion = false
  ) {}

  get isActive(): boolean {
    return this.active;
  }

  get bufferedCount(): number {
    return this.buffer.length;
  }

  start(): void {
    this.cancel();
    this.active = true;
    this.readableUntil = this.clock.nowMs() + (this.reducedMotion ? 0 : PING_PHASE_MINIMUM_MS);
  }

  notePingValue(): void {
    if (!this.active || this.reducedMotion) {
      return;
    }
    this.readableUntil = Math.max(
      this.readableUntil,
      this.clock.nowMs() + PING_RESULT_HOLD_MS
    );
    if (this.releaseTimer !== null) {
      this.clock.clearTimeout(this.releaseTimer);
      this.releaseTimer = null;
      this.scheduleRelease();
    }
  }

  deferTransfer(sample: TransferSampleInput): boolean {
    if (!this.active) {
      return false;
    }
    if (this.reducedMotion) {
      this.active = false;
      this.releaseTransfer(sample);
      return true;
    }

    const receivedAt = sample.sourceElapsedMs ?? this.clock.nowMs();
    const preserveTiming = this.ramp.preserveTiming(sample, receivedAt);
    if (this.buffer.length >= MAX_BUFFERED_TRANSFERS) {
      this.buffer.shift();
    }
    this.buffer.push({ sample, receivedAt, preserveTiming });

    if (this.replaying) {
      return true;
    }

    const remaining = this.readableUntil - this.clock.nowMs();
    if (remaining <= 0) {
      this.startReplay();
      return true;
    }
    if (this.releaseTimer === null) {
      this.scheduleRelease();
    }
    return true;
  }

  flushOnSuccess(): void {
    const last = this.buffer.length > 0 ? this.buffer[this.buffer.length - 1]?.sample ?? null : null;
    this.cancel();
    if (last !== null) {
      this.releaseTransfer(last);
    }
  }

  cancel(): void {
    if (this.releaseTimer !== null) {
      this.clock.clearTimeout(this.releaseTimer);
      this.releaseTimer = null;
    }
    if (this.replayTimer !== null) {
      this.clock.clearTimeout(this.replayTimer);
      this.replayTimer = null;
    }
    this.active = false;
    this.replaying = false;
    this.buffer = [];
    this.ramp.reset();
  }

  private scheduleRelease(): void {
    const remaining = Math.max(1, Math.ceil(this.readableUntil - this.clock.nowMs()));
    this.releaseTimer = this.clock.setTimeout(() => {
      this.releaseTimer = null;
      if (!this.active) return;
      const rem = this.readableUntil - this.clock.nowMs();
      if (rem > 0) {
        this.scheduleRelease();
        return;
      }
      this.startReplay();
    }, remaining);
  }

  private startReplay(): void {
    this.releaseTimer = null;
    if (this.buffer.length === 0) {
      this.active = false;
      return;
    }
    this.replaying = true;
    this.releaseNext();
  }

  private releaseNext(): void {
    this.replayTimer = null;
    if (!this.active) return;
    const released = this.buffer.shift();
    if (!released) {
      this.active = false;
      this.replaying = false;
      return;
    }
    this.releaseTransfer(released.sample);
    if (this.buffer.length > 0) {
      const next = this.buffer[0]!;
      const delay = replayDelay(released, next);
      this.replayTimer = this.clock.setTimeout(() => {
        this.releaseNext();
      }, delay);
      return;
    }
    this.active = false;
    this.replaying = false;
  }
}

export function replayDelay(
  previous: { readonly receivedAt: number },
  following: { readonly receivedAt: number; readonly preserveTiming: boolean }
): number {
  const sourceDelay = Math.max(1, following.receivedAt - previous.receivedAt);
  if (following.preserveTiming) {
    return sourceDelay;
  }
  return Math.min(sourceDelay, CATCH_UP_INTERVAL_MS);
}
