import { open } from "@tauri-apps/plugin-dialog";
import { api, type OwnedGame } from "../api";
import { button, dialog, errText, h, toast } from "./page";
import { formatBytes } from "../format";

/** Asks where to install (default folder prefilled), then queues the download. */
export async function startInstall(game: OwnedGame, key: string): Promise<boolean> {
  let dir: string;
  try {
    dir = (await api.gameDetail(key)).default_dir;
  } catch (e) {
    toast(errText(e), true);
    return false;
  }
  const pathText = h("div", { class: "path" }, dir);
  const change = button("Change folder", async () => {
    const picked = await open({ directory: true, multiple: false, defaultPath: dir, title: "Install location" });
    if (typeof picked === "string") {
      // The game gets its own folder inside the one picked.
      const leaf = dir.split("\\").pop() ?? game.title;
      dir = `${picked.replace(/\\$/, "")}\\${leaf}`;
      pathText.textContent = dir;
    }
  });
  const steam = h("p", { class: "warning-text" });
  if (key.startsWith("steam:") && !game.third_party_launcher) {
    steam.textContent = "Checking whether it needs the Steam app…";
    api
      .gameNeedsSteam(key)
      .then((need) => {
        steam.textContent =
          need === "yes"
            ? "You can download this, but it won't start without the Steam app."
            : need
              ? "This may need the Steam app to start. You'll know when you press Play."
              : "";
      })
      .catch(() => (steam.textContent = "Couldn't check whether this needs the Steam app."));
  }
  const body = h(
    "div",
    { class: "install-body" },
    h("p", { class: "secondary-text" }, game.install_size ? `Download size: ${formatBytes(game.install_size)}` : "Size is shown once the download starts."),
    game.third_party_launcher
      ? h("p", { class: "warning-text" }, `This game also needs ${game.third_party_launcher} to play.`)
      : null,
    steam,
    h("div", { class: "field-label" }, "Install location"),
    h("div", { class: "path-row" }, pathText, change),
  );
  const ok = await dialog({ title: `Install ${game.title}`, body, primary: "Install" });
  if (!ok) return false;
  try {
    await api.downloadsEnqueue(key, "install", dir);
    toast(`${game.title} added to Downloads`);
    return true;
  } catch (e) {
    toast(errText(e), true);
    return false;
  }
}
