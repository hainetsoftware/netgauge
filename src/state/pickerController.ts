import type { Clock } from "../gauge/pingPresentation";
import type { DecodedInvokeError } from "../ipc/decode";
import type {
  DirectoryQueryStatus,
  FavoriteServer,
  Server,
  ServerChoice,
} from "../ipc/wire.generated";

export const SEARCH_DEBOUNCE_MS = 450;
export const SEARCH_MIN_CHARS = 3;
export const SEARCH_MAX_SCALARS = 128;

export type SearchUiState =
  | { kind: "idle" }
  | { kind: "loading" }
  | { kind: "results"; servers: readonly Server[] }
  | { kind: "empty" }
  | { kind: "error"; error: DecodedInvokeError };

export type IdLookupUiState =
  | { kind: "idle" }
  | { kind: "loading"; targetId: string }
  | { kind: "verified"; server: Server }
  | { kind: "notFound"; targetId: string }
  | { kind: "unavailable"; targetId: string; error: DecodedInvokeError };

export interface DirectoryTransport {
  searchDirectory(query: string, requestId: string): Promise<{
    requestId: string;
    servers: Server[];
    status: DirectoryQueryStatus;
  }>;
  lookupServer(serverId: string, requestId: string): Promise<{
    requestId: string;
    server: Server | null;
    found: boolean;
  }>;
  cancelRequest(targetRequestId: string): Promise<unknown>;
}

export function isDigitsOnlyQuery(trimmed: string): boolean {
  return trimmed.length > 0 && /^[0-9]+$/.test(trimmed);
}

export function canonicalizeManualId(raw: string): string | null {
  const trimmed = raw.trim();
  if (!/^[0-9]+$/.test(trimmed)) return null;
  const stripped = trimmed.replace(/^0+/, "");
  if (stripped.length !== 4 && stripped.length !== 5) return null;
  return stripped;
}

export class PickerController {
  private nearbyServers: Server[] = [];
  private favorites: FavoriteServer[] = [];
  private lastAutoServerLabel: string | null = null;

  // Selection priority: committedAdvanced > selectedNearbyId > automatic
  private committedAdvanced: {
    choice: Exclude<ServerChoice, { kind: "automatic" | "nearby" }>;
    server: Server | null;
  } | null = null;
  private selectedNearbyId: string | null = null;
  private rememberedNearbyId: string | null = null;

  // Directory search/lookup modal session state
  private modalOpen = false;
  private searchDraft = "";
  private searchState: SearchUiState = { kind: "idle" };
  private idDraft = "";
  private idState: IdLookupUiState = { kind: "idle" };
  private activeMode: "search" | "id" = "search";

  private debounceTimer: number | null = null;
  private generation = 0;
  private activeRequestId: string | null = null;
  private requestCounter = 0;
  private listeners = new Set<() => void>();

