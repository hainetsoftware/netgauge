import { parseInvokeError, type DecodedInvokeError } from "../ipc/decode";
import type { IpcClient } from "../ipc/client";
import type {
  ExportFormat,
  FavoriteServer,
  HistoryEntry,
  HistorySortField,
  LegacyImportMode,
  Server,
  Settings,
  SettingsPatch,
  SetupLinkId,
  SetupState,
  SortDirection,
} from "../ipc/wire.generated";
import {
  formatNumber,
  formatTimestamp,
  getCatalog,
  localizeError,
  type ResolvedLocale,
} from "../locale";
import { canonicalizeManualId, PickerController } from "../state/pickerController";
import { el, trapFocusKeydown } from "./domHelpers";
import { formatHistoryServerLabel, formatMetricOrMissing, formatServerLabel } from "./formatters";

export type ActiveModalKind = "setup" | "picker" | "history" | "settings" | "about" | null;

export interface ModalContext {
  ipc: IpcClient;
  locale: ResolvedLocale;
  setup: SetupState | null;
  settings: Settings;
  picker: PickerController;
  onRefreshSetup: () => Promise<void>;
  onSettingsUpdated: (settings: Settings) => void;
  onRefreshNearby: () => Promise<void>;
  onToggleFavorite: (params: {
    server: Server;
    favorite: boolean;
    source: FavoriteServer["source"];
    verification: FavoriteServer["verification"];
  }) => Promise<void>;
  setupNotice?: string | null;
  onSetupNotice?: (msg: string | null) => void;
  onErrorNotice: (msg: string) => void;
  onClose: () => void;
}

export function formatErrorDisplay(err: DecodedInvokeError, locale: ResolvedLocale): string {
  const cat = getCatalog(locale);
  if (err.kind === "app") {
    const base = localizeError(err.error, locale);
    return err.error.detail ? `${base} — ${err.error.detail}` : base;
  }
  return `${cat.errUnknownTransport}: ${err.message}`;
}

export function createModalShell(
  titleText: string,
  closeLabel: string,
  allowEscapeClose: boolean,
  onClose: () => void
): {
  backdrop: HTMLDivElement;
  panel: HTMLDivElement;
  body: HTMLDivElement;
  footer: HTMLDivElement;
  closeBtn: HTMLButtonElement;
} {
  const titleId = `modal-title-${Math.random().toString(36).slice(2, 8)}`;
  const closeBtn = el("button", {
    className: "btn btn-icon",
    text: closeLabel,
    attrs: { type: "button", "aria-label": closeLabel },
  });
  closeBtn.addEventListener("click", onClose);

  const header = el("div", { className: "modal-header" }, [
    el("h2", { className: "modal-title", text: titleText, attrs: { id: titleId } }),
    closeBtn,
  ]);
  const body = el("div", { className: "modal-body" });
  const footer = el("div", { className: "modal-footer" });

  const panel = el(
    "div",
    {
      className: "modal-panel",
      attrs: {
        role: "dialog",
        "aria-modal": "true",
        "aria-labelledby": titleId,
        tabindex: "-1",
      },
    },
    [header, body, footer]
  );

  const backdrop = el("div", { className: "modal-backdrop" }, [panel]);
  backdrop.addEventListener("click", (e) => {
    if (allowEscapeClose && e.target === backdrop) {
      onClose();
    }
  });
  panel.addEventListener("keydown", (e) => {
    if (allowEscapeClose && e.key === "Escape") {
      e.preventDefault();
      onClose();
      return;
    }
    trapFocusKeydown(e, panel);
  });

  return { backdrop, panel, body, footer, closeBtn };
}

