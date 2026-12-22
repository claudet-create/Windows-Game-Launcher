import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clickRouter } from "./clicks";

describe("clickRouter", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("a single click runs the single action after the delay", () => {
    const single = vi.fn();
    const double = vi.fn();
    const r = clickRouter(single, double, 220);
    r.click();
    expect(single).not.toHaveBeenCalled();
    vi.advanceTimersByTime(220);
    expect(single).toHaveBeenCalledTimes(1);
    expect(double).not.toHaveBeenCalled();
  });

  it("a double click runs only the double action", () => {
    const single = vi.fn();
    const double = vi.fn();
    const r = clickRouter(single, double, 220);
    r.click();
    vi.advanceTimersByTime(100);
    r.click();
    r.dblclick();
    vi.advanceTimersByTime(500);
    expect(double).toHaveBeenCalledTimes(1);
    expect(single).not.toHaveBeenCalled();
  });

  it("two separate clicks run the single action twice", () => {
    const single = vi.fn();
    const r = clickRouter(single, vi.fn(), 220);
    r.click();
    vi.advanceTimersByTime(300);
    r.click();
    vi.advanceTimersByTime(300);
    expect(single).toHaveBeenCalledTimes(2);
  });
});
