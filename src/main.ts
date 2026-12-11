import "./ui/styles.css";
import type { Clock } from "./gauge/pingPresentation";
import { CanvasGaugeRenderer, type GaugeTheme } from "./gauge/renderer";
import { IpcClient } from "./ipc/client";
import { parseInvokeError } from "./ipc/decode";
import type {
  FavoriteServer,
  RuntimeOverrides,
  Server,
  Settings,
  SetupState,
} from "./ipc/wire.generated";
import { getCatalog, resolveLocale, type ResolvedLocale } from "./locale";
import { PickerController } from "./state/pickerController";
import { RunController } from "./state/runController";
import { createSvgIcon, el, getFocusableElements } from "./ui/domHelpers";
import { formatMetricOrMissing, formatSelectedChoiceSummary, formatServerLabel } from "./ui/formatters";
import {
  formatErrorDisplay,
  renderAboutModal,
  renderHistoryModal,
  renderPickerModal,
  renderSetupModal,
  renderSettingsModal,
  type ActiveModalKind,
  type ModalContext,
} from "./ui/modals";

const browserClock: Clock = {
  nowMs: () => performance.now(),
  setTimeout: (fn, delayMs) => window.setTimeout(fn, delayMs),
  clearTimeout: (handle) => window.clearTimeout(handle),
};

class NetGaugeApp {
  private readonly ipc = new IpcClient();
  private readonly runCtrl = new RunController(browserClock);
  private readonly picker: PickerController;

  private appVersion = "0.1.0";
  private setup: SetupState | null = null;
  private persistedSettings: Settings = {
    plainUi: false,
    accentColors: false,
    autoRange: true,
    measurementDecimals: 2,
    colorScheme: "system",
    keepHistory: true,
    language: "system",
    lastAutoServer: null,
  };
  private runtimeOverrides: RuntimeOverrides = {
    plainUi: null,
    accentColors: null,
  };

  private activeModal: ActiveModalKind = null;
  private lastFocusedBeforeModal: HTMLElement | null = null;
  private pickerModalRefresh: (() => void) | null = null;
  private modalHost = el("div");
  private barRafId: number | null = null;
  private lastAnnouncementText = "";
  private noticeText: string | null = null;
  private setupNoticeText: string | null = null;

  // DOM nodes for targeted updates without rebuilding Canvas
  private rootEl: HTMLElement;
  private liveRegion = el("div", {
    className: "sr-only",
    attrs: { "aria-live": "polite", "aria-atomic": "true" },
  });
  private headerEl!: HTMLElement;
  private navEl!: HTMLElement;
  private mainScrollEl!: HTMLElement;
  private phaseBarShellEl!: HTMLDivElement;
  private selectorPaneEl!: HTMLDivElement;
  private detailsPaneEl!: HTMLDivElement;
  private headerSetupBtn!: HTMLButtonElement;
  private headerRefreshBtn!: HTMLButtonElement;
  private headerHistoryBtn!: HTMLButtonElement;
  private headerSettingsBtn!: HTMLButtonElement;
  private headerAboutBtn!: HTMLButtonElement;
  private bannerSlot = el("div");
  private dlValueEl!: HTMLSpanElement;
  private ulValueEl!: HTMLSpanElement;
  private idlePingEl!: HTMLSpanElement;
  private dlPingEl!: HTMLSpanElement;
  private ulPingEl!: HTMLSpanElement;
  private jitterEl!: HTMLSpanElement;
  private lossEl!: HTMLSpanElement;
  private dlLabelEl!: HTMLSpanElement;
  private ulLabelEl!: HTMLSpanElement;
  private idlePingLabelEl!: HTMLSpanElement;
  private dlPingLabelEl!: HTMLSpanElement;
  private ulPingLabelEl!: HTMLSpanElement;
  private jitterLabelEl!: HTMLSpanElement;
  private lossLabelEl!: HTMLSpanElement;
  private gaugeContainer!: HTMLElement;
  private classicContainer!: HTMLElement;
  private classicPhaseEl!: HTMLDivElement;
  private classicReadoutEl!: HTMLDivElement;
  private canvasEl!: HTMLCanvasElement;
  private gaugeRenderer!: CanvasGaugeRenderer;
  private contextSlot!: HTMLElement;
  private serverTitleEl!: HTMLSpanElement;
  private serverSubEl!: HTMLSpanElement;
  private serverBadgeEl!: HTMLSpanElement;
  private pickServerBtn!: HTMLButtonElement;
  private detailsServerEl!: HTMLSpanElement;
  private detailsIspEl!: HTMLSpanElement;
  private primaryBtn!: HTMLButtonElement;
  private clearBtn!: HTMLButtonElement;
  private openResultBtn!: HTMLButtonElement;
  private historyStatusEl!: HTMLDivElement;
  private phaseBarFill!: HTMLDivElement;

