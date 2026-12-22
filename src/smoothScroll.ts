/** Smooth mouse-wheel scrolling, done here because Windows' own follows its "animation effects" switch. */

/** Where the page is after `ms` more of gliding towards `target`. The first frame can be stamped before the
 * wheel event that caused it; going back in time would jerk the page, and stop it dead at the top. */
export function glide(from: number, target: number, ms: number): number {
  const next = target + (from - target) * Math.exp(-Math.max(ms, 0) / 55);
  return Math.abs(next - target) < 0.5 ? target : next;
}

let on = false;
let moving = 0;

export function setSmoothScroll(value: boolean): void {
  on = value;
}

/** Stops gliding (another page is being shown). */
export function stopScroll(): void {
  cancelAnimationFrame(moving);
  moving = 0;
}

export function wireSmoothScroll(el: HTMLElement): void {
  let target = 0;
  let at = 0;
  let last = 0;
  const step = (now: number) => {
    // Something else scrolled (the scroll bar, a key): leave it to that.
    if (Math.abs(el.scrollTop - at) > 2) return void (moving = 0);
    target = Math.min(target, el.scrollHeight - el.clientHeight);
    at = glide(at, target, now - last);
    last = now;
    el.scrollTop = at;
    moving = at === target ? 0 : requestAnimationFrame(step);
  };
  el.addEventListener(
    "wheel",
    (e) => {
      // Drop-down lists scroll themselves; Ctrl + wheel isn't scrolling.
      if (!on || e.ctrlKey || (e.target as Element).closest(".flyout")) return;
      e.preventDefault();
      if (!moving) {
        at = target = el.scrollTop;
        last = performance.now();
        moving = requestAnimationFrame(step);
      }
      const px = e.deltaMode === WheelEvent.DOM_DELTA_LINE ? e.deltaY * 40 : e.deltaY;
      target = Math.max(0, Math.min(target + px, el.scrollHeight - el.clientHeight));
    },
    { passive: false },
  );
}
