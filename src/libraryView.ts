import { STORE_NAMES, type AccountInfo, type LibraryEntry, type StoreId } from "./api";

const STORE_ORDER: StoreId[] = ["epic", "gog", "steam", "itch", "amazon", "local"];

export type StoreGroup = { store: StoreId; entries: LibraryEntry[] };

/** One section per store that has games, in a fixed store order; game order is kept. */
export function groupByStore(entries: LibraryEntry[]): StoreGroup[] {
  return STORE_ORDER.map((store) => ({ store, entries: entries.filter((e) => e.game.key.store === store) })).filter(
    (g) => g.entries.length > 0,
  );
}

function hasSeveralAccounts(store: StoreId, accounts: AccountInfo[]): boolean {
  return accounts.filter((a) => a.store === store).length > 1;
}

/**
 * The account shown on a game's card: the installing account if it owns the game, else the first owner.
 * `null` unless the game's store has more than one linked account.
 */
export function ownerLabel(entry: LibraryEntry, accounts: AccountInfo[]): string | null {
  if (!hasSeveralAccounts(entry.game.key.store, accounts)) return null;
  const byId = new Map(accounts.filter((a) => a.store === entry.game.key.store).map((a) => [a.account_id, a.display_name]));
  const installer = entry.installed?.account_id;
  const ordered = installer && entry.owners.includes(installer) ? [installer, ...entry.owners] : entry.owners;
  for (const id of ordered) {
    const name = byId.get(id);
    if (name !== undefined) return name;
  }
  return null;
}

/** "Owned by A", "Owned by A and B", "Owned by A, B and C". */
export function ownedByText(names: string[]): string {
  if (names.length <= 1) return `Owned by ${names.join("")}`;
  return `Owned by ${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
}

/** Dropdown entries for the account filter; empty when no store has more than one account. */
export function accountFilterOptions(accounts: AccountInfo[]): [string, string][] {
  if (!accounts.some((a) => hasSeveralAccounts(a.store, accounts))) return [];
  return [["all", "All accounts"], ...accounts.map((a): [string, string] => [a.account_id, `${a.display_name} (${STORE_NAMES[a.store]})`])];
}

/** Only the games the account owns; "all" keeps everything (including installed games nobody owns). */
export function filterByAccount(entries: LibraryEntry[], accountId: string): LibraryEntry[] {
  return accountId === "all" ? entries : entries.filter((e) => e.owners.includes(accountId));
}