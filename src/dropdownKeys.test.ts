import { describe, expect, it } from "vitest";
import { moveIndex } from "./dropdownKeys";

describe("moveIndex", () => {
  it("arrows move one step and stop at the ends", () => {
    expect(moveIndex(0, "ArrowDown", 4)).toBe(1);
    expect(moveIndex(3, "ArrowDown", 4)).toBe(3);
    expect(moveIndex(2, "ArrowUp", 4)).toBe(1);
    expect(moveIndex(0, "ArrowUp", 4)).toBe(0);
  });
  it("Home and End jump to the ends", () => {
    expect(moveIndex(2, "Home", 4)).toBe(0);
    expect(moveIndex(1, "End", 4)).toBe(3);
  });
  it("other keys leave it alone", () => {
    expect(moveIndex(2, "a", 4)).toBe(2);
  });
  it("nothing highlighted yet starts at the top or bottom", () => {
    expect(moveIndex(-1, "ArrowDown", 4)).toBe(0);
    expect(moveIndex(-1, "ArrowUp", 4)).toBe(3);
  });
});