export function renderSetupModal(ctx: ModalContext): HTMLDivElement {
  const cat = getCatalog(ctx.locale);
  const setup = ctx.setup;
  const allowClose = true;

  const { backdrop, body, footer } = createModalShell(
    cat.setupTitle,
    cat.actionClose,
    allowClose,
    ctx.onClose
  );
  body.classList.add("setup-body");

  const statusMsg = el("div", {
    attrs: { "aria-live": "polite" },
    text: ctx.setupNotice ?? "",
  });
  if (setup === null) {
    body.appendChild(el("p", { className: "server-sub-text", text: cat.statusLoading }));
    body.appendChild(statusMsg);
    const closeBtn = el("button", {
      className: "btn",
      text: cat.actionClose,
      attrs: { type: "button" },
    });
    closeBtn.addEventListener("click", ctx.onClose);
    footer.appendChild(closeBtn);
    return backdrop;
  }

  const openLinkBtn = (linkId: SetupLinkId, label: string) => {
    const btn = el("button", {
      className: "btn",
      text: label,
      attrs: { type: "button" },
    });
    btn.addEventListener("click", async () => {
      try {
        await ctx.ipc.openSetupLink(linkId);
      } catch (err) {
        ctx.onErrorNotice(formatErrorDisplay(parseInvokeError(err), ctx.locale));
      }
    });
    return btn;
  };

  // Consent card
  const consentCard = el("section", { className: "card" }, [
    el("h3", { text: cat.setupConsentHeading }),
    el("p", { text: cat.setupConsentBody }),
    el("p", { className: "server-sub-text", text: cat.setupConsentDataNotice }),
  ]);

  if (setup?.consent.needsRefresh) {
    consentCard.appendChild(
      el("div", { className: "banner banner-warn", text: cat.setupConsentRefreshNotice })
    );
  }

  const linksRow = el("div", { className: "actions-bar" }, [
    openLinkBtn("eula", cat.setupLinksEula),
    openLinkBtn("terms", cat.setupLinksTerms),
    openLinkBtn("privacy", cat.setupLinksPrivacy),
  ]);
  consentCard.appendChild(linksRow);

  const consentActions = el("div", { className: "actions-bar" });
  if (setup?.consent.accepted) {
    const acceptedInfo = setup.consent.acceptedAtUtc
      ? `${cat.setupConsentAcceptedAt} ${formatTimestamp(setup.consent.acceptedAtUtc, ctx.locale)}`
      : cat.setupConsentAcceptedAt;
    consentCard.appendChild(el("p", { className: "badge badge-verified", text: acceptedInfo }));

    const withdrawBtn = el("button", {
      className: "btn btn-danger",
      text: cat.setupWithdrawConsent,
      attrs: { type: "button" },
    });
    withdrawBtn.addEventListener("click", async () => {
      try {
        ctx.onSetupNotice?.(null);
        await ctx.ipc.setConsent(false);
      } catch (err) {
        const msg = formatErrorDisplay(parseInvokeError(err), ctx.locale);
        ctx.onSetupNotice?.(msg);
        statusMsg.textContent = msg;
      } finally {
        await ctx.onRefreshSetup().catch(() => {});
      }
    });
    consentActions.appendChild(withdrawBtn);
  } else {
    const acceptBtn = el("button", {
      className: "btn btn-primary",
      text: cat.actionAcceptContinue,
      attrs: { type: "button" },
    });
    acceptBtn.addEventListener("click", async () => {
      try {
        ctx.onSetupNotice?.(null);
        await ctx.ipc.setConsent(true);
      } catch (err) {
        const msg = formatErrorDisplay(parseInvokeError(err), ctx.locale);
        ctx.onSetupNotice?.(msg);
        statusMsg.textContent = msg;
      } finally {
        await ctx.onRefreshSetup().catch(() => {});
      }
    });
    const declineBtn = el("button", {
      className: "btn",
      text: cat.actionDecline,
      attrs: { type: "button" },
    });
    declineBtn.addEventListener("click", async () => {
      try {
        ctx.onSetupNotice?.(null);
        await ctx.ipc.setConsent(false);
        await ctx.onRefreshSetup();
      } catch {
        // Leave setup non-accepted cleanly if backend not ready or already declined.
      }
      ctx.onClose();
    });
    consentActions.append(declineBtn, acceptBtn);
  }
  consentCard.appendChild(consentActions);
  body.appendChild(consentCard);

  // CLI executable card
  const cliCard = el("section", { className: "card" }, [
    el("h3", { text: cat.setupCliHeading }),
    el("p", { className: "server-sub-text", text: cat.setupCliAcquireHint }),
  ]);

  const cliStatusText = (() => {
    switch (setup?.cli.status) {
      case "ready":
        return `${cat.setupCliStatusReady}${setup.cli.version ? ` (v${setup.cli.version})` : ""}`;
      case "approvedUnprobed":
        return cat.setupCliStatusApprovedUnprobed;
      case "candidatePendingApproval":
        return cat.setupCliStatusPending;
      case "missing":
        return cat.setupCliStatusMissing;
      case "unsupported":
        return cat.setupCliStatusUnsupported;
      case "wrongPublisher":
        return cat.setupCliStatusWrongPublisher;
      case "blocked":
        return cat.setupCliStatusBlocked;
      default:
        return cat.setupCliStatusUnconfigured;
    }
  })();

  cliCard.appendChild(el("div", { className: "badge", text: cliStatusText }));
  if (setup?.cli.resolvedPath) {
    cliCard.appendChild(
      el("p", { className: "server-sub-text", text: setup.cli.resolvedPath })
    );
  }
  if (setup?.cli.lastError) {
    cliCard.appendChild(
      el("div", {
        className: "banner banner-danger",
        text: formatErrorDisplay({ kind: "app", error: setup.cli.lastError }, ctx.locale),
      })
    );
  }

  const cliActions = el("div", { className: "actions-bar" }, [
    openLinkBtn("cliDownload", cat.setupCliDownloadLink),
  ]);

  const chooseBtn = el("button", {
    className: "btn",
    text: cat.setupCliChooseFile,
    attrs: { type: "button" },
  });
  chooseBtn.addEventListener("click", async () => {
    try {
      ctx.onSetupNotice?.(null);
      await ctx.ipc.chooseCli();
    } catch (err) {
      const msg = formatErrorDisplay(parseInvokeError(err), ctx.locale);
      ctx.onSetupNotice?.(msg);
      statusMsg.textContent = msg;
    } finally {
      await ctx.onRefreshSetup().catch(() => {});
    }
  });
  cliActions.appendChild(chooseBtn);

  if (setup?.cli.status === "approvedUnprobed" || setup?.cli.status === "ready") {
    const reprobeBtn = el("button", {
      className: "btn btn-primary",
      text: cat.setupCliReprobe,
      attrs: { type: "button" },
    });
    if (!setup.consent.accepted) reprobeBtn.disabled = true;
    reprobeBtn.addEventListener("click", async () => {
      try {
        ctx.onSetupNotice?.(null);
        await ctx.ipc.probeCli(null);
      } catch (err) {
        const msg = formatErrorDisplay(parseInvokeError(err), ctx.locale);
        ctx.onSetupNotice?.(msg);
        statusMsg.textContent = msg;
      } finally {
        await ctx.onRefreshSetup().catch(() => {});
      }
    });
    cliActions.appendChild(reprobeBtn);
  }
  cliCard.appendChild(cliActions);

  if (setup && setup.cli.detectedCandidates.length > 0) {
    cliCard.appendChild(el("h4", { text: cat.setupCliDetectedCandidates }));
    const list = el("div", { className: "list-stack" });
    for (const cand of setup.cli.detectedCandidates) {
      const approveBtn = el("button", {
        className: "btn btn-primary",
        text: cat.setupCliApproveProbe,
        attrs: { type: "button" },
      });
      if (!setup.consent.accepted) approveBtn.disabled = true;
      approveBtn.addEventListener("click", async () => {
        try {
          ctx.onSetupNotice?.(null);
          await ctx.ipc.probeCli(cand.path);
        } catch (err) {
          const msg = formatErrorDisplay(parseInvokeError(err), ctx.locale);
          ctx.onSetupNotice?.(msg);
          statusMsg.textContent = msg;
        } finally {
          await ctx.onRefreshSetup().catch(() => {});
        }
      });

      const candSourceLabel =
        cand.source === "approved"
          ? cat.cliSourceApproved
          : cand.source === "pathEnv"
            ? cat.cliSourcePathEnv
            : cand.source === "platformLocation"
              ? cat.cliSourcePlatformLocation
              : cat.cliSourceUserSelected;
      list.appendChild(
        el("div", { className: "list-item" }, [
          el("div", { className: "list-item-main" }, [
            el("span", { className: "server-summary-text", text: cand.path }),
            el("span", {
              className: "server-sub-text",
              text: `${candSourceLabel} · ${formatNumber(cand.fileSize, 0, ctx.locale)} ${cat.unitBytes}`,
            }),
          ]),
          approveBtn,
        ])
      );
    }
    cliCard.appendChild(list);
  }

  body.appendChild(cliCard);
  body.appendChild(statusMsg);

  if (allowClose) {
    const doneBtn = el("button", {
      className: "btn",
      text: cat.actionClose,
      attrs: { type: "button" },
    });
    doneBtn.addEventListener("click", ctx.onClose);
    footer.appendChild(doneBtn);
  }

  return backdrop;
}

