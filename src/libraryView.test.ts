import { describe, expect, it } from "vitest";
import type { AccountInfo, LibraryEntry, StoreId } from "./api";
import { accountFilterOptions, filterByAccount, groupByStore, ownedByText, ownerLabel } from "./libraryView";

function entry(store: StoreId, id: string, title: string): LibraryEntry {
  return {
    game: { key: { store, id }, title, art_url: null, install_size: null, third_party_launcher: null, prerequisites: [] },
    installed: null,
    needs_steam: null,
    setup_script: false,
    owners: [],
  };
}

function acct(store: StoreId, id: string, name: string): AccountInfo {
  return { store, account_id: id, display_name: name, status: { kind: "Linked", display_name: name } };
}
function owned(store: StoreId, id: string, owners: string[], installedBy: string | null = null): LibraryEntry {
  const e = entry(store, id, id);
  e.owners = owners;
  if (installedBy) e.installed = { path: "C:\\G", build: "1", size: 1, account_id: installedBy };
  return e;
}

describe("groupByStore", () => {
  it("makes one section per store, in a fixed store order, keeping game order", () => {
    const list = [entry("steam", "s1", "Alpha"), entry("epic", "e1", "Beta"), entry("epic", "e2", "Gamma")];
    const groups = groupByStore(list);
    expect(groups.map((g) => g.store)).toEqual(["epic", "steam"]);
    expect(groups[0].entries.map((e) => e.game.title)).toEqual(["Beta", "Gamma"]);
  });

  it("leaves out stores with no games", () => {
    expect(groupByStore([entry("gog", "g", "X")]).map((g) => g.store)).toEqual(["gog"]);
    expect(groupByStore([])).toEqual([]);
  });
});

describe("ownerLabel", () => {
  const two = [acct("epic", "a1", "Alice"), acct("epic", "a2", "Bob")];
  it("is null with one account in that store", () => {
    expect(ownerLabel(owned("epic", "g", ["a1"]), [acct("epic", "a1", "Alice")])).toBeNull();
  });
  it("ignores accounts of other stores when counting", () => {
    expect(ownerLabel(owned("epic", "g", ["a1"]), [acct("epic", "a1", "Alice"), acct("gog", "b1", "Bob")])).toBeNull();
  });
  it("is the first owner's name with two accounts", () => {
    expect(ownerLabel(owned("epic", "g", ["a2", "a1"]), two)).toBe("Bob");
  });
  it("prefers the installing account when it owns the game", () => {
    expect(ownerLabel(owned("epic", "g", ["a1", "a2"], "a2"), two)).toBe("Bob");
  });
  it("falls back to the first owner when the installer no longer owns it", () => {
    expect(ownerLabel(owned("epic", "g", ["a1"], "a2"), two)).toBe("Alice");
  });
  it("is null with no owners, and skips unknown ids", () => {
    expect(ownerLabel(owned("epic", "g", []), two)).toBeNull();
    expect(ownerLabel(owned("epic", "g", ["zz", "a2"]), two)).toBe("Bob");
    expect(ownerLabel(owned("epic", "g", ["zz"]), two)).toBeNull();
  });
});

describe("ownedByText", () => {
  it("joins names with commas and and", () => {
    expect(ownedByText(["A"])).toBe("Owned by A");
    expect(ownedByText(["A", "B"])).toBe("Owned by A and B");
    expect(ownedByText(["A", "B", "C"])).toBe("Owned by A, B and C");
  });
});

describe("account filter", () => {
  const list = [owned("epic", "x", ["a1"]), owned("epic", "y", ["a1", "a2"]), owned("epic", "z", [])];
  it("shows everything for all accounts and only owned games otherwise", () => {
    expect(filterByAccount(list, "all").length).toBe(3);
    expect(filterByAccount(list, "a2").map((e) => e.game.key.id)).toEqual(["y"]);
    expect(filterByAccount(list, "a1").map((e) => e.game.key.id)).toEqual(["x", "y"]);
  });
  it("offers options only when a store has more than one account", () => {
    expect(accountFilterOptions([acct("epic", "a1", "Alice"), acct("gog", "b1", "Bob")])).toEqual([]);
    expect(accountFilterOptions([acct("epic", "a1", "Alice"), acct("epic", "a2", "Bob")])).toEqual([
      ["all", "All accounts"],
      ["a1", "Alice (Epic)"],
      ["a2", "Bob (Epic)"],
    ]);
  });
});