import type { JobView, LibraryEntry } from "./api";

export type CardAction = "install" | "queued" | "starting" | "play" | "stop" | "blocked";

/** Which main button a game shows. A failed download doesn't count as in progress. */
export function cardAction(entry: LibraryEntry, running: boolean, job: JobView | undefined, starting = false): CardAction {
  if (running) return "stop";
  if (starting) return "starting";
  if (job && (job.state === "active" || job.state === "queued" || job.state === "paused")) return "queued";
  if (!entry.installed) return "install";
  if (entry.game.third_party_launcher || entry.needs_steam === "yes") return "blocked";
  return "play";
}
