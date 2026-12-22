import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { currentRoute, navigate, onRouteChange, startRouter, type Page, type Route } from "./router";
import { NavHistory } from "./navHistory";
import { stopScroll, wireSmoothScroll } from "./smoothScroll";
import { animate, POP, toast, type PageRender } from "./pages/page";
import { renderLibrary } from "./pages/library";
import { renderDownloads } from "./pages/downloads";
import { renderAccounts } from "./pages/accounts";
import { applyLook, applyTheme as applyThemeSetting, renderSettings } from "./pages/settings";
import { api, events, type JobView } from "./api";
import { renderGameDetail } from "./pages/gameDetail";
import { renderFrameGen } from "./pages/framegen";
import { renderPerformance } from "./pages/performance";

const PAGES: Record<Page, PageRender> = {
  library: renderLibrary,
  downloads: renderDownloads,
  performance: renderPerformance,
  framegen: renderFrameGen,
  accounts: renderAccounts,
  settings: renderSettings,
  game: renderGameDetail,
};

let cleanup: void | (() => void);
const history = new NavHistory();

function show(route: Route): void {
  if (cleanup) cleanup();
  stopScroll();
  const content = document.getElementById("content")!;
  content.replaceChildren();
  content.scrollTop = 0;
  cleanup = PAGES[route.page](content, route);

  const navPage = route.page === "game" ? "library" : route.page;
  document.querySelectorAll<HTMLElement>(".nav-item").forEach((a) => {
    a.classList.toggle("selected", a.dataset.page === navPage);
  });
  history.visit(route);
  (document.getElementById("back") as HTMLButtonElement).disabled = !history.canGoBack;
  (document.getElementById("forward") as HTMLButtonElement).disabled = !history.canGoForward;
}

async function applyTheme(): Promise<void> {
  try {
    const accent = await invoke<string>("get_accent_color");
    document.documentElement.style.setProperty("--accent", accent);
  } catch {
    /* keep default accent outside Tauri */
  }
  try {
    const backdrop = await invoke<string>("get_backdrop");
    document.body.classList.toggle("solid", backdrop !== "mica");
  } catch {
    document.body.classList.add("solid");
  }
}

function wireChrome(): void {
  const win = getCurrentWindow();
  document.getElementById("win-min")!.addEventListener("click", () => win.minimize());
  document.getElementById("win-close")!.addEventListener("click", () => win.close());
  const go = (r: Route | undefined) => r && navigate(r);
  document.getElementById("back")!.addEventListener("click", () => go(history.back()));
  document.getElementById("forward")!.addEventListener("click", () => go(history.forward()));
  wireSmoothScroll(document.getElementById("content")!);
  document.querySelectorAll<HTMLElement>(".nav-item").forEach((a) => {
    a.addEventListener("click", () => navigate({ page: a.dataset.page as Page }));
  });
  document.getElementById("search")!.addEventListener("input", () => {
    if (currentRoute().page !== "library") navigate({ page: "library" });
    window.dispatchEvent(new CustomEvent("wgl:search"));
  });
}

async function wireBadge(): Promise<void> {
  const badge = document.getElementById("downloads-badge")!;
  const navItem = badge.closest(".nav-item")!;
  const jobs = new Map<number, JobView>();
  const draw = () => {
    const all = [...jobs.values()];
    const n = all.filter((j) => j.state === "active" || j.state === "queued").length;
    const count = n > 0 ? String(n) : "";
    if (count !== badge.textContent) animate(badge, POP);
    badge.textContent = count;
    navItem.classList.toggle("downloading", all.some((j) => j.state === "active"));
  };
  const reload = async () => {
    jobs.clear();
    for (const j of await api.downloadsList()) jobs.set(j.id, j);
    draw();
  };
  window.addEventListener("wgl:downloads-reload", reload);
  events.downloads((j) => {
    jobs.set(j.id, j);
    draw();
  });
  await reload();
}

window.addEventListener("DOMContentLoaded", async () => {
  await applyTheme();
  try {
    const settings = await api.settingsGet();
    applyThemeSetting(settings.theme);
    applyLook(settings);
  } catch {
    /* outside Tauri */
  }
  wireChrome();
  onRouteChange(show);
  startRouter();
  wireBadge().catch(() => {});
  events.note((m) => toast(m));
});
