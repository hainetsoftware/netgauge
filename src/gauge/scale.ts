import {
  clamp,
  easeOutCubic,
  linearWindow,
  reversedEaseOutCubic,
  smoothWindow,
} from "./easing";
import {
  curvedGeometry,
  fractionForScale,
  GAUGE_SCALES,
  rotateGeometry,
  tickGeometryForScale,
  type DialDimensions,
  type TickGeometry,
} from "./geometry";

export const SCALE_TRANSITION_DURATION_MS = 1050;
export const VISIBLE_TRANSITION_END = 0.7;

const MAJOR_TICK_WINDOWS: Readonly<Record<number, readonly [number, number]>> = {
  2500: [0.26, 0.46],
  5000: [0.31, 0.51],
  10000: [0.41, 0.61],
};

const MAJOR_TICK_ARC_DEGREES: Readonly<Record<number, number>> = {
  2500: 20,
  5000: 17,
};

const REPLACED_TICKS: Readonly<Record<number, number>> = {
  25: 20,
  250: 300,
};

const REPLACEMENT_SOURCES: Readonly<Record<number, number>> = {
  20: 25,
  300: 250,
};

export interface TickFrame {
  readonly value: number;
  readonly scaleIndex: number;
  readonly geometry: TickGeometry;
  readonly opacity: number;
}

export class ScaleTransition {
  private fromIndex: number | null = null;
  private toIndex: number | null = null;
  private settledFromIndex: number | null = null;
  private settledToIndex: number | null = null;
  private direction: 1 | -1 = 1;
  private frameTime = 1;
  private lastTickMs = 0;

  get active(): boolean {
    return this.fromIndex !== null && this.toIndex !== null;
  }

  get targetIndex(): number | null {
    return this.toIndex ?? this.settledToIndex;
  }

  get currentFrameTime(): number {
    return this.frameTime;
  }

  get isReversing(): boolean {
    return this.active && this.direction < 0;
  }

  start(fromIndex: number, toIndex: number, nowMs: number): void {
    if (
      this.settledFromIndex === fromIndex &&
      this.settledToIndex === toIndex &&
      !this.active
    ) {
      return;
    }
    if (
      this.fromIndex === fromIndex &&
      this.toIndex === toIndex &&
      this.direction === 1 &&
      this.frameTime >= 1
    ) {
      return;
    }

    const sameTransition = this.fromIndex === fromIndex && this.toIndex === toIndex;
    this.fromIndex = fromIndex;
    this.toIndex = toIndex;
    this.settledFromIndex = null;
    this.settledToIndex = null;
    if (!sameTransition) {
      this.frameTime = 0;
    }
    this.direction = 1;
    this.lastTickMs = nowMs;
  }

  reverse(nowMs: number): boolean {
    if (this.active) {
      if (this.frameTime <= 0) {
        return false;
      }
      if (this.direction < 0) {
        return true;
      }
      this.frameTime = Math.min(this.frameTime, VISIBLE_TRANSITION_END);
      this.direction = -1;
      this.lastTickMs = nowMs;
      return true;
    }
    if (this.settledFromIndex !== null && this.settledToIndex !== null) {
      this.fromIndex = this.settledFromIndex;
      this.toIndex = this.settledToIndex;
      this.settledFromIndex = null;
      this.settledToIndex = null;
      this.frameTime = VISIBLE_TRANSITION_END;
      this.direction = -1;
      this.lastTickMs = nowMs;
      return true;
    }
    return false;
  }

  snapTo(scaleIndex: number): number {
    this.fromIndex = null;
    this.toIndex = null;
    this.settledFromIndex = null;
    this.settledToIndex = null;
    this.direction = 1;
    this.frameTime = 1;
    return scaleIndex;
  }

  /** Advance normalized playback time; returns collapsed scale index if reversal finished. */
  advance(nowMs: number): number | null {
    if (!this.active) {
      return null;
    }
    const dt = Math.max(0, nowMs - this.lastTickMs);
    this.lastTickMs = nowMs;
    const delta = dt / SCALE_TRANSITION_DURATION_MS;

    if (this.direction > 0) {
      this.frameTime = clamp(this.frameTime + delta, 0, 1);
      if (this.frameTime >= 1) {
        this.settledFromIndex = this.fromIndex;
        this.settledToIndex = this.toIndex;
        this.fromIndex = null;
        this.toIndex = null;
        this.direction = 1;
      }
      return null;
    }

    this.frameTime = clamp(this.frameTime - delta, 0, VISIBLE_TRANSITION_END);
    if (this.frameTime <= 0) {
      const collapsed = this.fromIndex;
      this.fromIndex = null;
      this.toIndex = null;
      this.settledFromIndex = null;
      this.settledToIndex = null;
      this.direction = 1;
      this.frameTime = 0;
      return collapsed;
    }
    return null;
  }