  constructor(
    private readonly clock: Clock,
    private readonly directory: DirectoryTransport | null = null
  ) {}

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  }

  private emit(): void {
    for (const fn of this.listeners) fn();
  }

  private nextRequestId(): string {
    this.requestCounter += 1;
    return `picker-${this.requestCounter}`;
  }

  get activeChoice(): ServerChoice {
    if (this.committedAdvanced !== null) {
      return this.committedAdvanced.choice;
    }
    if (this.selectedNearbyId !== null) {
      return { kind: "nearby", serverId: this.selectedNearbyId };
    }
    return { kind: "automatic" };
  }

  get committedAdvancedServer(): Server | null {
    return this.committedAdvanced?.server ?? null;
  }

  get nearbyList(): readonly Server[] {
    return this.nearbyServers;
  }

  get favoriteList(): readonly FavoriteServer[] {
    return this.favorites;
  }

  get lastAutoLabel(): string | null {
    return this.lastAutoServerLabel;
  }

  get currentModalState() {
    return {
      open: this.modalOpen,
      activeMode: this.activeMode,
      searchDraft: this.searchDraft,
      searchState: this.searchState,
      idDraft: this.idDraft,
      idState: this.idState,
    };
  }

  setLastAutoServer(label: string | null): void {
    this.lastAutoServerLabel = label;
    this.emit();
  }

  setFavorites(favorites: FavoriteServer[]): void {
    this.favorites = favorites;
    this.emit();
  }

  applyNearbyRefreshSuccess(servers: Server[]): void {
    this.nearbyServers = servers;
    if (
      this.selectedNearbyId !== null &&
      !servers.some((s) => s.id === this.selectedNearbyId)
    ) {
      this.selectedNearbyId = null;
    }
    if (
      this.rememberedNearbyId !== null &&
      !servers.some((s) => s.id === this.rememberedNearbyId)
    ) {
      this.rememberedNearbyId = null;
    }
    // Committed advanced choice is preserved across refresh!
    this.emit();
  }

  selectAutomatic(): void {
    this.committedAdvanced = null;
    this.selectedNearbyId = null;
    this.rememberedNearbyId = null;
    this.emit();
  }

  selectNearby(serverId: string): void {
    this.committedAdvanced = null;
    this.selectedNearbyId = serverId;
    this.rememberedNearbyId = serverId;
    this.emit();
  }

  commitDirectoryServer(server: Server): void {
    if (this.selectedNearbyId !== null) {
      this.rememberedNearbyId = this.selectedNearbyId;
    }
    this.committedAdvanced = {
      choice: { kind: "directory", serverId: server.id },
      server,
    };
    this.closeModal();
    this.emit();
  }

  commitManualVerified(server: Server): void {
    if (this.selectedNearbyId !== null) {
      this.rememberedNearbyId = this.selectedNearbyId;
    }
    this.committedAdvanced = {
      choice: { kind: "manualVerified", serverId: server.id },
      server,
    };
    this.closeModal();
    this.emit();
  }

  commitManualUnverified(rawId: string): boolean {
    const canonical = canonicalizeManualId(rawId);
    if (!canonical) return false;
    if (this.selectedNearbyId !== null) {
      this.rememberedNearbyId = this.selectedNearbyId;
    }
    this.committedAdvanced = {
      choice: { kind: "manualUnverified", serverId: canonical },
      server: null,
    };
    this.closeModal();
    this.emit();
    return true;
  }

  clearAdvanced(): void {
    this.committedAdvanced = null;
    if (
      this.rememberedNearbyId !== null &&
      this.nearbyServers.some((s) => s.id === this.rememberedNearbyId)
    ) {
      this.selectedNearbyId = this.rememberedNearbyId;
    } else {
      this.selectedNearbyId = null;
    }
    this.emit();
  }

  openModal(): void {
    this.modalOpen = true;
    this.emit();
  }

  closeModal(): void {
    this.modalOpen = false;
    this.cancelPendingDirectory();
    this.searchState = { kind: "idle" };
    this.idState = { kind: "idle" };
    this.emit();
  }

  switchMode(mode: "search" | "id"): void {
    if (this.activeMode === mode) return;
    this.activeMode = mode;
    this.cancelPendingDirectory();
    this.searchState = { kind: "idle" };
    this.idState = { kind: "idle" };
    this.emit();
  }

  onSearchInput(raw: string): void {
    const bounded = Array.from(raw).slice(0, SEARCH_MAX_SCALARS).join("");
    this.searchDraft = bounded;
    this.cancelPendingDirectory();
    this.searchState = { kind: "idle" };

    const trimmed = bounded.trim();
    if (isDigitsOnlyQuery(trimmed)) {
      // Digits-only query routes directly to exact ID mode without silent 5-digit truncation.
      this.activeMode = "id";
      this.idDraft = trimmed.slice(0, 12);
      this.searchState = { kind: "idle" };
      this.revalidateStaleVerifiedId();
      this.emit();
      return;
    }

    const scalarLen = Array.from(trimmed).length;
    if (scalarLen < SEARCH_MIN_CHARS) {
      this.searchState = { kind: "idle" };
      this.emit();
      return;
    }

    const scheduledGen = this.generation;
    this.debounceTimer = this.clock.setTimeout(() => {
      this.debounceTimer = null;
      if (this.generation !== scheduledGen || !this.modalOpen) return;
      void this.executeSearch(trimmed, scheduledGen);
    }, SEARCH_DEBOUNCE_MS);
    this.emit();
  }

  submitSearchImmediate(): void {
    const trimmed = this.searchDraft.trim();
    if (isDigitsOnlyQuery(trimmed)) {
      this.activeMode = "id";
      this.idDraft = trimmed.slice(0, 12);
      this.submitIdLookup();
      return;
    }
    if (Array.from(trimmed).length < SEARCH_MIN_CHARS) {
      return;
    }
    this.cancelPendingDirectory();
    const gen = this.generation;
    void this.executeSearch(trimmed, gen);
  }

  onIdInput(raw: string): void {
    const digitsOnly = raw.replace(/[^0-9]/g, "").slice(0, 12);
    this.idDraft = digitsOnly;
    this.cancelPendingDirectory();
    this.revalidateStaleVerifiedId();
    this.emit();
  }

  submitIdLookup(): void {
    const canonical = canonicalizeManualId(this.idDraft);
    if (!canonical) return;
    this.cancelPendingDirectory();
    const gen = this.generation;
    void this.executeIdLookup(canonical, gen);
  }

  private revalidateStaleVerifiedId(): void {
    const currentCanonical = canonicalizeManualId(this.idDraft);
    if (this.idState.kind === "verified" && this.idState.server.id !== currentCanonical) {
      this.idState = { kind: "idle" };
    } else if (
      (this.idState.kind === "notFound" || this.idState.kind === "unavailable") &&
      this.idState.targetId !== currentCanonical
    ) {
      this.idState = { kind: "idle" };
    }
  }

  cancelPendingDirectory(): void {
    this.generation += 1;
    if (this.debounceTimer !== null) {
      this.clock.clearTimeout(this.debounceTimer);
      this.debounceTimer = null;
    }
    if (this.activeRequestId !== null && this.directory !== null) {
      const target = this.activeRequestId;
      this.activeRequestId = null;
      void this.directory.cancelRequest(target).catch(() => {});
    }
  }

  private async executeSearch(query: string, expectedGen: number): Promise<void> {
    if (!this.directory) return;
    const reqId = this.nextRequestId();
    this.activeRequestId = reqId;
    this.searchState = { kind: "loading" };
    this.emit();

    try {
      const res = await this.directory.searchDirectory(query, reqId);
      if (this.generation !== expectedGen || res.requestId !== reqId) {
        return;
      }
      this.activeRequestId = null;
      this.searchState =
        res.status === "empty" || res.servers.length === 0
          ? { kind: "empty" }
          : { kind: "results", servers: res.servers };
      this.emit();
    } catch (err) {
      if (this.generation !== expectedGen) return;
      this.activeRequestId = null;
      const decoded: DecodedInvokeError =
        typeof err === "object" && err !== null && "kind" in err
          ? (err as DecodedInvokeError)
          : { kind: "transport", message: "Directory search failed" };
      this.searchState = { kind: "error", error: decoded };
      this.emit();
    }
  }

  private async executeIdLookup(canonicalId: string, expectedGen: number): Promise<void> {
    if (!this.directory) return;
    const reqId = this.nextRequestId();
    this.activeRequestId = reqId;
    this.idState = { kind: "loading", targetId: canonicalId };
    this.emit();

    try {
      const res = await this.directory.lookupServer(canonicalId, reqId);
      if (this.generation !== expectedGen || res.requestId !== reqId) {
        return;
      }
      this.activeRequestId = null;
      if (res.found && res.server !== null) {
        this.idState = { kind: "verified", server: res.server };
      } else {
        this.idState = { kind: "notFound", targetId: canonicalId };
      }
      this.emit();
    } catch (err) {
      if (this.generation !== expectedGen) return;
      this.activeRequestId = null;
      const decoded: DecodedInvokeError =
        typeof err === "object" && err !== null && "kind" in err
          ? (err as DecodedInvokeError)
          : { kind: "transport", message: "Directory lookup failed" };
      this.idState = { kind: "unavailable", targetId: canonicalId, error: decoded };
      this.emit();
    }
  }
}
