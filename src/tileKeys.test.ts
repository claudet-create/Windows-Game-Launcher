import { describe, expect, it } from "vitest";
import { opensTile } from "./tileKeys";

describe("opensTile", () => {
  const tile = {};
  const playButton = {};
  it("Enter on the card itself opens the game page", () => {
    expect(opensTile("Enter", tile, tile)).toBe(true);
  });
  it("Enter on the Play button inside the card does not", () => {
    expect(opensTile("Enter", playButton, tile)).toBe(false);
  });
  it("other keys do nothing", () => {
    expect(opensTile(" ", tile, tile)).toBe(false);
  });
});
