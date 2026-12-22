// The in-game performance overlay window: the chosen readings, refreshed every second.
import { api } from "./api";
import { overlayLines } from "./perfView";

const panel = document.getElementById("panel")!;

async function tick(): Promise<void> {
  try {
    const [snap, settings] = await Promise.all([api.perfSnapshot(), api.settingsGet()]);
    document.body.dataset.corner = settings.overlay.corner;
    const lines = overlayLines(snap, settings.overlay.items, new Date());
    panel.replaceChildren(
      ...lines.flatMap(([k, v]) => {
        const key = document.createElement("span");
        key.className = "k";
        key.textContent = k;
        const val = document.createElement("span");
        val.className = "v";
        val.textContent = v;
        return [key, val];
      }),
    );
  } catch {
    /* keep the last reading */
  }
  window.setTimeout(tick, 1000);
}

tick();
