import type { Route } from "../router";
import { artSrc, changeSettings, type Settings } from "../api";

/** A page renders into `el`. It may return a cleanup function, called on navigation away. */
export type PageRender = (el: HTMLElement, route: Route) => void | (() => void);

export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs: Record<string, string> = {},
  ...children: (Node | string | null | undefined | false)[]
): HTMLElementTagNameMap[K] {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") el.className = v;
    else el.setAttribute(k, v);
  }
  for (const c of children) {
    if (c === null || c === undefined || c === false) continue;
    el.append(typeof c === "string" ? document.createTextNode(c) : c);
  }
  return el;
}

const still = () => document.documentElement.classList.contains("still"); // Settings → Animations off

/** Animates `el` once, unless animations are off. Pages are drawn again often; unlike a CSS animation this never plays again by itself. */
export function animate(el: HTMLElement, frames: Keyframe[], ms = 250, delay = 0): Animation | null {
  return still() ? null : el.animate(frames, { duration: ms, delay, easing: "cubic-bezier(0.1, 0.9, 0.2, 1)", fill: "backwards" });
}

export const FADE: Keyframe[] = [{ opacity: 0 }, {}];
export const RISE: Keyframe[] = [{ opacity: 0, translate: "0 16px" }, {}];
export const POP: Keyframe[] = [{ opacity: 0, scale: 0.6 }, {}];

/** Fades something out, then removes it. Clicks and keys pass it by meanwhile. */
export function leave(el: HTMLElement, frames: Keyframe[] = [{}, { opacity: 0 }]): void {
  el.inert = true;
  if (still()) return el.remove();
  void el.animate(frames, { duration: 130, easing: "ease-in", fill: "forwards" }).finished.finally(() => el.remove());
}

const rising = new WeakMap<Element, Animation>();

/** Puts `nodes` in `parent` in place of what it shows. New ones rise in one after the other, and those that were
 * there glide to their new place. A row is known by its `data-key`, or else by its title. */
export function swap(parent: HTMLElement, ...nodes: HTMLElement[]): void {
  if (nodes.length === parent.children.length && nodes.every((n, i) => n === parent.children[i])) return;
  if (still()) return parent.replaceChildren(...nodes);
  const rows = () =>
    ([...parent.children] as HTMLElement[])
      .flatMap((c) => (c.matches(".store-section") ? [...c.querySelectorAll<HTMLElement>(".section-title, .card, .tile")].map((el) => ({ el, of: c.dataset.key })) : [{ el: c, of: "" }]))
      .map(({ el, of }) => ({ el, key: `${of} ${el.dataset.key ?? (el.querySelector(".primary") ?? el).textContent}`, at: el.getBoundingClientRect() }))
      .filter(({ at }) => at.top < window.innerHeight && at.bottom > 0); // nothing flies in from off the screen
  const before = new Map(rows().map((r) => [r.key, r]));
  parent.replaceChildren(...nodes);
  let fresh = 0;
  for (const { el, key, at } of rows()) {
    const was = before.get(key);
    const rise = was && rising.get(was.el);
    if (was && rise?.playState !== "running") {
      const [x, y] = [was.at.left - at.left, was.at.top - at.top];
      if (Math.abs(x) + Math.abs(y) > 1) animate(el, [{ translate: `${x}px ${y}px` }, {}], 300);
    } else if (was?.el !== el) {
      // Drawn again while it was rising: the new one carries on from there.
      const a = animate(el, RISE, 300, rise ? Number(rise.effect!.getTiming().delay) : 30 * Math.min(fresh++, 12))!;
      if (rise) a.currentTime = rise.currentTime;
      rising.set(el, a);
    }
  }
}

export function icon(codepoint: string, cls = "icon"): HTMLElement {
  const i = h("i", { class: cls });
  i.textContent = codepoint;
  return i;
}

export const ICONS = {
  chevron: "\uE76C",
  download: "\uE896",
  pause: "\uE769",
  play: "\uE768",
  cancel: "\uE711",
  refresh: "\uE72C",
  folder: "\uE8B7",
  error: "\uE783",
  info: "\uE946",
  game: "\uE7FC",
  person: "\uE77B",
  shield: "\uE83D",
  delete: "\uE74D",
  sync: "\uE895",
  grid: "\uF0E2",
  list: "\uE8FD",
  speed: "\uEC4A",
  theme: "\uE790",
  stack: "\uF156",
  stop: "\uE71A",
  bell: "\uEA8F",
  bolt: "\uE945",
  screen: "\uE7F4",
  expand: "\uE740",
  tune: "\uE9E9",
};

/** A card row like the ones in Windows Settings. */
export function card(opts: {
  icon?: HTMLElement;
  primary: string | Node;
  secondary?: string | Node | null;
  right?: (Node | null | false)[];
  onClick?: () => void;
  extraClass?: string;
}): HTMLElement {
  const c = h(
    "div",
    { class: `card${opts.onClick ? " clickable" : ""}${opts.extraClass ? " " + opts.extraClass : ""}` },
    opts.icon ?? null,
    h("div", { class: "text" }, h("div", { class: "primary" }, opts.primary), opts.secondary ? h("div", { class: "secondary" }, opts.secondary) : null),
    ...(opts.right ?? []),
  );
  if (opts.onClick) {
    c.addEventListener("click", (e) => {
      if ((e.target as HTMLElement).closest("button, select, input")) return;
      opts.onClick!();
    });
  }
  return c;
}

