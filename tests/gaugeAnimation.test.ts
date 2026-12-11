import { describe, expect, it } from "vitest";
import { GaugeModel } from "../src/gauge/controller";
import { dialDimensions } from "../src/gauge/geometry";

describe("Gauge needle, handoff, reset, and scale morph animations", () => {
  it("tracks target 100 and retargets to 200 at 250 ms with exact midpoints", () => {
    const g = new GaugeModel();
    g.setPhase("download", 0);
    g.setTarget(100, 0);

    g.advance(250);
    expect(g.value).toBeCloseTo(87.5, 8);

    // Retarget to 200 at t=250 -> starts from 87.5
    g.setTarget(200, 250);
    g.advance(500); // midpoint of [250, 750]
    expect(g.value).toBeCloseTo(185.9375, 8);

    g.advance(750);
    expect(g.value).toBeCloseTo(200, 8);

    // Separate direct 100 completion check
    const g2 = new GaugeModel();
    g2.setPhase("download", 0);
    g2.setTarget(100, 0);
    g2.advance(500);
    expect(g2.value).toBeCloseTo(100, 8);
  });

  it("executes download->upload handoff reset keeping outgoing color until settle", () => {
    const g = new GaugeModel();
    g.setPhase("download", 0);
    g.setTarget(100, 0);
    g.advance(500);
    expect(g.value).toBeCloseTo(100, 8);
    expect(g.colorPhase).toBe("download");

    g.setPhase("upload", 500);
    g.setTarget(250, 500); // queued while settling
    g.advance(800); // 300ms into 600ms handoff
    expect(g.value).toBeCloseTo(50, 8);
    expect(g.colorPhase).toBe("download");

    g.advance(1100); // 600ms settle complete
    expect(g.value).toBeCloseTo(0, 8);
    expect(g.colorPhase).toBe("upload");

    g.advance(1600); // follows queued upload target over 500ms
    expect(g.value).toBeCloseTo(250, 8);
  });

  it("resets final 100 over 1600 ms via smootherstep and checks auto-range threshold", () => {
    const g = new GaugeModel();
    g.setPhase("download", 0);
    g.setTarget(959.999, 0);
    expect(g.maxScaleMbps).toBe(1000);

    // Auto-range disabled keeps 1000
    g.setAutoRange(false);
    g.setTarget(1200, 100);
    expect(g.maxScaleMbps).toBe(1000);

    // Auto-range enabled expands at >= 960
    g.setAutoRange(true);
    g.setTarget(960, 200);
    expect(g.maxScaleMbps).toBe(10000);

    // Final reset from 100
    const g2 = new GaugeModel();
    g2.setPhase("download", 0);
    g2.setTarget(100, 0);
    g2.advance(500);
    g2.setPhase("done", 500);

    g2.advance(1300); // 800ms midpoint
    expect(g2.value).toBeCloseTo(50, 8);
    g2.advance(2100); // 1600ms end
    expect(g2.value).toBeCloseTo(0, 8);
  });

  it("evaluates reversible 10 Gbps scale morph at t=0.35 and reverses with zero jump", () => {
    const g = new GaugeModel();
    g.setPhase("download", 0);
    g.setTarget(960, 0);
    g.advance(500); // needle reaches 960 while morph is in flight; let's check a fresh morph at t=0.35

    const gMorph = new GaugeModel();
    gMorph.setPhase("download", 0);
    // Start morph at t=0
    gMorph.setTarget(960, 0);
    // Pin value directly via reduced-motion-free check: advance 0.35 * 1050 = 367.5ms
    gMorph.advance(367.5);
    expect(gMorph.scaleTransition.currentFrameTime).toBeCloseTo(0.35, 8);
    expect(gMorph.scaleTransition.motionProgress()).toBeCloseTo(0.875, 8);

    // Pinned v = 960 fraction on morphing scale at t=0.35:
    const pinnedFrac = gMorph.scaleTransition.fraction(960, gMorph.scaleIndex);
    expect(Math.abs(pinnedFrac - 0.7767258187)).toBeLessThan(1e-8);

    // Reverse from that frame and verify zero geometry jump
    const dimsBefore = dialDimensions(330, 330);
    const framesBefore = gMorph.tickFrames(dimsBefore);
    gMorph.scaleTransition.reverse(367.5);
    const framesAfter = gMorph.tickFrames(dimsBefore);
    expect(gMorph.scaleTransition.fraction(960, gMorph.scaleIndex)).toBeCloseTo(pinnedFrac, 8);
    expect(framesAfter.length).toBe(framesBefore.length);
    for (let i = 0; i < framesBefore.length; i++) {
      expect(framesAfter[i]!.geometry).toEqual(framesBefore[i]!.geometry);
    }

    // Mid-morph resize changes absolute geometry only
    const dimsBig = dialDimensions(660, 660);
    const framesBig = gMorph.tickFrames(dimsBig);
    expect(framesBig[0]!.geometry[0]).toBeCloseTo(framesAfter[0]!.geometry[0] * 2, 6);

    // Tick fade windows & rotations check at 2500 / 5000 / 10000
    const gWindows = new GaugeModel();
    gWindows.scaleTransition.start(1, 2, 1000);
    gWindows.advance(1000 + 0.36 * 1050);
    const framesMid = gWindows.tickFrames(dimsBefore);
    const tick2500 = framesMid.find((f) => f.value === 2500)!;
    const tick10000 = framesMid.find((f) => f.value === 10000)!;
    expect(tick2500.opacity).toBeGreaterThan(0);
    expect(tick2500.opacity).toBeLessThan(1);
    expect(tick10000.opacity).toBe(0);
  });
});
