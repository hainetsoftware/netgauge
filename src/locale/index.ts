import { EN_CATALOG } from "./en";
import { IT_CATALOG } from "./it";
import type { MessageCatalog } from "./types";
import type { AppError, AppLanguage, ErrorCode } from "../ipc/wire.generated";

export type ResolvedLocale = "en" | "it";

export function resolveLocale(
  setting: AppLanguage,
  systemLocale: string = typeof navigator !== "undefined" ? navigator.language : "en"
): ResolvedLocale {
  if (setting === "en") return "en";
  if (setting === "it") return "it";
  const normalized = systemLocale.toLowerCase();
  if (normalized === "it" || normalized.startsWith("it-") || normalized.startsWith("it_")) {
    return "it";
  }
  return "en";
}

export function getCatalog(locale: ResolvedLocale): MessageCatalog {
  return locale === "it" ? IT_CATALOG : EN_CATALOG;
}

export function intlLocaleTag(locale: ResolvedLocale): string {
  return locale === "it" ? "it-IT" : "en-US";
}

export function formatNumber(
  value: number | null | undefined,
  decimals: number,
  locale: ResolvedLocale,
  missingText = "—"
): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return missingText;
  }
  const safeDecimals = Math.min(Math.max(Math.trunc(decimals), 0), 4);
  return new Intl.NumberFormat(intlLocaleTag(locale), {
    minimumFractionDigits: safeDecimals,
    maximumFractionDigits: safeDecimals,
    useGrouping: true,
  }).format(value);
}

export function formatGaugeTick(
  tickMbps: number,
  scaleMaxMbps: number,
  locale: ResolvedLocale
): string {
  if (scaleMaxMbps > 1000 && (tickMbps === 1000 || tickMbps === 2500 || tickMbps === 5000 || tickMbps === 10000)) {
    const gbps = tickMbps / 1000;
    const dec = tickMbps === 2500 ? 1 : 0;
    const num = new Intl.NumberFormat(intlLocaleTag(locale), {
      minimumFractionDigits: dec,
      maximumFractionDigits: dec,
      useGrouping: false,
    }).format(gbps);
    return `${num}G`;
  }
  return new Intl.NumberFormat(intlLocaleTag(locale), {
    minimumFractionDigits: 0,
    maximumFractionDigits: 0,
    useGrouping: false,
  }).format(tickMbps);
}

export function formatTimestamp(utcIso: string, locale: ResolvedLocale): string {
  const date = new Date(utcIso);
  if (Number.isNaN(date.getTime())) {
    return utcIso;
  }
  return new Intl.DateTimeFormat(intlLocaleTag(locale), {
    dateStyle: "medium",
    timeStyle: "short",
  }).format(date);
}

const ERROR_KEYS: Record<ErrorCode, keyof MessageCatalog> = {
  consentRequired: "errConsentRequired",
  providerDisabled: "errProviderDisabled",
  directoryDisabled: "errDirectoryDisabled",
  cliMissing: "errCliMissing",
  cliWrongPublisher: "errCliWrongPublisher",
  cliUnsupported: "errCliUnsupported",
  cliBlocked: "errCliBlocked",
  containmentUnavailable: "errContainmentUnavailable",
  busy: "errBusy",
  shuttingDown: "errShuttingDown",
  invalidInput: "errInvalidInput",
  spawnFailed: "errSpawnFailed",
  startupTimeout: "errStartupTimeout",
  stallTimeout: "errStallTimeout",
  runTimeout: "errRunTimeout",
  outputIncomplete: "errOutputIncomplete",
  protocolError: "errProtocolError",
  serverMismatch: "errServerMismatch",
  serverUnavailable: "errServerUnavailable",
  rateLimited: "errRateLimited",
  networkUnavailable: "errNetworkUnavailable",
  providerRejected: "errProviderRejected",
  directoryUnavailable: "errDirectoryUnavailable",
  directoryForbidden: "errDirectoryForbidden",
  directoryInvalidResponse: "errDirectoryInvalidResponse",
  storageFailed: "errStorageFailed",
  exportFailed: "errExportFailed",
};

export function localizeError(error: AppError, locale: ResolvedLocale): string {
  const catalog = getCatalog(locale);
  const key = ERROR_KEYS[error.code];
  const base = catalog[key] ?? catalog.errUnknownTransport;
  if (error.retryAfterMs !== null && error.retryAfterMs > 0) {
    const secs = Math.max(1, Math.ceil(error.retryAfterMs / 1000));
    return `${base} (${secs}s)`;
  }
  return base;
}

export type { MessageCatalog };
