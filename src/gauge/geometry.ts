import { clamp } from "./easing";

export interface GaugeScaleDef {
  readonly maxMbps: number;
  readonly ticks: readonly number[];
}

export const GAUGE_SCALES: readonly GaugeScaleDef[] = [
  { maxMbps: 100, ticks: [0, 1, 5, 10, 25, 50, 100] },
  { maxMbps: 1000, ticks: [0, 1, 5, 10, 25, 50, 100, 250, 500, 1000] },
  {
    maxMbps: 10000,
    ticks: [0, 1, 5, 10, 20, 50, 100, 300, 500, 1000, 2500, 5000, 10000],
  },
];

export const DEFAULT_SCALE_INDEX = 1;
export const EXPANSION_THRESHOLD_MBPS = 960;
export const START_ANGLE_DEG = 135;
export const SWEEP_ANGLE_DEG = 270;

const STANDARD_TICK_OFFSETS: Readonly<Record<number, readonly [number, number]>> = {
  0: [-0.354, 0.354],
  1: [-0.65, 0.14],
  5: [-0.4, -0.125],
  10: [-0.15, -0.25],
  25: [0, -0.45],
  50: [0.13, -0.31],
};

const EXTENDED_TICK_OFFSETS: Readonly<Record<number, readonly [number, number]>> = {
  0: [-0.354, 0.354],
  1: [-0.462, 0.191],
  5: [-0.7, 0],
  50: [0, -0.25],
  100: [0, -0.3],
  300: [-0.088, -0.088],
  2500: [-0.5, 0],
};

export interface DialDimensions {
  readonly s: number;
  readonly cx: number;
  readonly cy: number;
  readonly rOuter: number;
  readonly ring: number;
  readonly rInner: number;
  readonly rMid: number;
  readonly tickOuter: number;
  readonly tickInner: number;
  readonly labelRadius: number;
  readonly labelSize: number;
  readonly needleTip: number;
  readonly needleTail: number;
  readonly needleHalf: number;
  readonly hubOuter: number;
  readonly hubInner: number;
  readonly glowOuter: number;
  readonly glowInner: number;
}

export type TickGeometry = readonly [number, number, number, number, number, number];

export function fractionForScale(mbps: number, maxMbps: number): number {
  const safeMax = maxMbps > 0 ? maxMbps : 1000;
  const clamped = clamp(Number.isFinite(mbps) ? mbps : 0, 0, safeMax);
  return Math.log1p(clamped) / Math.log1p(safeMax);
}

export function angleDegForFraction(fraction: number): number {
  return START_ANGLE_DEG + SWEEP_ANGLE_DEG * fraction;
}

export function angleRadForFraction(fraction: number): number {
  return (angleDegForFraction(fraction) * Math.PI) / 180;
}

export function dialDimensions(width: number, height: number): DialDimensions {
  const s = Math.min(width, height);
  const cx = width / 2;
  const cy = height / 2;
  const rOuter = 0.47 * s;
  const ring = 0.068 * s;
  const rInner = rOuter - ring;
  const rMid = rOuter - ring / 2;
  const tickOuter = rInner - 0.01 * s;
  const tickInner = tickOuter - 0.028 * s;
  const labelRadius = rInner - 0.078 * s;
  const labelSize = 0.042 * s;

  return {
    s,
    cx,
    cy,
    rOuter,
    ring,
    rInner,
    rMid,
    tickOuter,
    tickInner,
    labelRadius,
    labelSize,
    needleTip: 0.303 * s,
    needleTail: 0.072 * s,
    needleHalf: 0.011 * s,
    hubOuter: 0.028 * s,
    hubInner: 0.013 * s,
    glowOuter: rMid - 0.3 * ring,
    glowInner: rMid - 1.75 * ring,
  };
}

export function opticalOffset(
  tick: number,
  scaleIndex: number,
  labelSize: number
): readonly [number, number] {
  const scaleMax = GAUGE_SCALES[scaleIndex]?.maxMbps ?? 1000;
  const table = scaleMax <= 1000 ? STANDARD_TICK_OFFSETS : EXTENDED_TICK_OFFSETS;
  const pair = table[tick] ?? [0, 0];
  const unit = 0.62 * labelSize;
  return [pair[0] * unit, pair[1] * unit];
}

export function tickGeometryForScale(
  tick: number,
  scaleIndex: number,
  dims: DialDimensions
): TickGeometry {
  const maxMbps = GAUGE_SCALES[scaleIndex]?.maxMbps ?? 1000;
  const angle = angleRadForFraction(fractionForScale(tick, maxMbps));
  const cosA = Math.cos(angle);
  const sinA = Math.sin(angle);
  const [ox, oy] = opticalOffset(tick, scaleIndex, dims.labelSize);

  return [
    cosA * dims.tickOuter,
    sinA * dims.tickOuter,
    cosA * dims.tickInner,
    sinA * dims.tickInner,
    cosA * dims.labelRadius + ox,
    sinA * dims.labelRadius + oy,
  ];
}

export function shortestAngularDelta(beforeAngle: number, afterAngle: number): number {
  const twoPi = 2 * Math.PI;
  const shifted = afterAngle - beforeAngle + Math.PI;
  const mod = ((shifted % twoPi) + twoPi) % twoPi;
  return mod - Math.PI;
}

function polarArcPoint(
  bx: number,
  by: number,
  ax: number,
  ay: number,
  progress: number,
  bow: number
): readonly [number, number] {
  const br = Math.hypot(bx, by);
  const ar = Math.hypot(ax, ay);
  const ba = Math.atan2(by, bx);
  const aa = Math.atan2(ay, ax);
  const delta = shortestAngularDelta(ba, aa);
  const angle = ba + delta * progress;
  let radius = br + (ar - br) * progress;
  radius += Math.min(br, ar) * bow * Math.sin(Math.PI * progress);
  return [Math.cos(angle) * radius, Math.sin(angle) * radius];
}

export function curvedGeometry(
  before: TickGeometry,
  after: TickGeometry,
  progress: number,
  labelBow = 0.025
): TickGeometry {
  const p0 = polarArcPoint(before[0], before[1], after[0], after[1], progress, 0);
  const p1 = polarArcPoint(before[2], before[3], after[2], after[3], progress, 0);
  const p2 = polarArcPoint(before[4], before[5], after[4], after[5], progress, labelBow);
  return [p0[0], p0[1], p1[0], p1[1], p2[0], p2[1]];
}

export function rotateGeometry(geom: TickGeometry, angleRad: number): TickGeometry {
  const cosA = Math.cos(angleRad);
  const sinA = Math.sin(angleRad);
  return [
    geom[0] * cosA - geom[1] * sinA,
    geom[0] * sinA + geom[1] * cosA,
    geom[2] * cosA - geom[3] * sinA,
    geom[2] * sinA + geom[3] * cosA,
    geom[4] * cosA - geom[5] * sinA,
    geom[4] * sinA + geom[5] * cosA,
  ];
}