export function renderPickerModal(ctx: ModalContext): {
  backdrop: HTMLDivElement;
  refreshView: () => void;
} {
  const cat = getCatalog(ctx.locale);
  const { backdrop, body, footer } = createModalShell(
    cat.serverPickerTitle,
    cat.actionClose,
    true,
    () => {
      ctx.picker.closeModal();
      ctx.onClose();
    }
  );

  const searchInput = el("input", {
    className: "input-text",
    attrs: {
      type: "search",
      placeholder: cat.serverSearchPlaceholder,
      "aria-label": cat.serverSearchPlaceholder,
    },
  });
  const idInput = el("input", {
    className: "input-text",
    attrs: {
      type: "text",
      inputmode: "numeric",
      maxlength: "12",
      placeholder: cat.serverIdPlaceholder,
      "aria-label": cat.serverIdPlaceholder,
    },
  });

  const dynamicContainer = el("div", { className: "list-stack" });

  const buildServerRow = (
    server: Server,
    badgeText: string | null,
    favSource: FavoriteServer["source"],
    favVerification: FavoriteServer["verification"],
    onSelect: () => void
  ) => {
    const isFav = ctx.picker.favoriteList.some((f) => f.serverId === server.id);
    const favBtn = el("button", {
      className: "btn btn-icon",
      text: isFav ? "★" : "☆",
      attrs: {
        type: "button",
        "aria-label": isFav ? cat.serverFavoriteRemove : cat.serverFavoriteAdd,
        "aria-pressed": String(isFav),
      },
    });
    favBtn.addEventListener("click", async () => {
      await ctx.onToggleFavorite({
        server,
        favorite: !isFav,
        source: favSource,
        verification: favVerification,
      });
      refreshView();
    });

    const selectBtn = el("button", {
      className: "btn",
      text: cat.actionConfirm,
      attrs: { type: "button" },
    });
    selectBtn.addEventListener("click", onSelect);

    const subtitleParts = [`ID ${server.id}`];
    if (server.distanceKm !== null) {
      subtitleParts.push(`${formatNumber(server.distanceKm, 1, ctx.locale)} ${cat.unitKm}`);
    }

    const rowChildren: Node[] = [
      el("div", { className: "list-item-main" }, [
        el("span", {
          className: "server-summary-text",
          text: formatServerLabel(server, ctx.locale),
        }),
        el("span", { className: "server-sub-text", text: subtitleParts.join(" · ") }),
      ]),
    ];
    if (badgeText) {
      rowChildren.push(el("span", { className: "badge", text: badgeText }));
    }
    rowChildren.push(favBtn, selectBtn);
    return el("div", { className: "list-item" }, rowChildren);
  };

  searchInput.addEventListener("input", () => {
    ctx.picker.onSearchInput(searchInput.value);
    const state = ctx.picker.currentModalState;
    if (state.activeMode === "id") {
      idInput.value = state.idDraft;
    }
  });
  searchInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      ctx.picker.submitSearchImmediate();
    }
  });

  idInput.addEventListener("input", () => {
    ctx.picker.onIdInput(idInput.value);
    idInput.value = ctx.picker.currentModalState.idDraft;
  });
  idInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      ctx.picker.submitIdLookup();
    }
  });

  const refreshView = () => {
    const state = ctx.picker.currentModalState;
    const wasSearchFocused = typeof document !== "undefined" && document.activeElement === searchInput;
    const wasIdFocused = typeof document !== "undefined" && document.activeElement === idInput;
    if (searchInput.value !== state.searchDraft) {
      searchInput.value = state.searchDraft;
    }
    if (idInput.value !== state.idDraft) {
      idInput.value = state.idDraft;
    }

    dynamicContainer.replaceChildren();

    // Automatic row
    const autoBtn = el("button", {
      className: "btn",
      text: cat.actionConfirm,
      attrs: { type: "button" },
    });
    autoBtn.addEventListener("click", () => {
      ctx.picker.selectAutomatic();
      ctx.picker.closeModal();
      ctx.onClose();
    });
    dynamicContainer.appendChild(
      el("div", { className: "list-item" }, [
        el("div", { className: "list-item-main" }, [
          el("span", { className: "server-summary-text", text: cat.serverAutomatic }),
          ctx.picker.lastAutoLabel
            ? el("span", {
                className: "server-sub-text",
                text: `${cat.serverLastAutoPrefix} ${ctx.picker.lastAutoLabel}`,
              })
            : null,
        ]),
        autoBtn,
      ])
    );

    // Advanced Search & ID section
    const tabSearch = el("button", {
      className: "btn tab-btn",
      text: cat.serverAdvancedSection,
      attrs: {
        type: "button",
        role: "tab",
        "aria-selected": String(state.activeMode === "search"),
      },
    });
    tabSearch.addEventListener("click", () => ctx.picker.switchMode("search"));

    const tabId = el("button", {
      className: "btn tab-btn",
      text: cat.serverLookupButton,
      attrs: {
        type: "button",
        role: "tab",
        "aria-selected": String(state.activeMode === "id"),
      },
    });
    tabId.addEventListener("click", () => ctx.picker.switchMode("id"));

    const advCard = el("section", { className: "card" }, [
      el("div", { className: "tab-row", attrs: { role: "tablist" } }, [tabSearch, tabId]),
    ]);

    if (state.activeMode === "search") {
      advCard.appendChild(searchInput);
      advCard.appendChild(el("p", { className: "server-sub-text", text: cat.serverSearchHint }));
      if (state.searchState.kind === "loading") {
        advCard.appendChild(el("p", { className: "server-sub-text", text: cat.statusLoading }));
      } else if (state.searchState.kind === "empty") {
        advCard.appendChild(el("p", { className: "server-sub-text", text: cat.serverNoResults }));
      } else if (state.searchState.kind === "error") {
        advCard.appendChild(
          el("div", {
            className: "banner banner-danger",
            text: formatErrorDisplay(state.searchState.error, ctx.locale),
          })
        );
      } else if (state.searchState.kind === "results") {
        const resList = el("div", { className: "list-stack" });
        for (const srv of state.searchState.servers) {
          resList.appendChild(
            buildServerRow(srv, cat.serverVerifiedBadge, "directory", "verified", () => {
              ctx.picker.commitDirectoryServer(srv);
              ctx.onClose();
            })
          );
        }
        advCard.appendChild(resList);
      }
    } else {
      const verifyBtn = el("button", {
        className: "btn btn-primary",
        text: cat.serverLookupButton,
        attrs: { type: "button" },
      });
      const canonicalDraft = canonicalizeManualId(state.idDraft);
      verifyBtn.disabled = !canonicalDraft || state.idState.kind === "loading";
      verifyBtn.addEventListener("click", () => ctx.picker.submitIdLookup());

      advCard.appendChild(el("div", { className: "selector-row" }, [idInput, verifyBtn]));
      advCard.appendChild(el("p", { className: "server-sub-text", text: cat.serverIdHint }));

      if (state.idState.kind === "verified" && state.idState.server.id === canonicalDraft) {
        advCard.appendChild(
          buildServerRow(
            state.idState.server,
            cat.serverVerifiedBadge,
            "manualVerified",
            "verified",
            () => {
              if (state.idState.kind === "verified") {
                ctx.picker.commitManualVerified(state.idState.server);
                ctx.onClose();
              }
            }
          )
        );
      } else if (state.idState.kind === "notFound") {
        advCard.appendChild(
          el("div", { className: "banner banner-warn", text: cat.serverIdNotFound })
        );
      } else if (state.idState.kind === "unavailable") {
        const directBtn = el("button", {
          className: "btn",
          text: canonicalDraft
            ? `${cat.serverUseDirectIdButton} #${canonicalDraft}`
            : cat.serverUseDirectIdButton,
          attrs: { type: "button" },
        });
        directBtn.disabled = !canonicalDraft;
        directBtn.addEventListener("click", () => {
          if (ctx.picker.commitManualUnverified(state.idDraft)) {
            ctx.onClose();
          }
        });
        advCard.appendChild(
          el("div", { className: "banner banner-warn" }, [
            el("span", {
              text: `${cat.serverVerificationUnavailable} (${formatErrorDisplay(
                state.idState.error,
                ctx.locale
              )})`,
            }),
            directBtn,
          ])
        );
      }
    }
    dynamicContainer.appendChild(advCard);

    // Favorites section
    if (ctx.picker.favoriteList.length > 0) {
      dynamicContainer.appendChild(el("h3", { text: cat.serverFavoritesSection }));
      for (const fav of ctx.picker.favoriteList) {
        const srv: Server = {
          id: fav.serverId,
          name: fav.serverName,
          city: fav.serverCity,
          country: fav.serverCountry,
          distanceKm: null,
        };
        const badge =
          fav.verification === "verified"
            ? cat.serverVerifiedBadge
            : fav.verification === "unverified"
              ? cat.serverUnverifiedBadge
              : cat.serverListedBadge;
        dynamicContainer.appendChild(
          buildServerRow(srv, badge, fav.source, fav.verification, () => {
            if (fav.source === "nearby") {
              ctx.picker.selectNearby(srv.id);
            } else if (fav.source === "manualUnverified") {
              ctx.picker.commitManualUnverified(srv.id);
            } else if (fav.source === "manualVerified") {
              ctx.picker.commitManualVerified(srv);
            } else {
              ctx.picker.commitDirectoryServer(srv);
            }
            ctx.picker.closeModal();
            ctx.onClose();
          })
        );
      }
    }

    // Nearby servers section
    const refreshNearbyBtn = el("button", {
      className: "btn btn-icon",
      text: cat.actionRefreshServers,
      attrs: { type: "button" },
    });
    refreshNearbyBtn.addEventListener("click", async () => {
      await ctx.onRefreshNearby();
      refreshView();
    });
    dynamicContainer.appendChild(
      el("div", { className: "selector-row" }, [
        el("h3", { text: cat.serverNearbySection }),
        refreshNearbyBtn,
      ])
    );

    if (ctx.picker.nearbyList.length === 0) {
      dynamicContainer.appendChild(
        el("p", { className: "server-sub-text", text: cat.serverNoResults })
      );
    } else {
      for (const srv of ctx.picker.nearbyList) {
        dynamicContainer.appendChild(
          buildServerRow(srv, cat.serverListedBadge, "nearby", "listed", () => {
            ctx.picker.selectNearby(srv.id);
            ctx.picker.closeModal();
            ctx.onClose();
          })
        );
      }
    }

    if (wasSearchFocused && state.activeMode === "search") {
      searchInput.focus();
    } else if (wasIdFocused && state.activeMode === "id") {
      idInput.focus();
    }
  };

  body.appendChild(dynamicContainer);

  if (ctx.picker.activeChoice.kind !== "automatic" && ctx.picker.activeChoice.kind !== "nearby") {
    const clearAdvBtn = el("button", {
      className: "btn",
      text: cat.serverClearAdvanced,
      attrs: { type: "button" },
    });
    clearAdvBtn.addEventListener("click", () => {
      ctx.picker.clearAdvanced();
      ctx.picker.closeModal();
      ctx.onClose();
    });
    footer.appendChild(clearAdvBtn);
  }

  const closeBtn = el("button", {
    className: "btn",
    text: cat.actionClose,
    attrs: { type: "button" },
  });
  closeBtn.addEventListener("click", () => {
    ctx.picker.closeModal();
    ctx.onClose();
  });
  footer.appendChild(closeBtn);

  refreshView();
  return { backdrop, refreshView };
}

