import { expect, it } from "vitest";
import { upscales } from "./framegenView";

it("a game's own upscaling choice wins over the tab's", () => {
  expect([upscales("default", true), upscales("default", false), upscales("on", false), upscales("off", true)]).toEqual([true, false, true, false]);
});
