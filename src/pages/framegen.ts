import { api, type FgMode, type Settings } from "../api";
import { dropdown } from "./dropdown";
import { card, errText, h, icon, ICONS, saveSettings, setToggle, toggleSwitch, type PageRender } from "./page";

const SHARPNESS: [string, string][] = [
  ["0", "Off"],
  ["25", "Low"],
  ["50", "Medium"],
  ["75", "High"],
  ["100", "Maximum"],
];

export const GENERATION: [FgMode, string][] = [
  ["dynamic", "Dynamic (picks for you)"],
  ["x1.5", "1.5×"],
  ["x2", "Up to 2×"],
  ["x3", "Up to 3×"],
  ["x4", "Up to 4×"],
];
/** Modes that add few frames, each with a switch of its own. Only one mode can run at a time. */
export const LIGHT: [mode: FgMode, name: string, what: string][] = [
  ["fidelity", "Fidelity generation", "One generated frame after every 2 to 4 real ones, so nearly everything you see is the game's own picture. Motion is less smooth than with frame generation."],
  ["hitch", "Hitch filler", "Generated frames only where the game misses one, to hide stutter. Your frame rate stays the same, and the picture comes about three quarters of a frame later. Helps with short hitches, not long freezes."],
];
export const isFull = (mode: FgMode) => GENERATION.some(([m]) => m === mode);

const FEWER = "WGL uses fewer, or pauses, when they wouldn't fit on your screen: 2× needs a game at half its refresh rate or below, 3× a third and 4× a quarter.";
const modeText = (mode: FgMode) =>
  mode === "dynamic" ? `Shows as many frames as fit on your screen, up to 4×, and eases off when your graphics card is full. ${FEWER}` : `The most WGL shows for each of the game's own frames. ${FEWER}`;

let lastMode: FgMode = "dynamic"; // what the switch turns back on

