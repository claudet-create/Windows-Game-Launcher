import { groupAccounts, sectionButtons } from "../accountsView";
import { api, events, STORE_NAMES, unlistenAll, type AccountInfo, type StoreId } from "../api";
import { animate, button, card, dialog, errText, FADE, h, icon, ICONS, swap, toast, type PageRender } from "./page";

const STORE_TITLES: Record<StoreId, string> = { ...STORE_NAMES, epic: "Epic Games", amazon: "Amazon Games" };

function statusLine(a: AccountInfo): string {
  switch (a.status.kind) {
    case "Linked":
      return "Linked";
    case "NeedsReauth":
      return "Sign in again: your sign-in has expired";
    case "NotLinked":
      return "Not linked";
  }
}

/** `accountId`: the account being signed in again, so its row is reused. */
async function pasteCode(accountId?: string): Promise<void> {
  const input = h("input", { type: "text", placeholder: "Paste the code or the whole page text", class: "wide" }) as HTMLInputElement;
  const body = h(
    "div",
    {},
    h("p", {}, "If the sign-in window doesn't finish on its own: sign in to Epic Games in your browser, open the page below, and paste what it shows."),
    h("p", { class: "mono selectable" }, "https://www.epicgames.com/id/api/redirect?clientId=34a02cf8f4414e29b15921876da36f9a&responseType=code"),
    input,
  );
  setTimeout(() => input.focus(), 0);
  if (!(await dialog({ title: "Sign in with a code", body, primary: "Sign in" }))) return;
  try {
    const name = await api.epicLoginWithCode(input.value, accountId);
    toast(`Signed in as ${name}`);
  } catch (e) {
    toast(errText(e), true);
  }
}

/** Shows Steam's QR code until it's approved on the phone or the dialog is closed. */
async function steamSignIn(): Promise<void> {
  const code = h("div", { class: "qr" }, "Getting a code from Steam…");
  const done = new AbortController();
  const stop = unlistenAll([
    events.steamCode((svg) => {
      const img = h("img", { alt: "Steam sign-in code", src: `data:image/svg+xml,${encodeURIComponent(svg)}` });
      code.replaceChildren(img);
      animate(img, FADE);
    }),
    events.steamClosed(() => done.abort()),
  ]);
  api.accountAdd("steam").catch((e) => {
    toast(errText(e), true);
    done.abort();
  });
  const body = h(
    "div",
    {},
    h("p", {}, "Open the Steam app on your phone, tap the Steam Guard shield, and scan this code. WGL never sees your password."),
    code,
    h("p", { class: "secondary-text" }, "WGL isn't made or approved by Valve. Many Steam games won't start without the Steam app, which WGL doesn't use."),
  );
  await dialog({ title: "Sign in to Steam", body, primary: "Cancel", secondary: null, done: done.signal });
  stop();
  if (!done.signal.aborted) await api.steamSigninCancel();
}

/** itch.io links with a key made on its site, which can be taken back there at any time. */
async function itchSignIn(): Promise<void> {
  const input = h("input", { type: "password", placeholder: "Paste the key", class: "wide", "aria-label": "itch.io API key", autocomplete: "off" }) as HTMLInputElement;
  const body = h(
    "div",
    {},
    h("p", {}, "In your browser, sign in to itch.io, open the page below, choose Generate new API key, and paste the key here."),
    h("p", { class: "mono selectable" }, "https://itch.io/user/settings/api-keys"),
    input,
  );
  setTimeout(() => input.focus(), 0);
  if (!(await dialog({ title: "Link itch.io", body, primary: "Link" }))) return;
  try {
    toast(`Signed in as ${await api.itchLogin(input.value)}`);
  } catch (e) {
    toast(errText(e), true);
  }
}

export const renderAccounts: PageRender = (el) => {
  const sections = h("div", {});
  el.append(h("h1", {}, "Accounts"), sections);

  const startSignIn = (store: StoreId, accountId?: string) => {
    if (store === "steam") return steamSignIn();
    if (store === "itch") return itchSignIn();
    return api.accountAdd(store, accountId).catch((e) => toast(errText(e), true));
  };

  function accountCard(a: AccountInfo): HTMLElement {
    const expired = a.status.kind === "NeedsReauth";
    const right: HTMLElement[] = [];
    if (expired) {
      if (a.store === "epic") right.push(button("Use a code", () => pasteCode(a.account_id)));
      right.push(button("Sign in again", () => startSignIn(a.store, a.account_id), "btn accent"));
    }
    right.push(
      button("Unlink", async () => {
        const ok = await dialog({
          title: `Unlink ${a.display_name}?`,
          body: `WGL forgets this ${STORE_NAMES[a.store]} sign-in. Installed games stay on your PC.`,
          primary: "Unlink",
        });
        if (ok) await api.accountRemove(a.store, a.account_id).catch((e) => toast(errText(e), true));
      }),
    );
    return card({
      icon: icon(ICONS.game, "icon card-icon"),
      primary: a.display_name,
      secondary: statusLine(a),
      right,
      extraClass: expired ? "warning" : undefined,
    });
  }

  function section(store: StoreId, accounts: AccountInfo[]): HTMLElement {
    const head = h("div", { class: "section-title row" }, h("span", {}, STORE_TITLES[store]));
    const cards = h("div", { class: "cards" });
    const actions = h("div", { class: "row-actions" });
    for (const b of sectionButtons(store)) {
      actions.append(b === "code" ? button("Use a code", () => pasteCode()) : button("Add account", () => startSignIn(store), "btn accent"));
    }
    head.append(actions);
    if (accounts.length === 0) {
      cards.append(card({ icon: icon(ICONS.game, "icon card-icon"), primary: "No accounts linked" }));
    }
    cards.append(...accounts.map(accountCard));
    return h("div", { class: "store-section", "data-key": store }, head, cards);
  }

  async function load(): Promise<void> {
    const list = await api.accountsList().catch((e) => {
      toast(errText(e), true);
      return [] as AccountInfo[];
    });
    swap(sections, ...groupAccounts(list).map((s) => section(s.store, s.accounts)), morePlatforms());
  }

  /** Platforms WGL doesn't link, and what to do instead. */
  function morePlatforms(): HTMLElement {
    const cards = h(
      "div",
      { class: "cards" },
      card({
        icon: icon(ICONS.info, "icon card-icon"),
        primary: "Humble Bundle",
        secondary: "Install the game from Humble's site, then choose Add a game in the Library.",
      }),
      card({
        icon: icon(ICONS.info, "icon card-icon"),
        primary: "EA app, Ubisoft Connect, Battle.net and Rockstar",
        secondary: "Their games only start through their own launchers, so linking them here wouldn't let you play without installing those. If you have one, use Add a game in the Library.",
      }),
    );
    return h("div", { class: "store-section" }, h("div", { class: "section-title" }, "More platforms"), cards);
  }

  load();
  return unlistenAll([
    events.accounts(() => load()),
    events.accountError((m) => toast(m, true)),
    events.accountInfo((m) => toast(m)),
  ]);
};
