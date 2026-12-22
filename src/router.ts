export type Page = "library" | "downloads" | "performance" | "framegen" | "accounts" | "settings" | "game";
export type Route = { page: Page; param?: string };

const TOP_LEVEL: Page[] = ["library", "downloads", "performance", "framegen", "accounts", "settings"];

export function parseHash(hash: string): Route {
  const parts = hash.replace(/^#\/?/, "").split("/");
  const [page, ...rest] = parts;
  if (page === "game" && rest.length > 0 && rest.join("/") !== "") {
    return { page: "game", param: decodeURIComponent(rest.join("/")) };
  }
  if ((TOP_LEVEL as string[]).includes(page)) {
    return { page: page as Page };
  }
  return { page: "library" };
}

export function toHash(r: Route): string {
  return r.param !== undefined ? `#/${r.page}/${r.param}` : `#/${r.page}`;
}

type Listener = (r: Route) => void;
const listeners: Listener[] = [];

export function onRouteChange(fn: Listener): void {
  listeners.push(fn);
}

export function currentRoute(): Route {
  return parseHash(window.location.hash);
}

export function navigate(r: Route): void {
  const h = toHash(r);
  if (window.location.hash === h) {
    listeners.forEach((l) => l(r));
  } else {
    window.location.hash = h;
  }
}

export function startRouter(): void {
  window.addEventListener("hashchange", () => {
    const r = currentRoute();
    listeners.forEach((l) => l(r));
  });
  const r = currentRoute();
  listeners.forEach((l) => l(r));
}
