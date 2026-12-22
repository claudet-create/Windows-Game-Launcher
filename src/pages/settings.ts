import { version } from "../../package.json";
import { open } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api, type CoverSize, type Settings, type Theme } from "../api";
import { button, card, errText, h, icon, ICONS, saveSettings, swap, toast, toggleSwitch, type PageRender } from "./page";
import { dropdown } from "./dropdown";
import { setSmoothScroll } from "../smoothScroll";

/** Every theme, and whether it builds on Windows' light or dark look. The colours are in tokens.css. */
export const THEMES: [theme: Theme, name: string, base: "light" | "dark" | null][] = [
  ["system", "Use system setting", null],
  ["light", "Light", "light"],
  ["dark", "Dark", "dark"],
  ["black", "Black", "dark"],
  ["slate", "Slate", "dark"],
  ["forest", "Forest", "dark"],
  ["plum", "Plum", "dark"],
  ["mist", "Mist", "light"],
  ["sand", "Sand", "light"],
  ["blossom", "Blossom", "light"],
];

export function applyTheme(theme: Theme): void {
  const root = document.documentElement;
  const base = THEMES.find(([t]) => t === theme)?.[2] ?? null;
  root.classList.toggle("light", base === "light");
  root.classList.toggle("dark", base === "dark");
  root.dataset.theme = theme;
  // The Mica backdrop follows the window's theme, so a forced light/dark page needs a matching window.
  try {
    getCurrentWindow()
      .setTheme(base)
      .catch(() => {});
  } catch {
    /* outside Tauri */
  }
}

/** Whether things move, and how big covers are. */
export function applyLook(s: Settings): void {
  setSmoothScroll(s.smooth_scrolling);
  document.documentElement.classList.toggle("still", !s.animations);
  document.documentElement.dataset.covers = s.cover_size;
}

type Switches = "notifications" | "smooth_scrolling" | "animations" | "notice_games" | "minimize_on_play" | "hold_downloads";

export const renderSettings: PageRender = (el) => {
  const list = h("div", { class: "cards" });
  el.append(h("h1", {}, "Settings"), list);

  // Changes are saved without drawing the page again, which would cut the switches' animation short.
  function draw(s: Settings): void {
    const section = (name: string) => h("div", { class: "section-title" }, name);
    const row = (glyph: string, primary: string, secondary: string | Node, ...right: Node[]) => card({ icon: icon(glyph, "icon card-icon"), primary, secondary, right });
    const change = (edit: (s: Settings) => void) => {
      edit(s);
      applyLook(s);
      void saveSettings(edit);
    };
    const onOff = (glyph: string, key: Switches, primary: string, secondary: string) => row(glyph, primary, secondary, toggleSwitch(s[key], (on) => change((s) => (s[key] = on)), primary));

    const folder = h("span", { class: "path" }, s.install_root);
    const limit = h("input", { type: "number", min: "0", step: "100", placeholder: "Unlimited", "aria-label": "Speed limit in KB/s" }) as HTMLInputElement;
    limit.value = s.bandwidth_limit_kbps ? String(s.bandwidth_limit_kbps) : "";
    limit.addEventListener("change", () => {
      const v = Math.max(0, Math.floor(Number(limit.value) || 0));
      limit.value = v > 0 ? String(v) : "";
      change((s) => (s.bandwidth_limit_kbps = v > 0 ? v : null));
    });

    swap(
      list,
      section("Games"),
      onOff(ICONS.game, "notice_games", "Notice games started without WGL", "Installed games show as running however you started them, so the performance panel and Frame Modifications work in them too"),
      onOff(ICONS.play, "minimize_on_play", "Minimise WGL when a game starts", "Only for games you start from WGL"),
      section("Downloads"),
      row(
        ICONS.folder,
        "Default install folder",
        folder,
        button("Browse", async () => {
          const picked = await open({ directory: true, multiple: false, defaultPath: s.install_root, title: "Default install folder" });
          if (typeof picked !== "string") return;
          folder.textContent = picked;
          change((s) => (s.install_root = picked));
        }),
      ),
      row(ICONS.download, "Downloads at once", "How many games download at the same time", dropdown([["1", "1"], ["2", "2"], ["3", "3"]], String(s.max_concurrent), (v) => change((s) => (s.max_concurrent = Number(v))), "Downloads at once")),
      row(ICONS.speed, "Download speed limit", "In KB/s. Leave empty for no limit.", limit),
      onOff(ICONS.pause, "hold_downloads", "Wait while I'm playing", "Downloads stop when a game starts and carry on when you close it"),
      onOff(ICONS.bell, "notifications", "Notifications", "Tell me when downloads start, finish or run into trouble"),
      section("Appearance"),
      row(
        ICONS.theme,
        "Theme",
        "The first three use your Windows accent colour. The others have their own.",
        dropdown(THEMES.map(([theme, name]): [string, string] => [theme, name]), s.theme, (v) => {
          applyTheme(v as Theme);
          change((s) => (s.theme = v as Theme));
        }, "Theme"),
      ),
      row(ICONS.grid, "Cover size", "How big games are in the Library", dropdown([["small", "Small"], ["medium", "Medium"], ["large", "Large"]], s.cover_size, (v) => change((s) => (s.cover_size = v as CoverSize)), "Cover size")),
      onOff(ICONS.sync, "animations", "Animations", "Pages, cards, buttons and messages move and fade"),
      onOff(ICONS.list, "smooth_scrolling", "Smooth scrolling", "The mouse wheel glides through pages instead of jumping"),
      section("Storage"),
      row(ICONS.delete, "Clear art cache", "Deletes saved game artwork. It downloads again when needed.", button("Clear", () => api.artClearCache().then(() => toast("Art cache cleared")).catch((e) => toast(errText(e), true)))),
      section("About"),
      row(
        ICONS.info,
        `WGL (Windows Game Launcher) ${version}`,
        "Free software under the GNU GPL v3 or later. Epic Games support is based on Legendary and Amazon support on nile (both GPL-3.0). Upscaling uses AMD FSR 1 (MIT). Not affiliated with Epic Games, GOG, Valve, itch.io, Amazon or AMD.",
      ),
    );
  }

  api.settingsGet().then(draw, (e) => list.replaceChildren(h("p", { class: "empty" }, errText(e))));
};
