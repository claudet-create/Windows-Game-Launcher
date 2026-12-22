import type { GameFramegen } from "./api";

/** Whether WGL upscales a game: its own choice, or the tab's when it has none. */
export function upscales(own: GameFramegen["upscaling"], tab: boolean): boolean {
  return own === "default" ? tab : own === "on";
}
