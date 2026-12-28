# Using Kybisis in a TypeScript or JavaScript app

> Experimental. Nothing is published on npm yet, and stored data may become unreadable with any change
> of the protocol. Build the files yourself: `npm ci && npm run build -w js`.

| File | For |
|---|---|
| `js/dist/modules/index.js` | Web apps. About 220 KB, 80 KB compressed. Exporting and the camera load when they are used. |
| `js/dist/kybisis.js` | Userscripts and pages without modules. One file with everything, about 360 KB, that defines `Kybisis`. |

## An app with a list

```ts
import { Kybisis, panel } from "./kybisis/index.js";

const sync = await Kybisis.open({
  app: "org.example.films",             // never changes, and is the same on all platforms
  relay: "https://sync.example.org",    // the server that helps with codes
  deviceName: "Living room TV",
});

const films = sync.collection<{ title: string; seen?: boolean }>("films");
films.subscribe((items) => draw(items));          // now, and after every change from anywhere
await films.put("tt0089881", { title: "Ran" });   // stored on this device when this resolves
await films.patch("tt0089881", { seen: true });

const settings = panel(sync);                     // everything the user needs, as one element
document.querySelector("#sync")!.append(settings.element);
```

The app works without a server. The user connects a device in the panel when they want to.

The panel first asks whether another device is connected already. If not, this one makes the vault. With
[`create = "open"`](server.md) that takes nothing but the server's address. Otherwise the panel asks for a setup
link from the server. If the user says yes on two new devices, one shows digits, the other types them, and they
make the vault together. Of two new devices, a phone or computer gets to manage a television. Set
`isShared` in the options if the app knows better than the browser's name what it runs on.

A server lets in only the web pages it knows. Whoever runs it lists the app's address under
[`browser_origins`](server.md). Userscripts do not need that.

## Live or not

An app looks for changes when it opens, when the user comes back to it, whenever it changes something itself, and
about once an hour in between. That is enough for favourites and settings, and costs next to nothing.

With `isLive: true` in the options, changes from other devices arrive within a second while the page is visible.
For that, a request is open all the time, about 72 an hour. Use it where people watch the same list on two screens.
Where it matters only at one moment, call `sync.sync()` instead.

## What to know

- **An edit is done when it is stored here.** Sending it is another matter, and `sync.status` tells about
  it: `pending` counts what the server does not have yet. Do not show "synced" because `put` returned.
- **IDs should come from what the record is about,** such as a film's number. Two devices that add the same
  film then have one record. Use random IDs where two records may have the same content.
- **Fields merge one by one.** If two devices change different fields of a record, both changes stay. If
  they change the same field, the later one stays, and the other is in `sync.recent()` on the device
  that made it.
- **Deleting wins over editing.** An edit from a device that did not know of the deletion yet does not
  bring the record back. `put` after the deletion does. `patch` then fails, and `recreate` is `put` for
  deleted records only.
- **There is no schema.** The library does not check what the fields of a record are. Versions of an app
  that know a field keep it, and so do versions that do not. Add new fields with new names, treat
  missing ones as normal, and use another `app` for content that older versions must not touch.
- **`batch`** stores several edits as one step, which Undo takes back as one. If its callback is `async`, it is
  stored when that has finished, or not at all if it fails. Other devices can still see
  the parts at different moments.
- **What `get`, `list` and `subscribe` give** is shared: everyone who reads a record gets the same object until
  the record changes. Do not change it. To edit a copy, take `structuredClone(item.fields)`.
- **One edit** can have up to 64 KiB, however many fields it changes. `put` fails with an `EditError` above that.
  How much a vault holds is up to the server.

## Earlier times

The library keeps what records were before they changed, whichever device changed them. It makes a restore
point before the first change of an hour, and before connecting, importing and restoring. An app needs to do
nothing for that. The panel has it under "Earlier versions".

```js
const [newest] = sync.points();                 // { id, atMs, why }, newest first
const different = sync.differences(newest.id);  // [{ collection, id, then, now }]
await sync.restore(newest.id, different.filter((d) => d.collection === "favorites"));
```

- Without a second argument, `restore` takes everything back, and that also deletes what was added since.
  Show what would change, and let the user choose.
- A restore is a new edit. It reaches the other devices, and it makes a restore point first, so it can be
  taken back.
