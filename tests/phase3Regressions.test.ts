import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { JSDOM } from "jsdom";
import type { Channel } from "@tauri-apps/api/core";
import { GaugeModel } from "../src/gauge/controller";
import { PingPresentation } from "../src/gauge/pingPresentation";
import { CanvasGaugeRenderer, MAX_BACKING_PX } from "../src/gauge/renderer";
import { ProgressTimeline } from "../src/gauge/timeline";
import { IpcClient, type InvokeTransport } from "../src/ipc/client";
import { PickerController, canonicalizeManualId } from "../src/state/pickerController";
import { RunController } from "../src/state/runController";
import { renderPickerModal, renderSetupModal, type ModalContext } from "../src/ui/modals";
import { FakeClock } from "./helpers/fakeClock";

describe("Phase 3 Frontend Regressions", () => {
  it("F06: picker keeps search enabled during loading, clears stale states, does not silently truncate 123456, and labels direct ID", () => {
    const dom = new JSDOM("<!doctype html><body><div id='host'></div></body>");
    (globalThis as unknown as { document: Document }).document = dom.window.document;
    (globalThis as unknown as { HTMLElement: typeof HTMLElement }).HTMLElement =
      dom.window.HTMLElement;
    (globalThis as unknown as { Node: typeof Node }).Node = dom.window.Node;

    const clock = new FakeClock();
    const pendingResolvers: Array<(v: unknown) => void> = [];
    const picker = new PickerController(clock, {
      searchDirectory: () => new Promise((res) => pendingResolvers.push(res)) as never,
      lookupServer: () =>
        Promise.reject({ kind: "app", error: { code: "directoryUnavailable", retryable: true, detail: null, retryAfterMs: null } }),
      cancelRequest: async () => ({ requestId: "c1", cancelled: true }),
    });

    picker.openModal();
    const ctx: ModalContext = {
      ipc: {} as IpcClient,
      locale: "en",
      setup: null,
      settings: {
        plainUi: false,
        accentColors: false,
        autoRange: true,
        measurementDecimals: 2,
        colorScheme: "system",
        keepHistory: true,
        language: "en",
        lastAutoServer: null,
      },
      picker,
      onRefreshSetup: async () => {},
      onSettingsUpdated: () => {},
      onRefreshNearby: async () => {},
      onToggleFavorite: async () => {},
      onErrorNotice: () => {},
      onClose: () => picker.closeModal(),
    };

    const modal = renderPickerModal(ctx);
    dom.window.document.body.appendChild(modal.backdrop);
    picker.subscribe(() => modal.refreshView());

    // Enter 6 digits: must NOT silently truncate to 12345!
    picker.onSearchInput("123456");
    expect(picker.currentModalState.activeMode).toBe("id");
    expect(picker.currentModalState.idDraft).toBe("123456");
    expect(canonicalizeManualId("123456")).toBeNull();

    // Switch back to search, start loading, verify searchInput stays enabled so user can refine/cancel
    picker.switchMode("search");
    picker.onSearchInput("mil");
    picker.submitSearchImmediate();
    const searchEl = modal.backdrop.querySelector("input[type='search']") as HTMLInputElement;
    expect(searchEl.disabled).toBe(false);

    // Edit to < 3 chars clears loading immediately
    picker.onSearchInput("mi");
    expect(picker.currentModalState.searchState.kind).toBe("idle");

    // Verify unavailability shows exact ID on direct button
    picker.switchMode("id");
    picker.onIdInput("12345");
    picker.submitIdLookup();
    return Promise.resolve().then(() =>
      Promise.resolve().then(() => {
        const directBtn = Array.from(modal.backdrop.querySelectorAll("button")).find((b) =>
          b.textContent?.includes("Use Unverified ID")
        );
        expect(directBtn?.textContent).toContain("#12345");

        picker.closeModal();
        expect(picker.currentModalState.searchState.kind).toBe("idle");
        expect(picker.currentModalState.idState.kind).toBe("idle");
      })
    );
  });

  it("F07: first-run consent modal is dismissible via Escape/Decline cleanly", async () => {
    const dom = new JSDOM("<!doctype html><body></body>");
    (globalThis as unknown as { document: Document }).document = dom.window.document;
    (globalThis as unknown as { HTMLElement: typeof HTMLElement }).HTMLElement =
      dom.window.HTMLElement;
    (globalThis as unknown as { Node: typeof Node }).Node = dom.window.Node;

    let closedCount = 0;
    let consentCalls: boolean[] = [];
    const clock = new FakeClock();
    const picker = new PickerController(clock);

    const ctx: ModalContext = {
      ipc: {
        setConsent: async (accepted: boolean) => {
          consentCalls.push(accepted);
          return {} as never;
        },
      } as unknown as IpcClient,
      locale: "en",
      setup: {
        requestId: "r1",
        consent: { accepted: false, provider: "ookla", revision: 1, acceptedAtUtc: null, needsRefresh: false },
        cli: {
          status: "unconfigured",
          approvedPath: null,
          resolvedPath: null,
          detectedCandidates: [],
          version: null,
          lastError: null,
        },
        providerEnabled: true,
        directoryEnabled: true,
        setupLinks: [],
        legacyCandidates: [],
      },
      settings: {
        plainUi: false,
        accentColors: false,
        autoRange: true,
        measurementDecimals: 2,
        colorScheme: "system",
        keepHistory: true,
        language: "en",
        lastAutoServer: null,
      },
      picker,
      onRefreshSetup: async () => {},
      onSettingsUpdated: () => {},
      onRefreshNearby: async () => {},
      onToggleFavorite: async () => {},
      onErrorNotice: () => {},
      onClose: () => {
        closedCount += 1;
      },
    };

    const modal = renderSetupModal(ctx);
    dom.window.document.body.appendChild(modal);

    const declineBtn = Array.from(modal.querySelectorAll("button")).find(
      (b) => b.textContent === "Decline"
    ) as HTMLButtonElement | undefined;
    expect(declineBtn).toBeDefined();
    declineBtn!.click();
    await Promise.resolve();
    await Promise.resolve();
    expect(consentCalls).toEqual([false]);
    expect(closedCount).toBe(1);

    const panel = modal.querySelector(".modal-panel") as HTMLElement;
    panel.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    expect(closedCount).toBe(2);
  });

  it("F08: IpcClient sends startRequestId on ack/cancel and ACKs recovered snapshot seq", async () => {
    const calls: Array<{ cmd: string; args: Record<string, unknown> }> = [];
    const holder: { channel: { onmessage?: (msg: unknown) => void } | null } = { channel: null };

    const transport: InvokeTransport = {
      createChannel: <T>() => {
        const ch = { onmessage: undefined } as unknown as Channel<T>;
        holder.channel = ch as unknown as { onmessage?: (msg: unknown) => void };
        return ch;
      },
      invoke: async <T>(cmd: string, args: Record<string, unknown>): Promise<T> => {
        calls.push({ cmd, args });
        if (cmd === "open_session") {
          return { sessionToken: "sess-1", appVersion: "0.1.0", platform: "linux" } as T;
        }
        if (cmd === "start_run") {
          return { requestId: "req-start-42", runId: "run-42", choice: { kind: "automatic" } } as T;
        }
        if (cmd === "get_run_status") {
          return {
            requestId: "q1",
            runId: "run-42",
            startRequestId: "req-start-42",
            choice: { kind: "automatic" },
            state: "running",
            stopping: false,
            lastSeq: 5,
            elapsedMs: 500,
            phase: "download",
            server: null,
            isp: null,
            idleLatencyMs: 9,
            jitterMs: 1,
            downloadMbps: 300,
            downloadProgress: 0.4,
            downloadLatencyMs: 20,
            uploadMbps: null,
            uploadProgress: null,
            uploadLatencyMs: null,
            terminal: null,
          } as T;
        }
        if (cmd === "ack_run_events") {
          const req = args.request as { startRequestId?: string; seq: number };
          expect(req.startRequestId).toBe("req-start-42");
          return { requestId: "ack1", runId: "run-42", ackedSeq: req.seq } as T;
        }
        if (cmd === "cancel_run") {
          const req = args.request as { startRequestId?: string; runId: string };
          expect(req.startRequestId).toBe("req-start-42");
          return { requestId: "c1", runId: req.runId, accepted: true, alreadyTerminal: false } as T;
        }
        throw new Error(`unexpected cmd ${cmd}`);
      },
    };

    const ipc = new IpcClient(transport);
    await ipc.openSession();
    let recoveredSeq = 0;
    await ipc.startRun(
      { kind: "automatic" },
      {
        onEvent: () => {},
        onRecoveredSnapshot: (s) => {
          recoveredSeq = s.lastSeq;
        },
        onTerminal: () => {},
        onError: () => {},
      },
      "req-start-42"
    );

    // Emit out-of-order seq 4 causing gap recovery -> must query get_run_status AND ACK seq 5
    holder.channel?.onmessage?.({
      schemaVersion: 1,
      requestId: "req-start-42",
      runId: "run-42",
      seq: 4,
      elapsedMs: 400,
      event: { kind: "ping", latencyMs: 9, jitterMs: 1 },
    });
    await new Promise((r) => setTimeout(r, 20));
    expect(recoveredSeq).toBe(5);
    const ackCalls = calls.filter((c) => c.cmd === "ack_run_events");
    expect(ackCalls.some((c) => (c.args.request as { seq: number }).seq === 5)).toBe(true);

    await ipc.cancelRun("run-42");
    expect(calls.some((c) => c.cmd === "cancel_run")).toBe(true);
    // Clean up watchdog timer by reopening session
    await ipc.openSession();
  });

  it("F11 & F12: PingPresentation preserves sourceElapsedMs across batched events, markStopping starts immediate reset, ScaleTransition settles active=false yet still reverses", () => {
    // 1. Batched sourceElapsedMs deltas preserved in PingPresentation
    const clock = new FakeClock();
    const releasedAt: number[] = [];
    const pres = new PingPresentation(clock, () => {
      releasedAt.push(clock.nowMs());
    });
    pres.start();
    clock.advanceTo(1700);
    // Events batched at same wall clock 1700 ms (before 1800ms ping minimum), with backend timestamps 160 ms apart
    pres.deferTransfer({
      phase: "download",
      mbps: 100,
      progress: 0.1,
      loadedLatencyMs: null,
      sourceElapsedMs: 100,
    });
    pres.deferTransfer({
      phase: "download",
      mbps: 150,
      progress: 0.2,
      loadedLatencyMs: null,
      sourceElapsedMs: 260,
    });
    clock.advanceTo(2000);
    expect(releasedAt).toEqual([1800, 1960]);

    // 2. RunController markStopping starts gauge/progress cancel immediately & setReducedMotion cancels pending timers
    const ctrl = new RunController(clock);
    ctrl.beginNewRun({ kind: "automatic" });
    ctrl.handleRunEvent({
      schemaVersion: 1,
      requestId: "r1",
      runId: "run1",
      seq: 1,
      elapsedMs: 0,
      event: { kind: "started", choice: { kind: "automatic" } },
    });
    ctrl.handleRunEvent({
      schemaVersion: 1,
      requestId: "r1",
      runId: "run1",
      seq: 2,
      elapsedMs: 2500,
      event: { kind: "sample", phase: "download", mbps: 400, progress: 0.4, loadedLatencyMs: 20 },
    });
    ctrl.markStopping();
    expect(ctrl.snapshot().buttonState).toBe("stopping");
    expect(ctrl.gauge.phase).toBe("cancel");
    expect(ctrl.progress.state).toBe("fading-out");

    // 3. ScaleTransition expansion settles to active === false at t >= 1050, yet GaugeModel.setPhase("done") smoothly reverses
    const gauge = new GaugeModel();
    gauge.setPhase("download", 0);
    gauge.setTarget(1500, 100);
    expect(gauge.scaleIndex).toBe(2);
    expect(gauge.scaleTransition.active).toBe(true);
    gauge.advance(1200);
    expect(gauge.scaleTransition.active).toBe(false);
    gauge.setPhase("done", 1200);
    // Needle reset crosses midpoint cleanly, then reverses back to 1000 Mbps scale
    gauge.advance(2100);
    gauge.advance(3600);
    expect(gauge.scaleIndex).toBe(1);

    // 4. ProgressTimeline completes opacity fade-in cleanly before fraction fade-out even on big time jumps
    const bar = new ProgressTimeline();
    bar.setPhase("ping", 0);
    bar.setPhase("download", 0);
    bar.setFraction(0.8, 0, "download");
    bar.advance(2000);
    expect(bar.phase).toBe("download");
    expect(bar.fraction).toBeGreaterThan(0);

    // 5. CanvasGaugeRenderer caps backing resolution <= 2048px even if viewport > 2048
    const fakeCanvas = { width: 0, height: 0, getContext: () => null } as unknown as HTMLCanvasElement;
    const renderer = new CanvasGaugeRenderer(fakeCanvas, gauge, "en", {
      dark: false,
      foregroundRgb: [0, 0, 0],
      surfaceRgb: [255, 255, 255],
      accentRgb: [0, 120, 212],
      fontFamily: "sans-serif",
    });
    renderer.resize(3000, 3000, 2);
    expect(fakeCanvas.width).toBeLessThanOrEqual(MAX_BACKING_PX);
    expect(fakeCanvas.height).toBeLessThanOrEqual(MAX_BACKING_PX);
  });

  it("F15: styles.css defines unconditional [hidden] rule outside media queries", () => {
    const css = fs.readFileSync(path.resolve("src/ui/styles.css"), "utf8");
    const firstBlock = css.slice(0, css.indexOf("@media"));
    expect(firstBlock).toMatch(/\[hidden\]\s*\{\s*display:\s*none\s*!important;\s*\}/);
    const matches = css.match(/\[hidden\]/g) ?? [];
    expect(matches.length).toBe(1);
  });

  it("L1, L3, L5: setup refreshes on failed replacement, delayed snapshot cannot resurrect terminal, and stopping/t=0/reduced-motion invariants hold", async () => {
    // L1: Setup modal refreshes and surfaces error when replacement candidate returns ConsentRequired
    const dom = new JSDOM("<!doctype html><body></body>");
    (globalThis as unknown as { document: Document }).document = dom.window.document;
    (globalThis as unknown as { HTMLElement: typeof HTMLElement }).HTMLElement =
      dom.window.HTMLElement;
    (globalThis as unknown as { Node: typeof Node }).Node = dom.window.Node;

    let refreshCount = 0;
    let savedSetupNotice: string | null = null;
    const modal = renderSetupModal({
      ipc: {
        probeCli: async () => {
          throw { code: "consentRequired", retryable: false, detail: "re-consent", retryAfterMs: null };
        },
      } as unknown as IpcClient,
      locale: "en",
      setup: {
        requestId: "s1",
        consent: { accepted: true, provider: "ookla", revision: 1, acceptedAtUtc: "2026-01-01T00:00:00Z", needsRefresh: false },
        cli: {
          status: "ready",
          approvedPath: "/bin/a",
          resolvedPath: "/bin/a",
          detectedCandidates: [{ path: "/bin/b", source: "pathEnv", fileSize: 12 }],
          version: "1.2.0.84",
          lastError: null,
        },
        providerEnabled: true,
        directoryEnabled: true,
        setupLinks: [],
        legacyCandidates: [],
      },
      settings: {
        plainUi: false,
        accentColors: false,
        autoRange: true,
        measurementDecimals: 2,
        colorScheme: "system",
        keepHistory: true,
        language: "en",
        lastAutoServer: null,
      },
      picker: new PickerController(new FakeClock()),
      setupNotice: null,
      onSetupNotice: (msg) => {
        savedSetupNotice = msg;
      },
      onRefreshSetup: async () => {
        refreshCount += 1;
      },
      onSettingsUpdated: () => {},
      onRefreshNearby: async () => {},
      onToggleFavorite: async () => {},
      onErrorNotice: () => {},
      onClose: () => {},
    });
    const approveBtn = Array.from(modal.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Approve & Verify")
    ) as HTMLButtonElement;
    approveBtn.click();
    await Promise.resolve();
    await Promise.resolve();
    expect(refreshCount).toBe(1);
    expect(savedSetupNotice).toContain("re-consent");

    // L3: Delayed non-terminal snapshot after terminal must never resurrect RunController
    const choice = { kind: "automatic" } as const;
    const ev = (seq: number, event: unknown) => ({
      schemaVersion: 1 as const,
      requestId: "req-l3",
      runId: "run-l3",
      seq,
      elapsedMs: 0,
      event: event as never,
    });
    const inboxHolder: { onmessage?: (msg: unknown) => void } = {};
    let resolveDelayed!: () => void;
    const consumer = new RunController(new FakeClock());
    consumer.beginNewRun(choice);
    const ipc = new IpcClient({
      createChannel: () => {
        return inboxHolder as unknown as Channel<unknown>;
      },
      invoke: async <T>(cmd: string, args?: Record<string, unknown>): Promise<T> => {
        const r = (args?.request ?? {}) as { requestId: string; seq?: number };
        if (cmd === "open_session") return { sessionToken: "s-l3", appVersion: "0.1.0", platform: "linux" } as T;
        if (cmd === "start_run") return { requestId: r.requestId, runId: "run-l3", choice } as T;
        if (cmd === "ack_run_events") return { requestId: r.requestId, runId: "run-l3", ackedSeq: r.seq } as T;
        if (cmd === "get_run_status") {
          return new Promise<T>((res) => {
            resolveDelayed = () =>
              res({
                requestId: r.requestId,
                runId: "run-l3",
                startRequestId: "req-l3",
                choice,
                state: "running",
                stopping: false,
                lastSeq: 1,
                elapsedMs: 5,
                phase: "ping",
                server: null,
                isp: null,
                idleLatencyMs: null,
                jitterMs: null,
                downloadMbps: null,
                downloadProgress: null,
                downloadLatencyMs: null,
                uploadMbps: null,
                uploadProgress: null,
                uploadLatencyMs: null,
                terminal: null,
              } as T);
          });
        }
        throw new Error(`unexpected ${cmd}`);
      },
    });
    await ipc.openSession();
    await ipc.startRun(
      choice,
      {
        onEvent: (e) => consumer.handleRunEvent(e),
        onRecoveredSnapshot: (s) => consumer.applyRecoveredSnapshot(s),
        onTerminal: () => {},
        onError: () => {},
      },
      "req-l3"
    );
    inboxHolder.onmessage?.(ev(1, { kind: "started", choice }));
    inboxHolder.onmessage?.(ev(3, { kind: "terminal", outcome: { kind: "cancelled", reason: "user" } }));
    inboxHolder.onmessage?.(ev(2, { kind: "phase", phase: "ping" }));
    inboxHolder.onmessage?.(ev(3, { kind: "terminal", outcome: { kind: "cancelled", reason: "user" } }));
    expect(consumer.snapshot().uiPhase).toBe("cancelled");
    resolveDelayed();
    await new Promise((r) => setTimeout(r, 10));
    expect(consumer.snapshot().uiPhase).toBe("cancelled");
    expect(consumer.snapshot().buttonState).toBe("start");
    await ipc.openSession();

    // L5: markStopping suppresses late samples; same-frame t=0 timeline keeps ping first; runtime reduced-motion snaps immediately
    const stopClock = new FakeClock();
    const stopCtrl = new RunController(stopClock);
    stopCtrl.beginNewRun(choice);
    stopCtrl.handleRunEvent(ev(1, { kind: "started", choice }));
    stopCtrl.markStopping();
    stopCtrl.handleRunEvent(ev(2, { kind: "sample", phase: "download", mbps: 900, progress: 0.25, loadedLatencyMs: null }));
    expect(stopCtrl.snapshot().uiPhase).toBe("ping");
    expect(stopCtrl.gauge.phase).toBe("cancel");
    expect(stopCtrl.gauge.target).toBe(0);

    const progress = new ProgressTimeline();
    progress.setPhase("ping", 0);
    progress.setPhase("upload", 0);
    progress.setPhase("done", 0);
    expect(progress.phase).toBe("ping");

    const animGauge = new GaugeModel();
    animGauge.setPhase("download", 0);
    animGauge.setTarget(800, 0);
    expect(animGauge.isAnimating).toBe(true);
    animGauge.setReducedMotion(true);
    expect(animGauge.isAnimating).toBe(false);
    expect(animGauge.value).toBe(800);

    progress.setReducedMotion(true);
    expect(progress.active).toBe(false);
  });

  it("L5: keeps Ping progress idle until first acceptance across delayed, rejected, and duplicate starts", () => {
    const choice = { kind: "automatic" } as const;
    const mkEv = (seq: number, event: unknown) => ({
      schemaVersion: 1 as const,
      requestId: "req-l5",
      runId: "run-l5",
      seq,
      elapsedMs: 0,
      event: event as never,
    });

    // 1. Delayed start acceptance: advancing 1600 ms before invoke acceptance keeps Ping idle & 0
    const delayClock = new FakeClock();
    const delayCtrl = new RunController(delayClock);
    delayCtrl.beginNewRun(choice);
    delayClock.advanceBy(1600);
    delayCtrl.progress.advance(delayClock.nowMs());
    expect(delayCtrl.snapshot().runId).toBeNull();
    expect(delayCtrl.snapshot().uiPhase).toBe("idle");
    expect(delayCtrl.gauge.phase).toBe("idle");
    expect(delayCtrl.progress.state).toBe("hidden");
    expect(delayCtrl.progress.fraction).toBe(0);
    expect(delayCtrl.progress.opacity).toBe(0);

    // 2. Rejected start invoke: Ping remains unstarted and transitions cleanly to error
    delayCtrl.handleInvokeStartFailure({ kind: "transport", message: "invoke rejected" });
    expect(delayCtrl.snapshot().uiPhase).toBe("error");
    expect(delayCtrl.progress.fraction).toBe(0);
    expect(delayCtrl.progress.opacity).toBe(0);

    // 3. First acceptance starts Ping once; duplicate started/phase events or late reconcile do not restart completed timer
    const dupClock = new FakeClock();
    const dupCtrl = new RunController(dupClock);
    dupCtrl.beginNewRun(choice);
    dupCtrl.handleRunEvent(mkEv(1, { kind: "started", choice }));
    expect(dupCtrl.snapshot().uiPhase).toBe("ping");
    expect(dupCtrl.snapshot().runId).toBe("run-l5");
    expect(dupCtrl.progress.state).toBe("fading-in");

    // Advance past full Ping completion + opacity fade-in while Ping phase settles to fraction=1
    dupClock.advanceBy(1600);
    dupCtrl.progress.advance(dupClock.nowMs());
    expect(dupCtrl.progress.fraction).toBe(1);
    expect(dupCtrl.progress.opacity).toBe(1);

    // Duplicate started event + duplicate ping phase + late reconcileStartedRun after timer already ran
    dupCtrl.handleRunEvent(mkEv(2, { kind: "started", choice }));
    dupCtrl.handleRunEvent(mkEv(3, { kind: "phase", phase: "ping" }));
    dupCtrl.reconcileStartedRun("run-l5", choice);
    dupClock.advanceBy(50);
    dupCtrl.progress.advance(dupClock.nowMs());
    expect(dupCtrl.progress.fraction).toBe(1);
    expect(dupCtrl.progress.opacity).toBe(1);
    expect(dupCtrl.snapshot().uiPhase).toBe("ping");

    // Verify transfer sample arrives after Ping hold ends (1800ms minimum hold from accepted start)
    dupCtrl.handleRunEvent(mkEv(4, { kind: "sample", phase: "download", mbps: 250, progress: 0.3, loadedLatencyMs: 12 }));
    expect(dupCtrl.snapshot().uiPhase).toBe("ping");
    dupClock.advanceBy(350);
    expect(dupCtrl.snapshot().uiPhase).toBe("download");
  });
});
