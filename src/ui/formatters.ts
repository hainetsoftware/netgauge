import type { HistoryEntry, Server, ServerChoice } from "../ipc/wire.generated";
import { formatNumber, getCatalog, type ResolvedLocale } from "../locale";

export function formatServerLabel(server: Server | null, locale: ResolvedLocale): string {
  const cat = getCatalog(locale);
  if (!server) return cat.missingValue;
  const name = server.name?.trim() || "";
  const city = server.city?.trim() || "";
  const country = server.country?.trim() || "";

  let base = "";
  if (name && city) {
    base = `${name} — ${city}`;
  } else if (name) {
    base = name;
  } else if (city) {
    base = city;
  } else {
    base = `${cat.serverMissingName} #${server.id}`;
  }

  if (country) {
    base = `${base} (${country})`;
  }
  return base;
}

export function formatHistoryServerLabel(entry: HistoryEntry, locale: ResolvedLocale): string {
  if (entry.serverName || entry.serverCity || entry.serverCountry) {
    return formatServerLabel(
      {
        id: entry.serverId ?? "",
        name: entry.serverName,
        city: entry.serverCity,
        country: entry.serverCountry,
        distanceKm: null,
      },
      locale
    );
  }
  if (entry.legacyServerLabel) return entry.legacyServerLabel;
  if (entry.serverId) return `#${entry.serverId}`;
  return getCatalog(locale).missingValue;
}

export function formatSelectedChoiceSummary(
  choice: ServerChoice,
  nearby: readonly Server[],
  advancedServer: Server | null,
  lastAutoLabel: string | null,
  locale: ResolvedLocale
): { title: string; subtitle: string; badge: string | null } {
  const cat = getCatalog(locale);
  switch (choice.kind) {
    case "automatic":
      return {
        title: cat.serverAutomatic,
        subtitle: lastAutoLabel ? `${cat.serverLastAutoPrefix} ${lastAutoLabel}` : cat.statusReady,
        badge: null,
      };
    case "nearby": {
      const match = nearby.find((s) => s.id === choice.serverId) ?? null;
      return {
        title: match ? formatServerLabel(match, locale) : `#${choice.serverId}`,
        subtitle: `ID ${choice.serverId}`,
        badge: cat.serverListedBadge,
      };
    }
    case "directory":
      return {
        title: advancedServer ? formatServerLabel(advancedServer, locale) : `#${choice.serverId}`,
        subtitle: `ID ${choice.serverId}`,
        badge: cat.serverVerifiedBadge,
      };
    case "manualVerified":
      return {
        title: advancedServer ? formatServerLabel(advancedServer, locale) : `#${choice.serverId}`,
        subtitle: `ID ${choice.serverId}`,
        badge: cat.serverVerifiedBadge,
      };
    case "manualUnverified":
      return {
        title: `#${choice.serverId}`,
        subtitle: `ID ${choice.serverId}`,
        badge: cat.serverUnverifiedBadge,
      };
  }
}

export function formatMetricOrMissing(
  value: number | null,
  decimals: number,
  locale: ResolvedLocale
): string {
  const cat = getCatalog(locale);
  return formatNumber(value, decimals, locale, cat.missingValue);
}
