import { open } from "@tauri-apps/plugin-dialog";
import { api, events, STORE_NAMES, unlistenAll, type AccountInfo, type FgMode, type GameDetail, type GameFramegen, type JobView, type Need, type Optimizer, type Settings } from "../api";
import { ownedByText } from "../libraryView";
import { cardAction } from "../cardAction";
import { upscales } from "../framegenView";
import { formatBytes } from "../format";
import { navigate } from "../router";
import { animate, artImg, button, card, dblButton, dialog, errText, FADE, h, icon, ICONS, POP, slide, swap, toast, toggleSwitch, type PageRender } from "./page";
import { dropdown } from "./dropdown";
import { GENERATION, isFull, LIGHT } from "./framegen";
import { startInstall } from "./install";
import { playGame, starting, stopGame } from "./play";

/** Descriptions fetched this session, so going back and forth doesn't refetch them. */
const descriptions = new Map<string, string | null>();

/** The game's description beside its picture: the first few lines, with Show more / Show less for long
 * ones. `view` remembers which, because the page is drawn again when things change. */
function aboutBlock(text: string, view: { open: boolean }): HTMLElement {
  const words = h("div", { class: "about-text" }, text);
  const el = h("div", { class: `about${view.open ? "" : " clamped"}` }, words);
  if (text.length > 320 || text.split("\n").length > 4) {
    const label = () => (view.open ? "Show less" : "Show more");
    const more = h("button", { class: "link-btn", "aria-expanded": String(view.open) }, label());
    more.addEventListener("click", () => {
      view.open = !view.open;
      more.textContent = label();
      more.setAttribute("aria-expanded", String(view.open));
      void slide(words, () => el.classList.toggle("clamped", !view.open));
    });
    el.append(more);
  }
  return el;
}

