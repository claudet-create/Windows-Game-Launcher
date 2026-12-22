import { describe, expect, it } from "vitest";
import { glide } from "./smoothScroll";

describe("glide", () => {
  const run = (from: number, to: number, frameMs: number, totalMs: number) => {
    const seen = [from];
    for (let t = 0; t < totalMs; t += frameMs) seen.push(glide(seen[seen.length - 1], to, frameMs));
    return seen;
  };

  it("moves towards the target without passing it, and arrives", () => {
    const seen = run(0, 300, 7, 600);
    expect(seen.every((v, i) => i === 0 || (v >= seen[i - 1] && v <= 300))).toBe(true);
    expect(seen[seen.length - 1]).toBe(300);
  });

  it("feels the same on a 60 Hz and a 144 Hz screen", () => {
    const at = (ms: number) => run(0, 300, ms, 96).slice(-1)[0];
    expect(Math.abs(at(16) - at(8))).toBeLessThan(5);
  });

  it("never goes backwards when a frame is stamped before the wheel turned", () => {
    expect(glide(0, 300, -7)).toBe(0);
    expect(glide(500, 200, -7)).toBe(500);
  });
});