  constructor(rootEl: HTMLElement) {
    this.rootEl = rootEl;
    this.picker = new PickerController(browserClock, {
      searchDirectory: (query, requestId) => this.ipc.searchDirectory(query, requestId),
      lookupServer: (serverId, requestId) => this.ipc.lookupServer(serverId, requestId),
      cancelRequest: (targetRequestId) => this.ipc.cancelRequest(targetRequestId),
    });
  }

  private get effectiveSettings(): Settings {
    return {
      ...this.persistedSettings,
      plainUi: this.runtimeOverrides.plainUi ?? this.persistedSettings.plainUi,
      accentColors: this.runtimeOverrides.accentColors ?? this.persistedSettings.accentColors,
    };
  }

  private get locale(): ResolvedLocale {
    return resolveLocale(this.effectiveSettings.language);
  }

  async init(): Promise<void> {
    this.buildShell();
    this.bindMediaQueries();
    this.bindShortcuts();

    this.runCtrl.subscribe(() => this.syncRunView());
    this.picker.subscribe(() => {
      this.syncSelectorSummary();
      this.pickerModalRefresh?.();
    });

    try {
      const session = await this.ipc.openSession();
      this.appVersion = session.appVersion;
      const [settingsRes, setupState, favs] = await Promise.all([
        this.ipc.getSettings(),
        this.ipc.getSetup(),
        this.ipc.listFavorites(),
      ]);
      this.persistedSettings = settingsRes.settings;
      this.runtimeOverrides = settingsRes.runtimeOverrides;
      this.setup = setupState;
      this.picker.setLastAutoServer(this.persistedSettings.lastAutoServer);
      this.picker.setFavorites(favs.favorites);

      this.applySettingsToUi();
      this.syncSetupBanner();
      this.syncSelectorSummary();
      this.syncRunView();
      if (this.activeModal === "setup") {
        this.renderActiveModal();
      }

      if (!setupState.consent.accepted) {
        this.openModal("setup");
      } else if (setupState.cli.status === "approvedUnprobed") {
        // Revalidate already-approved CLI version silently on launch after consent.
        void this.probeApprovedCliOnStartup();
      } else if (setupState.cli.status === "ready") {
        void this.refreshNearby();
      }
    } catch (err) {
      this.noticeText = formatErrorDisplay(parseInvokeError(err), this.locale);
      this.syncSetupBanner();
    }
  }

  private async probeApprovedCliOnStartup(): Promise<void> {
    try {
      await this.ipc.probeCli(null);
      await this.refreshSetup();
      if (this.setup?.cli.status === "ready") {
        void this.refreshNearby();
      }
    } catch {
      await this.refreshSetup();
    }
  }