export const renderFrameGen: PageRender = (el) => {
  const own = h("div", { class: "cards" });
  const tag = (text: string) => h("span", { class: "tag" }, text);
  el.append(
    h("h1", {}, "Frame Modifications"),
    own,
    h("div", { class: "cards" },
      h("div", { class: "section-title" }, "Good to know"),
      card({
        icon: icon(ICONS.info, "icon card-icon"),
        primary: "How to use it",
        secondary:
          "Run the game in windowed or borderless mode. For more frames per second, set it to a smaller window, like 1280 × 720, and let upscaling fill your screen. In many Unreal Engine games WGL sets that window for you. Switching away from the game hides it. Both add a little input delay. Extra frames pause while a game runs under 20 fps, because they would only slow it down further.",
      }),
      card({
        icon: icon(ICONS.info, "icon card-icon"),
        primary: "Works with any game",
        secondary: "Rev11 works on the game's picture, so games don't need to support it and their files aren't changed.",
      }),
    ),
  );

  const upscale = "Fills your screen with the game and sharpens it with AMD FSR.";
  const smoother = "Shows generated frames between the game's real ones, so motion looks smoother.";
  void (async () => {
    let settings: Settings;
    let supported: boolean;
    let hasNvidia: boolean;
    try {
      [settings, supported, hasNvidia] = await Promise.all([api.settingsGet(), api.framegenSupported(), api.nvidiaSupported()]);
    } catch (e) {
      own.replaceChildren(h("p", { class: "empty" }, errText(e)));
      return;
    }
    const save = (change: Partial<Settings["framegen"]>) => saveSettings((s) => Object.assign(s.framegen, change));
    const { upscaling, sharpness, generation, nvidia, occlusion, adaptive, text_guard, out_of_view } = settings.framegen;
    if (isFull(generation)) lastMode = generation;
    const bolt = () => icon(ICONS.bolt, "icon card-icon");
    /** Cards that unfold while a switch is on. */
    const fold = (open: boolean, ...cards: HTMLElement[]) => {
      const inner = h("div", { class: "cards" }, ...cards);
      const el = h("div", { class: "fold" }, inner);
      const set = (on: boolean) => {
        el.classList.toggle("open", on);
        inner.inert = !on;
      };
      set(open);
      return { el, set };
    };
    const onOff = (primary: string, secondary: string, on: boolean, change: (on: boolean) => Partial<Settings["framegen"]>) =>
      card({ primary, secondary, right: [toggleSwitch(on, (on) => save(change(on)), primary)] });
    const upscalingMore = fold(
      supported && upscaling,
      card({ primary: "Sharpness", secondary: "How much detail WGL brings back after upscaling.", right: [dropdown(SHARPNESS, String(sharpness), (v) => save({ sharpness: Number(v) }), "Sharpness")] }),
    );
    const about = h("span", {}, modeText(lastMode));
    const generationMore = fold(
      supported && isFull(generation),
      ...(hasNvidia
        ? [onOff("Use NVIDIA's instead", "Your graphics card has frame generation of its own. Games with DLSS Frame Generation use that: turn it on in the game's graphics settings. For other games, WGL turns on NVIDIA Smooth Motion, which shows up to twice the frames. Turn this off to always use WGL's.", nvidia, (on) => ({ nvidia: on }))]
        : []),
      card({
        primary: hasNvidia ? "Frames shown by WGL's own" : "Frames shown",
        secondary: about,
        right: [
          dropdown(GENERATION, lastMode, (v) => {
            lastMode = v as FgMode;
            about.textContent = modeText(lastMode);
            choose(lastMode);
          }, "Frames shown"),
        ],
      }),
    );
    const full = toggleSwitch(isFull(generation), (on) => choose(on ? lastMode : "off"), "WGL Frame Generation");
    const light = LIGHT.map(([mode, name]) => toggleSwitch(generation === mode, (on) => choose(on ? mode : "off"), name));
    /** Turning one on turns the others off. */
    function choose(mode: FgMode): void {
      setToggle(full, isFull(mode));
      generationMore.set(isFull(mode));
      LIGHT.forEach(([m], i) => setToggle(light[i], m === mode));
      void save({ generation: mode });
    }
    const needs = () => tag("Needs a newer Windows");
    own.replaceChildren(
      h("div", { class: "section-title" }, "Rev11: WGL's own"),
      card({
        icon: bolt(),
        primary: "WGL Upscaling",
        secondary: `${upscale} Each game can follow this or choose its own on its page.`,
        right: [supported ? toggleSwitch(upscaling, (on) => (upscalingMore.set(on), save({ upscaling: on })), "WGL Upscaling") : needs()],
      }),
      upscalingMore.el,
      card({
        icon: bolt(),
        primary: "WGL Frame Generation",
        secondary: `${smoother} Works with or without upscaling. On its page, each game can choose its own, with a frame target and a focus area.`,
        right: [supported ? full : needs()],
      }),
      generationMore.el,
      ...LIGHT.map(([, name, what], i) => card({ icon: bolt(), primary: name, secondary: `${what} Runs instead of frame generation.`, right: [supported ? light[i] : needs()] })),
      ...(supported ? [h("div", { class: "section-title" }, "Picture quality of generated frames"),
      onOff("Text guard", "Finds text and menus that stay in place while the picture moves, and always takes them from real frames.", text_guard, (on) => ({ text_guard: on })),
      onOff("Fill in hidden areas", "Draws what a moving thing uncovers from the frame that shows it, so edges smear less.", occlusion, (on) => ({ occlusion: on })),
      onOff("Follow fast movement", "Looks further when the picture moves fast, like a quick camera turn, and does less work when it's slow.", adaptive, (on) => ({ adaptive: on })),
      ] : []),
      h("div", { class: "section-title" }, "Power"),
      card({
        icon: bolt(),
        primary: "Out-of-view savings",
        secondary: "While you're in another window, Windows runs the game in its efficiency mode, so it uses less power and leaves more for what you're doing. The game may run slower until you switch back.",
        right: [toggleSwitch(out_of_view, (on) => save({ out_of_view: on }), "Out-of-view savings")],
      }),
    );
  })();
};
