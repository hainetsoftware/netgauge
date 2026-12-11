import { describe, expect, it } from "vitest";
import { GaugeModel } from "../src/gauge/controller";
import {
  angleDegForFraction,
  dialDimensions,
  fractionForScale,
} from "../src/gauge/geometry";
import { buildDitherMaskPixels, CanvasGaugeRenderer } from "../src/gauge/renderer";

describe("Gauge math vectors and geometry", () => {
  it("matches exact fractions and angles for M=1000 and M=10000", () => {
    const cases1000: readonly [number, number, number][] = [
      [0, 0, 135],
      [10, 0.3470806751, 228.7117823],
      [100, 0.6680104685, 315.3628265],
      [960, 0.9940972908, 403.4062685],
    ];
    for (const [v, expectedF, expectedDeg] of cases1000) {
      const f = fractionForScale(v, 1000);
      const deg = angleDegForFraction(f);
      expect(Math.abs(f - expectedF)).toBeLessThan(1e-8);
      expect(Math.abs(deg - expectedDeg)).toBeLessThan(1e-5);
    }

    const cases10000: readonly [number, number, number][] = [
      [960, 0.7456727513, 135 + 270 * 0.7456727513],
      [2500, 0.8495191999, 135 + 270 * 0.8495191999],
      [10000, 1.0, 405],
      [25000, 1.0, 405],
    ];
    for (const [v, expectedF, expectedDeg] of cases10000) {
      const f = fractionForScale(v, 10000);
      const deg = angleDegForFraction(f);
      expect(Math.abs(f - expectedF)).toBeLessThan(1e-8);
      expect(Math.abs(deg - expectedDeg)).toBeLessThan(1e-5);
    }
  });

  it("matches 330x330 baseline dial dimensions", () => {
    const dims = dialDimensions(330, 330);
    expect(dims.cx).toBeCloseTo(165, 6);
    expect(dims.cy).toBeCloseTo(165, 6);
    expect(dims.rOuter).toBeCloseTo(155.1, 6);
    expect(dims.rMid).toBeCloseTo(143.88, 6);
    expect(dims.ring).toBeCloseTo(22.44, 6);
    expect(dims.rInner).toBeCloseTo(132.66, 6);
    expect(dims.needleTip).toBeCloseTo(99.99, 6);
  });

  it("builds deterministic 64x64 dither mask and instruments glow zero vs positive", () => {
    const ditherA = buildDitherMaskPixels(64);
    const ditherB = buildDitherMaskPixels(64);
    expect(ditherA).toEqual(ditherB);
    expect(ditherA.some((v, idx) => idx % 4 === 3 && v > 0)).toBe(true);

    // Mock minimal 2D context for headless glow instrumentation check
    const noop = () => {};
    const mockGradient = { addColorStop: noop };
    const mockCtx = {
      save: noop,
      restore: noop,
      setTransform: noop,
      translate: noop,
      rotate: noop,
      clearRect: noop,
      beginPath: noop,
      closePath: noop,
      arc: noop,
      moveTo: noop,
      lineTo: noop,
      clip: noop,
      fill: noop,
      stroke: noop,
      fillRect: noop,
      fillText: noop,
      drawImage: noop,
      createPattern: () => ({}),
      createRadialGradient: () => mockGradient,
      createLinearGradient: () => mockGradient,
      measureText: () => ({ width: 20 }),
      putImageData: noop,
    } as unknown as CanvasRenderingContext2D;

    const fakeCanvas = {
      width: 330,
      height: 330,
      getContext: () => mockCtx,
    } as unknown as HTMLCanvasElement;

    // Polyfill minimal document.createElement for headless node environment
    const prevDoc = (globalThis as { document?: unknown }).document;
    (globalThis as { document?: unknown }).document = {
      createElement: () => ({ width: 64, height: 64, getContext: () => mockCtx }),
    };

    try {
      const model = new GaugeModel();
      const renderer = new CanvasGaugeRenderer(fakeCanvas, model, "en", {
        dark: false,
        foregroundRgb: [15, 23, 42],
        surfaceRgb: [255, 255, 255],
        accentRgb: [2, 132, 199],
        fontFamily: "sans-serif",
      });

      renderer.drawFrame(0);
      expect(renderer.instrumentation.lastFraction).toBe(0);
      expect(renderer.instrumentation.glowDrawn).toBe(false);

      model.setPhase("download", 0);
      model.setTarget(100, 0);
      renderer.drawFrame(500);
      expect(renderer.instrumentation.lastFraction).toBeGreaterThan(0);
      expect(renderer.instrumentation.glowDrawn).toBe(true);
    } finally {
      (globalThis as { document?: unknown }).document = prevDoc;
    }
  });
});
