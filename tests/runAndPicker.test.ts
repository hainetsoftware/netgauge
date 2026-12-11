import { describe, expect, it } from "vitest";
import { JSDOM } from "jsdom";
import { IpcClient, type InvokeTransport } from "../src/ipc/client";
import type { Channel } from "@tauri-apps/api/core";
import { getCatalog, formatGaugeTick, formatNumber, resolveLocale } from "../src/locale";
import { PickerController } from "../src/state/pickerController";
import { RunController } from "../src/state/runController";
import { renderSetupModal, type ModalContext } from "../src/ui/modals";
import { FakeClock } from "./helpers/fakeClock";

describe("RunController, PickerController, IpcClient, Locale, and Accessible DOM", () => {
  it("applies final measurements and history status immediately before animations finish", () => {
    const clock = new FakeClock();
    const ctrl = new RunController(clock);
    ctrl.beginNewRun({ kind: "automatic" });

    ctrl.handleRunEvent({
      schemaVersion: 1,
      requestId: "req-1",
      runId: "run-1",
      seq: 1,
      elapsedMs: 0,
      event: { kind: "started", choice: { kind: "automatic" } },
    });
    ctrl.handleRunEvent({
      schemaVersion: 1,
      requestId: "req-1",
      runId: "run-1",
      seq: 2,
      elapsedMs: 100,
      event: {
        kind: "terminal",
        outcome: {
          kind: "succeeded",
          result: {
            runId: "run-1",
            timestamp: "2026-01-02T02:04:05.000Z",
            downloadMbps: 500,
            uploadMbps: 100,
            idleLatencyMs: 8,
            jitterMs: 0,
            downloadLatencyMs: 22,
            uploadLatencyMs: 31,
            packetLossPct: null,
            server: { id: "123", name: "Rete", city: "Roma", country: "IT", distanceKm: null },
            isp: "Lab",
            resultUrl: "https://www.speedtest.net/result/1234567890",
          },
          history: "saved",
        },
      },
    });

    // Final metrics & history status are already committed at t=0, while resultUrl reveal waits 330 ms
    const snap0 = ctrl.snapshot();
    expect(snap0.uiPhase).toBe("done");
    expect(snap0.headlineDownloadMbps).toBe(500);
    expect(snap0.historyStatus).toBe("saved");
    expect(snap0.resultActionVisible).toBe(false);

    clock.advanceBy(329);
    expect(ctrl.snapshot().resultActionVisible).toBe(false);
    clock.advanceBy(1);
    expect(ctrl.snapshot().resultActionVisible).toBe(true);
  });

  it("handles picker 449/450 ms debounce, Enter, digits routing, priority, and unverified fallback", async () => {
    const clock = new FakeClock();
    const calls: string[] = [];
    const picker = new PickerController(clock, {
      async searchDirectory(query, requestId) {
        calls.push(`search:${query}:${requestId}`);
        return {
          requestId,
          status: "ok",
          servers: [{ id: "12345", name: "Rete", city: "Roma", country: "Italia", distanceKm: 5 }],
        };
      },
      async lookupServer(serverId, requestId) {
        calls.push(`lookup:${serverId}:${requestId}`);
        return { requestId, found: false, server: null };
      },
      async cancelRequest(targetRequestId) {
        calls.push(`cancel:${targetRequestId}`);
        return { requestId: "c", cancelled: true };
      },
    });

    picker.openModal();
    picker.onSearchInput("Rom");
    clock.advanceBy(449);
    expect(calls.length).toBe(0);
    clock.advanceBy(1);
    expect(calls.length).toBe(1);
    expect(calls[0]).toContain("search:Rom:");

    // Digits-only routes to ID mode and never fires text search
    picker.onSearchInput("12345");
    expect(picker.currentModalState.activeMode).toBe("id");
    expect(picker.currentModalState.idDraft).toBe("12345");

    // Enter dispatches immediate search in search mode
    picker.switchMode("search");
    picker.onSearchInput("Milano");
    picker.submitSearchImmediate();
    await Promise.resolve();
    expect(calls.some((c) => c.startsWith("search:Milano:"))).toBe(true);

    // Selection priority & clearAdvanced restoring remembered nearby row
    picker.applyNearbyRefreshSuccess([
      { id: "100", name: "Nearby", city: "Rome", country: "IT", distanceKm: 1 },
    ]);
    picker.selectNearby("100");
    expect(picker.activeChoice).toEqual({ kind: "nearby", serverId: "100" });

    picker.commitManualUnverified("54321");
    expect(picker.activeChoice).toEqual({ kind: "manualUnverified", serverId: "54321" });

    // Refresh preserves committed advanced choice
    picker.applyNearbyRefreshSuccess([
      { id: "100", name: "Nearby", city: "Rome", country: "IT", distanceKm: 1 },
    ]);
    expect(picker.activeChoice).toEqual({ kind: "manualUnverified", serverId: "54321" });

    // Clearing advanced restores remembered nearby row
    picker.clearAdvanced();
    expect(picker.activeChoice).toEqual({ kind: "nearby", serverId: "100" });
  });

  it("recovers from channel sequence gap via get_run_status and reconciles early started event", async () => {
    let channelRef: Channel<unknown> | null = null;
    const acked: number[] = [];

    const transport: InvokeTransport = {
      createChannel<T>() {
        const ch = { onmessage: () => {} } as unknown as Channel<T>;
        channelRef = ch as unknown as Channel<unknown>;
        return ch;
      },
      async invoke<T>(cmd: string, args: Record<string, unknown>): Promise<T> {
        if (cmd === "open_session") {
          return { sessionToken: "sess-1", appVersion: "0.1.0", platform: "linux" } as T;
        }
        if (cmd === "start_run") {
          // Emit `started` BEFORE start_run resolves!
          channelRef?.onmessage?.({
            schemaVersion: 1,
            requestId: (args.request as { requestId: string }).requestId,
            runId: "run-early",
            seq: 1,
            elapsedMs: 0,
            event: { kind: "started", choice: { kind: "automatic" } },
          });
          return {
            requestId: (args.request as { requestId: string }).requestId,
            runId: "run-early",
            choice: { kind: "automatic" },
          } as T;
        }
        if (cmd === "ack_run_events") {
          acked.push((args.request as { seq: number }).seq);
          return {
            requestId: "r",
            runId: "run-early",
            ackedSeq: (args.request as { seq: number }).seq,
          } as T;
        }
        if (cmd === "get_run_status") {
          return {
            requestId: "q",
            runId: "run-early",
            startRequestId: "start-req",
            choice: { kind: "automatic" },
            state: "running",
            stopping: false,
            lastSeq: 5,
            elapsedMs: 100,
            phase: "download",
            server: null,
            isp: null,
            idleLatencyMs: 9,
            jitterMs: 1,
            downloadMbps: 120,
            downloadProgress: 0.5,
            downloadLatencyMs: null,
            uploadMbps: null,
            uploadProgress: null,
            uploadLatencyMs: null,
            terminal: null,
          } as T;
        }
        throw new Error(`unexpected cmd ${cmd}`);
      },
    };

    const ipc = new IpcClient(transport);
    await ipc.openSession();
    const events: number[] = [];
    let recoveredSeq = 0;

    await ipc.startRun(
      { kind: "automatic" },
      {
        onEvent: (ev) => events.push(ev.seq),
        onRecoveredSnapshot: (snap) => {
          recoveredSeq = snap.lastSeq;
        },
        onTerminal: () => {},
        onError: () => {},
      },
      "start-req"
    );

    expect(events).toEqual([1]);

    // Send out-of-order seq 4 (forward gap) -> triggers get_run_status recovery
    channelRef!.onmessage!({
      schemaVersion: 1,
      requestId: "start-req",
      runId: "run-early",
      seq: 4,
      elapsedMs: 50,
      event: { kind: "phase", phase: "download" },
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(recoveredSeq).toBe(5);
    expect(acked).toContain(1);
  });

  it("formats en and it locales including 2,5G and falls back unsupported locales to en", () => {
    expect(resolveLocale("system", "de-DE")).toBe("en");
    expect(resolveLocale("system", "it-IT")).toBe("it");
    expect(formatGaugeTick(2500, 10000, "it")).toBe("2,5G");
    expect(formatGaugeTick(2500, 10000, "en")).toBe("2.5G");
    expect(formatNumber(12.34, 2, "it")).toBe("12,34");
    expect(getCatalog("it").actionStart).toBe("Avvia test");
  });

  it("renders accessible modal safely with Esc handling and text-only escaping", () => {
    const dom = new JSDOM("<!doctype html><html><body></body></html>");
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    (globalThis as unknown as { document: Document }).document = dom.window.document;
    (globalThis as unknown as { window: Window }).window = dom.window as unknown as Window;

    try {
      let closed = false;
      const clock = new FakeClock();
      const ctx: ModalContext = {
        ipc: new IpcClient(),
        locale: "en",
        setup: {
          requestId: "r",
          consent: {
            accepted: true,
            provider: "ookla",
            revision: 1,
            acceptedAtUtc: "2026-01-01T00:00:00.000Z",
            needsRefresh: false,
          },
          cli: {
            status: "candidatePendingApproval",
            approvedPath: null,
            resolvedPath: "/usr/bin/<img src=x onerror=alert(1)>",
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
        picker: new PickerController(clock),
        onRefreshSetup: async () => {},
        onSettingsUpdated: () => {},
        onRefreshNearby: async () => {},
        onToggleFavorite: async () => {},
        onErrorNotice: () => {},
        onClose: () => {
          closed = true;
        },
      };

      const modal = renderSetupModal(ctx);
      dom.window.document.body.appendChild(modal);

      // Untrusted text never creates HTML elements
      expect(modal.querySelector("img")).toBeNull();
      expect(modal.textContent).toContain("<img src=x onerror=alert(1)>");

      // Esc key closes modal when allowed
      const panel = modal.querySelector("[role='dialog']")!;
      panel.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      expect(closed).toBe(true);
    } finally {
      (globalThis as unknown as { document: Document }).document = prevDoc;
      (globalThis as unknown as { window: Window }).window = prevWin;
    }
  });
});
