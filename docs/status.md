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
| Dependency selection | Done for what is built. SPAKE2 and HPKE are **open**: [`dependencies.md`](dependencies.md) |
| Independent design review | **Open.** Needs a reviewer. The findings so far are the implementer's own: [`plan-review.md`](plan-review.md) |

## 0.1

| Asked for | State |
|---|---|
| Rust core, merge model | Done: [`crates/core`](../crates/core) |
| Simulator, replayable traces, trace reduction | Done: [`sim`](../sim) |
| Protocol fixtures | Done for encoding, merge, keys, envelopes and page digests, checked in Rust and TypeScript |
| Exhaustive small worlds | Done: every schedule of 7 actions in three small worlds, 3 × 2,097,152, no failures |
| Ten million randomized schedules, no unexplained failure | Done: 10,000,008 schedules over nine scenarios, no failures |
| Deliberately broken rules are noticed | Done: 11 rules. Random schedules find 7, directed tests cover the other 4. |

The ten million schedules can be repeated on GitHub with the *gate* workflow, or here:

```sh
cargo run --release -p kybisis-sim -- random --schedules 10_000_008 --seed 1000000000
cargo run --release -p kybisis-sim -- exhaustive --depth 7
```

These numbers say that the model and its checks agree. They say nothing about the parts that are
not modelled: HTTP, signatures, SQLite, pairing and recovery.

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

**Not tested:** a real Chromium 68 or 94 engine, any browser other than Chromium, a userscript
manager, Android, iOS, TLS and root certificates on a TV, and storage that survives a power cut.
