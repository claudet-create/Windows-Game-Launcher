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

/** Game art thumbnail; falls back to a game glyph. */
export function artImg(url: string | null, cls = "art"): HTMLElement {
  if (!url) {
    const ph = h("div", { class: `${cls} art-placeholder` });
    ph.append(icon(ICONS.game));
    return ph;
  }
  const img = h("img", { class: cls, alt: "" }) as HTMLImageElement;
  img.loading = "lazy";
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
      backdrop.remove();
      document.removeEventListener("keydown", onKey);
      resolve(v);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close(false);
    };
    const primary = button(opts.primary, () => close(true), "btn accent");
    const backdrop = h(
      "div",
      { class: "dialog-backdrop" },
      h(
        "div",
        { class: "dialog", role: "dialog", "aria-modal": "true" },
        h("div", { class: "body" }, h("h2", {}, opts.title), typeof opts.body === "string" ? h("p", {}, opts.body) : opts.body),
        h("div", { class: "footer" }, primary, opts.secondary === null ? null : button(opts.secondary ?? "Cancel", () => close(false))),
      ),
    );
    document.addEventListener("keydown", onKey);
    opts.done?.addEventListener("abort", () => close(false), { once: true });
    document.body.append(backdrop);
    primary.focus();
  });
}

/** Short message at the bottom of the window. */
export function toast(message: string, isError = false): void {
  const t = h("div", { class: `toast${isError ? " error" : ""}`, role: "status" }, message);
  document.body.append(t);
  setTimeout(() => t.remove(), 5000);
}

/** Saves a change to the settings; a failure shows as a toast. */
export function saveSettings(edit: (s: Settings) => void): Promise<void> {
  return changeSettings(edit).catch((e) => toast(errText(e), true));
}

/** Slides `el` from its height now to the one it has after `change`. */
export function slide(el: HTMLElement, change: () => void): Promise<unknown> {
  const from = el.offsetHeight;
  change();
  if (document.documentElement.classList.contains("still")) return Promise.resolve();
  const to = el.offsetHeight;
  return el.animate([{ height: `${from}px`, overflow: "hidden" }, { height: `${to}px`, overflow: "hidden" }], { duration: 260, easing: "cubic-bezier(0.2, 0.9, 0.3, 1)" }).finished.catch(() => {});
}

export function errText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}
