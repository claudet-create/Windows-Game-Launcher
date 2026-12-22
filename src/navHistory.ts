import type { Route } from "./router";

/** The pages visited, for the Back and Forward buttons. */
export class NavHistory {
  private routes: Route[] = [];
  private at = -1;

  /** Notes the page now shown. The page Back or Forward just moved to isn't a new visit. */
  visit(r: Route): void {
    const now = this.routes[this.at];
    if (now && now.page === r.page && now.param === r.param) return;
    this.routes = [...this.routes.slice(0, ++this.at), r];
  }

  get canGoBack(): boolean {
    return this.at > 0;
  }

  get canGoForward(): boolean {
    return this.at < this.routes.length - 1;
  }

  back(): Route | undefined {
    return this.canGoBack ? this.routes[--this.at] : undefined;
  }

  forward(): Route | undefined {
    return this.canGoForward ? this.routes[++this.at] : undefined;
  }
}
