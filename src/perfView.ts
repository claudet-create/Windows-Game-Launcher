/** Pure helpers for the Performance page and the in-game overlay. */
import type { FgMode, PerfSnapshot } from "./api";
import { formatSpeed } from "./format";

/** What the overlay can show, in the order it shows them. */
export const OVERLAY_ITEMS: { key: string; label: string }[] = [
  { key: "names", label: "Component names (like RTX 4070)" },
  { key: "cpu_usage", label: "CPU usage" },
  { key: "cpu_speed", label: "CPU clock speed" },
  { key: "cpu_temp", label: "CPU temperature" },
  { key: "gpu_usage", label: "GPU usage" },
  { key: "gpu_temp", label: "GPU temperature" },
  { key: "vram", label: "VRAM in use" },
  { key: "ram", label: "Memory in use" },
  { key: "disk", label: "Disk activity" },
  { key: "net", label: "Network speed" },
  { key: "fg_fps", label: "Frame rate" },
  { key: "time", label: "Clock" },
];

/** "NVIDIA GeForce RTX 4070" → "RTX 4070", "AMD Ryzen 7 5700X 8-Core Processor" → "Ryzen 7 5700X". */
export function shortName(name: string): string {
  return name
    .replace(/\((R|TM)\)/gi, "")
    .replace(/^\d+th Gen /, "")
    .replace(/^(AMD|NVIDIA GeForce|NVIDIA|Intel) /, "")
    .replace(/ (\d+-Core Processor|CPU @.*|Graphics)$/, "")
    .trim();
}

/** "x2" → " (2×)", "off" → " (paused)". */
function modeText(mode: FgMode): string {
  const named: Partial<Record<FgMode, string>> = { off: "paused", fidelity: "fidelity", hitch: "hitch filler" };
  return ` (${named[mode] ?? `${mode.slice(1)}×`})`;
}

/** The overlay's lines for the chosen `items`: one per component, with its readings side by side. */
export function overlayLines(s: PerfSnapshot, items: string[], now: Date): [string, string][] {
  const gb = (b: number) => (b / 1024 ** 3).toFixed(1);
  const pct = (v: number | null) => (v !== null ? pctText(v) : null);
  const named = (label: string, name: string) => (items.includes("names") && shortName(name)) || label;
  const g = s.gpu;
  const lines: [label: string, readings: [key: string, text: string | null][]][] = [
    [named("CPU", s.cpu.name), [
      ["cpu_usage", pct(s.cpu.usage)],
      ["cpu_speed", s.cpu.mhz ? `${(s.cpu.mhz / 1000).toFixed(2)} GHz` : null],
      ["cpu_temp", tempText(s.cpu.temp_c)],
    ]],
    [named("GPU", g?.name ?? ""), g ? [
      ["gpu_usage", pct(g.usage)],
      ["gpu_temp", tempText(g.temp_c)],
      ["vram", g.vram_used !== null ? `${gb(g.vram_used)} / ${gb(g.vram_total)} GB` : null],
    ] : []],
    ["RAM", [["ram", `${gb(s.memory.used)} / ${gb(s.memory.total)} GB`]]],
    ["Disk", [["disk", pct(s.disk.active)]]],
    ["Net", [["net", s.net.down_bps !== null && s.net.up_bps !== null ? `↓ ${formatSpeed(s.net.down_bps)} ↑ ${formatSpeed(s.net.up_bps)}` : null]]],
    ["FPS", [["fg_fps", s.framegen ? (s.framegen.mode ? `${s.framegen.real} → ${s.framegen.shown}${modeText(s.framegen.mode)}` : String(s.framegen.real)) : null]]],
    ["Time", [["time", `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`]]],
  ];
  return lines
    .map(([label, readings]): [string, string] => [label, readings.filter(([k, v]) => v && items.includes(k)).map(([, v]) => v).join("  ")])
    .filter(([, text]) => text !== "");
}

export function pctText(v: number | null | undefined): string {
  return v === null || v === undefined ? "—" : `${Math.round(v)}%`;
}

export function tempText(c: number | null | undefined): string | null {
  return c === null || c === undefined ? null : `${Math.round(c)} °C`;
}

/** The last `limit` values, newest last. */
export function pushHistory(history: number[], value: number, limit: number): number[] {
  const next = [...history, value];
  return next.length > limit ? next.slice(next.length - limit) : next;
}

const n = (v: number) => String(+v.toFixed(1));

/**
 * An SVG area path for a graph `w`×`h` with room for `slots` values: newest at the right edge,
 * values scaled against `max` (clamped), closed along the bottom so it can be filled.
 */
export function sparkPath(values: number[], max: number, w: number, h: number, slots: number): string {
  if (values.length === 0) return "";
  const { first, points, x } = layout(values, max, w, h, slots);
  return `M${n(x(first))},${n(h)} ${points.map((p) => `L${p}`).join(" ")} L${n(x(slots - 1))},${n(h)} Z`;
}

/** The top edge of `sparkPath`'s area, as an open line. */
export function sparkLine(values: number[], max: number, w: number, h: number, slots: number): string {
  if (values.length === 0) return "";
  return layout(values, max, w, h, slots)
    .points.map((p, i) => `${i === 0 ? "M" : "L"}${p}`)
    .join(" ");
}

function layout(values: number[], max: number, w: number, h: number, slots: number) {
  const shown = values.slice(-slots);
  const first = slots - shown.length;
  const x = (i: number) => (slots <= 1 ? w : (w * i) / (slots - 1));
  const y = (v: number) => h - (Math.min(Math.max(v, 0), max) / (max || 1)) * h;
  return { first, x, points: shown.map((v, i) => `${n(x(first + i))},${n(y(v))}`) };
}
