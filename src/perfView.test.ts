import { describe, expect, it } from "vitest";
import type { FgMode, PerfSnapshot } from "./api";
import { OVERLAY_ITEMS, overlayLines, pctText, pushHistory, shortName, sparkLine, sparkPath, tempText } from "./perfView";

const GB = 1024 ** 3;
const snap: PerfSnapshot = {
  cpu: { name: "Ryzen", threads: 16, usage: 37.2, mhz: 4200, temp_c: null },
  memory: { used: 20.7 * GB, total: 64 * GB },
  gpu: { name: "RTX", usage: 91.6, temp_c: 70.6, vram_used: 7.1 * GB, vram_total: 12 * GB, fan_rpm: null },
  disk: { active: 12, read_bps: 0, write_bps: 0 },
  net: { down_bps: 1.5 * 1024 * 1024, up_bps: 40 * 1024 },
  framegen: null,
};

describe("overlayLines", () => {
  const at = new Date(2026, 11, 20, 21, 5);
  const everything = OVERLAY_ITEMS.map((i) => i.key);

  it("puts each component's readings on one line, in a fixed order", () => {
    expect(overlayLines(snap, ["vram", "ram", "gpu_temp", "gpu_usage", "cpu_usage"], at)).toEqual([
      ["CPU", "37%"],
      ["GPU", "92%  71 °C  7.1 / 12.0 GB"],
      ["RAM", "20.7 / 64.0 GB"],
    ]);
  });

  it("shows everything, with the components' own names", () => {
    const s = { ...snap, cpu: { ...snap.cpu, name: "AMD Ryzen 7 5700X 8-Core Processor", temp_c: 60 }, gpu: { ...snap.gpu!, name: "NVIDIA GeForce RTX 4070" }, framegen: { real: 60, shown: 120, mode: "x2" as const } };
    expect(overlayLines(s, everything, at)).toEqual([
      ["Ryzen 7 5700X", "37%  4.20 GHz  60 °C"],
      ["RTX 4070", "92%  71 °C  7.1 / 12.0 GB"],
      ["RAM", "20.7 / 64.0 GB"],
      ["Disk", "12%"],
      ["Net", "↓ 1.5 MB/s ↑ 40.0 KB/s"],
      ["FPS", "60 → 120 (2×)"],
      ["Time", "21:05"],
    ]);
  });

  it("says when frame generation is paused, and only the game's own frame rate when it is off", () => {
    const fps = (mode: FgMode | null) => overlayLines({ ...snap, framegen: { real: 80, shown: 80, mode } }, ["fg_fps"], at);
    expect(fps("off")).toEqual([["FPS", "80 → 80 (paused)"]]);
    expect(fps(null)).toEqual([["FPS", "80"]]);
    expect(fps("x1.5")).toEqual([["FPS", "80 → 80 (1.5×)"]]);
  });

  it("leaves out what this PC doesn't report, and lines with nothing left", () => {
    expect(overlayLines(snap, ["cpu_temp", "fg_fps"], at)).toEqual([]);
    expect(overlayLines({ ...snap, gpu: null }, ["gpu_usage", "vram", "names"], at)).toEqual([]);
  });
});

describe("shortName", () => {
  it("drops the maker and the small print", () => {
    expect(shortName("Intel(R) Core(TM) i7-12700K CPU @ 3.60GHz")).toBe("Core i7-12700K");
    expect(shortName("12th Gen Intel(R) Core(TM) i5-12400F")).toBe("Core i5-12400F");
    expect(shortName("AMD Radeon RX 7800 XT")).toBe("Radeon RX 7800 XT");
    expect(shortName("Intel(R) Arc(TM) A770 Graphics")).toBe("Arc A770");
  });
});

describe("sparkLine", () => {
  it("is the top edge of the area: the same points, open", () => {
    expect(sparkLine([0, 50, 100], 100, 100, 50, 3)).toBe("M0,50 L50,25 L100,0");
    expect(sparkLine([], 100, 100, 50, 3)).toBe("");
  });
});

describe("perf text", () => {
  it("percent rounds, and a missing reading is a dash", () => {
    expect(pctText(37.4)).toBe("37%");
    expect(pctText(99.6)).toBe("100%");
    expect(pctText(null)).toBe("—");
  });

  it("temperature rounds to whole degrees", () => {
    expect(tempText(54.6)).toBe("55 °C");
    expect(tempText(null)).toBeNull();
  });
});

describe("history", () => {
  it("keeps the newest values up to the limit", () => {
    let h: number[] = [];
    for (let i = 0; i < 5; i++) h = pushHistory(h, i, 3);
    expect(h).toEqual([2, 3, 4]);
  });
});

describe("sparkPath", () => {
  it("draws newest on the right, scaled to the box, as a closed area", () => {
    // 3 points across a 100x50 box, max 100: x = 0, 50, 100; y = 50 - v/2
    expect(sparkPath([0, 50, 100], 100, 100, 50, 3)).toBe("M0,50 L0,50 L50,25 L100,0 L100,50 Z");
  });

  it("with fewer values than slots it starts part way across", () => {
    expect(sparkPath([100], 100, 100, 50, 3)).toBe("M100,50 L100,0 L100,50 Z");
  });

  it("clamps values above the max and is empty with no values", () => {
    expect(sparkPath([200], 100, 100, 50, 2)).toBe("M100,50 L100,0 L100,50 Z");
    expect(sparkPath([], 100, 100, 50, 3)).toBe("");
  });
});