export const renderGameDetail: PageRender = (el, route) => {
  const key = route.param ?? "";
  const crumbTitle = h("span", {}, "");
  const libLink = h("a", { href: "#/library" }, "Library");
  el.append(h("h1", { class: "breadcrumb" }, libLink, icon(ICONS.chevron), crumbTitle));
  const body = h("div", { class: "cards" });
  el.append(body);

  async function queue(kind: "update" | "repair", label: string): Promise<void> {
    try {
      await api.downloadsEnqueue(key, kind);
      toast(label);
    } catch (e) {
      toast(errText(e), true);
    }
  }

  function draw(d: GameDetail): void {
    const g = d.entry.game;
    const inst = d.entry.installed;
    crumbTitle.textContent = g.title;
    const action = cardAction(d.entry, running, job, starting.has(key));
    const busy = (label: string) => {
      const b = button(label, () => {});
      b.disabled = true;
      return b;
    };
    const mainButton =
      action === "install"
        ? button("Install", () => startInstall(g, key), "btn accent")
        : action === "play"
          ? dblButton(icon(ICONS.play), () => playGame(key, g.title), "hero-play", `Double-click to play ${g.title}`)
          : action === "stop"
            ? dblButton(icon(ICONS.stop), () => stopGame(key), "hero-play stop", `Double-click to stop ${g.title}`)
            : action === "starting"
              ? busy("Starting…")
              : action === "queued"
                ? busy(job?.state === "active" ? "Downloading…" : "Queued")
                : null;
    if (mainButton && shown && shown !== action) animate(mainButton, POP);
    shown = action;
    const words = descriptions.get(key);
    const aboutEl = words ? aboutBlock(words, about) : null;
    if (aboutEl && !about.shown) animate(aboutEl, FADE, 300);
    about.shown = !!words;
    const hero = h(
      "div",
      { class: "hero", "data-key": "hero" },
      artImg(g.art_url, "hero-art"),
      h(
        "div",
        { class: "hero-text" },
        h("div", { class: "hero-title" }, g.title),
        h("div", { class: "secondary" }, `${STORE_NAMES[g.key.store]}${running ? " · Running" : inst ? " · Installed" : ""}`),
        aboutEl,
        h(
          "div",
          { class: "hero-actions" },
          mainButton,
          inst && d.update_available && !job && !running ? button("Update", () => queue("update", `${g.title} update queued`), "btn accent") : null,
        ),
      ),
    );
    const names = d.entry.owners
      .map((id) => accounts.find((a) => a.store === g.key.store && a.account_id === id)?.display_name)
      .filter((n): n is string => n !== undefined);
    const local = g.key.store === "local";
    const info = (glyph: string, primary: string, secondary?: string, ...right: Node[]) => card({ icon: icon(glyph, "icon card-icon"), primary, secondary, right });
    const act = async (work: () => Promise<void>) => {
      try {
        await work();
      } catch (e) {
        toast(errText(e), true);
      }
    };

    // What the player should know first: nothing here means nothing is wrong.
    const notes: HTMLElement[] = [];
    if (!local && names.length === 0) {
      notes.push(info(ICONS.info, "Not in your library", "No linked account owns this game any more. Sign in to one that does to play it. You can still uninstall it."));
    }
    if (g.third_party_launcher) {
      notes.push(info(ICONS.info, `Requires ${g.third_party_launcher}`, `WGL downloads the game, but it can only be played with ${g.third_party_launcher} installed.`));
    }
    const steamNote = {
      yes: ["Needs the Steam app", "It's wrapped in Steam's copy protection, so it can't start from WGL."],
      probably: ["Probably needs the Steam app", "It closed straight away last time. You can still try Play."],
      maybe: ["May need the Steam app", "It uses Steam's features. Many such games won't start without the Steam app, but some do."],
    };
    const needs = d.entry.needs_steam;
    if (needs) notes.push(info(ICONS.info, steamNote[needs][0], steamNote[needs][1]));
    if (d.entry.setup_script) notes.push(info(ICONS.info, "This game has setup steps WGL doesn't run", "If it doesn't start, that may be why."));
    if (inst && needed) {
      for (const n of needed.filter((n) => n.missing)) {
        const [primary, why, ...right] = n.link
          ? [`Missing: ${n.name}`, "Install it, then come back here.", h("a", { class: "btn", href: n.link, target: "_blank" }, "Get it")]
          : local
            ? [`Missing file: ${n.name}`, "Put it back in the game's folder, or install the game again."]
            : [`Missing file: ${n.name}`, "Verify brings it back if it's one of the game's own.", button("Verify", () => queue("repair", `Verifying ${g.title}`))];
        const files = n.link ? ` (${n.files.join(", ")})` : "";
        notes.push(card({ icon: icon(ICONS.info, "icon card-icon"), primary, secondary: `The game may not start without it${files}. ${why}`, right, extraClass: "warning" }));
      }
    } else if (g.prerequisites.length > 0) {
      notes.push(info(ICONS.info, `Needs ${g.prerequisites.join(", ")}`, "WGL doesn't install these. Install them yourself if the game asks."));
    }
    if (inst && resolution && frames && upscales(frames.upscaling, tab.upscaling)) {
      notes.push(
        card({
          icon: icon(ICONS.info, "icon card-icon"),
          primary: "Launch resolution and WGL Upscaling work against each other",
          secondary: "Launch resolution makes the whole screen smaller, so there's less for upscaling to fill. Set one of them back, and pick a smaller window in the game instead.",
          extraClass: "warning",
        }),
      );
    }

    if (inst && nvidia === "dlss") {
      notes.push(
        info(
          ICONS.bolt,
          "This game has NVIDIA DLSS Frame Generation",
          "Turn it on in the game's graphics settings, together with DLSS upscaling. It usually looks better than WGL's and slows the game down less.",
        ),
      );
    }

    const playing: HTMLElement[] = [];
    const modifications: HTMLElement[] = [];
    if (inst && display) {
      const { modes, current } = display;
      const size = (m: string) => m.replace("x", " × ");
      const options: [string, string][] = [["", "Don't change"], ...modes.map((m): [string, string] => [m, m === current ? `${size(m)} (current)` : size(m)])];
      if (resolution && !modes.includes(resolution)) options.push([resolution, `${size(resolution)} (not offered by this screen)`]);
      playing.push(
        info(
          ICONS.screen,
          "Launch resolution",
          "Your screen switches to this while you play",
          dropdown(options, resolution ?? "", (v) => act(async () => {
            await api.gameResolutionSet(key, v || null);
            resolution = v || null;
            draw(last!);
            toast(v ? `${g.title} will start at ${size(v)}` : `${g.title} will start at your current resolution`);
          }), "Launch resolution"),
        ),
      );
    }
    if (inst && frames) {
      const saveFrames = (change: Partial<GameFramegen>, what: string, choice: string) => act(async () => {
        const next = { ...frames!, ...change };
        await api.gameFramegenSet(key, next);
        frames = next;
        nvidia = await api.gameNvidia(key).catch(() => null);
        if (!("focus" in change)) draw(d); // nothing else follows it, and drawing would cut its switch short
        toast(`${what} for ${g.title}: ${choice}${running ? " (from the next start)" : ""}`);
      });
      const pick = (what: string, options: [string, string][], value: string, change: (v: string) => Partial<GameFramegen>) =>
        dropdown(options, value, (v) => saveFrames(change(v), what, options.find(([o]) => o === v)![1]), what);
      const rates = (none: string, fps: number[]): [string, string][] => [["", none], ...fps.map((n): [string, string] => [String(n), `${n} fps`])];
      if (limiter) {
        playing.push(
          info(
            ICONS.speed,
            "Frame limiter",
            "The most frames per second the game makes by itself",
            pick("Frame limiter", rates("No limit", [30, 36, 40, 45, 48, 50, 60, 72, 75, 90, 100, 120, 144, 165, 240]), String(frames.limit ?? ""), (v) => ({ limit: Number(v) || null })),
          ),
        );
      }

      const more = (primary: string, secondary: string, control: HTMLElement) => card({ primary, secondary, right: [control], extraClass: "compact" });
      const sizing: HTMLElement[] = [];
      const screen = display?.current?.split("x").map(Number);
      if (screen && !resolution && optimizer?.window && upscales(frames.upscaling, tab.upscaling)) {
        const part = (of: number) => screen.map((n) => Math.floor((n * of) / 2) * 2).join(" × ");
        const sizes: [string, string][] = [["quality", `${part(2 / 3)} (sharper)`], ["performance", `${part(1 / 2)} (faster)`], ["own", "Set it in the game"]];
        sizing.push(more("Game resolution", "Set in a window when the game starts. Yours comes back when upscaling is off.", pick("Game resolution", sizes, frames.window, (v) => ({ window: v as GameFramegen["window"] }))));
      }

      const modes: [FgMode, string][] = [["off", "Off"], ...GENERATION, ...LIGHT.map(([mode, name]): [FgMode, string] => [mode, name])];
      const mode = frames.generation ?? tab.generation;
      const maker = {
        dlss: "This game has NVIDIA's own. Turn it on in the game's graphics settings.",
        smooth: "NVIDIA Smooth Motion adds the frames for this game",
      };
      const upscaled = upscales(frames.upscaling, tab.upscaling);
      modifications.push(
        info(
          ICONS.expand,
          "WGL Upscaling",
          upscaled && optimizer && !optimizer.window ? "Fills your screen with a smaller game window. Choose windowed mode and a lower resolution in the game." : "Fills your screen with a smaller game window",
          pick("WGL Upscaling", [["default", `Use WGL setting (${tab.upscaling ? "On" : "Off"})`], ["off", "Off"], ["on", "On"]], frames.upscaling, (v) => ({ upscaling: v as GameFramegen["upscaling"] })),
        ),
        ...sizing,
        info(
          ICONS.bolt,
          "WGL Frame Generation",
          nvidia ? maker[nvidia] : "Adds frames between the game's own, for smoother motion",
          pick("WGL Frame Generation", [["", `Use WGL setting (${modes.find(([m]) => m === tab.generation)![1].replace(/ \(.*/, "")})`], ...modes], frames.generation ?? "", (v) => ({ generation: (v || null) as FgMode | null })),
        ),
      );
      // Only for frames WGL makes itself, so they are only here while it does.
      if (!nvidia && isFull(mode)) {
        modifications.push(
          more("Frame target", "Adds only enough frames to get close to this", pick("Frame target", rates("As many as fit", [60, 75, 90, 100, 120, 144, 165, 180, 240]), String(frames.target ?? ""), (v) => ({ target: Number(v) || null }))),
        );
      }
      if (!nvidia && mode !== "off") {
        modifications.push(
          more("Focus area", "Full effort in the middle of the screen, less at the edges", toggleSwitch(frames.focus, (on) => saveFrames({ focus: on }, "Focus area", on ? "On" : "Off"), "Focus area")),
        );
      }
    }

    if (inst) {
      playing.push(
        info(
          ICONS.shield,
          "Run as administrator",
          "For games that won't work without it. Windows asks each time, and WGL can't close the game for you.",
          toggleSwitch(admin, (on) => act(async () => {
            await api.gameAdminSet(key, on);
            admin = on;
          }), "Run as administrator"),
        ),
      );
    }

    const tuning: HTMLElement[] = [];
    if (inst && optimizer) {
      const { state, choice, changed, files: names } = optimizer;
      const optimize = (to: Optimizer["choice"], file: string | null = null) => act(async () => {
        try {
          await api.gameOptimize(key, to, file);
          toast(to ? `${g.title}'s settings are changed. Start it to see the difference.` : `${g.title} has its original settings back`);
        } finally {
          optimizer = await api.gameOptimizer(key).catch(() => optimizer);
          draw(last!);
        }
      });
      const why = {
        ready: "Cleaner takes out motion blur, film grain and other lens effects. High fidelity adds detail and costs frames. WGL changes the game's own settings files and remembers what they were. Close the game first.",
        anti_cheat: "This game has anti-cheat, which can take changed files for cheating. WGL leaves it alone.",
        start_first: "Start the game once, so it makes its settings files. Then come back here.",
        unknown: "WGL doesn't know this game's settings files. Use the game's own graphics settings.",
      };
      const choices: [string, string][] = [["", "Original settings"], ["clean", "Cleaner picture"], ["fast", "Cleaner and faster"], ["high", "High fidelity"], ["clean_high", "Cleaner, high fidelity"], ...(choice === "file" ? [["file", "Your file"] as [string, string]] : [])];
      tuning.push(info(ICONS.tune, "Optimize settings", why[state], ...(state === "ready" ? [dropdown(choices, choice, (v) => optimize(v as Optimizer["choice"]), "Optimize settings")] : [])));
      if (state === "ready") {
        const choose = button("Choose file", async () => {
          const file = await open({ multiple: false, title: "Choose a settings file", filters: [{ name: "Settings files", extensions: ["ini"] }] });
          if (typeof file === "string") await optimize("file", file);
        });
        tuning.push(card({ primary: "Use a file you downloaded", secondary: `Takes the place of the game's own file with the same name: ${names.join(", ")}`, right: [choose], extraClass: "compact" }));
      }
      if (choice) {
        tuning.push(card({ primary: "What changed", secondary: changed.join(" · "), right: [button("Put back", () => optimize(""))], extraClass: "compact" }));
      }
    }

    const files: HTMLElement[] = [];
    if (inst && local) {
      files.push(info(ICONS.folder, "Program", inst.path));
    } else if (inst) {
      files.push(
        info(ICONS.folder, "Install location", inst.path, h("span", { class: "secondary-text" }, formatBytes(inst.size))),
        info(ICONS.sync, "Version", d.latest_build && d.latest_build !== inst.build ? `${inst.build} (latest: ${d.latest_build})` : inst.build),
        info(ICONS.shield, "Verify and repair files", "Checks every file and downloads any that are damaged or missing.", button("Verify", () => queue("repair", `Verifying ${g.title}`))),
      );
    } else if (g.install_size) {
      files.push(info(ICONS.stack, "Download size", formatBytes(g.install_size)));
    }
    if (inst && needed) {
      const have = needed.filter((n) => !n.missing).map((n) => n.name);
      const missing = needed.length - have.length;
      const found = have.length > 0 ? `On this PC: ${have.join(", ")}` : missing ? "" : "Nothing beyond Windows and its own files";
      const store = g.prerequisites.length > 0 ? `${STORE_NAMES[g.key.store]} lists: ${g.prerequisites.join(", ")}` : "";
      files.push(info(ICONS.stack, "What it needs", [missing ? `${missing} missing, see the top of this page` : "", found, store].filter(Boolean).join(" · ")));
    }
    if (inst) {
      const [verb, what, ask, done] = local
        ? ["Remove", "Remove from WGL", "It leaves WGL's list. Its files stay on your PC.", "removed from WGL"]
        : ["Uninstall", "Uninstall", `This deletes ${inst.path} and everything in it.`, "uninstalled"];
      files.push(
        info(
          ICONS.delete,
          what,
          local ? "Takes it off your list. Its files stay on your PC." : "Deletes the game's folder from this PC.",
          button(verb, async () => {
            if (!(await dialog({ title: `${verb} ${g.title}?`, body: ask, primary: verb }))) return;
            await act(async () => {
              await api.gameUninstall(key);
              toast(`${g.title} ${done}`);
              if (local) navigate({ page: "library" });
              else await load();
            });
          }),
        ),
      );
    }

    const section = (name: string, rows: HTMLElement[]) => (rows.length > 0 ? [h("div", { class: "section-title" }, name), ...rows] : []);
    swap(
      body,
      hero,
      ...notes,
      ...section("Playing", playing),
      ...section("Frame Modifications", modifications),
      ...section("Game Optimizer", tuning),
      ...section("Files", files),
      ...section("Account", names.length > 0 ? [info(ICONS.person, ownedByText(names))] : []),
    );
  }

  const about = { open: false, shown: false };
  let shown = ""; // what the main button did when last drawn
  let accounts: AccountInfo[] = [];
  let display: { modes: string[]; current: string | null } | null = null;
  let resolution: string | null = null;
  let frames: GameFramegen | null = null;
  let admin = false;
  let limiter = false;
  let running = false;
  let job: JobView | undefined;
  let last: GameDetail | null = null;
  let nvidia: "dlss" | "smooth" | null = null;
  let optimizer: Optimizer | null = null;
  let needed: Need[] | null = null;
  let tab: Pick<Settings["framegen"], "upscaling" | "generation"> = { upscaling: false, generation: "off" }; // the Frame Modifications tab's choices

  async function checkNeeds(): Promise<void> {
    needed = await api.gameNeeds(key).catch(() => null);
    if (last) draw(last);
  }

  async function load(): Promise<void> {
    try {
      running = (await api.gamesRunning()).includes(key);
      job = (await api.downloadsList()).find((j) => `${j.game.store}:${j.game.id}` === key && j.state !== "done");
      accounts = await api.accountsList();
      // Resolution choices are extras: if they can't be read, the page still opens without them.
      display = await api.displayModes().catch(() => null);
      resolution = await api.gameResolutionGet(key).catch(() => null);
      admin = await api.gameAdminGet(key).catch(() => false);
      frames = await api.gameFramegenGet(key).catch(() => null);
      limiter = await api.limiterSupported().catch(() => false);
      tab = await api.settingsGet().then((s) => s.framegen).catch(() => tab);
      last = await api.gameDetail(key);
      draw(last);
      // These look through the game's folder, which can take a moment.
      if (last.entry.installed) {
        void api.gameOptimizer(key).then((found) => {
          optimizer = found;
          if (last) draw(last);
        }).catch(() => {});
        void checkNeeds();
      }
      void api.gameNvidia(key).then((found) => {
        if (found === nvidia) return;
        nvidia = found;
        if (last) draw(last);
      }).catch(() => {});
    } catch (e) {
      swap(
        body,
        card({ icon: icon(ICONS.error, "icon card-icon"), primary: "Couldn't open this game", secondary: errText(e), extraClass: "error", right: [button("Back to Library", () => navigate({ page: "library" }))] }),
      );
    }
  }

  load();
  if (!descriptions.has(key)) {
    api
      .gameDescription(key)
      .then((text) => {
        descriptions.set(key, text);
        if (text && last) draw(last);
      })
      .catch(() => {});
  }
  const redraw = () => last && draw(last);
  window.addEventListener("wgl:starting", redraw);
  // Back from installing what was missing.
  const back = () => needed?.some((n) => n.missing) && void checkNeeds();
  window.addEventListener("focus", back);
  const unlisten = unlistenAll([
    events.library(() => load()),
    events.accounts(() => load()),
    events.downloads((j) => {
      if (`${j.game.store}:${j.game.id}` !== key) return;
      const wasBusy = job?.state;
      job = j.state === "done" ? undefined : j;
      if (j.state === "done" || wasBusy !== j.state) load();
    }),
    events.running((game, isRunning) => {
      if (game !== key) return;
      running = isRunning;
      if (last) draw(last);
    }),
  ]);
  return () => {
    window.removeEventListener("wgl:starting", redraw);
    window.removeEventListener("focus", back);
    unlisten();
  };
};
