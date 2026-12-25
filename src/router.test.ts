import { describe, expect, it } from "vitest";
import { parseHash, toHash } from "./router";

describe("parseHash", () => {
  it("parses a game sub-page with its key", () => {
    expect(parseHash("#/game/epic:abc")).toEqual({ page: "game", param: "epic:abc" });
  });

  it("defaults to the library for an empty hash", () => {
    expect(parseHash("")).toEqual({ page: "library" });
  });

  it("falls back to the library for an unknown page", () => {
    expect(parseHash("#/nope")).toEqual({ page: "library" });
  });

  it("round-trips a top-level page", () => {
    expect(toHash(parseHash("#/downloads"))).toBe("#/downloads");
  });

  it("knows the performance page", () => {
    expect(parseHash("#/performance")).toEqual({ page: "performance" });
  });

  it("opens the library in place of the frame generation page", () => {
    expect(parseHash("#/framegen")).toEqual({ page: "library" });
  });

  it("round-trips a game key containing a colon", () => {
    expect(toHash(parseHash("#/game/epic:abc"))).toBe("#/game/epic:abc");
  });
});
