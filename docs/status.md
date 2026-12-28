# Status

What each milestone of the [plan](implementation-plan.md) asks for, and what there is. A line counts
as done only if something in this repository, or a result recorded here, shows it.

## 0.0

| Asked for | State |
|---|---|
| UI prototype | Done: [`prototypes/connect`](../prototypes/connect) |
| Five people connect without help | **Open.** Needs five people. The prototype's README has the session sheet. |
| Feasibility on target hardware | Partly. See the measurements below. |
| Real target hardware completes a protected round trip | Partly. The native client did it on an LG C3 with webOS 10, which is newer than the plan's targets. **Open** for those, and for the web client on any TV. |
| Protocol draft | Done: [`spec/PROTOCOL.md`](../spec/PROTOCOL.md). It lists what is undecided. |
| Dependency selection | Done for what is built: [`dependencies.md`](dependencies.md) |
| Independent design review | **Open.** Needs a reviewer. The findings so far are the implementer's own: [`plan-review.md`](plan-review.md) |

## 0.1

| Asked for | State |
|---|---|
| Rust core, merge model | Done: [`crates/core`](../crates/core) |
| Simulator, replayable traces, trace reduction | Done: [`sim`](../sim) |
| Protocol fixtures | Done for encoding, merge, keys, envelopes, page digests, signed requests and messages, checked in Rust and TypeScript |
| Exhaustive small worlds | Done: every schedule of 7 actions in three small worlds, 3 × 2,097,152, no failures |
| Ten million randomized schedules, no unexplained failure | Done: 10,000,008 schedules over nine scenarios, no failures |
| Deliberately broken rules are noticed | Done: 11 rules. Random schedules find 7, directed tests cover the other 4. |

The ten million schedules can be repeated on GitHub with the *gate* workflow, or here:

```sh
cargo run --release -p kybisis-sim -- random --schedules 10_000_008 --seed 1000000000
cargo run --release -p kybisis-sim -- exhaustive --depth 7
```

These numbers say that the model and its checks agree. They say nothing about the parts that are
not modelled: HTTP, signatures, pairing and recovery. SQLite is covered below, in 0.2.

### An earlier run of the gate failed

The first run had 10 failures in the `removal-restore` scenario, all reported as an edit accepted
from a removed device. They have one cause. The service committed a removal, but only a *member*
heard of it, and the reply to the administrator was lost. Then the service was restored to a backup
from before the removal. The administrator still had an unresolved attempt and made the removal
again, but in between the removed device could write.

The check had counted the removal as complete from the moment any device heard of it. Now a removal
stands as long as the service or an administrator knows of it. Without a restore that is as strict
as before. The same seeds pass, and one of these schedules is kept as
`sim/regressions/removal-undone-by-restore.trace`. The protocol was not changed for this, so whoever
reviews it should decide whether they agree.

So there is a window: until the administrator's device has learned that a removal is complete, a
restore of the server can undo it. The user interface must not say "removed" before that.

## 0.2

| Asked for | State |
|---|---|
| SQLite server | Done: [`crates/server`](../crates/server). Random schedules of the simulator run against both the model and SQLite and must give the same answers. |
| HTTP, signed requests | Done, with [fixtures](../spec/fixtures/http.json) |
| Paging, pins | Done. 16 MiB arrive over a connection that breaks after every 3 MiB, with a new process each time. |
| Adjustable allowances | Done: default and per vault, in effect at once |
| Command line | Done for the server and for [a device](../crates/client). |
| Backup and restore | Done. Not in the plan's row, but the installer is of little use without it. |
| Standalone installation in under five minutes | Done with a test authority: 6 seconds on x86-64 and 5 on ARM from running the installer to a synced edit, on Ubuntu 24.04 in CI. CI fails above five minutes. **Open:** the same with a public DNS name and Let's Encrypt. |
| A vault grows beyond 1 MiB while connected | Done: `a_vault_grows_past_its_allowance_while_devices_are_connected` in [`end_to_end.rs`](../crates/server/tests/end_to_end.rs) |

The end-to-end tests run the real program. They also kill it while a device writes, lose answers,
repeat and alter requests, and restore a backup.

