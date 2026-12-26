# Browser probe

Checks whether an engine can run the pure JavaScript client: it runs all protocol fixtures, times
the cryptography and tries the available storage.

```sh
npm ci
npm run build -w prototypes/probe
```

| File in `dist/` | Use |
|---|---|
| `index.html` | One self-contained page. Serve it over HTTPS or from `localhost` and open it on the device. |
| `kybisis-probe.user.js` | The same as a userscript. Install it and open <https://example.org/>. |

The result is a table on the page. The storage line counts runs: reload, restart the browser or the
device, and look whether the count went on. The probe sends nothing anywhere.

The bundle is compiled for Chromium 68. `npm test -w prototypes/probe` also runs it under Node with
newer library functions removed. That finds missing functions, but does not replace a run on a real
old engine.
