# Kybisis list

An extension for Chrome and Firefox that saves pages to a list. Your devices share the list, end-to-end
encrypted, through a [server](../docs/server.md) of your own. It also shows how an extension can use Kybisis.

> Experimental, and not in the browsers' stores.

```
npm ci
npm run build -w extension
```

- **Chrome:** open `chrome://extensions`, turn on "Developer mode", choose "Load unpacked" and then
  `extension/dist/chrome`.
- **Firefox:** open `about:debugging#/runtime/this-firefox`, choose "Load Temporary Add-on" and then
  `extension/dist/firefox/manifest.json`. Firefox removes it when it closes.

Enter the address of the server under "Whole list and devices". The browser then asks whether the extension
may use it. Nothing has to be added to the server's `browser_origins`.

The browser ends the extension's background whenever it likes. So [`worker.ts`](src/worker.ts) keeps nothing in
variables: everything is in IndexedDB, and alarms wake it again.

`npm test -w extension` needs Chrome, uses Firefox if `geckodriver` is there, and needs
`cargo build -p kybisis-server -p kybisis-client`.