export function button(label: string | Node, onClick: () => void, cls = "btn"): HTMLButtonElement {
  const b = h("button", { class: cls }, label);
  b.addEventListener("click", (e) => {
    e.stopPropagation();
    onClick();
  });
  return b;
}

/**
 * A button that acts on double-click (games start and stop this way, so a stray click never
 * launches anything). Keyboard users press Enter or Space once, since keys have no double-press.
 */
export function dblButton(label: string | Node, onDouble: () => void, cls: string, title: string): HTMLButtonElement {
  const b = h("button", { class: cls, title, "aria-label": title }, label);
  b.addEventListener("click", (e) => e.stopPropagation());
  b.addEventListener("dblclick", (e) => {
    e.stopPropagation();
    onDouble();
  });
  b.addEventListener("keydown", (e) => {
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      e.stopPropagation();
      onDouble();
    }
  });
  return b;
}

/** Windows 11 toggle switch with "On"/"Off" beside it. */
export function toggleSwitch(on: boolean, onChange: (on: boolean) => void, label: string): HTMLElement {
  const sw = h("button", { class: "toggle", role: "switch", "aria-label": label }, h("span", { class: "knob" }));
  const el = h("span", { class: "toggle-wrap" }, h("span", { class: "toggle-state" }), sw);
  setToggle(el, on);
  sw.addEventListener("click", (e) => {
    e.stopPropagation();
    const next = !sw.classList.contains("on");
    setToggle(el, next);
    onChange(next);
  });
  return el;
}

/** Moves a `toggleSwitch` without telling anyone. */
export function setToggle(el: HTMLElement, on: boolean): void {
  const sw = el.querySelector(".toggle")!;
  sw.classList.toggle("on", on);
  sw.setAttribute("aria-checked", String(on));
  el.querySelector(".toggle-state")!.textContent = on ? "On" : "Off";
}

export function iconButton(glyph: string, title: string, onClick: () => void): HTMLButtonElement {
  const b = button(icon(glyph), onClick, "btn icon-btn");
  b.title = title;
  b.setAttribute("aria-label", title);
  return b;
}

const artShown = new Set<string>(); // fades in the first time only

/** Game art thumbnail; falls back to a game glyph. */
export function artImg(url: string | null, cls = "art"): HTMLElement {
  if (!url) {
    const ph = h("div", { class: `${cls} art-placeholder` });
    ph.append(icon(ICONS.game));
    return ph;
  }
  const img = h("img", { class: cls, alt: "" }) as HTMLImageElement;
  img.loading = "lazy";
  img.addEventListener("load", () => {
    if (!artShown.has(url)) animate(img, FADE, 300);
    artShown.add(url);
  });
  artSrc(url)
    .then((src) => (img.src = src))
    .catch(() => img.replaceWith(artImg(null, cls)));
  return img;
}

/** Windows 11 style content dialog. Resolves true for the primary button, and closes with false when
 * `done` fires. `secondary: null` leaves only the primary button. */
export function dialog(opts: { title: string; body: Node | string; primary: string; secondary?: string | null; danger?: boolean; done?: AbortSignal }): Promise<boolean> {
  return new Promise((resolve) => {
    const close = (v: boolean) => {
      leave(backdrop);
      animate(box, [{}, { scale: 0.96 }], 130);
      document.removeEventListener("keydown", onKey);
      resolve(v);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close(false);
    };
    const primary = button(opts.primary, () => close(true), "btn accent");
    const box = h(
      "div",
      { class: "dialog", role: "dialog", "aria-modal": "true" },
      h("div", { class: "body" }, h("h2", {}, opts.title), typeof opts.body === "string" ? h("p", {}, opts.body) : opts.body),
      h("div", { class: "footer" }, primary, opts.secondary === null ? null : button(opts.secondary ?? "Cancel", () => close(false))),
    );
    const backdrop = h("div", { class: "dialog-backdrop" }, box);
    document.addEventListener("keydown", onKey);
    opts.done?.addEventListener("abort", () => close(false), { once: true });
    document.body.append(backdrop);
    animate(backdrop, FADE, 150);
    animate(box, [{ scale: 1.06 }, {}]);
    primary.focus();
  });
}

/** Short message at the bottom of the window. */
export function toast(message: string, isError = false): void {
  const t = h("div", { class: `toast${isError ? " error" : ""}`, role: "status" }, message);
  document.body.append(t);
  animate(t, [{ opacity: 0, translate: "0 24px" }, {}]);
  setTimeout(() => leave(t, [{}, { opacity: 0, translate: "0 24px" }]), 5000);
}

/** Saves a change to the settings; a failure shows as a toast. */
export function saveSettings(edit: (s: Settings) => void): Promise<void> {
  return changeSettings(edit).catch((e) => toast(errText(e), true));
}

/** Slides `el` from its height now to the one it has after `change`. */
export function slide(el: HTMLElement, change: () => void): Promise<unknown> {
  const from = el.offsetHeight;
  change();
  if (still()) return Promise.resolve();
  const to = el.offsetHeight;
  return el.animate([{ height: `${from}px`, overflow: "hidden" }, { height: `${to}px`, overflow: "hidden" }], { duration: 260, easing: "cubic-bezier(0.2, 0.9, 0.3, 1)" }).finished.catch(() => {});
}

export function errText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}
