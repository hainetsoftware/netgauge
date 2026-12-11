import {
  clamp,
  easeInOutCubic,
  easeOutCubic,
  smootherstep,
  smoothWindow,
} from "./easing";
import {
  DEFAULT_SCALE_INDEX,
  EXPANSION_THRESHOLD_MBPS,
  GAUGE_SCALES,
  type DialDimensions,
} from "./geometry";
import { ScaleTransition, type TickFrame } from "./scale";

export const NEEDLE_TRACK_DURATION_MS = 500;
export const HANDOFF_RESET_DURATION_MS = 600;
export const FINAL_RESET_DURATION_MS = 1600;
export const PING_VALUE_DURATION_MS = 160;
export const PING_SPEED_CROSSFADE_MS = 300;
export const HANDOFF_ZERO_THRESHOLD_MBPS = 0.5;

export type GaugePhase = "idle" | "ping" | "download" | "upload" | "cancel" | "done";
export type TransferColorPhase = "download" | "upload";

type NeedleTweenMode = "track" | "handoffReset" | "finalReset";

interface NeedleTween {
  mode: NeedleTweenMode;
  from: number;
  to: number;
  startMs: number;
  durationMs: number;
  active: boolean;
}

interface ScalarTween {
  from: number;
  to: number;
  startMs: number;
  durationMs: number;
  active: boolean;
}

export class GaugeModel {
  private _phase: GaugePhase = "idle";
  private _colorPhase: TransferColorPhase = "download";
  private _value = 0;
  private _target = 0;
  private _settling = false;
  private _collapseScaleAfterReset = false;
  private _scaleReverseStarted = false;
  private _needleResetMidpoint = 0;
  private _scaleIndex = DEFAULT_SCALE_INDEX;
  private _autoRange = true;
  private _useAccentColor = false;
  private _decimals: 0 | 1 | 2 = 2;
  private _reducedMotion = false;

  private _pingValue: number | null = null;
  private _pingTween: ScalarTween = {
    from: 0,
    to: 0,
    startMs: 0,
    durationMs: PING_VALUE_DURATION_MS,
    active: false,
  };

  private _crossfadeActive = false;
  private _crossfadeProgress = 1;
  private _crossfadeStartMs = 0;

  private _needleTween: NeedleTween = {
    mode: "track",
    from: 0,
    to: 0,
    startMs: 0,
    durationMs: NEEDLE_TRACK_DURATION_MS,
    active: false,
  };

  public readonly scaleTransition = new ScaleTransition();

  get phase(): GaugePhase {
    return this._phase;
  }

  get colorPhase(): TransferColorPhase {
    return this._colorPhase;
  }

  get value(): number {
    return this._value;
  }

  get target(): number {
    return this._target;
  }

  get pingValue(): number | null {
    return this._pingValue;
  }

  get scaleIndex(): number {
    return this._scaleIndex;
  }

  get maxScaleMbps(): number {
    return GAUGE_SCALES[this._scaleIndex]?.maxMbps ?? 1000;
  }

  get autoRange(): boolean {
    return this._autoRange;
  }

  get useAccentColor(): boolean {
    return this._useAccentColor;
  }

  get decimals(): 0 | 1 | 2 {
    return this._decimals;
  }

  get reducedMotion(): boolean {
    return this._reducedMotion;
  }

  get crossfadeActive(): boolean {
    return this._crossfadeActive;
  }

  get isAnimating(): boolean {
    return (
      this._needleTween.active ||
      this._pingTween.active ||
      this._crossfadeActive ||
      this.scaleTransition.active
    );
  }

  setAutoRange(enabled: boolean): void {
    this._autoRange = enabled;
  }

  setUseAccentColor(enabled: boolean): void {
    this._useAccentColor = enabled;
  }

  setDecimals(decimals: 0 | 1 | 2): void {
    this._decimals = decimals;
  }

  setReducedMotion(enabled: boolean): void {
    this._reducedMotion = enabled;
    if (!enabled) {
      return;
    }
    this._pingTween.active = false;
    this._crossfadeActive = false;
    this._crossfadeProgress = 1;
    if (this._settling) {
      this._settling = false;
      if (this._phase === "download" || this._phase === "upload") {
        this._colorPhase = this._phase;
      }
      this._value = this._target;
    } else {
      this._value = this._target;
    }
    this._needleTween.active = false;
    if (this._collapseScaleAfterReset || this._scaleReverseStarted) {
      this._scaleIndex = this.scaleTransition.snapTo(DEFAULT_SCALE_INDEX);
      this._collapseScaleAfterReset = false;
      this._scaleReverseStarted = false;
    } else if (this.scaleTransition.active) {
      this._scaleIndex = this.scaleTransition.snapTo(this._scaleIndex);
    }
  }

