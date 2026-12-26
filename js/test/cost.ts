// What the storage for userscripts costs with several tabs open: node js/test/cost.ts [records]

import { Session } from "../src/session.ts";
import { UserscriptStore } from "../src/userscript.ts";
import { webHost } from "../src/web.ts";
import { Storage } from "./manager.ts";

const records = Number(process.argv[2] ?? 860);
const storage = new Storage(() => 1);
const pause = (ms: number) => new Promise((r) => setTimeout(r, ms));
const film = (n: number) =>
  new Map<string, string | number>([
    ["title", `A film with a name ${n}`],
    ["year", 1990 + (n % 30)],
    ["poster", `https://img.example.org/t/p/w500/${n}abcdefghijklmnop.jpg`],
    ["added", 1_700_000_000_000 + n],
  ]);
const open = () => Session.open(webHost, new UserscriptStore(storage.tab(), "t", webHost), "t");
const put = (session: Session, id: string, n: number) =>
  session.edit((replica, time, id16) => replica.put("films", id, film(n), id16(), time));

const tabs = [await open()];
await tabs[0]!.edit((replica, time, id16) => {
  for (let n = 0; n < records; n++) replica.put("films", `tt${n}`, film(n), id16(), time);
});
const start = performance.now();
while (tabs.length < 5) tabs.push(await open());
const size = Math.max(...[...storage.values.values()].map((v) => v.length));
console.log(`${records} records: opening ${((performance.now() - start) / 4).toFixed()} ms, document ${(size / 1024).toFixed()} KiB`);
for (const tab of tabs) await put(tab, "first", 0);
await pause(1500);
for (const count of [1, 10]) {
  const [volume, cpu] = [storage.volume, process.cpuUsage()];
  let stored = 0;
  for (let n = 0; n < count; n++) {
    const from = performance.now();
    await put(tabs[n % 5]!, `new ${n}`, n);
    stored += performance.now() - from;
    await pause(200);
  }
  await pause(1500);
  const { user, system } = process.cpuUsage(cpu);
  console.log(
    `${count} edits: stored after ${(stored / count).toFixed(1)} ms; each cost all five tabs ` +
      `${((user + system) / 1000 / count).toFixed()} ms of CPU and ${((storage.volume - volume) / 1048576 / count).toFixed(1)} MiB`,
  );
}
process.exit();