export function renderHistoryModal(ctx: ModalContext): HTMLDivElement {
  const cat = getCatalog(ctx.locale);
  const { backdrop, body, footer } = createModalShell(
    cat.historyTitle,
    cat.actionClose,
    true,
    ctx.onClose
  );

  let sortBy: HistorySortField = "date";
  let sortDirection: SortDirection = "desc";
  let confirmAction: { kind: "clear" } | { kind: "export"; format: ExportFormat } | null = null;
  let entries: HistoryEntry[] = [];

  const sortSelect = el("select", {
    className: "input-select",
    attrs: { "aria-label": cat.historySortLabel },
  }, [
    el("option", { text: cat.historySortDate, attrs: { value: "date" } }),
    el("option", { text: cat.historySortOverall, attrs: { value: "overall" } }),
    el("option", { text: cat.historySortDownload, attrs: { value: "download" } }),
    el("option", { text: cat.historySortUpload, attrs: { value: "upload" } }),
    el("option", { text: cat.historySortPing, attrs: { value: "ping" } }),
  ]);

  const dirBtn = el("button", {
    className: "btn btn-icon",
    text: "↓",
    attrs: { type: "button", "aria-label": cat.historySortToggleLabel },
  });

  const statusBanner = el("div", { attrs: { "aria-live": "polite" } });
  const listEl = el("div", { className: "list-stack" });

  const renderRows = () => {
    listEl.replaceChildren();

    if (confirmAction !== null) {
      const msg =
        confirmAction.kind === "clear" ? cat.historyClearConfirm : cat.historyExportConfirm;
      const confirmBtn = el("button", {
        className: confirmAction.kind === "clear" ? "btn btn-danger" : "btn btn-primary",
        text: cat.actionConfirm,
        attrs: { type: "button" },
      });
      const cancelBtn = el("button", {
        className: "btn",
        text: cat.actionCancel,
        attrs: { type: "button" },
      });
      cancelBtn.addEventListener("click", () => {
        confirmAction = null;
        renderRows();
      });
      confirmBtn.addEventListener("click", async () => {
        const pending = confirmAction;
        confirmAction = null;
        if (!pending) return;
        try {
          if (pending.kind === "clear") {
            await ctx.ipc.clearHistory(true);
            await reload();
          } else {
            const res = await ctx.ipc.exportHistory(pending.format, true);
            if (!res.cancelled) {
              statusBanner.replaceChildren(
                el("div", {
                  className: "banner banner-success",
                  text: `${cat.historyExportSuccess} ${res.exportedRows}`,
                })
              );
            }
            renderRows();
          }
        } catch (err) {
          statusBanner.replaceChildren(
            el("div", {
              className: "banner banner-danger",
              text: formatErrorDisplay(parseInvokeError(err), ctx.locale),
            })
          );
          renderRows();
        }
      });

      listEl.appendChild(
        el("div", { className: "banner banner-warn" }, [
          el("span", { text: msg }),
          el("div", { className: "actions-bar" }, [cancelBtn, confirmBtn]),
        ])
      );
    }

    if (entries.length === 0) {
      listEl.appendChild(el("p", { className: "server-sub-text", text: cat.historyEmpty }));
      return;
    }

    const dec = ctx.settings.measurementDecimals;
    for (const item of entries) {
      const dl = formatMetricOrMissing(item.downloadMbps, dec, ctx.locale);
      const ul = formatMetricOrMissing(item.uploadMbps, dec, ctx.locale);
      const ping = formatMetricOrMissing(item.idleLatencyMs, dec, ctx.locale);
      const serverLabel = formatHistoryServerLabel(item, ctx.locale);

      const rowActions: Node[] = [];
      if (item.hasResultUrl) {
        const openBtn = el("button", {
          className: "btn btn-icon",
          text: cat.actionOpenResult,
          attrs: { type: "button" },
        });
        openBtn.addEventListener("click", async () => {
          try {
            await ctx.ipc.openResult(item.runId);
          } catch (err) {
            statusBanner.replaceChildren(
              el("div", {
                className: "banner banner-danger",
                text: formatErrorDisplay(parseInvokeError(err), ctx.locale),
              })
            );
          }
        });
        rowActions.push(openBtn);
      }

      const metaParts = [formatTimestamp(item.timestampUtc, ctx.locale), serverLabel];
      if (item.resultHost) {
        metaParts.push(`${cat.historyResultHost} ${item.resultHost}`);
      }

      listEl.appendChild(
        el("div", { className: "list-item" }, [
          el("div", { className: "list-item-main" }, [
            el("span", {
              className: "server-summary-text",
              text: `↓ ${dl} ${cat.unitMbps} · ↑ ${ul} ${cat.unitMbps} · ${ping} ${cat.unitMs}`,
            }),
            el("span", { className: "server-sub-text", text: metaParts.join(" · ") }),
          ]),
          ...rowActions,
        ])
      );
    }
  };

  const reload = async () => {
    try {
      const res = await ctx.ipc.listHistory(sortBy, sortDirection);
      entries = res.entries;
      renderRows();
    } catch (err) {
      statusBanner.replaceChildren(
        el("div", {
          className: "banner banner-danger",
          text: formatErrorDisplay(parseInvokeError(err), ctx.locale),
        })
      );
    }
  };

  sortSelect.addEventListener("change", () => {
    sortBy = sortSelect.value as HistorySortField;
    sortDirection = sortBy === "ping" ? "asc" : "desc";
    dirBtn.textContent = sortDirection === "asc" ? "↑" : "↓";
    void reload();
  });

  dirBtn.addEventListener("click", () => {
    sortDirection = sortDirection === "desc" ? "asc" : "desc";
    dirBtn.textContent = sortDirection === "asc" ? "↑" : "↓";
    void reload();
  });

  body.appendChild(
    el("div", { className: "selector-row" }, [
      el("label", { text: cat.historySortLabel }),
      el("div", { className: "actions-bar" }, [sortSelect, dirBtn]),
    ])
  );
  body.appendChild(statusBanner);
  body.appendChild(listEl);

  const exportJsonBtn = el("button", {
    className: "btn",
    text: cat.historyExportJson,
    attrs: { type: "button" },
  });
  exportJsonBtn.addEventListener("click", () => {
    confirmAction = { kind: "export", format: "json" };
    renderRows();
  });

  const exportCsvBtn = el("button", {
    className: "btn",
    text: cat.historyExportCsv,
    attrs: { type: "button" },
  });
  exportCsvBtn.addEventListener("click", () => {
    confirmAction = { kind: "export", format: "csv" };
    renderRows();
  });

  const clearBtn = el("button", {
    className: "btn btn-danger",
    text: cat.historyClearAll,
    attrs: { type: "button" },
  });
  clearBtn.addEventListener("click", () => {
    confirmAction = { kind: "clear" };
    renderRows();
  });

  const closeBtn = el("button", {
    className: "btn",
    text: cat.actionClose,
    attrs: { type: "button" },
  });
  closeBtn.addEventListener("click", ctx.onClose);

  footer.append(exportJsonBtn, exportCsvBtn, clearBtn, closeBtn);
  void reload();
  return backdrop;
}

