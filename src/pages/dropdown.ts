import { moveIndex } from "../dropdownKeys";
import { h, icon, leave } from "./page";

let openClose: (() => void) | null = null;

/**
 * A Windows 11 style drop-down (ComboBox): a button showing the current choice that opens a
 * rounded flyout under it. Keyboard: Enter/Space/Down opens, arrows move, Enter picks, Esc closes.
 */
export function dropdown(
  options: [string, string][],
  value: string,
  onChange: (v: string) => void,
  label: string,
): HTMLElement {
  let current = value;
  const text = h("span", { class: "dd-text" });
  const btn = h("button", { class: "dropdown", type: "button", "aria-haspopup": "listbox", "aria-expanded": "false", "aria-label": label }, text, icon("\uE70D", "icon dd-chevron"));
  const setText = () => (text.textContent = options.find(([v]) => v === current)?.[1] ?? "");
  setText();

  function open(): void {
    openClose?.();
    const list = h("div", { class: "flyout", role: "listbox", "aria-label": label, tabindex: "-1" });
    let hi = options.findIndex(([v]) => v === current);
    const items = options.map(([v, t], i) => {
      const it = h("div", { class: `flyout-item${v === current ? " selected" : ""}`, role: "option", "aria-selected": String(v === current) }, t);
      it.addEventListener("mouseenter", () => setHi(i));
      it.addEventListener("mousedown", (e) => e.preventDefault());
      it.addEventListener("click", () => pick(i));
      return it;
    });
    list.append(...items);
    const setHi = (i: number) => {
      hi = i;
      items.forEach((el, j) => el.classList.toggle("highlighted", j === i));
    };
    setHi(hi);

    const r = btn.getBoundingClientRect();
    list.style.minWidth = `${r.width}px`;
    list.style.left = `${r.left}px`;
    document.body.append(list);
    // Open downwards unless there's no room; then upwards.
    const below = window.innerHeight - r.bottom;
    list.style.top = below >= list.offsetHeight + 8 ? `${r.bottom + 4}px` : `${Math.max(8, r.top - list.offsetHeight - 4)}px`;
    btn.setAttribute("aria-expanded", "true");
    btn.classList.add("open");

    const close = () => {
      leave(list, [{}, { opacity: 0, translate: "0 -6px" }]);
      btn.setAttribute("aria-expanded", "false");
      btn.classList.remove("open");
      document.removeEventListener("mousedown", outside, true);
      document.removeEventListener("keydown", keys, true);
      window.removeEventListener("blur", close);
      window.removeEventListener("resize", close);
      document.getElementById("content")?.removeEventListener("scroll", close);
      if (openClose === close) openClose = null;
    };
    const pick = (i: number) => {
      const [v] = options[i];
      close();
      btn.focus();
      if (v !== current) {
        current = v;
        setText();
        onChange(v);
      }
    };
    const outside = (e: MouseEvent) => {
      if (!list.contains(e.target as Node) && !btn.contains(e.target as Node)) close();
    };
    const keys = (e: KeyboardEvent) => {
      if (e.key === "Escape" || e.key === "Tab") {
        if (e.key === "Escape") e.preventDefault();
        close();
        btn.focus();
      } else if (e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        if (hi >= 0) pick(hi);
      } else if (["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) {
        e.preventDefault();
        setHi(moveIndex(hi, e.key, options.length));
      }
    };
    document.addEventListener("mousedown", outside, true);
    document.addEventListener("keydown", keys, true);
    window.addEventListener("blur", close);
    window.addEventListener("resize", close);
    document.getElementById("content")?.addEventListener("scroll", close);
    openClose = close;
  }

  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    if (btn.classList.contains("open")) openClose?.();
    else open();
  });
  btn.addEventListener("keydown", (e) => {
    if (!btn.classList.contains("open") && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
      e.preventDefault();
      open();
    }
  });
  return btn;
}
