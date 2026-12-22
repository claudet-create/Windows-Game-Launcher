// Typed wrappers for the Rust commands (names mirror src-tauri/src/commands.rs).
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type StoreId = "epic" | "gog" | "steam" | "itch" | "amazon" | "local";
export type GameKey = { store: StoreId; id: string };
export type OwnedGame = {
  key: GameKey;
  title: string;
  art_url: string | null;
  install_size: number | null;
  third_party_launcher: string | null;
  prerequisites: string[];
};
/** One reading from Rust's perf::Snapshot; `null` where Windows gives no value. */
export type PerfSnapshot = {
  cpu: { name: string; threads: number; usage: number | null; mhz: number | null; temp_c: number | null };
  memory: { used: number; total: number };
  gpu: { name: string; usage: number | null; temp_c: number | null; vram_used: number | null; vram_total: number; fan_rpm: number | null } | null;
  disk: { active: number | null; read_bps: number | null; write_bps: number | null };
  net: { down_bps: number | null; up_bps: number | null };
  /** Frame rates while Frame Modifications run. `mode` is `off` while frame generation is paused, `null` when it isn't on. */
  framegen: { real: number; shown: number; mode: FgMode | null } | null;
};
export type InstallInfo = { path: string; build: string; size: number; account_id: string | null };
/** `owners`: ids of the linked accounts that own the game, in link order. */
export type LibraryEntry = {
  game: OwnedGame;
  installed: InstallInfo | null;
  owners: string[];
  /** Steam games: how sure WGL is that they need the Steam app to start. */
  needs_steam: NeedsSteam;
  setup_script: boolean;
};
export type NeedsSteam = "maybe" | "probably" | "yes" | null;
/** Rust StoreError: unit variants serialize as strings, the others as { Variant: message }. */
export type StoreError = string | Record<string, string>;
export type StoreLibraryResult = { store: StoreId; account_id: string; result: { Ok: number } | { Err: StoreError } };
export type AccountStatus = { kind: "NotLinked" } | { kind: "Linked"; display_name: string } | { kind: "NeedsReauth" };
export type AccountInfo = { store: StoreId; account_id: string; display_name: string; status: AccountStatus };
export type JobState = "queued" | "active" | "paused" | "failed" | "done";
export type JobKind = "install" | "update" | "repair";
export type JobView = {
  id: number;
  game: GameKey;
  title: string;
  state: JobState;
  bytes_done: number;
  bytes_total: number;
  speed_bps: number;
  eta_secs: number | null;
  error: string | null;
  kind: JobKind;
  dir: string;
};
export type Theme = "system" | "light" | "dark" | "black" | "slate" | "forest" | "plum" | "sand" | "mist" | "blossom";
export type Settings = {
  install_root: string;
  max_concurrent: number;
  bandwidth_limit_kbps: number | null;
  theme: Theme;
  notifications: boolean;
  smooth_scrolling: boolean;
  animations: boolean;
  cover_size: CoverSize;
  notice_games: boolean;
  minimize_on_play: boolean;
  hold_downloads: boolean;
  /** The in-game performance overlay; `items` are OVERLAY_ITEMS keys. */
  overlay: { enabled: boolean; items: string[]; corner: Corner; shortcut: boolean };
  /** WGL Upscaling and Frame Generation defaults; `sharpness` 0 (off) to 100. */
  framegen: { upscaling: boolean; sharpness: number; generation: FgMode; nvidia: boolean; occlusion: boolean; adaptive: boolean; text_guard: boolean; out_of_view: boolean };
};
export type CoverSize = "small" | "medium" | "large";
export type Corner = "top-left" | "top-right" | "bottom-left" | "bottom-right";
export type FgMode = "off" | "x1.5" | "x2" | "x3" | "x4" | "dynamic" | "fidelity" | "hitch";
/** What WGL can do with a game's own settings files, and what it did. */
export interface Optimizer {
  state: "ready" | "anti_cheat" | "start_first" | "unknown";
  choice: "" | "clean" | "fast" | "high" | "clean_high" | "file";
  changed: string[];
  files: string[];
  /** WGL can set the size of the game's window, for upscaling. */
  window: boolean;
}
/** Something a game needs from Windows: a redistributable, or a file that belongs to none (no `link`). */
export interface Need {
  name: string;
  link: string | null;
  missing: boolean;
  /** The missing files. */
  files: string[];
}
/** A game's own choices: follow the tab's setting (`default` / `null`), or always its own. */
export type GameFramegen = { upscaling: "default" | "off" | "on"; generation: FgMode | null; focus: boolean; target: number | null; limit: number | null; window: "quality" | "performance" | "own" };
export type GameDetail = {
  entry: LibraryEntry;
  latest_build: string | null;
  update_available: boolean;
  default_dir: string;
};

