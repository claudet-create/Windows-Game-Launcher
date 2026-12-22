import { api, events, keyStr, STORE_NAMES, storeErrorText, unlistenAll, type AccountInfo, type JobView, type LibraryEntry, type StoreLibraryResult } from "../api";
import { shownLibraryErrors } from "../accountsView";
import { formatBytes } from "../format";
import { navigate } from "../router";
import { animate, artImg, button, card, h, icon, iconButton, ICONS, POP, swap, toast, type PageRender } from "./page";
import { startInstall } from "./install";
import { addGame } from "./addGame";
import { accountFilterOptions, filterByAccount, groupByStore, ownerLabel } from "../libraryView";
import { cardAction } from "../cardAction";
import { opensTile } from "../tileKeys";
import { dropdown } from "./dropdown";
import { clickRouter } from "../clicks";
import { playGame, starting, stopGame } from "./play";

type Filters = { store: string; installed: string; sort: string; account: string };
const filters: Filters = { store: "all", installed: "all", sort: "name", account: "all" };
let lastErrors: StoreLibraryResult[] = [];

const select = dropdown;

function statusText(e: LibraryEntry, job: JobView | undefined): string {
  const store = STORE_NAMES[e.game.key.store];
  if (job && job.state !== "done") {
    const s = { queued: "Queued", active: "Downloading", paused: "Paused", failed: "Download failed" }[job.state];
    return `${store} · ${s}`;
  }
  if (e.game.key.store === "local") return store;
  if (e.installed) return `${store} · Installed · ${formatBytes(e.installed.size)}`;
  return e.game.install_size ? `${store} · ${formatBytes(e.game.install_size)}` : store;
}

