# Review of the implementation plan, draft 6

Written by the implementer while building milestones 0.0 to 0.2. It is **not** the independent
review the plan asks for. The plan's design holds up: per-record deletion vectors, stamps that never
change once sent, one immutable generation per membership, and storage that cannot read content.
These are the points where building it showed a gap.

*Built* means the code and the draft protocol already follow the proposal.

## Blocking, before the protocol freezes

### 1. There are no official test vectors for SPAKE2 on edwards25519

Sections 7 and 8 select RFC 9382 with `Ed25519/SHA-256/HKDF/HMAC`. The RFC defines that suite, but
its Appendix B has vectors for P-256 only. The libraries looked at so far do not fill the gap (see
[dependencies](dependencies.md)).

Options: use the P-256 suite, which has vectors but adds a second curve; keep edwards25519 and
publish vectors made by two independent implementations; or ship QR connection first and digits
later. No pairing cryptography has been written. **Owner:** protocol maintainer, before 0.3.

### 2. Stamps from the future must be held, not clamped

Test M02 allows "clamped/quarantined". Clamping rewrites a stamp using the receiver's own clock, so
two devices store different stamps and never agree. The simulator finds this in a short trace
(`sim/regressions/ClampFutureStamps.trace`).

*Built:* a write too far in the future is kept unchanged beside the record and applied when time
reaches it. Snapshots carry such writes separately. Merging them early would lose the value they
are waiting to replace.

### 3. A removal attempt needs a fixed successor

If every attempt prepares a different successor, then a lost reply, followed by a restore from an
older backup, followed by a new attempt, strands the devices that had already moved to the first
successor. The simulator finds this (`NewSuccessorPerAttempt.trace`).

*Built:* the successor's ID, its secrets and the set of removed devices belong to the *decision* and
are stored before the first attempt. Every attempt reuses them, with a new operation ID, snapshot
and nonces. Another removal waits until the first is resolved.

### 4. Every response needs the restore ID

The plan puts it in `/v1/info`. A cursor from *before* the backup is still valid after a restore, so
a device can carry on normally while edits it saw acknowledged are gone. Only a changed restore ID
tells it. *Built:* every response carries it.

## Decided here

### 5. An edit leaves the outbox when it is read back

A receipt alone is not enough. Until the confirmed state contains the edit, a restore or a switch to
another snapshot can still lose it. *Built.*

### 6. Compaction must respect pinned snapshots

If compaction drops log entries up to the newest snapshot, a slow device that is still downloading
an older, pinned one finds that its position no longer exists, starts again, and in a busy vault
never finishes. *Built:* entries after the oldest pinned snapshot stay. They should be charged to the
host's shared pool, not to the vault.

### 7. `put` on a live record updates the named fields

The plan does not say what happens to other fields. *Built:* they stay, which also preserves fields
that a newer version of the app added.

### 8. Cursor tags protect against restores nobody announced

When the restore ID changes, the random tag in a cursor adds nothing. It matters when a disk image
is restored without the procedure. Keep both, and test the tags without a restore ID change.

### 9. A removal can still be undone until the administrator knows it is complete

See [status](status.md#an-earlier-run-of-the-gate-failed). The interface must report a removal as
pending until then.

### 13. Resending needs the same bytes, not the same content

The service recognizes a repeated batch by the digest of what it received, and that is ciphertext.
Sealing the same changes again gives other bytes, which the service must refuse as a reused operation
ID. *Built:* a device stores the sealed batch before it sends it.

### 14. A restored vault needs a call to release it

Section 9 holds writes after a restore until an administrator confirms, but names no endpoint.
*Built:* `POST /confirm`, signed by the administrator. The repair for a vault the service has never
heard of is still missing. It needs generation changes, which come with 0.3.

### 15. Smaller differences from the plan's HTTP interface

- A wait that ends without news answers 200 with an empty page, not 204, so clients have one form.
- There is no call for receipts. Repeating the append returns the receipt.
- An upload is addressed by the ID of the snapshot it becomes, not by a second one.
- A pin is a time on the snapshot, not a row for each device. The service does not learn who reads.
- `decoded_page_kib` is not a setting. The service cannot decode pages.
- Tables for membership, recovery and transitions wait for the milestones that use them.

### 16. Operator commands use a loopback port

They go to the running service, so allowances change without a second writer to the database. The port
is random, and a secret in the data directory protects it. That works the same way on every system.

## Scope

### 10. iOS is missing

The milestones have Android but no iOS. UniFFI also produces Swift, and the core builds for iOS. It
needs its own milestone: the Swift package, Keychain storage and the limits on background work.

### 11. Userscripts need adapters

A userscript has no storage of its own with transactions, runs in many tabs at once and stops with
the page. The SDK therefore needs replaceable storage and HTTP, and a rule for who may write.
[Platforms](platforms.md#userscripts) has the proposal. It affects the design of the SDK in 0.4.

### 12. The available TVs cannot prove the oldest targets

The plan targets Chromium 68 and 94 (webOS 5 and webOS 23). The TVs at hand run webOS 10.2.2. Someone
has to lend older hardware, or the promise has to be narrowed. **Owner:** TV maintainer.