  crossfadeOpacities(): readonly [number, number] {
    if (!this._crossfadeActive) {
      const isPing = this._phase === "ping";
      return isPing ? [1, 0] : [0, 1];
    }
    return [
      1 - smoothWindow(this._crossfadeProgress, 0, 0.75),
      smoothWindow(this._crossfadeProgress, 0.25, 1),
    ];
  }

  fraction(): number {
    return this.scaleTransition.fraction(this._value, this._scaleIndex);
  }

  tickFrames(dims: DialDimensions): TickFrame[] {
    return this.scaleTransition.tickFrames(this._scaleIndex, dims);
  }

  reset(nowMs: number): void {
    this._phase = "ping";
    this.setPhase("idle", nowMs);
  }

  setPingValue(latencyMs: number, nowMs: number): void {
    if (!Number.isFinite(latencyMs) || latencyMs < 0) return;
    this.advance(nowMs);
    if (this._pingValue === null) {
      this._pingValue = 0;
    }
    if (this._reducedMotion) {
      this._pingValue = latencyMs;
      this._pingTween.active = false;
      return;
    }
    this._pingTween = {
      from: this._pingValue,
      to: latencyMs,
      startMs: nowMs,
      durationMs: PING_VALUE_DURATION_MS,
      active: true,
    };
  }

  setTarget(speedMbps: number, nowMs: number): void {
    if (!Number.isFinite(speedMbps)) return;
    const clampedSpeed = Math.max(0, speedMbps);
    this.advance(nowMs);
    this._target = clampedSpeed;

    if (this._autoRange) {
      this.growRangeFor(clampedSpeed, nowMs);
    }

    if (this._settling) {
      // Queue the target until inter-phase return-to-zero completes.
      return;
    }

    if (this._reducedMotion) {
      this._value = clampedSpeed;
      this._needleTween.active = false;
      return;
    }

    this._needleTween = {
      mode: "track",
      from: this._value,
      to: clampedSpeed,
      startMs: nowMs,
      durationMs: NEEDLE_TRACK_DURATION_MS,
      active: true,
    };
  }

  setPhase(phase: GaugePhase, nowMs: number): void {
    this.advance(nowMs);
    if (phase === this._phase) {
      return;
    }
    const previous = this._phase;
    this._phase = phase;

    if (phase === "ping") {
      this._pingValue = null;
      this._pingTween.active = false;
      this._crossfadeActive = false;
      this._crossfadeProgress = 1;
    } else if (previous === "ping" && phase === "download") {
      this._pingTween.active = false;
      if (this._reducedMotion) {
        this._crossfadeActive = false;
        this._crossfadeProgress = 1;
      } else {
        this._crossfadeActive = true;
        this._crossfadeProgress = 0;
        this._crossfadeStartMs = nowMs;
      }
    } else if (phase !== "download") {
      this._crossfadeActive = false;
      this._crossfadeProgress = 1;
    }

    if (phase === "idle") {
      if (previous === "cancel" && this._settling) {
        this._target = 0;
        return;
      }
      this._settling = false;
      this._target = 0;
      this._colorPhase = "download";
      this._needleTween.active = false;
      this._value = 0;
      if (this._scaleIndex > DEFAULT_SCALE_INDEX) {
        this._scaleIndex = this.scaleTransition.snapTo(DEFAULT_SCALE_INDEX);
      }
    } else if (phase === "download" || phase === "upload") {
      this._collapseScaleAfterReset = false;
      this._scaleReverseStarted = false;
      if (
        (previous === "download" || previous === "upload") &&
        this._value > HANDOFF_ZERO_THRESHOLD_MBPS
      ) {
        this._settling = true;
        this._needleResetMidpoint = this._value * 0.5;
        if (this._reducedMotion) {
          this._value = 0;
          this._settling = false;
          this._colorPhase = phase;
        } else {
          this._needleTween = {
            mode: "handoffReset",
            from: this._value,
            to: 0,
            startMs: nowMs,
            durationMs: HANDOFF_RESET_DURATION_MS,
            active: true,
          };
        }
      } else {
        this._colorPhase = phase;
      }
    } else if (phase === "cancel" || phase === "done") {
      this._target = 0;
      this._collapseScaleAfterReset = true;
      this._scaleReverseStarted = false;
      if (this._value > 0 && !this._reducedMotion) {
        this._settling = true;
        this._needleResetMidpoint = this._value * 0.5;
        this._needleTween = {
          mode: "finalReset",
          from: this._value,
          to: 0,
          startMs: nowMs,
          durationMs: FINAL_RESET_DURATION_MS,
          active: true,
        };
      } else {
        this._needleTween.active = false;
        this._settling = false;
        this._value = 0;
        if (this._reducedMotion) {
          this._scaleIndex = this.scaleTransition.snapTo(DEFAULT_SCALE_INDEX);
          this._collapseScaleAfterReset = false;
        } else {
          this.collapseScale(nowMs);
        }
      }
    }
  }