export const STORE_NAMES: Record<StoreId, string> = { epic: "Epic", gog: "GOG", steam: "Steam", itch: "itch.io", amazon: "Amazon", local: "On this PC" };

/** A game on Steam's store that may be the one being added. */
export type LocalMatch = { app: number; name: string; image: string | null };

export function keyStr(k: GameKey): string {
  return `${k.store}:${k.id}`;
}

export function storeErrorText(e: StoreError): string {
  if (typeof e === "string") {
    return (
      { NotLinked: "Not linked", AuthExpired: "Sign in again", DiskFull: "Not enough disk space", Cancelled: "Cancelled" }[e] ?? e
    );
  }
  const [k, v] = Object.entries(e)[0] ?? ["", ""];
  if (k === "Network") return `Couldn't connect (${v})`;
  if (k === "Corrupt") return `Damaged data: ${v}`;
  return v || k;
}

export const api = {
  /** `accountId`: the account being signed in again (omit to add a new one). */
  accountAdd: (store: StoreId, accountId?: string) => invoke<void>("account_add", { store, accountId: accountId ?? null }),
  accountRemove: (store: StoreId, accountId: string) => invoke<void>("account_remove", { store, accountId }),
  itchLogin: (key: string) => invoke<string>("itch_login", { key }),
  steamSigninCancel: () => invoke<void>("steam_signin_cancel"),
  gameNeedsSteam: (game: string) => invoke<NeedsSteam>("game_needs_steam", { game }),
  accountsList: () => invoke<AccountInfo[]>("accounts_list"),
  epicLoginWithCode: (code: string, accountId?: string) =>
    invoke<string>("epic_login_with_code", { code, accountId: accountId ?? null }),
  libraryRefresh: () => invoke<StoreLibraryResult[]>("library_refresh"),
  libraryList: () => invoke<LibraryEntry[]>("library_list"),
  downloadsEnqueue: (game: string, kind: JobKind, dir?: string) =>
    invoke<number>("downloads_enqueue", { game, dir: dir ?? null, kind }),
  downloadsPause: (id: number) => invoke<void>("downloads_pause", { id }),
  downloadsResume: (id: number) => invoke<void>("downloads_resume", { id }),
  downloadsCancel: (id: number) => invoke<void>("downloads_cancel", { id }),
  downloadsReorder: (id: number, position: number) => invoke<void>("downloads_reorder", { id, position }),
  downloadsList: () => invoke<JobView[]>("downloads_list"),
  downloadsClearDone: () => invoke<void>("downloads_clear_done"),
  gameDetail: (game: string) => invoke<GameDetail>("game_detail", { game }),
  gameDescription: (game: string) => invoke<string | null>("game_description", { game }),
  perfSnapshot: () => invoke<PerfSnapshot>("perf_snapshot"),
  displayModes: () => invoke<{ modes: string[]; current: string | null }>("display_modes"),
  gameResolutionGet: (game: string) => invoke<string | null>("game_resolution_get", { game }),
  gameResolutionSet: (game: string, resolution: string | null) => invoke<void>("game_resolution_set", { game, resolution }),
  gameAdminGet: (game: string) => invoke<boolean>("game_admin_get", { game }),
  gameAdminSet: (game: string, on: boolean) => invoke<void>("game_admin_set", { game, on }),
  gameFramegenGet: (game: string) => invoke<GameFramegen>("game_framegen_get", { game }),
  gameFramegenSet: (game: string, choice: GameFramegen) => invoke<void>("game_framegen_set", { game, choice }),
  /** NVIDIA's frame generation for a game: its own DLSS, Smooth Motion from the driver, or neither. */
  gameNvidia: (game: string) => invoke<"dlss" | "smooth" | null>("game_nvidia", { game }),
  /** Missing first; null when WGL can't tell. */
  gameNeeds: (game: string) => invoke<Need[] | null>("game_needs", { game }),
  gameOptimizer: (game: string) => invoke<Optimizer>("game_optimizer", { game }),
  /** "" puts the game's original settings back; "file" uses `file`. */
  gameOptimize: (game: string, choice: Optimizer["choice"], file: string | null = null) => invoke<void>("game_optimize", { game, choice, file }),
  nvidiaSupported: () => invoke<boolean>("nvidia_supported"),
  limiterSupported: () => invoke<boolean>("limiter_supported"),
  framegenSupported: () => invoke<boolean>("framegen_supported"),
  localGuess: (exe: string) => invoke<string>("local_guess", { exe }),
  localSearch: (name: string) => invoke<LocalMatch[]>("local_search", { name }),
  localAdd: (exe: string, title: string, steamApp: number | null, picture: string | null) => invoke<string>("local_add", { exe, title, steamApp, picture }),
  gameUninstall: (game: string) => invoke<void>("game_uninstall", { game }),
  settingsGet: () => invoke<Settings>("settings_get"),
  settingsSet: (settings: Settings) => invoke<void>("settings_set", { settings }),
  /** Deletes cached art; it downloads again next time a cover is shown. */
  artClearCache: () => invoke<void>("art_clear_cache").then(() => artMemo.clear()),
  gameLaunch: (game: string) => invoke<void>("game_launch", { game }),
  gameStop: (game: string) => invoke<void>("game_stop", { game }),
  gamesRunning: () => invoke<string[]>("games_running"),
};