  private buildShell(): void {
    const cat = getCatalog(this.locale);

    this.headerRefreshBtn = el("button", {
      className: "btn btn-icon",
      text: cat.actionRefreshServers,
      attrs: { type: "button" },
    });
    this.headerRefreshBtn.addEventListener("click", () => void this.refreshNearby());

    this.headerSetupBtn = el("button", {
      className: "btn btn-icon",
      text: cat.navSetup,
      attrs: { type: "button" },
    });
    this.headerSetupBtn.addEventListener("click", () => this.openModal("setup"));

    this.headerHistoryBtn = el("button", {
      className: "btn btn-icon",
      text: cat.navHistory,
      attrs: { type: "button" },
    });
    this.headerHistoryBtn.addEventListener("click", () => this.openModal("history"));

    this.headerSettingsBtn = el("button", {
      className: "btn btn-icon",
      text: cat.navSettings,
      attrs: { type: "button" },
    });
    this.headerSettingsBtn.addEventListener("click", () => this.openModal("settings"));

    this.headerAboutBtn = el("button", {
      className: "btn btn-icon",
      text: cat.navAbout,
      attrs: { type: "button" },
    });
    this.headerAboutBtn.addEventListener("click", () => this.openModal("about"));

    this.navEl = el("nav", { className: "nav-actions", attrs: { "aria-label": cat.navMainLabel } }, [
      this.headerRefreshBtn,
      this.headerSetupBtn,
      this.headerHistoryBtn,
      this.headerSettingsBtn,
      this.headerAboutBtn,
    ]);

    this.headerEl = el("header", { className: "top-header" }, [
      el("div", { className: "brand-group" }, [
        createSvgIcon(["M12 3a9 9 0 1 0 9 9", "M12 12l5-5"]),
        el("h1", { className: "brand-title", text: cat.appName }),
      ]),
      this.navEl,
    ]);

    this.dlValueEl = el("span", { className: "metric-value", text: cat.missingValue });
    this.ulValueEl = el("span", { className: "metric-value", text: cat.missingValue });
    this.dlLabelEl = el("span", { text: cat.metricDownload });
    this.ulLabelEl = el("span", { text: cat.metricUpload });

    const headlineGrid = el("section", { className: "headline-grid" }, [
      el("div", { className: "metric-card" }, [
        el("div", { className: "metric-label" }, [
          createSvgIcon(["M12 4v14", "M6 12l6 6 6-6"], 14),
          this.dlLabelEl,
        ]),
        el("div", { className: "metric-value-row" }, [
          this.dlValueEl,
          el("span", { className: "metric-unit", text: cat.unitMbps }),
        ]),
      ]),
      el("div", { className: "metric-card" }, [
        el("div", { className: "metric-label" }, [
          createSvgIcon(["M12 20V6", "M6 12l6-6 6 6"], 14),
          this.ulLabelEl,
        ]),
        el("div", { className: "metric-value-row" }, [
          this.ulValueEl,
          el("span", { className: "metric-unit", text: cat.unitMbps }),
        ]),
      ]),
    ]);

    this.idlePingEl = el("span", { className: "mini-metric-val", text: cat.missingValue });
    this.dlPingEl = el("span", { className: "mini-metric-val", text: cat.missingValue });
    this.ulPingEl = el("span", { className: "mini-metric-val", text: cat.missingValue });
    this.jitterEl = el("span", { className: "mini-metric-val", text: cat.missingValue });
    this.lossEl = el("span", { className: "mini-metric-val", text: cat.missingValue });

    this.idlePingLabelEl = el("span", { className: "mini-metric-label", text: cat.metricIdleLatency });
    this.dlPingLabelEl = el("span", { className: "mini-metric-label", text: cat.metricDownloadLatency });
    this.ulPingLabelEl = el("span", { className: "mini-metric-label", text: cat.metricUploadLatency });
    this.jitterLabelEl = el("span", { className: "mini-metric-label", text: cat.metricJitter });
    this.lossLabelEl = el("span", { className: "mini-metric-label", text: cat.metricPacketLoss });

    const secondaryGrid = el("section", { className: "secondary-metrics" }, [
      el("div", { className: "mini-metric" }, [this.idlePingLabelEl, this.idlePingEl]),
      el("div", { className: "mini-metric" }, [this.dlPingLabelEl, this.dlPingEl]),
      el("div", { className: "mini-metric" }, [this.ulPingLabelEl, this.ulPingEl]),
      el("div", { className: "mini-metric" }, [this.jitterLabelEl, this.jitterEl]),
      el("div", { className: "mini-metric" }, [this.lossLabelEl, this.lossEl]),
    ]);

    this.canvasEl = el("canvas", {
      className: "gauge-canvas",
      attrs: { "aria-hidden": "true" },
    });
    const gaugeFrame = el("div", { className: "gauge-frame" }, [this.canvasEl]);
    this.gaugeContainer = el("section", { className: "gauge-stage" }, [gaugeFrame]);

    this.classicPhaseEl = el("div", { className: "classic-phase", text: cat.phaseIdle });
    this.classicReadoutEl = el("div", { className: "classic-readout", text: cat.missingValue });
    this.classicContainer = el(
      "section",
      { className: "classic-stage", attrs: { hidden: "true" } },
      [this.classicPhaseEl, this.classicReadoutEl]
    );

    this.gaugeRenderer = new CanvasGaugeRenderer(
      this.canvasEl,
      this.runCtrl.gauge,
      this.locale,
      this.computeGaugeTheme()
    );

    const ro = new ResizeObserver((entries) => {
      const entry = entries[0];
      if (!entry) return;
      const { width, height } = entry.contentRect;
      if (width > 0 && height > 0) {
        this.gaugeRenderer.resize(width, height, window.devicePixelRatio || 1);
      }
    });
    ro.observe(gaugeFrame);

    // Stable two-row server context slot
    this.serverTitleEl = el("span", { className: "server-summary-text", text: cat.serverAutomatic });
    this.serverSubEl = el("span", { className: "server-sub-text", text: cat.statusReady });
    this.serverBadgeEl = el("span", { className: "badge", attrs: { hidden: "true" } });
    this.pickServerBtn = el("button", {
      className: "btn",
      text: cat.serverSelectLabel,
      attrs: { type: "button" },
    });
    this.pickServerBtn.addEventListener("click", () => {
      this.picker.openModal();
      this.openModal("picker");
    });

    this.selectorPaneEl = el("div", { className: "context-pane pane-selector" }, [
      el("div", { className: "selector-row" }, [
        el("div", { className: "list-item-main" }, [this.serverTitleEl, this.serverSubEl]),
        this.serverBadgeEl,
        this.pickServerBtn,
      ]),
    ]);

    this.detailsServerEl = el("span", { className: "server-summary-text", text: cat.missingValue });
    this.detailsIspEl = el("span", { className: "server-sub-text", text: cat.missingValue });
    this.detailsPaneEl = el("div", { className: "context-pane pane-details" }, [
      el("div", { className: "details-row" }, [
        el("div", { className: "list-item-main" }, [this.detailsServerEl, this.detailsIspEl]),
      ]),
    ]);
    this.detailsPaneEl.inert = true;

    this.contextSlot = el(
      "section",
      { className: "context-slot", attrs: { "data-mode": "selector" } },
      [this.selectorPaneEl, this.detailsPaneEl]
    );

    this.primaryBtn = el("button", {
      className: "btn btn-primary",
      text: cat.actionStart,
      attrs: { type: "button" },
    });
    this.primaryBtn.addEventListener("click", () => void this.onPrimaryAction());

    this.clearBtn = el("button", {
      className: "btn",
      text: cat.actionClear,
      attrs: { type: "button", hidden: "true" },
    });
    this.clearBtn.addEventListener("click", () => {
      this.runCtrl.clearResults();
    });

    this.openResultBtn = el("button", {
      className: "btn",
      text: cat.actionOpenResult,
      attrs: { type: "button", hidden: "true" },
    });
    this.openResultBtn.addEventListener("click", () => {
      const snap = this.runCtrl.snapshot();
      if (snap.runId) {
        void this.ipc.openResult(snap.runId).catch((err) => {
          this.noticeText = formatErrorDisplay(parseInvokeError(err), this.locale);
          this.syncSetupBanner();
        });
      }
    });

    this.historyStatusEl = el("div", {
      className: "server-sub-text",
      attrs: { style: "text-align:center;" },
    });

    const actionsBar = el("div", { className: "actions-bar" }, [
      this.primaryBtn,
      this.clearBtn,
      this.openResultBtn,
    ]);

    const mainCol = el("div", { className: "content-column" }, [
      this.bannerSlot,
      headlineGrid,
      secondaryGrid,
      this.gaugeContainer,
      this.classicContainer,
      this.contextSlot,
      actionsBar,
      this.historyStatusEl,
    ]);

    this.mainScrollEl = el("main", { className: "main-scroll" }, [mainCol]);

    this.phaseBarFill = el("div", { className: "phase-bar-fill phase-download" });
    this.phaseBarShellEl = el(
      "div",
      {
        className: "phase-bar-shell",
        attrs: {
          role: "progressbar",
          "aria-label": cat.phaseBarLabel,
          "aria-valuemin": "0",
          "aria-valuemax": "100",
          "aria-valuenow": "0",
        },
      },
      [this.phaseBarFill]
    );

    this.rootEl.replaceChildren(
      this.liveRegion,
      this.headerEl,
      this.mainScrollEl,
      this.phaseBarShellEl,
      this.modalHost
    );
    this.gaugeRenderer.resize(330, 330, window.devicePixelRatio || 1);
  }

