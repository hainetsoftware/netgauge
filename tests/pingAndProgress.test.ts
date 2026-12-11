import { describe, expect, it } from "vitest";
import { GaugeModel } from "../src/gauge/controller";
import {
  PingPresentation,
  type TransferSampleInput,
} from "../src/gauge/pingPresentation";
import { ProgressTimeline } from "../src/gauge/timeline";
import { FakeClock } from "./helpers/fakeClock";

describe("Ping presentation, crossfade, and progress bar timeline", () => {
  it("holds ping min 1800 ms, extends 350 ms on samples, and replays ramp then catch-up", () => {
    const clock = new FakeClock();
    const released: Array<{ atMs: number; sample: TransferSampleInput }> = [];
    const pres = new PingPresentation(clock, (sample) => {
      released.push({ atMs: clock.nowMs(), sample });
    });

    pres.start(); // readableUntil = 1800
    clock.advanceTo(100);
    pres.notePingValue(); // max(1800, 450) = 1800

    clock.advanceTo(300);
    pres.deferTransfer({ phase: "download", mbps: 100, progress: 0.1, loadedLatencyMs: null });
    clock.advanceTo(450);
    pres.deferTransfer({ phase: "download", mbps: 101, progress: 0.2, loadedLatencyMs: null });
    clock.advanceTo(600);
    pres.deferTransfer({ phase: "download", mbps: 99, progress: 0.3, loadedLatencyMs: null });
    clock.advanceTo(750);
    pres.deferTransfer({ phase: "download", mbps: 102, progress: 0.4, loadedLatencyMs: null });
    clock.advanceTo(900);
    pres.deferTransfer({ phase: "download", mbps: 105, progress: 0.5, loadedLatencyMs: null });

    clock.advanceTo(1700);
    pres.notePingValue(); // extends release to max(1800, 1700+350) = 2050 ms

    expect(released.length).toBe(0);
    clock.advanceTo(2049);
    expect(released.length).toBe(0);

    clock.advanceTo(2600);
    expect(released.map((r) => r.atMs)).toEqual([2050, 2200, 2350, 2500, 2560]);
  });

  it("holds unstable ramp until >= 1200 ms and bounds buffer at 64 entries", () => {
    const clock = new FakeClock();
    const released: Array<{ atMs: number; mbps: number }> = [];
    const pres = new PingPresentation(clock, (sample) => {
      released.push({ atMs: clock.nowMs(), mbps: sample.mbps });
    });
    pres.start();

    // Unstable samples (10, 100, 10, 100...) every 300 ms from 300 to 1800 (elapsed 1200 at 1500)
    for (let t = 300; t <= 1800; t += 300) {
      clock.advanceTo(t);
      pres.deferTransfer({
        phase: "download",
        mbps: t % 600 === 0 ? 100 : 10,
        progress: null,
        loadedLatencyMs: null,
      });
    }
    clock.advanceTo(3200);
    expect(released.length).toBe(6);
    expect(released.map((r) => r.atMs)).toEqual([1800, 2100, 2400, 2700, 3000, 3060]);

    // 64-entry eviction ring & cancel followed by immediate new run
    const clock2 = new FakeClock();
    const rel2: number[] = [];
    const pres2 = new PingPresentation(clock2, (s) => rel2.push(s.mbps));
    pres2.start();
    for (let i = 1; i <= 70; i++) {
      clock2.advanceTo(i * 10);
      pres2.deferTransfer({ phase: "download", mbps: i, progress: null, loadedLatencyMs: null });
    }
    expect(pres2.bufferedCount).toBe(64);
    pres2.cancel();
    expect(pres2.bufferedCount).toBe(0);
    expect(clock2.pendingTimerCount()).toBe(0);

    // Mid-300 ms crossfade opacities equal 7/27
    const g = new GaugeModel();
    g.setPhase("ping", 0);
    g.setPhase("download", 100);
    g.advance(250); // midpoint u=0.5 of 300ms crossfade
    const [pingOp, speedOp] = g.crossfadeOpacities();
    expect(Math.abs(pingOp - 7 / 27)).toBeLessThan(1e-8);
    expect(Math.abs(speedOp - 7 / 27)).toBeLessThan(1e-8);
  });

  it("sequences progress bar completions, retains highest pending fraction, and never simulates success on cancel", () => {
    const bar = new ProgressTimeline();
    bar.setPhase("download", 0);
    bar.advance(160);
    expect(bar.state).toBe("tracking");

    bar.setFraction(0.25, 160);
    bar.advance(340);
    expect(bar.fraction).toBeCloseTo(0.25, 6);

    // Switching to upload at 0.25 completes over 180 + round(360 * 0.75) = 450 ms, then 260 ms fade, then 160 ms fade-in
    bar.setPhase("upload", 340);
    bar.setFraction(0.6, 360);
    bar.setFraction(0.4, 380); // regression ignored; retains 0.6

    bar.advance(340 + 450);
    expect(bar.fraction).toBeCloseTo(1, 6);
    expect(bar.state).toBe("fading-out");

    bar.advance(340 + 450 + 260);
    expect(bar.phase).toBe("upload");
    expect(bar.state).toBe("fading-in");

    bar.advance(340 + 450 + 260 + 180);
    expect(bar.fraction).toBeGreaterThanOrEqual(0.6 - 1e-6);

    // Burst upload + terminal while download pending stays ordered and completes cleanly
    const bar2 = new ProgressTimeline();
    bar2.setPhase("ping", 0);
    bar2.setPhase("download", 10);
    bar2.setPhase("upload", 15);
    bar2.setPhase("done", 20);
    bar2.advance(5000);
    expect(bar2.state).toBe("hidden");

    // Cancel fades without raising fraction to 1
    const bar3 = new ProgressTimeline();
    bar3.setPhase("download", 0);
    bar3.advance(160);
    bar3.setFraction(0.3, 160);
    bar3.advance(340);
    bar3.setPhase("cancel", 340);
    expect(bar3.state).toBe("fading-out");
    expect(bar3.fraction).toBeCloseTo(0.3, 6);
    bar3.advance(340 + 260);
    expect(bar3.state).toBe("hidden");
  });
});
