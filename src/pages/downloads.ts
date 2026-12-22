import { api, events, unlistenAll, type JobView } from "../api";
import { formatBytes, formatEta, formatSpeed } from "../format";
import { navigate } from "../router";
import { animate, button, errText, h, icon, iconButton, ICONS, POP, swap, toast, type PageRender } from "./page";

function detail(j: JobView): string {
  const amount = j.bytes_total > 0 ? `${formatBytes(j.bytes_done)} of ${formatBytes(j.bytes_total)}` : formatBytes(j.bytes_done);
  switch (j.state) {
    case "active": {
      const verb = j.kind === "repair" ? "Verifying" : j.kind === "update" ? "Updating" : "Downloading";
      const parts = [verb, j.speed_bps > 0 ? formatSpeed(j.speed_bps) : null, j.eta_secs !== null ? `${formatEta(j.eta_secs)} left` : null, amount];
      return parts.filter(Boolean).join(" · ");
    }
    case "queued":
      return `Queued · ${amount}`;
    case "paused":
      return j.error ? `Paused: ${j.error} · ${amount}` : `Paused · ${amount}`;
    case "failed":
      return `Failed: ${j.error ?? "unknown error"}`;
    case "done":
      return j.kind === "repair" ? "Verified" : j.kind === "update" ? "Updated" : `Installed · ${formatBytes(j.bytes_total)}`;
  }
}

function act(p: Promise<unknown>): void {
  p.catch((e) => toast(errText(e), true));
}

const waiting = (j: JobView) => j.state === "queued" || j.state === "paused" || j.state === "failed";

type JobCard = { el: HTMLElement; state: JobView["state"]; update: (j: JobView) => void };

/** A job's card, for as long as it stays in this state. */
function jobCard(j: JobView): JobCard {
  const line = h("div", { class: "secondary" });
  const bar = h("div");
  const update = (j: JobView) => {
    line.textContent = detail(j);
    bar.style.width = `${(j.bytes_total > 0 ? Math.min(100, (j.bytes_done / j.bytes_total) * 100) : 0).toFixed(1)}%`;
  };
  update(j);
  const controls: HTMLElement[] = [];
  if (j.state === "active" || j.state === "queued") controls.push(iconButton(ICONS.pause, "Pause", () => act(api.downloadsPause(j.id))));
  if (j.state === "paused" || j.state === "failed") controls.push(iconButton(ICONS.play, j.state === "failed" ? "Retry" : "Resume", () => act(api.downloadsResume(j.id))));
  if (j.state !== "done")
    controls.push(
      iconButton(ICONS.cancel, "Cancel (keeps downloaded files)", () =>
        act(api.downloadsCancel(j.id).then(() => window.dispatchEvent(new Event("wgl:downloads-reload")))),
      ),
    );

  const c = h(
    "div",
    { class: `card job ${j.state}${j.state === "failed" ? " error" : ""}`, "data-key": String(j.id) },
    icon(j.state === "failed" ? ICONS.error : ICONS.download, "icon card-icon"),
    h(
      "div",
      { class: "text" },
      h("div", { class: "primary" }, j.title),
      line,
      j.state !== "done" ? h("div", { class: `progress${j.state === "paused" ? " paused" : ""}` }, bar) : null,
    ),
    h("div", { class: "controls" }, ...controls),
  );
  c.addEventListener("click", (e) => {
    if ((e.target as HTMLElement).closest("button")) return;
    navigate({ page: "game", param: `${j.game.store}:${j.game.id}` });
  });
  if (waiting(j)) {
    c.draggable = true;
    c.addEventListener("dragstart", (e) => {
      e.dataTransfer!.setData("text/plain", String(j.id));
      c.classList.add("dragging");
    });
    c.addEventListener("dragend", () => c.classList.remove("dragging"));
  }
  return { el: c, state: j.state, update };
}

export const renderDownloads: PageRender = (el) => {
  const jobs = new Map<number, JobView>();
  let cards = new Map<number, JobCard>();
  const listEl = h("div", { class: "cards" });
  const queueTitle = h("div", { class: "section-title" }, "Up next");
  const doneTitle = h("div", { class: "section-title row" }, h("span", {}, "Completed"), button("Clear", () => act(api.downloadsClearDone().then(load))));
  const empty = h("p", { class: "empty" }, "Nothing downloading. Install a game from your Library.");
  let pending = false;

  // Drop among the waiting ones to reorder.
  listEl.addEventListener("dragover", (e) => e.preventDefault());
  listEl.addEventListener("drop", (e) => {
    e.preventDefault();
    const id = Number(e.dataTransfer!.getData("text/plain"));
    const queue = [...listEl.querySelectorAll<HTMLElement>('.card[draggable="true"]')];
    let index = queue.findIndex((c) => e.clientY < c.getBoundingClientRect().top + c.offsetHeight / 2);
    if (index < 0) index = queue.length;
    // Position counts unfinished jobs; the active ones come first.
    const activeCount = [...jobs.values()].filter((j) => j.state === "active").length;
    const from = queue.findIndex((c) => Number(c.dataset.key) === id);
    if (from >= 0 && from < index) index -= 1;
    act(api.downloadsReorder(id, activeCount + index).then(load));
  });

  function draw(): void {
    pending = false;
    const all = [...jobs.values()];
    const old = cards;
    cards = new Map(
      all.map((j) => {
        const had = old.get(j.id);
        if (had?.state === j.state) {
          had.update(j); // the same card, so its bar glides and a click on it is never lost
          return [j.id, had];
        }
        const card = jobCard(j);
        if (had) card.el.querySelectorAll<HTMLElement>(".card-icon, .controls > *").forEach((part) => animate(part, POP));
        return [j.id, card];
      }),
    );
    const of = (list: JobView[]) => list.map((j) => cards.get(j.id)!.el);
    const queued = of(all.filter(waiting));
    const done = of(all.filter((j) => j.state === "done").reverse());
    swap(
      listEl,
      ...(all.length ? [] : [empty]),
      ...of(all.filter((j) => j.state === "active")),
      ...(queued.length ? [queueTitle, ...queued] : []),
      ...(done.length ? [doneTitle, ...done] : []),
    );
  }

  function schedule(): void {
    if (!pending) {
      pending = true;
      requestAnimationFrame(draw);
    }
  }

  async function load(): Promise<void> {
    jobs.clear();
    for (const j of await api.downloadsList()) jobs.set(j.id, j);
    draw();
  }

  el.append(h("h1", {}, "Downloads"), listEl);
  load();
  const reload = () => load();
  window.addEventListener("wgl:downloads-reload", reload);
  const unlisten = unlistenAll([
    events.downloads((j) => {
      jobs.set(j.id, j);
      schedule();
    }),
  ]);
  return () => {
    window.removeEventListener("wgl:downloads-reload", reload);
    unlisten();
  };
};