- Restore points stay on the device that made them. They are not synced or exported, and a new device has
  none. Clearing the site's data deletes them.
- All points of the last day are kept, then one for each day, up to 60 points and about 1 MiB. With
  `UserscriptStore` it is 128 KiB, because every change writes everything again. The oldest go first.
- They hold what was deleted, secrets too, until they make room for newer ones. `sync.forgetPoints()`
  deletes all of them at once.

## When the vault moves

An administrator can [move the vault to another server](server.md#moving-to-another-server), for now with a
native device or the command line. This library follows by itself. While `status.state` is `moving`, changes wait
here.

A page may not be allowed to use the new server. Then `status.movedTo` has its address, and everything stays
here until it works. The server needs the page under `browser_origins`, the page's own content security policy has
to name it, an extension has to ask the user for permission, and a userscript needs a `@connect` line. The panel
shows the address.

## Two vaults

If both devices have a vault already, connecting them ends with `two vaults`. One of them can leave its own with
`disconnect()` and then connect: what the app shows there becomes part of the other vault, and the vault it left stays
as it is for its other devices. The panel offers this. If both have a record with the same ID, each field keeps its
later value. Deletions do not come along, except when a device comes back to the vault it left. A record that was
deleted in the other vault stays deleted there.

## The password

The server has a password, so that strangers cannot fill it. Only the first device of an app needs it. The panel asks
for it, or the app knows it already:

```js
const sync = await Kybisis.open({ app: "org.example.films", relay: "https://sync.example.org", password: "..." });
```

- The user of the first device then only says that it is the first one.
- Whoever has the app can find the password in it, and on a web page everyone can. It makes new vaults, ten at once
  from one address and then one every ten minutes. It never opens a vault that exists. If somebody misuses it,
  change it on the server: connected devices go on.
- Keep it out of public source code. Put it in while building.
- An app whose source is open needs none. Leave it out, and the user of the first device is asked for the password or a
  one-time link from `kybisis link`. That happens once for each app. From then on each device has a key of its own, which
  can be taken away from it, and nothing in the app is worth finding.
- Another server gets nothing that it could use here, also if the user enters its address.

## The panel

`panel(sync, { language, remote, describe })` returns an element. It speaks English and Hungarian, works
with a remote control's arrow keys, and follows the user's dark mode. Call `close()` when the page with
it goes away. Colours can be set from outside:

```css
.sync { --kybisis-accent: #7a3fb0; --kybisis-on-accent: #fff; --kybisis-background: #fff; --kybisis-ink: #222; }
```

It works under a content security policy without `unsafe-inline`, except in browsers before Chromium 73,
where it then has no style. The policy needs `connect-src` with the address of the server.

An app that draws its own screens can use `Connecting`, which has the same steps without any drawing. For the access
code, `sync.recoverySheet` is the present one, to show whenever the user wants. It is `undefined` if there is none, or
if another device made it: `sync.hasRecoverySheet` tells the two apart. `newRecoverySheet()` ends the present one, so
ask first.

On a television, `settings.focus()` puts the focus into the panel when the user moves to it, and the arrow
keys that lead out of it are left to the app.

## Userscripts

Not tried in a real manager yet.

```js
// ==UserScript==
// @name     Favourites
// @match    https://films.example/*
// @require  <where you host kybisis.js>
// @grant    GM.getValue
// @grant    GM.setValue
// @grant    GM.deleteValue
// @grant    GM.listValues
// @grant    GM.xmlHttpRequest
// @grant    GM_addValueChangeListener
// @connect  sync.example.org
// ==/UserScript==

(async () => {
  const manager = {
    getValue: GM.getValue, setValue: GM.setValue, deleteValue: GM.deleteValue, listValues: GM.listValues,
    xmlHttpRequest: GM.xmlHttpRequest,
    // Without this one, tabs hear of each other a few seconds later.
    addValueChangeListener: typeof GM_addValueChangeListener === "function" ? GM_addValueChangeListener : undefined,
  };
  const host = Kybisis.userscriptHost(manager);
  const sync = await Kybisis.Kybisis.open({
    app: "org.example.favourites",
    relay: "https://sync.example.org",
    host,
    store: new Kybisis.UserscriptStore(manager, "favourites", host),
  });
})();
```

Read [what a userscript cannot protect](platforms.md#userscripts) first. Do not put `sync` on `window`, and
connect devices on a site that you trust.
