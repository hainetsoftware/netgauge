import type { Clock } from "../../src/gauge/pingPresentation";

interface ScheduledTimer {
  id: number;
  atMs: number;
  fn: () => void;
}

export class FakeClock implements Clock {
  private currentMs = 0;
  private nextId = 1;
  private timers: ScheduledTimer[] = [];

  nowMs(): number {
    return this.currentMs;
  }

  setTimeout(fn: () => void, delayMs: number): number {
    const id = this.nextId++;
    const atMs = this.currentMs + Math.max(0, delayMs);
    this.timers.push({ id, atMs, fn });
    this.timers.sort((a, b) => a.atMs - b.atMs || a.id - b.id);
    return id;
  }

  clearTimeout(handle: number): void {
    this.timers = this.timers.filter((t) => t.id !== handle);
  }

  advanceBy(ms: number): void {
    this.advanceTo(this.currentMs + ms);
  }

  advanceTo(targetMs: number): void {
    while (this.timers.length > 0 && this.timers[0]!.atMs <= targetMs) {
      const next = this.timers.shift()!;
      this.currentMs = next.atMs;
      next.fn();
    }
    this.currentMs = Math.max(this.currentMs, targetMs);
  }

  pendingTimerCount(): number {
    return this.timers.length;
  }
}
