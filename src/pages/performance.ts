import { api, events, unlistenAll, type Corner, type PerfSnapshot, type Settings } from "../api";
import { dropdown } from "./dropdown";
import { formatBytes, formatSpeed } from "../format";
import { OVERLAY_ITEMS, pctText, pushHistory, sparkLine, sparkPath, tempText } from "../perfView";
import { card, errText, h, icon, ICONS, saveSettings, swap, toggleSwitch, type PageRender } from "./page";

const SLOTS = 60; // one minute of history at one reading a second
const W = 300;
const H = 64;
const SVG = "http://www.w3.org/2000/svg";

/** One Task Manager-style card: title, big number, a minute of history, detail lines. */
function perfCard(glyph: string, title: string) {
  const sub = h("span", { class: "perf-sub" }, "");
  const big = h("div", { class: "perf-big" }, "—");
  const details = h("div", { class: "perf-details" });
  const svg = document.createElementNS(SVG, "svg");
  svg.setAttribute("class", "spark");
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  svg.setAttribute("preserveAspectRatio", "none");
  const fill = document.createElementNS(SVG, "path");
  fill.setAttribute("class", "spark-fill");
  const line = document.createElementNS(SVG, "path");
  line.setAttribute("class", "spark-line");
  svg.append(fill, line);
  const el = h(
    "div",
    { class: "perf-card" },
    h("div", { class: "perf-head" }, h("i", { class: "icon" }, glyph), h("span", { class: "perf-title" }, title), sub),
    big,
    svg,
    details,
  );
  let history: number[] = [];
  return {
    el,
    /** `graph` is the value plotted (0–`max`); rows are [label, value] detail lines. */
    set(bigText: string, subText: string, graph: number | null, max: number, rows: [string, string][]) {
      big.textContent = bigText;
      sub.textContent = subText;
      if (graph !== null) history = pushHistory(history, graph, SLOTS);
      fill.setAttribute("d", sparkPath(history, max, W, H, SLOTS));
      line.setAttribute("d", sparkLine(history, max, W, H, SLOTS));
      details.replaceChildren(...rows.map(([k, v]) => h("div", { class: "perf-row" }, h("span", {}, k), h("span", {}, v))));
    },
  };
}

const GB = 1024 ** 3;
const gb = (b: number) => `${(b / GB).toFixed(1)} GB`;

