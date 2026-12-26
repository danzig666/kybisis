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

*Built:* the P-256 suite, by the owner's decision of 2026-12-26. All four examples of the RFC are reproduced in
Rust and TypeScript. The price is a second curve, used for nothing else. **Open:** an independent review.

Also decided for the digits: always four for the locator and five secret ones, on private relays too, so
there is one form. A reader accepts three to five for the locator, so a relay can change that later. The QR
code and the digits belong to the same invitation. *Not built:* two devices without a vault that create one
while they connect. One of them has to create it first.

**Open, for the SDK in 0.4:** whether a device asks for digits only when the user wants them. The command line
always does. Four digits are easy to guess, so a stranger can take the reader's place and make the user show
a new code. With the QR code alone nobody could. The stranger learns nothing either way.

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
*Built:* `POST /confirm`, signed by the administrator.

### 17. How a service learns what it forgot

The plan lets an administrator repair a vault that is newer than the backup, and names no call for it.
*Built:* `POST /v1/transitions` takes the signed notes that led to the lost vault. They prove
themselves, starting from a key the service still knows. The service also keeps them beside its database
and applies them during a restore, so a removed device stays removed even if no administrator is around.
That closes most of the window in point 9, unless those files are lost as well.

### 18. A successor is signed for twice, but only once in the headers

The plan wants the request that prepares a successor signed by both administrator keys. Two signatures
in the headers would need a second signature profile. *Built:* the old key signs the request as usual,
and the new key signs a proof inside the body, which names both vaults and the content.

### 19. The members share one signing key

The service cannot tell members apart, and neither can other members. The device list is therefore
signed by the administrator, and a member cannot leave it or rename itself without one.

### 20. The QR code carries a secret, not only a key fingerprint

The plan puts an ephemeral public key's fingerprint in the code. That proves the display to the reader,
but not the reader to the display: the relay could take the reader's place. *Built:* the code also has
a secret that is never sent, and both sides mix it into the channel's keys. The six digits that both
devices show protect against someone who saw the code or replaced it.

### 21. A new administrator asks the service for older transitions

They do not fit through the relay, which passes on 4 KiB at a time. *Built:* a signed call returns one
note at a time. Only administrators keep them.

### 22. The recovery note travels with the device list

The plan has calls of its own to set, change and delete the recovery note. Then the list and the note
could disagree after a crash. *Built:* the note is a part of the two requests that write the list, and is
stored in the same transaction. There is only one call for recovery, to read the note.

### 23. A new recovery sheet also changes the vault's keys

The plan ends an old sheet by deleting its note. That does not stop someone who read the note earlier, or
finds it in a backup. *Built:* the vault is replaced as well, with the same devices. This costs one upload
of the content.

### 24. What the recovery sheet needed and the plan left open

The alphabet is Crockford's, the check is a part of SHA-256, and the secret comes first. The note is sealed in
HPKE's mode PSK. With base mode, a service that learned the public key could make up a note that leads to a
vault of its own.

### 25. An export is one passphrase away from readable

The plan asks for "independent archive recovery material" and leaves the format open. *Built:* the age format with
a random passphrase that is shown once. The administrator's key does not open the file, so it is still useful
when all keys are lost, and losing the passphrase makes it useless.

The plan also asks for a schema identifier in the export. Nothing in the protocol has a schema version yet. It
comes with the SDK, and the first frame has a version for that. *Not built:* combining two vaults, with import
IDs and a mapping for records that happen to have the same ID.

### 15. Smaller differences from the plan's HTTP interface

- A wait that ends without news answers 200 with an empty page, not 204, so clients have one form.
- There is no call for receipts. Repeating the append returns the receipt.
- An upload is addressed by the ID of the snapshot it becomes, not by a second one.
- A pin is a time on the snapshot, not a row for each device. The service does not learn who reads.
- `decoded_page_kib` is not a setting. The service cannot decode pages.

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
[Platforms](platforms.md#userscripts) has the rule that was built.

### 12. The available TVs cannot prove the oldest targets

The plan targets Chromium 68 and 94 (webOS 5 and webOS 23). The TVs at hand run webOS 10.2.2. Someone
has to lend older hardware, or the promise has to be narrowed. **Owner:** TV maintainer.

### 17. Apps give no schema

The plan's example passes a `schema` when it opens the database. The protocol has none: a record is a set
of named fields, and nothing says which ones belong there. An option that the library only stores would
promise something it does not do, so it was left out. [Using Kybisis in an app](apps.md#what-to-know) says
how to change content without breaking older versions.