  motionProgress(): number {
    const time = linearWindow(this.frameTime, 0, VISIBLE_TRANSITION_END);
    if (this.direction > 0) {
      return easeOutCubic(time);
    }
    return reversedEaseOutCubic(1 - time);
  }

  fraction(speedMbps: number, currentScaleIndex: number): number {
    if (!this.active || this.fromIndex === null || this.toIndex === null) {
      const maxMbps = GAUGE_SCALES[currentScaleIndex]?.maxMbps ?? 1000;
      return fractionForScale(speedMbps, maxMbps);
    }
    const fromMax = GAUGE_SCALES[this.fromIndex]?.maxMbps ?? 1000;
    const toMax = GAUGE_SCALES[this.toIndex]?.maxMbps ?? 1000;
    const before = fractionForScale(speedMbps, fromMax);
    const after = fractionForScale(speedMbps, toMax);
    return before + (after - before) * this.motionProgress();
  }

  tickFrames(currentScaleIndex: number, dims: DialDimensions): TickFrame[] {
    if (!this.active || this.fromIndex === null || this.toIndex === null) {
      const ticks = GAUGE_SCALES[currentScaleIndex]?.ticks ?? [];
      return ticks.map((tick) => ({
        value: tick,
        scaleIndex: currentScaleIndex,
        geometry: tickGeometryForScale(tick, currentScaleIndex, dims),
        opacity: 1,
      }));
    }

    const fromIdx = this.fromIndex;
    const toIdx = this.toIndex;
    const beforeTicks = new Set(GAUGE_SCALES[fromIdx]?.ticks ?? []);
    const afterTicks = new Set(GAUGE_SCALES[toIdx]?.ticks ?? []);
    const allTicks = Array.from(new Set([...beforeTicks, ...afterTicks])).sort((a, b) => a - b);

    const motion = this.motionProgress();
    const arcTime = linearWindow(this.frameTime, 0, VISIBLE_TRANSITION_END);
    const frames: TickFrame[] = [];

    for (const tick of allTicks) {
      const inBefore = beforeTicks.has(tick);
      const inAfter = afterTicks.has(tick);

      if (inBefore && inAfter) {
        const before = tickGeometryForScale(tick, fromIdx, dims);
        const after = tickGeometryForScale(tick, toIdx, dims);
        frames.push({
          value: tick,
          scaleIndex: toIdx,
          geometry: curvedGeometry(before, after, motion),
          opacity: 1,
        });
      } else if (inBefore) {
        const before = tickGeometryForScale(tick, fromIdx, dims);
        let geometry = before;
        const replacement = REPLACED_TICKS[tick];
        if (replacement !== undefined && afterTicks.has(replacement)) {
          const after = tickGeometryForScale(replacement, toIdx, dims);
          geometry = curvedGeometry(before, after, motion);
        }
        frames.push({
          value: tick,
          scaleIndex: fromIdx,
          geometry,
          opacity: 1 - smoothWindow(arcTime, 0, 0.75),
        });
      } else {
        const source = REPLACEMENT_SOURCES[tick];
        const [winStart, winEnd] = MAJOR_TICK_WINDOWS[tick] ?? [0.28, 0.48];
        const opacity =
          source !== undefined && beforeTicks.has(source)
            ? smoothWindow(arcTime, 0.25, 1)
            : smoothWindow(this.frameTime, winStart, winEnd);

        const after = tickGeometryForScale(tick, toIdx, dims);
        let geometry = after;
        if (source !== undefined && beforeTicks.has(source)) {
          const before = tickGeometryForScale(source, fromIdx, dims);
          geometry = curvedGeometry(before, after, motion);
        } else {
          const arcDeg = MAJOR_TICK_ARC_DEGREES[tick];
          if (arcDeg !== undefined) {
            const before = rotateGeometry(after, (arcDeg * Math.PI) / 180);
            const localTime = linearWindow(this.frameTime, winStart, winEnd);
            geometry = curvedGeometry(before, after, easeOutCubic(localTime), 0);
          }
        }
        frames.push({
          value: tick,
          scaleIndex: toIdx,
          geometry,
          opacity,
        });
      }
    }

    return frames;
  }
}
