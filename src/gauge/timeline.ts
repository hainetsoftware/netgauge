import { clamp, easeInOutCubic, easeOutCubic } from "./easing";
import type { Phase } from "../ipc/wire.generated";

export const PING_PROGRESS_DURATION_MS = 1600;
export const TRACKING_DURATION_MS = 180;
export const COMPLETION_MIN_DURATION_MS = 180;
export const COMPLETION_EXTRA_DURATION_MS = 360;
export const FADE_IN_DURATION_MS = 160;
export const FADE_OUT_DURATION_MS = 260;

export type BarVisualState =
  | "hidden"
  | "fading-in"
  | "tracking"
  | "completing"
  | "fading-out";

interface Tween {
  from: number;
  to: number;
  startMs: number;
  durationMs: number;
  active: boolean;
}

interface PendingPhaseEntry {
  phase: Phase;
  highestFraction: number;
  finishRequested: boolean;
}

const PHASE_ORDER: readonly Phase[] = ["ping", "download", "upload"];

export class ProgressTimeline {
  private _state: BarVisualState = "hidden";
  private _phase: Phase = "download";
  private _fraction = 0;
  private _opacity = 0;
  private _targetFraction = 0;
  private _pendingQueue: PendingPhaseEntry[] = [];
  private _finishCurrentAfterPending = false;
  private reducedMotion = false;

  private fractionTween: Tween = { from: 0, to: 0, startMs: 0, durationMs: 1, active: false };
  private opacityTween: Tween = { from: 0, to: 0, startMs: 0, durationMs: 1, active: false };

  get state(): BarVisualState {
    return this._state;
  }

  get phase(): Phase {
    return this._phase;
  }

  get fraction(): number {
    return this._fraction;
  }

  get opacity(): number {
    return this._opacity;
  }

  get active(): boolean {
    return this.fractionTween.active || this.opacityTween.active;
  }

  setReducedMotion(enabled: boolean): void {
    this.reducedMotion = enabled;
    if (!enabled) {
      return;
    }
    this.fractionTween.active = false;
    this.opacityTween.active = false;
    if (this._state === "fading-in" || this._state === "tracking") {
      this._state = "tracking";
      this._opacity = 1;
      this._fraction = this._phase === "ping" ? 1 : this._targetFraction;
    } else if (this._state === "completing" || this._state === "fading-out") {
      const lastPending = this._pendingQueue[this._pendingQueue.length - 1];
      this._pendingQueue = [];
      this._finishCurrentAfterPending = false;
      if (lastPending && !lastPending.finishRequested) {
        this._phase = lastPending.phase;
        this._targetFraction = lastPending.highestFraction;
        this._state = "tracking";
        this._opacity = 1;
        this._fraction = lastPending.phase === "ping" ? 1 : lastPending.highestFraction;
      } else {
        this._state = "hidden";
        this._opacity = 0;
        this._fraction = 0;
        this._targetFraction = 0;
      }
    }
  }

  reset(): void {
    this._state = "hidden";
    this._phase = "download";
    this._fraction = 0;
    this._opacity = 0;
    this._targetFraction = 0;
    this._pendingQueue = [];
    this._finishCurrentAfterPending = false;
    this.fractionTween.active = false;
    this.opacityTween.active = false;
  }

  setPhase(phase: Phase | "done" | "idle" | "cancel", nowMs: number): void {
    if (phase === "done") {
      this.finish(nowMs);
    } else if (phase === "idle" || phase === "cancel") {
      this.hide(nowMs);
    } else {
      this.requestPhase(phase, nowMs);
    }
  }

