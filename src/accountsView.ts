// Pure helpers for the Accounts page and the library's refresh errors.
import type { AccountInfo, StoreId, StoreLibraryResult } from "./api";

export const STORE_ORDER: StoreId[] = ["epic", "gog", "steam", "itch", "amazon"];

export type AccountSection = { store: StoreId; accounts: AccountInfo[] };

/** One section per store that has accounts; each holds its accounts in list (link) order. */
export function groupAccounts(list: AccountInfo[]): AccountSection[] {
  return STORE_ORDER.map((store) => ({ store, accounts: list.filter((a) => a.store === store) }));
}

/** The refresh failures worth showing. An account that was unlinked while its fetch was in
 * flight reports NotLinked; it no longer exists, so there is nothing to tell the user. */
export function shownLibraryErrors(results: StoreLibraryResult[]): StoreLibraryResult[] {
  return results.filter((r) => "Err" in r.result && r.result.Err !== "NotLinked");
}

/** The buttons a store's section header shows, left to right. Epic keeps its paste-a-code
 * fallback here (not only on expired cards) for when the sign-in window doesn't finish. */
export function sectionButtons(store: StoreId): ("code" | "add")[] {
  if (store === "epic") return ["code", "add"];
  return ["add"];
}