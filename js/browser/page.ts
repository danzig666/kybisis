// The page of the browser tests: a small app with a list and the panel.

import { IndexedDbStore, Kybisis, panel } from "../src/index.ts";

const query = new URLSearchParams(location.search);
const list = document.querySelector("ul")!;

const start = async () => {
  const sync = await Kybisis.open({ app: "test", relay: query.get("relay")!, deviceName: query.get("name")!, isLive: true });
  const films = sync.collection<{ title: string }>("films");
  films.subscribe((items) => {
    list.textContent = "";
    for (const { fields } of items) list.appendChild(document.createElement("li")).textContent = fields.title;
  });
  const drawn = panel(sync, { language: query.get("language") ?? "en", remote: query.has("remote") });
  document.querySelector("main")!.appendChild(drawn.element);
  return { sync, films, drawn };
};

declare global {
  interface Window {
    app: Promise<Awaited<ReturnType<typeof start>>>;
    IndexedDbStore: typeof IndexedDbStore;
  }
}
window.IndexedDbStore = IndexedDbStore;
if (query.has("name")) window.app = start();
