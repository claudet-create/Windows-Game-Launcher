import { describe, expect, it } from "vitest";
import { NavHistory } from "./navHistory";

const lib = { page: "library" } as const;
const game = { page: "game", param: "gog:1" } as const;
const set = { page: "settings" } as const;

describe("NavHistory", () => {
  it("goes back and forward through the pages visited", () => {
    const h = new NavHistory();
    [lib, game, set].forEach((r) => h.visit(r));
    expect([h.canGoBack, h.canGoForward]).toEqual([true, false]);
    expect(h.back()).toEqual(game);
    expect(h.back()).toEqual(lib);
    expect(h.back()).toBeUndefined();
    expect([h.canGoBack, h.canGoForward]).toEqual([false, true]);
    expect(h.forward()).toEqual(game);
    expect(h.forward()).toEqual(set);
    expect(h.forward()).toBeUndefined();
  });

  it("showing the page it just moved to doesn't count as a new visit", () => {
    const h = new NavHistory();
    [lib, game].forEach((r) => h.visit(r));
    h.visit(h.back()!);
    expect(h.canGoForward).toBe(true);
  });

  it("opening another page after going back drops the pages ahead", () => {
    const h = new NavHistory();
    [lib, game].forEach((r) => h.visit(r));
    h.back();
    h.visit(set);
    expect(h.canGoForward).toBe(false);
    expect(h.back()).toEqual(lib);
  });
});
