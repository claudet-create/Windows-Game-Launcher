import { describe, expect, it } from "vitest";
import { sameName } from "./localNames";

describe("sameName", () => {
  it("ignores case, spaces, marks and accents", () => {
    expect(sameName("Hollow Knight®", "hollow_knight")).toBe(true);
    expect(sameName("Pokémon", "Pokemon")).toBe(true);
    expect(sameName("Portal", "Portal 2")).toBe(false);
    expect(sameName("", "!!")).toBe(false);
  });
});
