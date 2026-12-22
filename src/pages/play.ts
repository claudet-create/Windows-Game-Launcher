import { api } from "../api";
import { errText, toast } from "./page";

/** Games between pressing Play and their process starting. Pages redraw on "wgl:starting". */
export const starting = new Set<string>();

function changed(): void {
  window.dispatchEvent(new Event("wgl:starting"));
}

/** Starts a game; errors (missing files, sign in again, ...) show as a toast. Repeat presses are ignored. */
export async function playGame(key: string, title: string): Promise<void> {
  if (starting.has(key)) return;
  starting.add(key);
  changed();
  try {
    await api.gameLaunch(key);
  } catch (e) {
    const msg = errText(e);
    if (msg !== "Already starting" && msg !== "Already running") toast(`Couldn't start ${title}: ${msg}`, true);
  } finally {
    starting.delete(key);
    changed();
  }
}

export async function stopGame(key: string): Promise<void> {
  try {
    await api.gameStop(key);
  } catch (e) {
    toast(errText(e), true);
  }
}