export function renderSettingsModal(ctx: ModalContext, onOpenSetup: () => void): HTMLDivElement {
  const cat = getCatalog(ctx.locale);
  const { backdrop, body, footer } = createModalShell(
    cat.settingsTitle,
    cat.actionClose,
    true,
    ctx.onClose
  );

  const statusArea = el("div", { attrs: { "aria-live": "polite" } });
  let cur = { ...ctx.settings };

  const patchSetting = async (patch: SettingsPatch) => {
    try {
      const res = await ctx.ipc.updateSettings(patch);
      cur = res.settings;
      ctx.onSettingsUpdated(res.settings);
    } catch (err) {
      statusArea.replaceChildren(
        el("div", {
          className: "banner banner-danger",
          text: formatErrorDisplay(parseInvokeError(err), ctx.locale),
        })
      );
    }
  };

  const makeToggle = (
    label: string,
    hint: string,
    checked: boolean,
    onChange: (val: boolean) => void
  ) => {
    const input = el("input", { attrs: { type: "checkbox" } });
    input.checked = checked;
    input.addEventListener("change", () => onChange(input.checked));
    return el("div", { className: "field-row" }, [
      el("div", { className: "list-item-main" }, [
        el("label", { text: label }),
        el("span", { className: "server-sub-text", text: hint }),
      ]),
      input,
    ]);
  };

  body.appendChild(
    makeToggle(cat.settingsPlainUi, cat.settingsPlainUiHint, cur.plainUi, (v) => {
      void patchSetting({ plainUi: v });
    })
  );
  body.appendChild(
    makeToggle(cat.settingsAccentColors, cat.settingsAccentColorsHint, cur.accentColors, (v) => {
      void patchSetting({ accentColors: v });
    })
  );
  body.appendChild(
    makeToggle(cat.settingsAutoRange, cat.settingsAutoRangeHint, cur.autoRange, (v) => {
      void patchSetting({ autoRange: v });
    })
  );
  body.appendChild(
    makeToggle(cat.settingsKeepHistory, cat.settingsKeepHistoryHint, cur.keepHistory, (v) => {
      void patchSetting({ keepHistory: v });
    })
  );

  const decSelect = el("select", { className: "input-select" }, [
    el("option", { text: "0", attrs: { value: "0" } }),
    el("option", { text: "1", attrs: { value: "1" } }),
    el("option", { text: "2", attrs: { value: "2" } }),
  ]);
  decSelect.value = String(cur.measurementDecimals);
  decSelect.addEventListener("change", () => {
    void patchSetting({ measurementDecimals: Number(decSelect.value) as 0 | 1 | 2 });
  });
  body.appendChild(
    el("div", { className: "field-row" }, [
      el("label", { text: cat.settingsDecimals }),
      decSelect,
    ])
  );

  const schemeSelect = el("select", { className: "input-select" }, [
    el("option", { text: cat.settingsSchemeSystem, attrs: { value: "system" } }),
    el("option", { text: cat.settingsSchemeLight, attrs: { value: "light" } }),
    el("option", { text: cat.settingsSchemeDark, attrs: { value: "dark" } }),
  ]);
  schemeSelect.value = cur.colorScheme;
  schemeSelect.addEventListener("change", () => {
    void patchSetting({ colorScheme: schemeSelect.value as Settings["colorScheme"] });
  });
  body.appendChild(
    el("div", { className: "field-row" }, [
      el("label", { text: cat.settingsColorScheme }),
      schemeSelect,
    ])
  );

  const langSelect = el("select", { className: "input-select" }, [
    el("option", { text: cat.settingsLanguageSystem, attrs: { value: "system" } }),
    el("option", { text: cat.settingsLanguageEn, attrs: { value: "en" } }),
    el("option", { text: cat.settingsLanguageIt, attrs: { value: "it" } }),
  ]);
  langSelect.value = cur.language;
  langSelect.addEventListener("change", () => {
    void patchSetting({ language: langSelect.value as Settings["language"] });
  });
  body.appendChild(
    el("div", { className: "field-row" }, [
      el("label", { text: cat.settingsLanguage }),
      langSelect,
    ])
  );

  // Legacy SpeedGTK import section
  const legacyCard = el("section", { className: "card" }, [
    el("h3", { text: cat.settingsLegacyHeading }),
    el("p", { className: "server-sub-text", text: cat.settingsLegacyHint }),
  ]);
  const runImport = async (mode: LegacyImportMode) => {
    try {
      const res = await ctx.ipc.importLegacy(mode);
      if (res.importedSettings) {
        const refreshed = await ctx.ipc.getSettings();
        ctx.onSettingsUpdated(refreshed.settings);
      }
      const parts = [
        `${cat.settingsImportResult}: +${res.importedRows}`,
        `${res.skippedRows} ${cat.settingsImportSkipped}`,
        `${res.duplicateRows} ${cat.settingsImportDuplicates}`,
      ];
      if (res.importedSettings) {
        parts.push(cat.settingsImportSettingsApplied);
      }
      const bannerNodes: HTMLElement[] = [
        el("div", {
          className: res.invalidFiles.length > 0 ? "banner banner-warn" : "banner banner-success",
          text: parts.join(" · "),
        }),
      ];
      if (res.invalidFiles.length > 0) {
        bannerNodes.push(
          el("div", {
            className: "banner banner-danger",
            text: `${cat.settingsImportInvalidFiles}: ${res.invalidFiles.join(", ")}`,
          })
        );
      }
      for (const warn of res.warnings) {
        bannerNodes.push(
          el("div", {
            className: "banner banner-warn",
            text: warn,
          })
        );
      }
      statusArea.replaceChildren(...bannerNodes);
    } catch (err) {
      statusArea.replaceChildren(
        el("div", {
          className: "banner banner-danger",
          text: formatErrorDisplay(parseInvokeError(err), ctx.locale),
        })
      );
    }
  };

  const makeImportBtn = (label: string, mode: LegacyImportMode) => {
    const b = el("button", { className: "btn", text: label, attrs: { type: "button" } });
    b.addEventListener("click", () => void runImport(mode));
    return b;
  };
  legacyCard.appendChild(
    el("div", { className: "actions-bar" }, [
      makeImportBtn(cat.settingsLegacyAutoImport, "autoDiscover"),
      makeImportBtn(cat.settingsLegacyChooseSettings, "chooseSettingsFile"),
      makeImportBtn(cat.settingsLegacyChooseHistory, "chooseHistoryFile"),
    ])
  );
  body.appendChild(legacyCard);
  body.appendChild(statusArea);

  const setupBtn = el("button", {
    className: "btn",
    text: cat.navSetup,
    attrs: { type: "button" },
  });
  setupBtn.addEventListener("click", onOpenSetup);

  const closeBtn = el("button", {
    className: "btn",
    text: cat.actionClose,
    attrs: { type: "button" },
  });
  closeBtn.addEventListener("click", ctx.onClose);

  footer.append(setupBtn, closeBtn);
  return backdrop;
}

export function renderAboutModal(ctx: ModalContext, appVersion: string): HTMLDivElement {
  const cat = getCatalog(ctx.locale);
  const { backdrop, body, footer } = createModalShell(
    cat.aboutTitle,
    cat.actionClose,
    true,
    ctx.onClose
  );

  body.append(
    el("p", { text: `${cat.appName} v${appVersion}` }),
    el("p", { text: cat.aboutDescription }),
    el("p", { className: "server-sub-text", text: cat.aboutAttribution }),
    el("p", { className: "server-sub-text", text: cat.aboutLicense }),
    el("p", { className: "server-sub-text", text: cat.aboutPrivacy })
  );

  const closeBtn = el("button", {
    className: "btn",
    text: cat.actionClose,
    attrs: { type: "button" },
  });
  closeBtn.addEventListener("click", ctx.onClose);
  footer.appendChild(closeBtn);
  return backdrop;
}