  setFraction(fraction: number, nowMs: number, samplePhase?: Phase): void {
    const target = clamp(Number.isFinite(fraction) ? fraction : 0, 0, 1);
    if (samplePhase !== undefined && this._pendingQueue.length > 0) {
      const pendingMatch = this._pendingQueue.find((e) => e.phase === samplePhase);
      if (pendingMatch) {
        pendingMatch.highestFraction = Math.max(pendingMatch.highestFraction, target);
        return;
      }
    } else if (samplePhase === undefined && this._pendingQueue.length > 0) {
      const last = this._pendingQueue[this._pendingQueue.length - 1]!;
      last.highestFraction = Math.max(last.highestFraction, target);
      return;
    }

    if (samplePhase !== undefined && samplePhase !== this._phase) {
      return;
    }
    if (
      this._state === "completing" ||
      this._state === "fading-out" ||
      this._state === "hidden"
    ) {
      return;
    }
    this._targetFraction = Math.max(this._targetFraction, target);
    this.animateFraction(this._targetFraction, TRACKING_DURATION_MS, nowMs);
  }

  finish(nowMs: number): void {
    if (this._state === "hidden") {
      return;
    }
    if (this._pendingQueue.length > 0) {
      const last = this._pendingQueue[this._pendingQueue.length - 1]!;
      last.finishRequested = true;
      for (let i = 0; i < this._pendingQueue.length - 1; i++) {
        this._pendingQueue[i]!.finishRequested = true;
      }
      return;
    }
    this._finishCurrentAfterPending = false;
    this.completeCurrentPhase(nowMs);
  }

  hide(nowMs: number): void {
    this._pendingQueue = [];
    this._finishCurrentAfterPending = false;
    this.fractionTween.active = false;
    if (this._state !== "hidden" && this._state !== "fading-out") {
      this.startFadeOut(nowMs);
    }
  }

  advance(nowMs: number): void {
    // Process up to a bounded number of sequential transitions if a single rAF skips across boundaries.
    for (let guard = 0; guard < 12; guard++) {
      let progressed = false;

      if (this.opacityTween.active) {
        const u = clamp(
          (nowMs - this.opacityTween.startMs) / this.opacityTween.durationMs,
          0,
          1
        );
        this._opacity = clamp(
          this.opacityTween.from + (this.opacityTween.to - this.opacityTween.from) * easeInOutCubic(u),
          0,
          1
        );
        if (u >= 1) {
          this.opacityTween.active = false;
          const endAt = this.opacityTween.startMs + this.opacityTween.durationMs;
          const stepMs = Math.min(nowMs, endAt);
          if (this._state === "fading-in") {
            this._state = "tracking";
            if (this._finishCurrentAfterPending) {
              this._finishCurrentAfterPending = false;
              this.completeCurrentPhase(stepMs);
              progressed = true;
            }
          } else if (this._state === "fading-out") {
            this.onFadeOutComplete(stepMs);
            progressed = true;
          }
        }
      }

      if (this.fractionTween.active) {
        const u = clamp(
          (nowMs - this.fractionTween.startMs) / this.fractionTween.durationMs,
          0,
          1
        );
        this._fraction = clamp(
          this.fractionTween.from + (this.fractionTween.to - this.fractionTween.from) * easeOutCubic(u),
          0,
          1
        );
        if (u >= 1) {
          this.fractionTween.active = false;
          if (this._state === "completing") {
            const endAt = this.fractionTween.startMs + this.fractionTween.durationMs;
            this.startFadeOut(Math.min(nowMs, endAt));
            progressed = true;
          }
        }
      }

      if (!progressed) {
        break;
      }
    }
  }

  private requestPhase(phase: Phase, nowMs: number): void {
    const rank = (p: Phase) => PHASE_ORDER.indexOf(p);

    if (this._state === "hidden") {
      this.beginPhase(phase, 0, nowMs);
      return;
    }

    const lastQueued =
      this._pendingQueue.length > 0
        ? this._pendingQueue[this._pendingQueue.length - 1]!.phase
        : this._phase;

    if (rank(phase) <= rank(lastQueued)) {
      return;
    }

    // Enqueue intermediate missing passes if any and keep phase-keyed queue ordered.
    for (const candidate of PHASE_ORDER) {
      if (rank(candidate) > rank(lastQueued) && rank(candidate) <= rank(phase)) {
        if (!this._pendingQueue.some((e) => e.phase === candidate)) {
          this._pendingQueue.push({
            phase: candidate,
            highestFraction: 0,
            finishRequested: candidate !== phase,
          });
        }
      }
    }

    // Mark earlier pending entries to finish so ordered progression completes smoothly.
    for (let i = 0; i < this._pendingQueue.length - 1; i++) {
      this._pendingQueue[i]!.finishRequested = true;
    }

    if (this._state === "fading-in" || this._state === "tracking") {
      this.completeCurrentPhase(nowMs);
    }
  }

