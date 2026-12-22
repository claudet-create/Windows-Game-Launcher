import { describe, expect, it } from "vitest";
import { groupAccounts, sectionButtons, shownLibraryErrors } from "./accountsView";
import type { AccountInfo, StoreLibraryResult } from "./api";

const acc = (store: AccountInfo["store"], id: string): AccountInfo => ({
  store,
  account_id: id,
  display_name: id.toUpperCase(),
  status: { kind: "Linked", display_name: id.toUpperCase() },
});

describe("groupAccounts", () => {
  it("returns Epic, GOG, Steam sections with accounts in list order", () => {
    const sections = groupAccounts([acc("gog", "g1"), acc("epic", "e1"), acc("epic", "e2"), acc("gog", "g2")]);
    expect(sections.map((s) => s.store)).toEqual(["epic", "gog", "steam", "itch", "amazon"]);
    expect(sections[0].accounts.map((a) => a.account_id)).toEqual(["e1", "e2"]);
    expect(sections[1].accounts.map((a) => a.account_id)).toEqual(["g1", "g2"]);
  });

  it("gives a store with no accounts an empty list", () => {
    const sections = groupAccounts([acc("epic", "e1")]);
    expect(sections[1].accounts).toEqual([]);
    expect(sections[2].accounts).toEqual([]);
    expect(groupAccounts([]).every((s) => s.accounts.length === 0)).toBe(true);
  });
});

describe("shownLibraryErrors", () => {
  const res = (account_id: string, result: StoreLibraryResult["result"]): StoreLibraryResult => ({ store: "epic", account_id, result });

  it("keeps real failures and drops successes", () => {
    const shown = shownLibraryErrors([res("a", { Ok: 3 }), res("b", { Err: "AuthExpired" })]);
    expect(shown.map((r) => r.account_id)).toEqual(["b"]);
  });

  it("hides the late result of an account that was just unlinked", () => {
    expect(shownLibraryErrors([res("gone", { Err: "NotLinked" })])).toEqual([]);
  });
});

describe("sectionButtons", () => {
  it("offers the paste-a-code fallback beside Add account for Epic, with or without accounts", () => {
    expect(sectionButtons("epic")).toEqual(["code", "add"]);
  });
  it("offers only Add account for GOG and Steam", () => {
    expect(sectionButtons("gog")).toEqual(["add"]);
    expect(sectionButtons("steam")).toEqual(["add"]);
  });
});