export const renderPerformance: PageRender = (el) => {
  const cpu = perfCard("\uE950", "CPU");
  const mem = perfCard("\uE9F5", "Memory");
  const gpu = perfCard("\uE7F4", "GPU");
  const disk = perfCard("\uEDA2", "Disk");
  const net = perfCard("\uE968", "Network");
  // Network has no fixed top, so its graph scales to the busiest second shown.
  let netPeak = 1024 * 1024;
  const overlaySection = h("div", { class: "cards perf-overlay" });
  const grid = h("div", { class: "perf-grid" });
  el.append(h("h1", {}, "Performance"), grid, overlaySection);
  swap(grid, cpu.el, gpu.el, mem.el, disk.el, net.el);

  /** "In-game overlay": on/off, then a switch per reading. Saved straight away. */
  async function drawOverlaySettings(): Promise<void> {
    let settings: Settings;
    try {
      settings = await api.settingsGet();
    } catch (e) {
      overlaySection.replaceChildren(h("p", { class: "empty" }, errText(e)));
      return;
    }
    const save = (change: Partial<Settings["overlay"]>) => saveSettings((s) => Object.assign(s.overlay, change));
    const items = new Set(settings.overlay.items);
    swap(
      overlaySection,
      h("div", { class: "section-title" }, "In-game overlay"),
      card({
        icon: icon(ICONS.speed, "icon card-icon"),
        primary: "Show performance in games",
        secondary:
          "A small panel while a game is running. Clicks go straight through it. You can turn it on and off during a game. It stays on top of fullscreen games too, except the few that take over the screen completely; use borderless in those.",
        right: [toggleSwitch(settings.overlay.enabled, (on) => save({ enabled: on }), "Show performance in games")],
      }),
      card({
        primary: "Shortcut",
        secondary: "Ctrl + Alt + P shows or hides it from inside a game",
        right: [toggleSwitch(settings.overlay.shortcut, (on) => save({ shortcut: on }), "Shortcut")],
        extraClass: "compact",
      }),
      card({
        primary: "Position",
        right: [
          dropdown([["top-left", "Top left"], ["top-right", "Top right"], ["bottom-left", "Bottom left"], ["bottom-right", "Bottom right"]], settings.overlay.corner, (v) => save({ corner: v as Corner }), "Position"),
        ],
        extraClass: "compact",
      }),
      h("div", { class: "section-title subtle" }, "What it shows"),
      ...OVERLAY_ITEMS.map((item) =>
        card({
          primary: item.label,
          right: [
            toggleSwitch(items.has(item.key), (on) => {
              if (on) items.add(item.key);
              else items.delete(item.key);
              save({ items: OVERLAY_ITEMS.map((i) => i.key).filter((k) => items.has(k)) });
            }, item.label),
          ],
          extraClass: "compact",
        }),
      ),
    );
  }
  drawOverlaySettings();

  function draw(s: PerfSnapshot): void {
    cpu.set(pctText(s.cpu.usage), s.cpu.name, s.cpu.usage, 100, [
      ["Speed", s.cpu.mhz ? `${(s.cpu.mhz / 1000).toFixed(2)} GHz` : "—"],
      ["Threads", String(s.cpu.threads)],
      ["Temperature", tempText(s.cpu.temp_c) ?? "Not reported by this PC"],
    ]);

    const memPct = s.memory.total ? (s.memory.used / s.memory.total) * 100 : null;
    mem.set(`${gb(s.memory.used)} of ${gb(s.memory.total)}`, `${pctText(memPct)} in use`, memPct, 100, [
      ["In use", formatBytes(s.memory.used)],
      ["Available", formatBytes(Math.max(0, s.memory.total - s.memory.used))],
    ]);

    if (s.gpu) {
      const g = s.gpu;
      gpu.set(pctText(g.usage), g.name, g.usage, 100, [
        ["Temperature", tempText(g.temp_c) ?? "Not reported"],
        ["VRAM", g.vram_used !== null ? `${gb(g.vram_used)} of ${gb(g.vram_total)}` : `${gb(g.vram_total)}`],
        ...(g.fan_rpm ? ([["Fan", `${g.fan_rpm} RPM`]] as [string, string][]) : []),
      ]);
    } else {
      gpu.set("—", "No graphics card found", null, 100, []);
    }

    disk.set(pctText(s.disk.active), "Active time", s.disk.active, 100, [
      ["Read", s.disk.read_bps !== null ? formatSpeed(s.disk.read_bps) : "—"],
      ["Write", s.disk.write_bps !== null ? formatSpeed(s.disk.write_bps) : "—"],
    ]);

    const down = s.net.down_bps ?? 0;
    netPeak = Math.max(netPeak * 0.98, down, 1024 * 1024);
    net.set(s.net.down_bps !== null ? formatSpeed(down) : "—", "Download", down, netPeak, [
      ["Download", s.net.down_bps !== null ? formatSpeed(s.net.down_bps) : "—"],
      ["Upload", s.net.up_bps !== null ? formatSpeed(s.net.up_bps) : "—"],
    ]);
  }

  const unlisten = unlistenAll([events.settings(() => drawOverlaySettings())]); // the shortcut was used

  let stopped = false;
  async function tick(): Promise<void> {
    try {
      draw(await api.perfSnapshot());
    } catch {
      /* keep the last reading on screen */
    }
    if (!stopped) timer = window.setTimeout(tick, 1000);
  }
  let timer = window.setTimeout(tick, 0);
  return () => {
    stopped = true;
    unlisten();
    window.clearTimeout(timer);
  };
};
