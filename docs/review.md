# For reviewers

**Nobody independent has reviewed this yet.** Everything was designed, written and tested by the same author, with the help
of a language model. Until someone else has looked at it, do not put anything into Kybisis that must stay secret.

This page is for the person who does look. It says what is claimed, where it is, and where the author is least sure. About
4,000 lines of Rust with their tests, and 1,700 of TypeScript, decide whether the claims hold.

## What is claimed

1. The operator of a service, and everybody on the way, learn sizes, times, addresses and the number of devices, but no
   content, names of collections, or IDs of records.
2. The service cannot make up or alter content, a device list, a replacement or a move. It can withhold and delay. It can
   show an old state after a restore, and to some devices only.
3. A removed device reads nothing that is written after its removal.
4. Connecting gives access to the device in front of the user, if the user compares the two values.
5. Edits that the app was told are saved are not lost. The merge gives the same result everywhere.

What a member can do is not limited: every device that is connected can read, change and delete everything.
Members cannot be told apart, see [19](plan-review.md#19-the-members-share-one-signing-key).

## Where to look

| Subject | Specification | Rust, in `crates/core/src` | TypeScript, in `js/src` |
|---|---|---|---|
| Keys, envelopes, nonces | [5](../spec/PROTOCOL.md#5-keys-and-envelopes) | `keys.rs`, `envelope.rs` | `envelope.ts` |
| Signed requests, replays | [12](../spec/PROTOCOL.md#signature) | `sign.rs`, and `crates/server/src/auth.rs` | `http.ts` |
| Replacing a vault, grants, device list | [8](../spec/PROTOCOL.md#8-generation-changes) | `control.rs`, `delivery.rs`, `roster.rs` | `control.ts`, `hpke.ts`, `members.ts` |
| Connecting | [14](../spec/PROTOCOL.md#14-connecting-devices) | `connect.rs`, `spake2.rs`, and `crates/server/src/relay.rs` | `connect.ts`, `relay.ts`, `spake2.ts` |
| Recovery sheet | [15](../spec/PROTOCOL.md#15-recovery-sheet) | `recovery.rs` | `recovery.ts` |
| Exported files | [16](../spec/PROTOCOL.md#16-exported-files) | `archive.rs`, and `crates/client/src/archive.rs` | `archive.ts`, `export.ts` |
| Moving | [17](../spec/PROTOCOL.md#17-moving-to-another-service) | `moving.rs`, and `crates/client/src/moving.rs` | `session.ts` |
| What is accepted as input | [3](../spec/PROTOCOL.md#3-encoding) | `cbor.rs`, `wire.rs` | `cbor.ts`, `wire.ts` |
| Merging, clocks, sync | [4](../spec/PROTOCOL.md#4-records-and-merging), [7](../spec/PROTOCOL.md#7-ordinary-sync), [9](../spec/PROTOCOL.md#9-restoring-the-service) | `record.rs`, `hlc.rs`, `replica.rs`, `sync.rs` | `record.ts`, `replica.ts`, `sync.ts` |

[Dependencies](dependencies.md) says which parts are own code and why. [Test programme](tests.md) says which test shows what,
and [differences from the plan](plan-review.md) lists every decision with its reason.

## Questions the author cannot answer alone

1. **SPAKE2** is about 100 lines of own code in each language. The examples of RFC 9382 pass. Is anything missing that they do not
   show, such as the checks of points that are received? In JavaScript the arithmetic does not take constant time. Does that matter
   for a secret that is used once?
2. **HPKE** in TypeScript is own code from `@noble`, in modes Base and PSK.
3. **Digits.** Five of the nine are secret, with one attempt for each invitation. Is one in 100,000 enough, together with the
   comparison of six digits?
4. **The value to compare.** Can one side choose its messages so that both devices show the same value while somebody is in
   between?
5. **One signing key for all members.** Is anything built on the assumption that members can be told apart?
6. **A restore that undoes a removal.** There is a [window](status.md#an-earlier-run-of-the-gate-failed) in which that is possible. Is
   it acceptable, and does it say so clearly enough?
7. **A server restored to before a move**, which has also lost its notes: two administrators could end up with two vaults. See
   [0.8](status.md#08).
8. **Keys on the device.** The command line and native apps keep them in a file, which on Linux and macOS only the user can read. Browsers keep them in
   IndexedDB, where every script of the same page can read them. Android does not use its Keystore yet.
9. **Denial of service.** Limits per address exist only for connecting and for new vaults. Requests with a valid signature are
   limited per vault.

## How to try it

```sh
cargo test --workspace                     # needs Rust 1.89 or newer
npm ci && npm test -w js && npm run test:service -w js
cargo run --release -p kybisis-sim -- random --schedules 100000 --seed 1
```

`spec/fixtures` has an example for every format, with the keys that made it. A new one is made by `cargo run -p kybisis-fixtures`.

Please report findings as an [issue](https://github.com/danzig666/kybisis/issues). There are only pre-releases for testing, so nobody is
harmed by a public report. Every finding gets an entry in [plan-review.md](plan-review.md), with what was done about it.
