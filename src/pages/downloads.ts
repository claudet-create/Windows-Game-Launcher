import { api, events, unlistenAll, type JobView } from "../api";
import { formatBytes, formatEta, formatSpeed } from "../format";
import { navigate } from "../router";
import { button, errText, h, icon, iconButton, ICONS, toast, type PageRender } from "./page";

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

function jobCard(j: JobView, draggable: boolean): HTMLElement {
  const pct = j.bytes_total > 0 ? Math.min(100, (j.bytes_done / j.bytes_total) * 100) : 0;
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
    { class: `card job ${j.state}${j.state === "failed" ? " error" : ""}`, "data-id": String(j.id) },
    icon(j.state === "failed" ? ICONS.error : ICONS.download, "icon card-icon"),
    h(
      "div",
      { class: "text" },
      h("div", { class: "primary" }, j.title),
      h("div", { class: "secondary" }, detail(j)),
      j.state !== "done" ? h("div", { class: `progress${j.state === "paused" ? " paused" : ""}` }, h("div", { style: `width:${pct.toFixed(1)}%` })) : null,
    ),
    h("div", { class: "controls" }, ...controls),
  );
  c.addEventListener("click", (e) => {
    if ((e.target as HTMLElement).closest("button")) return;
    navigate({ page: "game", param: `${j.game.store}:${j.game.id}` });
  });
  if (draggable) {
    c.draggable = true;
    c.addEventListener("dragstart", (e) => {
      e.dataTransfer!.setData("text/plain", String(j.id));
      c.classList.add("dragging");
    });
    c.addEventListener("dragend", () => c.classList.remove("dragging"));
  }
  return c;
}

export const renderDownloads: PageRender = (el) => {
  const jobs = new Map<number, JobView>();
  const activeEl = h("div", { class: "cards" });
  const queueEl = h("div", { class: "cards" });
  const doneEl = h("div", { class: "cards" });
  const queueTitle = h("div", { class: "section-title" }, "Up next");
  const doneTitle = h("div", { class: "section-title row" }, h("span", {}, "Completed"), button("Clear", () => act(api.downloadsClearDone().then(load))));
  const empty = h("p", { class: "empty" }, "Nothing downloading. Install a game from your Library.");
  let pending = false;

  // Drop onto the queue list to reorder.
  queueEl.addEventListener("dragover", (e) => e.preventDefault());
  queueEl.addEventListener("drop", (e) => {
    e.preventDefault();
    const id = Number(e.dataTransfer!.getData("text/plain"));
    const cards = [...queueEl.querySelectorAll<HTMLElement>(".card")];
    let index = cards.findIndex((c) => e.clientY < c.getBoundingClientRect().top + c.offsetHeight / 2);
    if (index < 0) index = cards.length;
    // Position counts unfinished jobs; the active ones come first.
    const activeCount = [...jobs.values()].filter((j) => j.state === "active").length;
    const from = cards.findIndex((c) => Number(c.dataset.id) === id);
    if (from >= 0 && from < index) index -= 1;
    act(api.downloadsReorder(id, activeCount + index).then(load));
  });

  function draw(): void {
    pending = false;
    const all = [...jobs.values()];
    const active = all.filter((j) => j.state === "active");
    const queued = all.filter((j) => j.state === "queued" || j.state === "paused" || j.state === "failed");
    const done = all.filter((j) => j.state === "done").reverse();
    activeEl.replaceChildren(...active.map((j) => jobCard(j, false)));
    queueEl.replaceChildren(...queued.map((j) => jobCard(j, true)));
    doneEl.replaceChildren(...done.map((j) => jobCard(j, false)));
    queueTitle.style.display = queued.length ? "" : "none";
    doneTitle.style.display = done.length ? "" : "none";
    empty.style.display = all.length ? "none" : "";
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

  el.append(h("h1", {}, "Downloads"), empty, activeEl, queueTitle, queueEl, doneTitle, doneEl);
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
