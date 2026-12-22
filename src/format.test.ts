import { describe, expect, it } from "vitest";
import { formatBytes, formatEta, formatSpeed } from "./format";

describe("formatBytes", () => {
  it("shows GB with one decimal", () => {
    expect(formatBytes(16320875725)).toBe("15.2 GB");
  });
  it("shows small sizes in bytes with no decimal", () => {
    expect(formatBytes(512)).toBe("512 B");
  });
  it("shows MB and KB with no decimal", () => {
    expect(formatBytes(5 * 1024 * 1024 + 300000)).toBe("5 MB");
    expect(formatBytes(2048)).toBe("2 KB");
  });
  it("shows zero as 0 B", () => {
    expect(formatBytes(0)).toBe("0 B");
  });
});

describe("formatSpeed", () => {
  it("shows MB/s with one decimal", () => {
    expect(formatSpeed(13002342)).toBe("12.4 MB/s");
  });
  it("shows KB/s for slow downloads", () => {
    expect(formatSpeed(51200)).toBe("50.0 KB/s");
  });
});

describe("formatEta", () => {
  it("shows hours and minutes", () => {
    expect(formatEta(3840)).toBe("1 h 4 min");
  });
  it("shows minutes", () => {
    expect(formatEta(180)).toBe("3 min");
  });
  it("shows less than a minute", () => {
    expect(formatEta(30)).toBe("Less than a minute");
  });
  it("shows nothing for unknown", () => {
    expect(formatEta(null)).toBe("");
  });
});
