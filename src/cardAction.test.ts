import { describe, expect, it } from "vitest";
import type { JobView, LibraryEntry } from "./api";
import { cardAction } from "./cardAction";

function entry(installed: boolean, thirdParty: string | null = null): LibraryEntry {
  return {
    game: { key: { store: "epic", id: "g" }, title: "G", art_url: null, install_size: null, third_party_launcher: thirdParty, prerequisites: [] },
    installed: installed ? { path: "C:\\G", build: "1", size: 1, account_id: null } : null,
    needs_steam: null,
    setup_script: false,
    owners: [],
  };
}

function job(state: JobView["state"]): JobView {
  return { id: 1, game: { store: "epic", id: "g" }, title: "G", state, bytes_done: 0, bytes_total: 0, speed_bps: 0, eta_secs: null, error: null, kind: "install", dir: "" };
}

describe("cardAction", () => {
  it("a Steam game that can't start without Steam says so instead of playing, a doubtful one plays", () => {
    const need = (needs_steam: LibraryEntry["needs_steam"]) => cardAction({ ...entry(true), needs_steam }, false, undefined, false);
    expect(need("yes")).toBe("blocked");
    expect([need("probably"), need("maybe"), need(null)]).toEqual(["play", "play", "play"]);
  });

  it("running wins over everything", () => {
    expect(cardAction(entry(true), true, job("active"))).toBe("stop");
  });
  it("an unfinished download shows as queued", () => {
    expect(cardAction(entry(false), false, job("queued"))).toBe("queued");
    expect(cardAction(entry(true), false, job("paused"))).toBe("queued");
  });
  it("a finished download doesn't count", () => {
    expect(cardAction(entry(true), false, job("done"))).toBe("play");
  });
  it("a failed download doesn't hide Play or Install", () => {
    expect(cardAction(entry(true), false, job("failed"))).toBe("play");
    expect(cardAction(entry(false), false, job("failed"))).toBe("install");
  });
  it("a game that's starting shows as starting", () => {
    expect(cardAction(entry(true), false, undefined, true)).toBe("starting");
    expect(cardAction(entry(true), true, undefined, true)).toBe("stop");
  });
  it("not installed means install", () => {
    expect(cardAction(entry(false), false, undefined)).toBe("install");
  });
  it("games needing another launcher can't be played", () => {
    expect(cardAction(entry(true, "EA app"), false, undefined)).toBe("blocked");
  });
  it("installed games can be played", () => {
    expect(cardAction(entry(true), false, undefined)).toBe("play");
  });
});