**Not tested:** power loss (only the death of the process), a full disk (only a simulated lack of
space), certificate renewal, Cloudflare Tunnel, and any Linux other
than Ubuntu 24.04. **Not built:** limits per address (except for connecting, new vaults and wrong passwords) or per vault, compression and removing a vault.

## 0.3

| Asked for | State |
|---|---|
| Removal | Done: the administrator's program, the service and the notes between them. The [formats](../spec/PROTOCOL.md#8-generation-changes) have fixtures, checked in Rust and TypeScript. |
| Repair of a vault the service has lost | Done |
| Device panel | The list and the operations are there, as `kybisis-client devices` and `remove`. **Open:** a panel. It comes with the first app. |
| Connecting by QR code | Done in the service and the command line, in either direction: [`connect.rs`](../crates/server/tests/connect.rs). The [exchange](../spec/PROTOCOL.md#14-connecting-devices) has fixtures, checked in Rust and TypeScript. **Open:** a review by someone else, and a camera or screen in an app. |
| Connecting by digits | Done in the service and the command line, with SPAKE2 on [P-256](plan-review.md#1-there-are-no-official-test-vectors-for-spake2-on-edwards25519). The four examples of RFC 9382 and own fixtures are checked in Rust and TypeScript. **Open:** a review by someone else, and a digit pad in an app. |
| Access code | Done in the service and the command line: [`recovery.rs`](../crates/server/tests/recovery.rs). The [formats](../spec/PROTOCOL.md#15-recovery-sheet) have fixtures, checked in Rust and TypeScript. **Open:** a review by someone else, and a sheet to print from an app. |
| Portable export | Done in the command line: [`archive.rs`](../crates/server/tests/archive.rs). The [content](../spec/PROTOCOL.md#16-exported-files) has fixtures. The Rust client opens a file from the age format's JavaScript library. **Open:** the same in an app. An import of 20,000 records takes 2 seconds on a PC, but the time grows with the square of the number. |
| Two computers and an offline third device pass the lifecycle, `create = "closed"` and restore tests | Done as far as removal goes, with separate programs' state on one computer: [`devices.rs`](../crates/server/tests/devices.rs). **Open:** on separate computers. |

Random schedules with removals and restores run against the model and SQLite and must give the same
answers, also for the notes and repairs.

## 0.4

| Asked for | State |
|---|---|
| Rust and TypeScript agree on fixtures | Done for every format there is |
| Rust and TypeScript agree on randomized state | Done for a device's copy of a vault: edits, clocks, held writes, sending, reading and repair. CI compares 1,000 new histories of 200 steps on every run, after every step. The same for the decisions in the exchange with the service, with 400 random exchanges on every run. |
| TypeScript SDK | Done: [what an app calls](apps.md), storage in IndexedDB and in userscript managers, connecting by QR code, link, digits or access code, undo, export and import. [Tests](../js/service) with the real server cover sharing a vault with the Rust client, editing before connecting, lost requests and answers, several tabs, a full vault, removing devices and restored services. They run on both kinds of storage. |
| Web UI | Done: a [panel](../js/src/panel.ts) in English and Hungarian for pointers, keyboards, screen readers and remote controls. [Tests](../js/browser) use it in Chrome, under a strict content security policy, with the library functions that Chromium 68 lacks removed, with a simulated camera, and as a userscript with a stand-in for its manager. **Open:** people who try it. |
| A private relay works without a shared service | Done: the web client uses the relay of the server it is told, and connects by link without any. |
| Two devices without a vault make one while connecting | Done where the server has `create = "open"`, in the command line and the web client. Elsewhere one of them first needs the password or a setup link. **Open:** when a phone or computer joins a television's vault later, the offer to let it manage the vault instead. |

## 0.5

| Asked for | State |
|---|---|
| Native SDK | Done: [what an app calls](native.md), in Rust and in C. [Tests](../crates/server/tests/app.rs) with the real server cover editing before connecting and during open requests, connecting with every step, restarts, removal, a restored service and closing at any moment. A [program in C](../crates/ffi/tests/app.c) connects two apps with digits on Linux, Windows and macOS, on Linux with checks for wrong uses of memory. **Open:** Undo, recent changes, export and import, and a finished interface. |
| Restoring an earlier time, all of it or chosen records. Not in the plan's table: the user asked for it. | Done in [Rust, C](native.md#earlier-times) and the command line, and in [TypeScript](apps.md#earlier-times) with its panel. Each device has its own restore points. Random edits, changes from elsewhere, replaced vaults and wrong clocks run against a model that knows what was there. With the real server, a restore takes back what another device did. In a real browser, chosen records come back on another one too. In rdtnative's simulator, a favourite and a setting that another device had changed come back on both. **Open:** a real television. |
| Native code on televisions | Partly: the library builds for 32-bit ARM with an old glibc. **Open:** running it on one. |
| A television pairs with a phone or the command line without typing, and with another television by digits | Done in a real television app, rdtnative, running in its simulator: two simulated televisions and the command line on one computer, over plain HTTP. The two connected by digits, and the command line joined by typing the number a television showed. Changes made offline, declining, removal by another device, a restored server and moving to another server worked too. **Open:** real televisions, a server with HTTPS, a phone, and in that app a QR code, an access code and managing devices. **Not tried in it:** suspending, reinstalling, a full disk and an interrupted first copy. A device that disconnects itself stays in the others' list until an administrator removes it. |
| Favourites, `admin_pub` and membership survive reboots | Done for restarts of the app, also when it is killed. **Open:** a real reboot. |

## 0.6

| Asked for | State |
|---|---|
| Chrome and Firefox extensions | An [extension](../extension) that saves pages to a list and shares bookmarks, with the panel for connecting devices. [Tests](../extension/test) load the packages into real browsers. They run with permission for the test server, so **not tested:** the browser's questions for permissions, and bookmarks along with a browser's own sync. **Open:** icons, encryption of the local copy with a key that scripts cannot read, and publishing in the browsers' stores. |
| Both browsers and the command line share one list across forced background termination | Chrome and Firefox each share a list with the command line, while the tests end the background at many moments, also in the middle of its work. Alarms send and fetch without an open page. The bookmarks of Chrome and Firefox are in one vault, also with both backgrounds ended. Thousands of random histories of three simulated browsers end the same everywhere, without a loss. **Open:** a browser that ends completely. |

## 0.7

| Asked for | State |
|---|---|
| Container image | [Done](server.md#in-a-container), without rights and with a read-only system. CI uses it on x86-64 and ARM. **Open:** publishing it. |
| Home Assistant app | [Done](server.md#in-home-assistant), as far as it can be tested without Home Assistant. CI runs it in Docker with the network, settings and data directory that Home Assistant would give it, makes a backup the same way, goes back to it, and the vault waits for its administrator. **Open:** Home Assistant itself, a proxy or tunnel in it, and an app store entry. A restore there also deletes the app's own daily copies and what it knows about removed devices, so a device removed after the backup can read the backup's content until an administrator confirms. |
| Android, Compose UI | A [library](native.md#kotlin-on-android) for Kotlin, a finished screen and a sample app. Tests run it on a computer, with a simulated Android and the real server: they connect two devices by link and by digits, share, recover and restore, and use the screen with touch and with arrow keys. **Not tested:** a phone, a television and an emulator, so also the camera, background work and the packaged library on ARM. The screen also [exports and imports](native.md#exported-files). **Open:** keys in the Android Keystore, undo, and recent changes. |
| Android, one app for several | [Done](native.md#one-app-for-all-of-them): it joins whatever app lets it in, on several servers, and shows their devices. Tests press its buttons on a simulated Android with real servers. **Not tested:** a phone, so also the camera. |
| A phone scans a television | The code of the QR code and the reader are tested with drawn pictures: turned, noisy and unevenly lit. **Open:** a real camera and screen. |

## 0.8

| Asked for | State |
|---|---|
| Move a vault to another server | [Done](server.md#moving-to-another-server) for native apps, C and the command line. The [rules](../sim/src/moving.rs) were searched for every order of events, with lost and late requests. Restored backups are not part of that search, only of the tests. [Tests](../crates/server/tests/moving.rs) move vaults between two real servers and lose every request in turn, or its answer, or end the server right after it. Each time the same device goes on, gives up, or another administrator goes on, and all devices end in one vault with every edit. Browsers follow. **Open:** starting a move in a browser, and a real browser that asks for permission. If the old server is restored to before the move and has also lost its notes, its administrator's other devices could accept that copy, and there would be two vaults. |
| Combine two vaults | [Done](apps.md#two-vaults) by bringing one device's content along to the other vault, with an offer in the web panel and the Android panel. [Tests](../js/service/combine.test.ts) lose every request in turn, or its answer, and end the program: nothing is added twice, the vault that was left keeps its content and devices, and nobody else gets access. This differs from the plan, which had an import with an ID and a preview in two services at once: the step is a single one on the device, and sending again is harmless because of the operation IDs. The other devices of the vault that was left have to be connected one by one. |
| Load tests with measured numbers | [Done](load.md) with [a tool](../tools/load) that fills a server with a million vaults, and loads it with up to 30,000 devices. It found writes that waited while the server looked at every vault, and devices that came back slowly, or in vain at first, when all lost the connection at once. Both are fixed. **Open:** a pause of several seconds in two of five runs, a server on a machine of its own, and one that is up for weeks. |
| Maintenance | Housekeeping takes small steps. Deleting something makes room [in a full vault](../spec/PROTOCOL.md#7-ordinary-sync), also where not even the deletion fits. **Open:** discarding old deletion markers. That needs a signed rule that every device follows, because the others would put them back. |

## 0.9

| Asked for | State |
|---|---|
| Independent review | **Open.** Needs a reviewer. The [guide](review.md) says what is claimed, where to look and what the author is unsure about. |
| Recovery drill | Done in CI on x86-64 and ARM: a machine is lost with everything on it, and a server on an empty one starts from a copied backup. Edits from after the backup and from the time without a server come back, and a device that was removed after the backup stays out. **Open:** the same by an operator who has only the [instructions](server.md#backup-and-restore). |
| Compatibility suite | [Which test shows what](tests.md), for every situation in the plan, with what is open. CI checks that the tests exist. |
| Operational runbooks | Done: [what to do when something is wrong](server.md#when-something-is-wrong). |

## Beyond the plan

| What | State |
|---|---|
| [The service on Cloudflare](cloudflare.md) | Written for the free plan. The tests of the JavaScript devices, with the command line among them, also run with it, and [random requests](../js/service/both.test.ts) get the same answers as from the other server. Copies go from one to the other and back. **Not tested:** Cloudflare itself. |
| Looking once an hour | The default since the service on Cloudflare. Apps ask for [live changes](apps.md#live-or-not) if they need them. |

## 1.0

Not reached. What is missing needs people, not only code.

| Asked for | State |
|---|---|
| Signed builds | [A workflow](../.github/workflows/release.yml) for the server and the command line on Linux and Windows, the web files, the extension and the Android sample, started by hand. It builds those for Linux and the web twice and compares them, and signs the checksums of all. Each file comes with a [list of its parts](../tools/parts.mjs) (SBOM, CycloneDX), which leaves out the standard libraries of Rust and C. It publishes nothing. The [pre-releases](https://github.com/danzig666/kybisis/releases) are made of it. **Open:** builds for macOS. |
| Stable protocol | **Open.** It waits for the independent review, and for a rule for old deletion markers. |
| Published limits | [Measured load](load.md) and [the server's limits](server.md#how-much-it-can-take). |
| Release gates | **Open:** a real television, phone and camera, a certificate from Let's Encrypt with public DNS, a real Home Assistant, and people who try it without help. |

## Measurements

Native probe (`tools/probe`), run from the command line on an LG C3 TV with webOS 10.2.2:

| | 64-bit ARM | 32-bit ARM |
|---|---|---|
| Ed25519 sign | 104 µs | 155 µs |
| Ed25519 verify | 337 µs | 399 µs |
| Encrypt 256 KiB | 2.1 ms | 4.1 ms |
| Decrypt 256 KiB | 1.8 ms | 4.2 ms |

A change encrypted on a PC was decrypted on the TV, and the other way around. An altered envelope
was refused. The probe ran from memory-backed storage, so nothing is known yet about commits to
flash.

Browser probe (`prototypes/probe`): all fixtures pass in a current Chromium and, under Node, with
the library functions that Chromium 68 lacks removed.

The library for browsers has 220 KB, or 80 KB compressed, and 360 KB as one file for userscripts.

**Not tested:** a real Chromium 68 or 94 engine, any browser other than Chromium, a real userscript
manager, a real Android device, iOS, TLS and root certificates on a TV, and storage that survives a power cut.
