# Platforms

TVs are the hardest device to type on, so they shape the connection flow. They are only one of the
targets. Nothing in the protocol depends on the kind of device.

There are two implementations of the client. Everything else is a thin layer over one of them.

| Platform | Client | Local storage | Background sync | State |
|---|---|---|---|---|
| Web page | TypeScript | IndexedDB | No, only while open | Formats done |
| Chrome and Firefox extension | TypeScript | IndexedDB | Alarms wake it | Planned, 0.6 |
| Userscript | TypeScript | Userscript manager's storage | No, only while a matching page is open | Formats done |
| Android | Rust through UniFFI (Kotlin) | App files, Keystore | Scheduled work | Planned, 0.7 |
| iOS and iPadOS | Rust through UniFFI (Swift) | App files, Keychain | When the system allows it | Not in the plan yet |
| Windows, macOS, Linux | Rust | App files, credential store | Yes | Core done |
| Command line | Rust | App files | On request | [Done](../crates/client), connecting with a file until 0.3 |
| TV app, web based | TypeScript | IndexedDB | No, only while open | Formats done |
| TV app, native | Rust through a C interface | App files | Yes, if the app may | Core done, probe run on a TV |

CI builds the core for iOS, Android, WebAssembly and 32-bit ARM Linux. That shows it compiles there,
not that a client works there.

## What every platform has to provide

The core does no I/O. The host supplies these, and nothing more:

1. **Storage** that commits several values at once, or a way to emulate it.
2. **HTTPS** requests with certificate checks. Trust in the server depends on it.
3. **Secure random bytes.** Without them the client must refuse to run.
4. **Time**, right or wrong. A verified server response corrects it.
5. **One writer** per device identity.

## Browsers

Old TV engines set the floor: Chromium 68, without `BigInt`, WebAssembly or the WebCrypto algorithms
that are needed. The TypeScript client therefore uses JavaScript cryptography only. A hosted page is
as trustworthy as the server that delivers its code. An installed extension or app is better.

## Userscripts

A script for Tampermonkey, Violentmonkey or Greasemonkey should be able to sync its settings or
lists like any other app, by including the TypeScript client with `@require` or in its own bundle.

| Limit | Consequence |
|---|---|
| IndexedDB belongs to the website, not to the script | Keep all state in the manager's storage (`GM.getValue`, `GM.setValue`). Never in the site's own storage, where the site could read it. |
| That storage has no transactions | Write the whole new state under a second key, then switch one small pointer to it. |
| The same script runs in many tabs and on many sites at once | Each tab gets its own replica ID and outbox, or one tab holds a lease with an expiry. Two tabs must never write as one replica. |
| The site's security policy can block requests | Use `GM.xmlHttpRequest` with a `@connect` line for the storage server. |
| Some sites forbid WebAssembly and `eval` | The client uses neither. |
| The site can change and read the page | Show codes and confirmations in a closed shadow root, and prefer the manager's menu for "Connect a device". Never put keys, codes or the client object on `window`. |
| There is no background | Sync when a page opens, after an edit and when the tab becomes visible. |

A shadow root is a separation, not a wall. A hostile site can still cover the interface or watch
keys. Scripts that match every site should do their pairing on one trusted page.

Whether a per-tab identity or a lease is better is open. An identity per tab is simpler but adds a
component to deletion vectors for every tab that ever deletes something. The
[probe](../prototypes/probe) builds a userscript that measures storage and cryptography in a real
manager.
