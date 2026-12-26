// Repeats random histories from the Rust implementation, one JSON object on each line of the input:
//
//   cargo run --release -p kybisis-fixtures -- --histories 2000 --seed 1 | node js/test/histories.ts
//
// With `--exchanges`, the devices also talk to a model of the service, and are stored after every step.

import { createInterface } from "node:readline";

import { replay, replayExchange } from "../src/fixtures.ts";
import { stored } from "./stored.ts";

let [histories, steps, failed] = [0, 0, 0];
for await (const line of createInterface({ input: process.stdin })) {
  const history = JSON.parse(line);
  histories++;
  steps += history.steps.length;
  const difference = history.vault ? replayExchange(history, stored(25)) : replay(history);
  if (difference === undefined) continue;
  failed++;
  if (failed <= 10) console.error(difference);
}
console.log(`${histories} histories, ${steps} steps, ${failed} histories differ`);
process.exitCode = failed > 0 || histories === 0 ? 1 : 0;