  private bindMediaQueries(): void {
    const schemeQuery = window.matchMedia("(prefers-color-scheme: dark)");
    schemeQuery.addEventListener("change", () => {
      this.gaugeRenderer.setTheme(this.computeGaugeTheme());
    });
    const motionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
    const syncMotion = () => {
      this.runCtrl.setReducedMotion(motionQuery.matches);
      document.documentElement.dataset.reducedMotion = String(motionQuery.matches);
    };
    syncMotion();
    motionQuery.addEventListener("change", syncMotion);
  }

  private bindShortcuts(): void {
    window.addEventListener("keydown", (e) => {
      const primary = e.ctrlKey || e.metaKey;
      if (!primary) return;
      if (e.key === ",") {
        e.preventDefault();
        this.openModal("settings");
      } else if (e.key.toLowerCase() === "h") {
        e.preventDefault();
        this.openModal("history");
      }
    });
  }

  private probeSystemAccentRgb(dark: boolean): readonly [number, number, number] {
    const fallback: readonly [number, number, number] = dark ? [56, 189, 248] : [2, 132, 199];
    if (typeof document === "undefined" || !document.body) return fallback;
    try {
      const probe = document.createElement("span");
      probe.style.color = "AccentColor";
      probe.style.position = "absolute";
      probe.style.visibility = "hidden";
      document.body.appendChild(probe);
      const computed = getComputedStyle(probe).color;
      probe.remove();
      const match = computed.match(/rgba?\(\s*(\d+)[,\s]+(\d+)[,\s]+(\d+)/i);
      if (match) {
        return [Number(match[1]), Number(match[2]), Number(match[3])];
      }
    } catch {
      // Fallback safely when AccentColor is unavailable.
    }
    return fallback;
  }

  private computeGaugeTheme(): GaugeTheme {
    const scheme = this.effectiveSettings.colorScheme;
    const dark =
      scheme === "dark" ||
      (scheme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
    const accentRgb = this.effectiveSettings.accentColors
      ? this.probeSystemAccentRgb(dark)
      : dark
        ? ([56, 189, 248] as const)
        : ([2, 132, 199] as const);
    return {
      dark,
      foregroundRgb: dark ? [248, 250, 252] : [15, 23, 42],
      surfaceRgb: dark ? [17, 24, 39] : [255, 255, 255],
      accentRgb,
      fontFamily: "system-ui, -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif",
    };
  }

  private applySettingsToUi(): void {
    const eff = this.effectiveSettings;
    const root = document.documentElement;
    root.lang = this.locale;
    if (eff.colorScheme === "system") {
      delete root.dataset.theme;
    } else {
      root.dataset.theme = eff.colorScheme;
    }

    const theme = this.computeGaugeTheme();
    if (eff.accentColors) {
      const [r, g, b] = theme.accentRgb;
      root.style.setProperty("--accent", `rgb(${r}, ${g}, ${b})`);
    } else {
      root.style.removeProperty("--accent");
    }

    this.runCtrl.gauge.setUseAccentColor(eff.accentColors);
    this.runCtrl.gauge.setAutoRange(eff.autoRange);
    this.runCtrl.gauge.setDecimals(eff.measurementDecimals);

    this.gaugeContainer.hidden = eff.plainUi;
    this.classicContainer.hidden = !eff.plainUi;

    this.gaugeRenderer.setLocale(this.locale);
    this.gaugeRenderer.setTheme(theme);
    this.retranslateStaticLabels();
    this.syncSelectorSummary();
    this.syncRunView();
  }

  private retranslateStaticLabels(): void {
    const cat = getCatalog(this.locale);
    this.navEl.setAttribute("aria-label", cat.navMainLabel);
    this.phaseBarShellEl.setAttribute("aria-label", cat.phaseBarLabel);
    this.headerRefreshBtn.textContent = cat.actionRefreshServers;
    this.headerSetupBtn.textContent = cat.navSetup;
    this.headerHistoryBtn.textContent = cat.navHistory;
    this.headerSettingsBtn.textContent = cat.navSettings;
    this.headerAboutBtn.textContent = cat.navAbout;
    this.dlLabelEl.textContent = cat.metricDownload;
    this.ulLabelEl.textContent = cat.metricUpload;
    this.idlePingLabelEl.textContent = cat.metricIdleLatency;
    this.dlPingLabelEl.textContent = cat.metricDownloadLatency;
    this.ulPingLabelEl.textContent = cat.metricUploadLatency;
    this.jitterLabelEl.textContent = cat.metricJitter;
    this.lossLabelEl.textContent = cat.metricPacketLoss;
    this.pickServerBtn.textContent = cat.serverSelectLabel;
    this.clearBtn.textContent = cat.actionClear;
    this.openResultBtn.textContent = cat.actionOpenResult;
  }

  private syncSetupBanner(): void {
    const cat = getCatalog(this.locale);
    this.bannerSlot.replaceChildren();

    const snap = this.runCtrl.snapshot();
    if (snap.lastError !== null) {
      this.bannerSlot.appendChild(
        el("div", {
          className: "banner banner-danger",
          text: formatErrorDisplay(snap.lastError, this.locale),
        })
      );
      return;
    }

    if (this.noticeText) {
      this.bannerSlot.appendChild(
        el("div", { className: "banner banner-warn", text: this.noticeText })
      );
      return;
    }

    if (this.setup && (!this.setup.consent.accepted || this.setup.cli.status !== "ready")) {
      const openSetup = el("button", {
        className: "btn",
        text: cat.navSetup,
        attrs: { type: "button" },
      });
      openSetup.addEventListener("click", () => this.openModal("setup"));
      const msg = !this.setup.consent.accepted
        ? cat.errConsentRequired
        : cat.setupCliAcquireHint;
      this.bannerSlot.appendChild(
        el("div", { className: "banner banner-warn" }, [el("span", { text: msg }), openSetup])
      );
    }
  }

  private syncSelectorSummary(): void {
    const summary = formatSelectedChoiceSummary(
      this.picker.activeChoice,
      this.picker.nearbyList,
      this.picker.committedAdvancedServer,
      this.picker.lastAutoLabel,
      this.locale
    );
    this.serverTitleEl.textContent = summary.title;
    this.serverSubEl.textContent = summary.subtitle;
    if (summary.badge) {
      this.serverBadgeEl.textContent = summary.badge;
      this.serverBadgeEl.hidden = false;
    } else {
      this.serverBadgeEl.hidden = true;
    }
  }

  private syncRunView(): void {
    const snap = this.runCtrl.snapshot();
    const cat = getCatalog(this.locale);
    const dec = this.effectiveSettings.measurementDecimals;
    const jitterDec = dec === 0 ? 1 : 2;

    this.dlValueEl.textContent = formatMetricOrMissing(snap.headlineDownloadMbps, dec, this.locale);
    this.ulValueEl.textContent = formatMetricOrMissing(snap.headlineUploadMbps, dec, this.locale);
    this.idlePingEl.textContent =
      snap.idleLatencyMs !== null
        ? `${formatMetricOrMissing(snap.idleLatencyMs, dec, this.locale)} ${cat.unitMs}`
        : cat.missingValue;
    this.dlPingEl.textContent =
      snap.downloadLatencyMs !== null
        ? `${formatMetricOrMissing(snap.downloadLatencyMs, dec, this.locale)} ${cat.unitMs}`
        : cat.missingValue;
    this.ulPingEl.textContent =
      snap.uploadLatencyMs !== null
        ? `${formatMetricOrMissing(snap.uploadLatencyMs, dec, this.locale)} ${cat.unitMs}`
        : cat.missingValue;
    this.jitterEl.textContent =
      snap.jitterMs !== null
        ? `${formatMetricOrMissing(snap.jitterMs, jitterDec, this.locale)} ${cat.unitMs}`
        : cat.missingValue;
    this.lossEl.textContent =
      snap.packetLossPct !== null
        ? `${formatMetricOrMissing(snap.packetLossPct, 1, this.locale)}${cat.unitPct}`
        : cat.missingValue;

    const phaseTextMap = {
      idle: cat.phaseIdle,
      ping: cat.phasePing,
      download: cat.phaseDownload,
      upload: cat.phaseUpload,
      done: cat.phaseDone,
      cancelled: cat.phaseCancelled,
      error: cat.phaseError,
    };
    const phaseText = phaseTextMap[snap.uiPhase];
    this.classicPhaseEl.textContent = phaseText;
    if (snap.uiPhase === "ping") {
      this.classicReadoutEl.textContent =
        snap.idleLatencyMs !== null
          ? `${formatMetricOrMissing(snap.idleLatencyMs, dec, this.locale)} ${cat.unitMs}`
          : cat.missingValue;
    } else if (snap.uiPhase === "upload") {
      this.classicReadoutEl.textContent =
        snap.liveUploadMbps !== null
          ? `${formatMetricOrMissing(snap.liveUploadMbps, dec, this.locale)} ${cat.unitMbps}`
          : cat.missingValue;
    } else if (snap.uiPhase === "download" || snap.uiPhase === "done") {
      const val = snap.uiPhase === "done" ? snap.headlineDownloadMbps : snap.liveDownloadMbps;
      this.classicReadoutEl.textContent =
        val !== null ? `${formatMetricOrMissing(val, dec, this.locale)} ${cat.unitMbps}` : cat.missingValue;
    } else {
      this.classicReadoutEl.textContent = cat.missingValue;
    }

    // Polite screen-reader announcements ONLY on phase/terminal transitions.
    if (phaseText !== this.lastAnnouncementText && snap.uiPhase !== "idle") {
      this.lastAnnouncementText = phaseText;
      this.liveRegion.textContent = phaseText;
    }

    this.contextSlot.dataset.mode = snap.slotMode;
    this.selectorPaneEl.inert = snap.slotMode !== "selector";
    this.detailsPaneEl.inert = snap.slotMode !== "details";
    this.detailsServerEl.textContent = snap.server
      ? `${cat.serverProviderLabel}: ${formatServerLabel(snap.server, this.locale)}`
      : cat.missingValue;
    this.detailsIspEl.textContent = snap.isp ? `${cat.serverIspLabel}: ${snap.isp}` : cat.missingValue;

    const readyToStart = Boolean(
      this.setup?.consent.accepted &&
        this.setup?.providerEnabled &&
        this.setup?.cli.status === "ready"
    );

    if (snap.buttonState === "start") {
      this.primaryBtn.textContent = cat.actionStart;
      this.primaryBtn.disabled = !readyToStart;
    } else if (snap.buttonState === "cancel") {
      this.primaryBtn.textContent = cat.actionCancel;
      this.primaryBtn.disabled = snap.runId === null;
    } else if (snap.buttonState === "stopping") {
      this.primaryBtn.textContent = cat.actionStopping;
      this.primaryBtn.disabled = true;
    } else {
      this.primaryBtn.textContent = cat.actionRepeat;
      this.primaryBtn.disabled = !readyToStart;
    }

    this.clearBtn.hidden = !snap.clearActionVisible;
    this.openResultBtn.hidden = !snap.resultActionVisible;

    if (snap.uiPhase === "done" && snap.historyStatus) {
      this.historyStatusEl.textContent =
        snap.historyStatus === "saved"
          ? cat.statusHistorySaved
          : snap.historyStatus === "disabled"
            ? cat.statusHistoryDisabled
            : cat.statusHistoryFailed;
    } else {
      this.historyStatusEl.textContent = "";
    }

    this.syncSetupBanner();
    this.gaugeRenderer.requestRender();
    this.ensurePhaseBarLoop();
  }

  private ensurePhaseBarLoop(): void {
    if (this.barRafId !== null) return;
    const step = (ts: number) => {
      this.barRafId = null;
      this.runCtrl.progress.advance(ts);
      const frac = this.runCtrl.progress.fraction;
      const op = this.runCtrl.progress.opacity;
      const phase = this.runCtrl.progress.phase;
      this.phaseBarFill.className = `phase-bar-fill phase-${phase}`;
      this.phaseBarFill.style.transform = `scaleX(${frac})`;
      this.phaseBarFill.style.opacity = String(op);
      this.phaseBarShellEl.setAttribute("aria-valuenow", String(Math.round(frac * 100)));

      if (this.runCtrl.progress.active || this.runCtrl.progress.state !== "hidden") {
        this.barRafId = requestAnimationFrame(step);
      }
    };
    this.barRafId = requestAnimationFrame(step);
  }

  private async onPrimaryAction(): Promise<void> {
    const snap = this.runCtrl.snapshot();
    if (snap.buttonState === "cancel") {
      if (snap.runId) {
        this.runCtrl.markStopping();
        try {
          await this.ipc.cancelRun(snap.runId);
        } catch (err) {
          this.noticeText = formatErrorDisplay(parseInvokeError(err), this.locale);
          this.syncSetupBanner();
        }
      }
      return;
    }

    if (snap.buttonState === "stopping") return;

    const choice = this.picker.activeChoice;
    this.noticeText = null;
    this.runCtrl.beginNewRun(choice);

    try {
      const startRes = await this.ipc.startRun(choice, {
        onEvent: (ev) => {
          this.runCtrl.handleRunEvent(ev);
          if (ev.event.kind === "terminal" && ev.event.outcome.kind === "succeeded") {
            if (choice.kind === "automatic" && ev.event.outcome.result.server) {
              this.picker.setLastAutoServer(
                formatServerLabel(ev.event.outcome.result.server, this.locale)
              );
            }
          }
        },
        onRecoveredSnapshot: (recovered) => {
          this.runCtrl.applyRecoveredSnapshot(recovered);
        },
        onTerminal: () => {},
        onError: (err) => {
          this.noticeText = formatErrorDisplay(err, this.locale);
          this.syncSetupBanner();
        },
      });
      this.runCtrl.reconcileStartedRun(startRes.runId, startRes.choice);
    } catch (err) {
      this.runCtrl.handleInvokeStartFailure(parseInvokeError(err));
    }
  }

  private async refreshSetup(): Promise<void> {
    this.setup = await this.ipc.getSetup();
    if (this.setup.consent.accepted && this.setup.cli.status === "ready") {
      this.noticeText = null;
    }
    this.syncRunView();
    if (this.activeModal === "setup") {
      this.renderActiveModal();
    }
  }

  private async refreshNearby(): Promise<void> {
    if (!this.setup?.consent.accepted || this.setup?.cli.status !== "ready") return;
    try {
      const res = await this.ipc.listNearby();
      this.picker.applyNearbyRefreshSuccess(res.servers);
    } catch (err) {
      this.noticeText = formatErrorDisplay(parseInvokeError(err), this.locale);
      this.syncSetupBanner();
    }
  }

  private async toggleFavorite(params: {
    server: Server;
    favorite: boolean;
    source: FavoriteServer["source"];
    verification: FavoriteServer["verification"];
  }): Promise<void> {
    try {
      const res = await this.ipc.setFavorite({
        serverId: params.server.id,
        favorite: params.favorite,
        serverName: params.server.name,
        serverCity: params.server.city,
        serverCountry: params.server.country,
        source: params.source,
        verification: params.verification,
      });
      this.picker.setFavorites(res.favorites);
    } catch (err) {
      this.noticeText = formatErrorDisplay(parseInvokeError(err), this.locale);
      this.syncSetupBanner();
    }
  }

  private setBackgroundInert(inert: boolean): void {
    this.headerEl.inert = inert;
    this.mainScrollEl.inert = inert;
    this.phaseBarShellEl.inert = inert;
  }

  private openModal(kind: Exclude<ActiveModalKind, null>): void {
    if (this.activeModal === "picker" && kind !== "picker") {
      this.picker.closeModal();
    }
    if (this.activeModal === null) {
      this.lastFocusedBeforeModal =
        document.activeElement instanceof HTMLElement ? document.activeElement : null;
    }
    this.activeModal = kind;
    this.setBackgroundInert(true);
    this.renderActiveModal();
  }

  private closeModal(): void {
    if (this.activeModal === "picker") {
      this.picker.closeModal();
    }
    this.activeModal = null;
    this.pickerModalRefresh = null;
    this.setBackgroundInert(false);
    this.modalHost.replaceChildren();
    this.lastFocusedBeforeModal?.focus();
    this.lastFocusedBeforeModal = null;
  }

  private renderActiveModal(): void {
    this.pickerModalRefresh = null;
    const ctx: ModalContext = {
      ipc: this.ipc,
      locale: this.locale,
      setup: this.setup,
      settings: this.effectiveSettings,
      picker: this.picker,
      setupNotice: this.setupNoticeText,
      onSetupNotice: (msg) => {
        this.setupNoticeText = msg;
      },
      onRefreshSetup: () => this.refreshSetup(),
      onSettingsUpdated: (settings) => {
        this.persistedSettings = settings;
        this.applySettingsToUi();
        if (this.activeModal === "settings") {
          this.renderActiveModal();
        }
      },
      onRefreshNearby: () => this.refreshNearby(),
      onToggleFavorite: (p) => this.toggleFavorite(p),
      onErrorNotice: (msg) => {
        this.noticeText = msg;
        this.syncSetupBanner();
      },
      onClose: () => this.closeModal(),
    };

    let node: HTMLElement | null = null;
    switch (this.activeModal) {
      case "setup":
        node = renderSetupModal(ctx);
        break;
      case "picker": {
        const res = renderPickerModal(ctx);
        node = res.backdrop;
        this.pickerModalRefresh = res.refreshView;
        break;
      }
      case "history":
        node = renderHistoryModal(ctx);
        break;
      case "settings":
        node = renderSettingsModal(ctx, () => this.openModal("setup"));
        break;
      case "about":
        node = renderAboutModal(ctx, this.appVersion);
        break;
      case null:
        break;
    }

    if (node) {
      this.modalHost.replaceChildren(node);
      const focusables = getFocusableElements(node);
      if (focusables[0]) {
        focusables[0].focus();
      }
    } else {
      this.modalHost.replaceChildren();
    }
  }
}

const mount = document.getElementById("app");
if (mount) {
  const app = new NetGaugeApp(mount);
  void app.init();
}
