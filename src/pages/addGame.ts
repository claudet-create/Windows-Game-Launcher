import { open } from "@tauri-apps/plugin-dialog";
import { api, type LocalMatch } from "../api";
import { sameName } from "../localNames";
import { navigate } from "../router";
import { button, dialog, errText, h, toast } from "./page";

/** Adds a game that's already on this PC: pick its program, check the name, pick the match. */
export async function addGame(): Promise<void> {
  const exe = await open({ multiple: false, title: "Choose the game's program", filters: [{ name: "Programs", extensions: ["exe"] }] });
  if (typeof exe !== "string") return;

  const name = h("input", { type: "text", class: "wide", "aria-label": "Name" }) as HTMLInputElement;
  name.value = await api.localGuess(exe).catch(() => "");
  const matches = h("div", { class: "matches", role: "radiogroup", "aria-label": "Game details to use" });
  let app: number | null = null;
  let picture: string | null = null;

  const pick = (value: number | null, row: HTMLElement) => {
    app = value;
    matches.querySelectorAll(".match").forEach((m) => m.setAttribute("aria-checked", String(m === row)));
  };
  const row = (value: number | null, title: string, image: string | null): HTMLElement => {
    const el = h("button", { class: "match", type: "button", role: "radio", "aria-checked": "false" }, image ? h("img", { src: image, alt: "" }) : h("span", { class: "match-none" }), h("span", {}, title));
    el.addEventListener("click", () => pick(value, el));
    return el;
  };
  let asked = 0;
  async function search(): Promise<void> {
    const mine = ++asked;
    matches.replaceChildren(h("p", { class: "secondary-text" }, "Looking it up…"));
    let found: LocalMatch[] = [];
    let trouble = "";
    try {
      found = (await api.localSearch(name.value)).slice(0, 6);
    } catch (e) {
      trouble = `Couldn't look it up (${errText(e)}). You can still add it.`;
    }
    if (mine !== asked) return; // a newer search is on its way
    const none = row(null, "None of these", null);
    const rows = found.map((m) => ({ m, el: row(m.app, m.name, m.image) }));
    matches.replaceChildren(...(trouble ? [h("p", { class: "warning-text" }, trouble)] : []), ...rows.map((r) => r.el), none);
    const same = rows.find((r) => sameName(r.m.name, name.value));
    pick(same ? same.m.app : null, same ? same.el : none);
  }
  let timer = 0;
  let looking = search();
  name.addEventListener("input", () => {
    clearTimeout(timer);
    app = null; // the match was for the old name
    looking = new Promise((found) => (timer = window.setTimeout(() => search().then(found), 400)));
  });

  const pictureName = h("span", { class: "path" }, "From the match above");
  const body = h(
    "div",
    { class: "install-body" },
    h("div", { class: "path" }, exe),
    h("div", { class: "field-label" }, "Name"),
    name,
    h("div", { class: "field-label" }, "Picture and description from Steam's store"),
    matches,
    h("div", { class: "field-label" }, "Picture"),
    h("div", { class: "path-row" }, pictureName, button("Choose your own", async () => {
      const p = await open({ multiple: false, title: "Choose a picture", filters: [{ name: "Pictures", extensions: ["png", "jpg", "jpeg", "webp", "gif"] }] });
      if (typeof p === "string") {
        picture = p;
        pictureName.textContent = p;
      }
    })),
  );
  if (!(await dialog({ title: "Add a game", body, primary: "Add" }))) return;
  try {
    // Add can be pressed before the lookup is done; a slow one doesn't hold it up for long.
    await Promise.race([looking, new Promise((r) => setTimeout(r, 5000))]);
    const key = await api.localAdd(exe, name.value, app, picture);
    toast(`${name.value.trim()} added`);
    navigate({ page: "game", param: key });
  } catch (e) {
    toast(errText(e), true);
  }
}
