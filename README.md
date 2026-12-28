# Kybisis

Private sync for apps. Two devices connect with a QR code or a short number, and from then on share
one list: favourites, bookmarks, settings, progress. There are no accounts. A small server stores
only encrypted data, and anyone can run it.

Kybisis is meant for any app that has a list to share: browser pages and extensions, userscripts,
Android and iOS apps, desktop programs, command line tools and TV apps. See
[platforms](docs/platforms.md).

> **Experimental. Do not use it for real data.** The server, the command line client and the
> library for web apps work. The protocol is a draft that will change without notice, and nobody independent has reviewed it.

## What exists

| Part | What it is |
|---|---|
| [`crates/core`](crates/core) | State transitions in Rust, without I/O: encoding, clocks, merge, sync, quotas, encryption |
| [`crates/server`](crates/server) | The server: one program with SQLite, HTTPS, allowances and backups. [How to run it](docs/server.md) |
| [`cloudflare`](cloudflare) | The same service for Cloudflare Workers, where it fits into the free plan. [How to run it](docs/cloudflare.md) |
| [`crates/client`](crates/client) | A device for Windows, macOS and Linux, as a library and a command line |
| [`crates/ffi`](crates/ffi) | The same for apps in C and languages that can call C. [How to use it](docs/native.md) |
| [`crates/bindings`](crates/bindings), [`android`](android) | The same for Android, with a finished screen and a sample app |
| [`android/manager`](android/manager) | An Android app that manages the devices of several apps, on several servers. No app needs it. [How it works](docs/native.md#one-app-for-all-of-them) |
| [`integrations`](integrations) | The server as a container and as an app of Home Assistant |
| [`sim`](sim) | Deterministic simulator that runs the core through faults and shrinks what fails |
| [`js`](js) | Independent TypeScript implementation for web pages, userscripts and TV apps, with an interface. [How to use it](docs/apps.md) |
| [`spec`](spec) | [Draft protocol](spec/PROTOCOL.md) and the fixtures both implementations must match |
| [`prototypes/connect`](prototypes/connect) | Clickable mock-up of connecting two devices |
| [`prototypes/probe`](prototypes/probe), [`tools/probe`](tools/probe) | Checks whether an engine or device can run a client |
| [`tools/load`](tools/load) | Loads the server and [reports what it measured](docs/load.md) |
| [`docs`](docs) | [Using it in a web app](docs/apps.md), [in a native app](docs/native.md), [plan](docs/implementation-plan.md), [review of the plan](docs/plan-review.md), [for reviewers](docs/review.md), [tests](docs/tests.md), [status](docs/status.md), [dependencies](docs/dependencies.md), [platforms](docs/platforms.md) |

## Build and test

Needs Rust 1.88 or newer (1.89 and a C compiler for the server and the client), and Node 22.18 or newer for the JavaScript parts. CI checks both limits.

```sh
cargo test --workspace
cargo run -p kybisis-fixtures -- --check     # fixtures match the Rust code
npm ci
npm run check -w js && npm test -w js        # and the TypeScript code
npm test -w prototypes/probe
cargo build -p kybisis-server -p kybisis-client
npm run test:service -w js                   # with the real server
npm run test:browser -w js                   # and in the Chrome that is installed
npm run check -w cloudflare && npm test -w cloudflare
KYBISIS_SERVICE=cloudflare npm run test:service -w js   # the service for Cloudflare, on this computer
```

To try the server and two devices on one machine:

```sh
cargo run -p kybisis-server                                 # prints a link
cargo run -p kybisis-client -- create "<link>" --app notes
cargo run -p kybisis-client -- put list 1 title=Hello
cargo run -p kybisis-client -- sync
cargo run -p kybisis-client -- connect                      # in a second terminal, the next line
cargo run -p kybisis-client -- --data other.db connect "<the link it printed>" --app notes --name Laptop
cargo run -p kybisis-client -- --data other.db list list
```

The simulator:

```sh
cargo run --release -p kybisis-sim -- random --schedules 900_000
cargo run --release -p kybisis-sim -- exhaustive --depth 6
cargo run --release -p kybisis-sim -- bugs
cargo run --release -p kybisis-sim -- replay sim/regressions/*.trace
```

`random` tries schedules of edits, lost replies, crashes, wrong clocks, backups and device removals.
`exhaustive` tries every schedule of a given length in a small world. `bugs` breaks one rule at a
time to show that the checks notice. A failing schedule is shortened and saved to `sim/failures/`
as a text file that `replay` runs again.

## Licence

| Part | Licence |
|---|---|
| Everything except the server: core, clients, simulator, tools, prototypes, specification and documents | [Mozilla Public License 2.0](LICENSE) (`MPL-2.0`) |
| The server, in `crates/server` | [GNU Affero General Public License 3.0](LICENSE-AGPL) (`AGPL-3.0-only`) |

In short, and without replacing the licence texts: you may use all of it for free, also commercially.
An app of any kind, open or closed, may include the MPL parts. If you distribute changed versions of
those files, you must publish the changes. If you change the server and let others use it over a
network, you must offer them its source.

Copyright 2026 Danzig. For other terms, or before sending code, see [CONTRIBUTING.md](CONTRIBUTING.md).
