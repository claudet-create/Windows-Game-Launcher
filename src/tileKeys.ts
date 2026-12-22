/** Enter opens a card only when the card itself has focus, not a button inside it. */
export function opensTile(key: string, target: unknown, tile: unknown): boolean {
  return key === "Enter" && target === tile;
}
