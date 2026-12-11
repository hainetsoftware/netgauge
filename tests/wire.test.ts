import { describe, expect, it } from "vitest";
import {
  decodeAppError,
  decodeRunEvent,
  decodeRunStatusSnapshot,
  decodeSetupState,
  parseInvokeError,
} from "../src/ipc/decode";

describe("Wire decoders and runtime schema guards", () => {
  it("decodes valid golden Rust RunEvent envelopes", () => {
    const raw = {
      schemaVersion: 1,
      requestId: "req-1",
      runId: "run-1",
      seq: 5,
      elapsedMs: 1234,
      event: {
        kind: "terminal",
        outcome: {
          kind: "succeeded",
          result: {
            runId: "run-1",
            timestamp: "2026-01-02T02:04:05.000Z",
            downloadMbps: 960,
            uploadMbps: 100,
            idleLatencyMs: 9.25,
            jitterMs: null,
            downloadLatencyMs: 32,
            uploadLatencyMs: null,
            packetLossPct: null,
            server: {
              id: "12345",
              name: "Rete",
              city: "Roma",
              country: "Italia",
              distanceKm: null,
            },
            isp: "Lab",
            resultUrl: "https://www.speedtest.net/result/1234567890",
          },
          history: "saved",
        },
      },
    };
    const decoded = decodeRunEvent(raw);
    expect(decoded.seq).toBe(5);
    expect(decoded.event.kind).toBe("terminal");
  });

  it("rejects malformed, NaN, coerced boolean, and missing-null fields", () => {
    expect(() =>
      decodeRunEvent({
        schemaVersion: 2,
        requestId: "a",
        runId: "b",
        seq: 1,
        elapsedMs: 0,
        event: { kind: "phase", phase: "ping" },
      })
    ).toThrow();

    expect(() =>
      decodeRunEvent({
        schemaVersion: 1,
        requestId: "a",
        runId: "b",
        seq: 1,
        elapsedMs: 0,
        event: {
          kind: "sample",
          phase: "download",
          mbps: Number.NaN,
          progress: null,
          loadedLatencyMs: null,
        },
      })
    ).toThrow();

    expect(() =>
      decodeAppError({
        code: "rateLimited",
        retryable: "true",
        detail: null,
        retryAfterMs: 1000,
      })
    ).toThrow();

    expect(() =>
      decodeSetupState({
        requestId: "r1",
        consent: {
          accepted: false,
          provider: "ookla",
          revision: 1,
          acceptedAtUtc: null,
          needsRefresh: false,
        },
        cli: {
          status: "unconfigured",
          approvedPath: null,
          resolvedPath: null,
          detectedCandidates: [],
          version: null,
          // missing lastError null field -> must reject!
        },
        providerEnabled: true,
        directoryEnabled: true,
        setupLinks: [],
        legacyCandidates: [],
      })
    ).toThrow();
  });

  it("decodes RunStatusSnapshot and typed invoke errors", () => {
    const snap = decodeRunStatusSnapshot({
      requestId: "q1",
      runId: "run-9",
      startRequestId: "start-9",
      choice: { kind: "manualVerified", serverId: "12345" },
      state: "running",
      stopping: false,
      lastSeq: 4,
      elapsedMs: 500,
      phase: "download",
      server: null,
      isp: null,
      idleLatencyMs: 9.25,
      jitterMs: 0.5,
      downloadMbps: 300,
      downloadProgress: 0.5,
      downloadLatencyMs: 25,
      uploadMbps: null,
      uploadProgress: null,
      uploadLatencyMs: null,
      terminal: null,
    });
    expect(snap.choice?.kind).toBe("manualVerified");

    const parsedApp = parseInvokeError({
      code: "consentRequired",
      retryable: false,
      detail: "Consent needed",
      retryAfterMs: null,
    });
    expect(parsedApp.kind).toBe("app");

    const parsedTransport = parseInvokeError(new Error("IPC channel closed"));
    expect(parsedTransport.kind).toBe("transport");
  });
});
