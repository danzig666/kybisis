# Kybisis list

An extension for Chrome and Firefox that saves pages to a list, and that can share your bookmarks between
browsers. All of it goes through a [server](../docs/server.md) of your own, end-to-end encrypted. It also shows
how an extension can use Kybisis.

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

## Bookmarks

They are shared once you turn that on under "Whole list and devices", in every browser that takes part. The
browser asks for the permission then.

- The first time, the bookmarks of all browsers are put together. One that is in the same folder with the same
  title and address in two browsers is taken for the same.
- If more than 20 bookmarks and more than a quarter of all are gone at once, nothing more is shared until you say
  whether you meant that.
- If a bookmark is deleted in one browser and changed in another at the same time, it is deleted. "Earlier
  versions" can bring it back.
- What was put into a folder that somebody else deleted goes to "Other bookmarks".
- Chrome has no bookmarks menu. What is in Firefox's is in the folder "Bookmarks Menu" there. Chrome does not show
  Firefox's separators.
- Tags, keywords, dates and icons are not shared, nor are Firefox's saved searches and bookmarks with more than
  16 KiB of text.
- **Do not use it together with the browser's own bookmark sync.** Bookmarks could appear twice.
- The server allows 1 MiB per vault unless you [raise it](../docs/server.md). In a test, about 2,400 bookmarks with
  long addresses filled that.

[`bookmarks.ts`](src/bookmarks.ts) compares the browser, the shared records and what both were when they last
agreed. So it does not matter if an event gets lost or if the browser ends it halfway.

## How it works

The browser ends the extension's background whenever it likes. So [`worker.ts`](src/worker.ts) keeps nothing in
variables: everything is in IndexedDB, and alarms wake it again.

`npm test -w extension` needs Chrome, uses Firefox if `geckodriver` is there, and needs
`cargo build -p kybisis-server -p kybisis-client`.
