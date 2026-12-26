# Platforms

TVs are the hardest device to type on, so they shape the connection flow. They are only one of the
targets. Nothing in the protocol depends on the kind of device.

There are two implementations of the client. Everything else is a thin layer over one of them.

| Platform | Client | Local storage | Background sync | State |
|---|---|---|---|---|
| Web page | TypeScript | IndexedDB | No, only while open | [Done](apps.md), tested in Chrome |
| Chrome and Firefox extension | TypeScript | IndexedDB | Alarms wake it | [Works](../extension), not published |
| Userscript | TypeScript | Userscript manager's storage | No, only while a matching page is open | [Done](apps.md#userscripts), not yet tried in a real manager |
| Android | Rust through UniFFI (Kotlin) | App files | Scheduled work | [Works](native.md#kotlin-on-android) in tests on a computer, not yet tried on a device |
| iOS and iPadOS | Rust through UniFFI (Swift) | App files, Keychain | When the system allows it | Not in the plan yet |
| Windows, macOS, Linux | Rust, or C | App files | While the app runs | [Done](native.md), without a finished interface |
| Command line | Rust | App files | On request | [Done](../crates/client) |
| TV app, web based | TypeScript | IndexedDB | No, only while open | Done, not yet tried on a TV |
| TV app, native | Rust, or C | App files | While the app runs | [Done](native.md), only a probe has run on a TV |

CI builds the core for iOS, Android, WebAssembly and 32-bit ARM Linux, and the whole native client for the last. That shows it compiles there,
not that a client works there.

## What every platform has to provide

The core does no I/O. The host supplies these, and nothing more:

1. **Storage** that commits several values at once, or a way to emulate it.
2. **HTTPS** requests with certificate checks. Trust in the server depends on it.
3. **Secure random bytes.** Without them the client must refuse to run.
4. **Time**, right or wrong. A verified server response corrects it.
5. **One writer** per device identity.

## Browsers

Old TV engines set the floor: Chromium 68. It has `BigInt`, which the cryptography needs, but not the
WebCrypto algorithms, and pages without HTTPS have no WebCrypto at all. The TypeScript client therefore
uses JavaScript cryptography only, and no WebAssembly. A hosted page is
as trustworthy as the server that delivers its code. An installed extension or app is better.

## Userscripts

A script for Tampermonkey, Violentmonkey or Greasemonkey should be able to sync its settings or
lists like any other app, by including the TypeScript client with `@require` or in its own bundle.

| Limit | Consequence |
|---|---|
| IndexedDB belongs to the website, not to the script | Keep all state in the manager's storage (`GM.getValue`, `GM.setValue`). Never in the site's own storage, where the site could read it. |
| That storage has no transactions | Every value is written once and never changed. A tab first writes its new state, then deletes its earlier one. |
| The same script runs in many tabs and on many sites at once | Each tab writes only its own values, as an author of its own, and merges what it finds from the others. No tab waits for another one. |
| The site's security policy can block requests | Use `GM.xmlHttpRequest` with a `@connect` line for the storage server. |
| Some sites forbid WebAssembly and `eval` | The client uses neither. |
| The site can change and read the page | Show codes and confirmations in a closed shadow root, and prefer the manager's menu for "Connect a device". Never put keys, codes or the client object on `window`. |
| There is no background | Sync when a page opens, after an edit and when the tab becomes visible. |

A shadow root is a separation, not a wall. A hostile site can still cover the interface or watch
keys. Scripts that match every site should do their pairing on one trusted page.

A lease for one writing tab was the alternative. It would need a clock and an atomic write, and the
managers promise neither. The price is that every opened page that edits is a new author, and
each author that deletes a record adds a component to that record's deletion vector for good.
[`userscript.ts`](../js/src/userscript.ts) has the rules. [Tests](../js/test/userscript.test.ts) run several tabs
against storage that delivers values late and in any order, and [another one](../js/browser/engines.test.ts)
runs a script on two sites whose policy forbids every connection. The [probe](../prototypes/probe) builds a
userscript that measures storage and cryptography in a real manager.