let saving: Promise<unknown> = Promise.resolve();
/** Changes settings one at a time, each starting from what is saved now: another page or the overlay's
 * shortcut may have changed something else. */
export function changeSettings(edit: (s: Settings) => void): Promise<void> {
  const next = saving.then(async () => {
    const s = await api.settingsGet();
    edit(s);
    await api.settingsSet(s);
  });
  saving = next.catch(() => {});
  return next;
}

const artMemo = new Map<string, Promise<string>>();
/** A URL the webview can load for a game's art (cached on disk by the core). */
export function artSrc(url: string): Promise<string> {
  let p = artMemo.get(url);
  if (!p) {
    p = invoke<string>("art_get", { url }).then((name) => convertFileSrc(name, "wglart"));
    p.catch(() => artMemo.delete(url));
    artMemo.set(url, p);
  }
  return p;
}

export const events = {
  /** Steam's sign-in code as an SVG picture; sent again whenever Steam replaces it. */
  steamCode: (f: (svg: string) => void) => listen<string>("steam://code", (e) => f(e.payload)),
  steamClosed: (f: () => void) => listen("steam://closed", () => f()),
  /** A message for the bottom of the window. */
  note: (f: (m: string) => void) => listen<string>("app://note", (e) => f(e.payload)),
  /** WGL changed a setting by itself. */
  settings: (fn: () => void): Promise<UnlistenFn> => listen("settings://changed", () => fn()),
  downloads: (fn: (job: JobView) => void): Promise<UnlistenFn> => listen<JobView>("downloads://changed", (e) => fn(e.payload)),
  library: (fn: () => void): Promise<UnlistenFn> => listen("library://changed", () => fn()),
  accounts: (fn: () => void): Promise<UnlistenFn> => listen("accounts://changed", () => fn()),
  accountError: (fn: (msg: string) => void): Promise<UnlistenFn> => listen<string>("accounts://error", (e) => fn(e.payload)),
  accountInfo: (fn: (msg: string) => void): Promise<UnlistenFn> => listen<string>("accounts://info", (e) => fn(e.payload)),
  running: (fn: (game: string, running: boolean) => void): Promise<UnlistenFn> =>
    listen<{ game: string; running: boolean }>("games://running", (e) => fn(e.payload.game, e.payload.running)),
};

/** Runs every unlisten once the promises settle. */
export function unlistenAll(ps: Promise<UnlistenFn>[]): () => void {
  return () => ps.forEach((p) => p.then((u) => u()));
}