  private beginPhase(phase: Phase, initialTarget: number, nowMs: number): void {
    this.fractionTween.active = false;
    this.opacityTween.active = false;
    this._phase = phase;
    this._targetFraction = clamp(initialTarget, 0, 1);
    this._fraction = 0;
    this._opacity = 0;
    this._state = "fading-in";

    if (this.reducedMotion) {
      this._opacity = 1;
      this._state = "tracking";
      this._fraction = phase === "ping" ? 1 : this._targetFraction;
      return;
    }

    this.animateOpacity(1, FADE_IN_DURATION_MS, nowMs);
    if (phase === "ping") {
      this._targetFraction = 1;
      this.animateFraction(1, PING_PROGRESS_DURATION_MS, nowMs);
    } else if (this._targetFraction > 0) {
      this.animateFraction(this._targetFraction, TRACKING_DURATION_MS, nowMs);
    }
  }

  private completeCurrentPhase(nowMs: number): void {
    if (this._state === "completing" || this._state === "fading-out" || this._state === "hidden") {
      return;
    }
    this._state = "completing";
    this._targetFraction = 1;

    if (this.reducedMotion) {
      this._fraction = 1;
      this.startFadeOut(nowMs);
      return;
    }

    const remaining = 1 - this._fraction;
    if (Math.abs(remaining) <= 0.0001) {
      this._fraction = 1;
      this.startFadeOut(nowMs);
      return;
    }
    const duration = COMPLETION_MIN_DURATION_MS + Math.round(COMPLETION_EXTRA_DURATION_MS * remaining);
    this.animateFraction(1, duration, nowMs);
  }

  private startFadeOut(nowMs: number): void {
    this._state = "fading-out";
    if (this.reducedMotion) {
      this._opacity = 0;
      this.onFadeOutComplete(nowMs);
      return;
    }
    this.animateOpacity(0, FADE_OUT_DURATION_MS, nowMs);
  }

  private onFadeOutComplete(nowMs: number): void {
    const next = this._pendingQueue.shift();
    if (!next) {
      this._state = "hidden";
      this._targetFraction = 0;
      this._fraction = 0;
      return;
    }
    this.beginPhase(next.phase, next.highestFraction, nowMs);
    if (next.finishRequested) {
      this.completeCurrentPhase(nowMs);
    }
  }

  private animateFraction(target: number, durationMs: number, nowMs: number): void {
    const clamped = clamp(target, 0, 1);
    if (this.reducedMotion || Math.abs(clamped - this._fraction) <= 0.0001) {
      this._fraction = clamped;
      this.fractionTween.active = false;
      if (this._state === "completing") {
        this.startFadeOut(nowMs);
      }
      return;
    }
    this.fractionTween = {
      from: this._fraction,
      to: clamped,
      startMs: nowMs,
      durationMs: Math.max(1, durationMs),
      active: true,
    };
  }

  private animateOpacity(target: number, durationMs: number, nowMs: number): void {
    const clamped = clamp(target, 0, 1);
    if (this.reducedMotion) {
      this._opacity = clamped;
      this.opacityTween.active = false;
      return;
    }
    this.opacityTween = {
      from: this._opacity,
      to: clamped,
      startMs: nowMs,
      durationMs: Math.max(1, durationMs),
      active: true,
    };
  }
}
