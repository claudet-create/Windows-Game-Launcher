/** Whether two spellings are the same game: "Hollow Knight™" and "hollow_knight". */
export function sameName(a: string, b: string): boolean {
  const plain = (s: string) => s.toLowerCase().normalize("NFKD").replace(/[^\p{L}\p{N}]/gu, "");
  return plain(a) !== "" && plain(a) === plain(b);
}