export const renderLibrary: PageRender = (el) => {
  let entries: LibraryEntry[] = [];
  let loaded = false;
  let marked = new Set<string>(); // games with a "Running" or "Starting…" mark, which pops up once
  let jobs = new Map<string, JobView>();
  let accounts: AccountInfo[] = [];
  const accountSlot = h("span", { class: "account-filter" });
  const running = new Set<string>();
  const listEl = h("div", { class: "cards" });
  const errorsEl = h("div", { class: "cards" });
  const refreshBtn = iconButton(ICONS.refresh, "Refresh library", () => refresh());

  const search = document.getElementById("search") as HTMLInputElement;

  function visible(): LibraryEntry[] {
    const q = search.value.trim().toLowerCase();
    let list = filterByAccount(entries, filters.account).filter(
      (e) =>
        (filters.store === "all" || e.game.key.store === filters.store) &&
        (filters.installed === "all" ||
          (filters.installed === "running" ? running.has(keyStr(e.game.key)) : (filters.installed === "installed") === !!e.installed)) &&
        (!q || e.game.title.toLowerCase().includes(q)),
    );
    if (filters.sort === "size") list = [...list].sort((a, b) => (b.installed?.size ?? b.game.install_size ?? 0) - (a.installed?.size ?? a.game.install_size ?? 0));
    if (filters.sort === "installed") list = [...list].sort((a, b) => Number(!!b.installed) - Number(!!a.installed));
    return list;
  }

  /** What double-clicking a game does: start or stop it, or offer to install it. */
  function toggle(e: LibraryEntry): void {
    const key = keyStr(e.game.key);
    switch (cardAction(e, running.has(key), jobs.get(key), starting.has(key))) {
      case "play":
        playGame(key, e.game.title);
        break;
      case "stop":
        stopGame(key);
        break;
      case "install":
        startInstall(e.game, key);
        break;
      case "blocked":
        toast(`${e.game.title} needs ${e.game.third_party_launcher ?? "the Steam app"} to play.`);
        break;
      default:
        break;
    }
  }

  function draw(): void {
    if (!loaded) return;
    swap(
      errorsEl,
      ...shownLibraryErrors(lastErrors)
        .map((r) => {
          const err = (r.result as { Err: unknown }).Err as Parameters<typeof storeErrorText>[0];
          const text = storeErrorText(err);
          const right =
            text === "Sign in again" || text === "Not linked"
              ? button("Accounts", () => navigate({ page: "accounts" }))
              : button("Retry", () => refresh());
          return card({
            icon: icon(ICONS.error, "icon card-icon"),
            primary: `Couldn't load your ${STORE_NAMES[r.store]} library`,
            secondary: text,
            right: [right],
            extraClass: "error",
          });
        }),
    );
    const list = visible();
    listEl.className = "";
    if (entries.length === 0) {
      swap(
        listEl,
        card({
          icon: icon(ICONS.person, "icon card-icon"),
          primary: "Link an account to see your games",
          secondary: "Sign in on the Accounts page, or use Add a game for ones already on this PC.",
          right: [button("Accounts", () => navigate({ page: "accounts" }), "btn accent")],
        }),
      );
      return;
    }
    if (list.length === 0) {
      swap(listEl, h("p", { class: "empty" }, "No games match."));
      return;
    }
    const item = (e: LibraryEntry): HTMLElement => {
      const key = keyStr(e.game.key);
      const open = () => navigate({ page: "game", param: key });
      // One click opens the game's page; a double click starts or stops it.
      const clicks = clickRouter(open, () => toggle(e));
      const faded = e.installed ? "" : " not-installed";
      const isRunning = running.has(key);
      const owner = ownerLabel(e, accounts);
      const isStarting = starting.has(key);
      const sub = isRunning ? `${STORE_NAMES[e.game.key.store]} · Running` : statusText(e, jobs.get(key));
      const tile = h(
        "div",
        {
          "data-key": key,
          class: `tile${faded}${isRunning ? " running" : ""}`,
          tabindex: "0",
          title: e.installed ? `${e.game.title} (double-click to ${isRunning ? "stop" : "play"})` : `${e.game.title} (not installed)`,
        },
        h(
          "div",
          { class: "cover-wrap" },
          artImg(e.game.art_url, "cover"),
          isRunning || isStarting ? h("span", { class: "running-badge" }, isRunning ? "Running" : "Starting…") : null,
        ),
        h("div", { class: "tile-title" }, e.game.title),
        h("div", { class: "tile-sub" }, sub),
        owner ? h("div", { class: "tile-owner", title: `Owned by ${owner}` }, owner) : null,
      );
      tile.addEventListener("click", clicks.click);
      tile.addEventListener("dblclick", clicks.dblclick);
      tile.addEventListener("keydown", (ev) => opensTile(ev.key, ev.target, tile) && open());
      return tile;
    };
    swap(
      listEl,
      ...groupByStore(list).map((g) =>
        h(
          "section",
          { class: "store-section", "data-key": g.store },
          h("div", { class: "section-title", "data-key": "" }, STORE_NAMES[g.store], h("span", { class: "count" }, `${g.entries.length} ${g.entries.length === 1 ? "game" : "games"}`)),
          h("div", { class: "grid" }, ...g.entries.map(item)),
        ),
      ),
    );
    const now = new Set([...running, ...starting]);
    for (const tile of listEl.querySelectorAll<HTMLElement>(".tile")) {
      if (now.has(tile.dataset.key!) && !marked.has(tile.dataset.key!)) animate(tile.querySelector<HTMLElement>(".running-badge")!, POP);
    }
    marked = now;
  }

  /** Rebuilds the account filter; it only exists while some store has several linked accounts. */
  function drawAccountFilter(): void {
    const options = accountFilterOptions(accounts);
    if (!options.some(([v]) => v === filters.account)) filters.account = "all";
    accountSlot.replaceChildren(
      ...(options.length > 0 ? [select(options, filters.account, (v) => ((filters.account = v), draw()), "Account")] : []),
    );
  }

  async function loadAccounts(): Promise<void> {
    accounts = await api.accountsList();
    drawAccountFilter();
    draw();
  }

  async function load(): Promise<void> {
    entries = await api.libraryList();
    jobs = new Map((await api.downloadsList()).map((j) => [keyStr(j.game), j]));
    running.clear();
    for (const k of await api.gamesRunning()) running.add(k);
    loaded = true;
    draw();
  }

  async function refresh(): Promise<void> {
    refreshBtn.disabled = true;
    refreshBtn.firstElementChild!.classList.add("spinning");
    try {
      lastErrors = await api.libraryRefresh();
      await load();
    } finally {
      refreshBtn.disabled = false;
      refreshBtn.firstElementChild!.classList.remove("spinning");
    }
  }

  const toolbar = h(
    "div",
    { class: "toolbar" },
    select([["all", "All stores"], ["epic", "Epic"], ["gog", "GOG"], ["steam", "Steam"], ["itch", "itch.io"], ["amazon", "Amazon"], ["local", "On this PC"]], filters.store, (v) => ((filters.store = v), draw()), "Store"),
    select([["all", "All games"], ["installed", "Installed"], ["not", "Not installed"], ["running", "Running"]], filters.installed, (v) => ((filters.installed = v), draw()), "Installed"),
    accountSlot,
    select([["name", "Sort by name"], ["size", "Sort by size"], ["installed", "Installed first"]], filters.sort, (v) => ((filters.sort = v), draw()), "Sort"),
    h("span", { class: "spacer" }),
    button("Add a game", () => addGame()),
    refreshBtn,
  );

  el.append(h("h1", {}, "Library"), toolbar, errorsEl, listEl);

  const onSearch = () => draw();
  window.addEventListener("wgl:search", onSearch);
  window.addEventListener("wgl:starting", onSearch);
  const unlisten = unlistenAll([
    events.library(() => load()),
    events.accounts(() => loadAccounts()),
    events.running((game, isRunning) => {
      if (isRunning) running.add(game);
      else running.delete(game);
      draw();
    }),
    events.downloads((j) => {
      const k = keyStr(j.game);
      const prev = jobs.get(k);
      jobs.set(k, j);
      if (!prev || prev.state !== j.state) load();
    }),
  ]);

  loadAccounts().catch(() => {});
  load().then(() => {
    // First visit of the session: fetch fresh libraries in the background.
    if (!sessionStorage.getItem("wgl-refreshed")) {
      sessionStorage.setItem("wgl-refreshed", "1");
      refresh();
    }
  });

  return () => {
    window.removeEventListener("wgl:search", onSearch);
    window.removeEventListener("wgl:starting", onSearch);
    unlisten();
  };
};
