import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import encodeQR from "qr";

import { Server } from "../service/server.ts";
import { Site } from "./browser.ts";

/** A film of one picture: a screen with a code on it, in the format that Chrome plays as a camera. */
function film(text: string): Buffer {
  const [width, height] = [640, 480];
  const code = encodeQR(text, "raw", { border: 3 });
  const dot = Math.floor(400 / code.length);
  const [left, top] = [(width - dot * code.length) / 2, (height - dot * code.length) / 2];
  const light = Buffer.alloc(width * height, 90);
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const dark = code[Math.floor((y - top) / dot)]?.[Math.floor((x - left) / dot)];
      if (dark !== undefined) light[y * width + x] = dark ? 30 : 220;
    }
  }
  const frame = Buffer.concat([Buffer.from("FRAME\n"), light, Buffer.alloc((width * height) / 2, 128)]);
  return Buffer.concat([Buffer.from(`YUV4MPEG2 W${width} H${height} F10:1 Ip A1:1 C420jpeg\n`), frame, frame]);
}

test("the camera reads a code, and is off afterwards", async () => {
  const server = await Server.start();
  const dir = mkdtempSync(join(tmpdir(), "kybisis-film-"));
  const file = join(dir, "code.y4m");
  writeFileSync(file, film(await server.link()));
  const site = await Site.open(server.origin, [
    "--use-fake-device-for-media-stream",
    `--use-file-for-fake-video-capture=${file}`,
  ]);
  try {
    const context = await site.device();
    const query = { name: "a", relay: server.origin };
    // Without permission, the panel says what to do instead.
    const refused = await site.page(context, query);
    await refused.evaluate(() => {
      navigator.mediaDevices.getUserMedia = () => Promise.reject(new DOMException("no", "NotAllowedError"));
    });
    await refused.getByRole("button", { name: "Start syncing" }).click();
    await refused.getByRole("button", { name: "Yes, connect to it" }).click();
    await refused.getByRole("button", { name: "Scan with the camera" }).click();
    await refused.locator("section").getByText("The camera can't be used.").waitFor();
    await refused.close();

    await context.grantPermissions(["camera"]);
    const page = await site.page(context, query);
    await page.evaluate(() => {
      const { mediaDevices } = navigator;
      const ask = mediaDevices.getUserMedia.bind(mediaDevices);
      mediaDevices.getUserMedia = async (what) => ((window as any).stream = await ask(what));
    });
    await page.getByRole("button", { name: "Start syncing" }).click();
    await page.getByRole("button", { name: "Yes, connect to it" }).click();
    await page.getByRole("button", { name: "Scan with the camera" }).click();
    await page.locator("section").getByText("Now connect your other devices").waitFor();
    const states = await page.evaluate(() => (window as any).stream.getTracks().map((t: MediaStreamTrack) => t.readyState));
    assert.deepEqual(states, ["ended"]);
    assert.deepEqual(site.errors, []);
  } finally {
    await site.close();
    await server.stop();
    rmSync(dir, { recursive: true, force: true });
  }
});