  advance(nowMs: number): void {
    // 1. Advance scale transition first
    if (this.scaleTransition.active) {
      const collapsedIdx = this.scaleTransition.advance(nowMs);
      if (collapsedIdx !== null) {
        this._scaleIndex = collapsedIdx;
        this._collapseScaleAfterReset = false;
        this._scaleReverseStarted = false;
      }
    }

    // 2. Advance ping readout tween
    if (this._pingTween.active) {
      const u = clamp(
        (nowMs - this._pingTween.startMs) / this._pingTween.durationMs,
        0,
        1
      );
      this._pingValue = Math.max(
        0,
        this._pingTween.from + (this._pingTween.to - this._pingTween.from) * easeOutCubic(u)
      );
      if (u >= 1) {
        this._pingTween.active = false;
      }
    }

    // 3. Advance ping -> speed crossfade
    if (this._crossfadeActive) {
      const u = clamp((nowMs - this._crossfadeStartMs) / PING_SPEED_CROSSFADE_MS, 0, 1);
      this._crossfadeProgress = u;
      if (u >= 1) {
        this._crossfadeActive = false;
      }
    }

    // 4. Advance needle tween
    if (this._needleTween.active) {
      const u = clamp(
        (nowMs - this._needleTween.startMs) / this._needleTween.durationMs,
        0,
        1
      );
      if (this._needleTween.mode === "track") {
        this._value =
          this._needleTween.from +
          (this._needleTween.to - this._needleTween.from) * easeOutCubic(u);
      } else if (this._needleTween.mode === "handoffReset") {
        this._value =
          this._needleTween.from +
          (this._needleTween.to - this._needleTween.from) * easeInOutCubic(u);
      } else {
        this._value = this._needleTween.from * (1 - smootherstep(u));
      }

      if (
        this._settling &&
        this._collapseScaleAfterReset &&
        !this._scaleReverseStarted &&
        this._value <= this._needleResetMidpoint
      ) {
        this.collapseScale(nowMs);
      }

      if (u >= 1) {
        const endAt = this._needleTween.startMs + this._needleTween.durationMs;
        this._needleTween.active = false;
        this.completeSettling(Math.min(nowMs, endAt));
      }
    }
  }

  private completeSettling(nowMs: number): void {
    if (!this._settling || this._value > HANDOFF_ZERO_THRESHOLD_MBPS) {
      return;
    }
    this._settling = false;
    if (this._phase === "download" || this._phase === "upload") {
      this._colorPhase = this._phase;
    }
    if (this._target > 0) {
      this._needleTween = {
        mode: "track",
        from: this._value,
        to: this._target,
        startMs: nowMs,
        durationMs: NEEDLE_TRACK_DURATION_MS,
        active: true,
      };
    } else if (this._collapseScaleAfterReset) {
      this.collapseScale(nowMs);
    }
  }

  private collapseScale(nowMs: number): void {
    if (this._scaleReverseStarted) {
      return;
    }
    if (this._scaleIndex <= DEFAULT_SCALE_INDEX) {
      this._collapseScaleAfterReset = false;
      return;
    }
    if (this.scaleTransition.reverse(nowMs)) {
      this._scaleReverseStarted = true;
    } else {
      this._scaleIndex = DEFAULT_SCALE_INDEX;
      this._collapseScaleAfterReset = false;
      this._scaleReverseStarted = false;
    }
  }

  private growRangeFor(speedMbps: number, nowMs: number): void {
    let idx = this._scaleIndex;
    while (idx + 1 < GAUGE_SCALES.length) {
      const scaleMax = GAUGE_SCALES[idx]!.maxMbps;
      const threshold =
        idx === DEFAULT_SCALE_INDEX ? EXPANSION_THRESHOLD_MBPS : scaleMax;
      if (speedMbps < threshold) {
        break;
      }
      idx += 1;
    }

    if (idx !== this._scaleIndex) {
      const prevIdx = this._scaleIndex;
      this._scaleIndex = idx;
      if (this._reducedMotion) {
        this.scaleTransition.snapTo(idx);
      } else {
        this.scaleTransition.start(prevIdx, idx, nowMs);
      }
      this._scaleReverseStarted = false;
    } else if (idx > DEFAULT_SCALE_INDEX && speedMbps >= EXPANSION_THRESHOLD_MBPS) {
      if (!this._reducedMotion && this.scaleTransition.isReversing) {
        this.scaleTransition.start(DEFAULT_SCALE_INDEX, idx, nowMs);
      }
      this._scaleReverseStarted = false;
    }
  }
}
