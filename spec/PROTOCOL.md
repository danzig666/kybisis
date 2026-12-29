# Kybisis protocol, draft 1

**Not frozen.** Any part can change, and nothing here is compatible with a later draft. The
[plan](../docs/implementation-plan.md) explains the reasons. This document says what an
implementation has to do.

Each section is marked:

- **Tested**: two implementations agree on fixtures.
- **Modelled**: the simulator exercises the rules, but there is no wire format yet.
- **Open**: not decided, or decided but not tried.

"Must" states a requirement. `||` joins byte strings. `u32be` is an unsigned 32-bit integer, most
significant byte first.

1. [Vocabulary](#1-vocabulary)
2. [Identifiers](#2-identifiers)
3. [Encoding](#3-encoding)
4. [Records and merging](#4-records-and-merging)
5. [Keys and envelopes](#5-keys-and-envelopes)
6. [Page digests](#6-page-digests)
7. [Ordinary sync](#7-ordinary-sync)
8. [Generation changes](#8-generation-changes)
9. [Restoring the service](#9-restoring-the-service)
10. [Storage allowance](#10-storage-allowance)
11. [Errors](#11-errors)
12. [Requests](#12-requests)
13. [Compatibility](#13-compatibility)
14. [Connecting devices](#14-connecting-devices)
15. [Recovery sheet](#15-recovery-sheet)
16. [Exported files](#16-exported-files)
17. [Moving to another service](#17-moving-to-another-service)

## 1. Vocabulary

| Term | Meaning |
|---|---|
| Service | The server that stores vaults. It cannot read their content. |
| Vault | One generation of one dataset. It has fixed keys and a fixed set of members. |
| Successor | The vault that replaces another one, for example after a device is removed. |
| Cell | One database of a service. The vault ID names it. |
| Replica | One installation of an app, as an author of edits. |
| Member, administrator | Members read and write content. Administrators also decide who is a member. |
| Record | A value with named fields, identified by collection and ID. |
| Change | One record and the state to merge into it. |
| Batch | Changes submitted together under one operation ID. |
| Log, tail | Accepted batches since the active snapshot. |
| Cursor | A position in a vault's history. Clients treat it as opaque. |
| Snapshot | A complete image of a vault through a cursor, split into pages. |
| Pin | A promise to keep a snapshot, and the log after it, for a limited time. |
| Restore ID | A value that changes when the service was restored from a backup. |

## 2. Identifiers

*Tested.*

Replica, operation, vault and snapshot IDs are 16 bytes. Except for the cell in a vault ID, they are
random and carry no meaning.

```text
vault_id = cell_u32be || random_12        cell <= 2^20 - 1
```

A replica ID must never be used again after its local state was restored or copied. The device takes
a new one. Operations already issued keep their contents, stamps included.

## 3. Encoding

*Tested: [`fixtures/cbor.json`](fixtures/cbor.json).*

All structured data is CBOR in the core deterministic form of RFC 8949, section 4.2.1, with these
limits:

- Allowed items: null, booleans, integers, floating-point numbers, byte strings, UTF-8 text, arrays,
  and maps with text keys. Tags, `undefined`, other simple values and indefinite lengths are errors.
- Integers are from −(2^53 − 1) through 2^53 − 1.
- A number with an integral value is encoded as an integer, and negative zero as 0. An integral value
  outside the range, an infinity or NaN cannot be encoded.
- Other numbers use the shortest of binary16, binary32 and binary64 that keeps the exact value.
- Text is not normalized. A lone surrogate cannot be encoded.
- Map keys are unique and sorted by their encoded bytes, which puts shorter keys first.
- Arrays and maps are nested at most 32 deep.

A decoder must reject every other form, so that encoding a decoded value gives the same bytes back.
Bytes after the item are an error.

## 4. Records and merging

*Tested: [`fixtures/merge.json`](fixtures/merge.json), and whole histories of edits, sending and reading in
[`fixtures/replica.json`](fixtures/replica.json).*

### State

```text
change    = [collection: text, id: text, state]
state     = [vector, body]
vector    = [[replica_id, counter], ...]      sorted by replica_id, unique, counter >= 1
body      = null                              deleted
          | {field: [ms, counter, replica_id, op], ...}      live
op        = [0]                               clear the field
          | [1, value]                        set the field
```

The *deletion vector* holds the highest deletion counter known from each replica. The *stamp* of a
field is `(ms, counter, replica_id)`, compared in that order. Its counter is at most 2^32 − 1.

The value of a field is nested at most 16 deep. The messages and files that carry a change put more levels
around it, and those count towards the limit in section 3. An edit with a deeper value is refused, and so is
a received change.

One edit is at most 64 KiB, counted without its deletion vector and with stamps as long as they can get (9 bytes
for `ms`, 5 for the counter). So what was accepted once can be written again, also after a deletion. Records
that have grown beyond that are divided between fields. A part can exceed 64 KiB only by its vector and
stamps.

A live body may be empty: a record can exist without fields. A full record, a partial update and a
deletion marker all have this one form. Clearing a field is different from setting it to null.

### Merge

To merge states A and B:

1. The new vector is the larger counter for each replica. A missing counter is 0.
2. A side takes part only if its own vector equals the new vector.
3. If no side that takes part is live, the record is deleted.
4. Otherwise it is live. For each field, the write with the larger stamp wins. If the stamps are
   equal, the larger encoded `op` wins, compared as unsigned bytes.

The result does not depend on order, grouping or repetition.

### Edits

| Edit | Effect |
|---|---|
| Put | Writes the named fields under the current vector. Brings a deleted record back. Leaves other fields alone. |
| Patch, clear | The same, but only for a live record |
| Delete | Only for a live record. Raises the author's own counter by one and sends no fields. |
| Recreate | Only for a deleted record. Writes fields under the current vector. |

An edit that was made before the author knew of a deletion therefore loses to it, whatever its
stamp says. A deletion never removes a field written after a recreation that it did not know of.

### Clocks

- Stamps come from a hybrid logical clock. A new stamp is larger than every stamp the replica has
  used or accepted.
- `now` is the device's wall clock plus the offset measured from a verified HTTPS response.
- A wall clock before 2026-01-01 is wrong. Edits made then wait on the device.
- An edit gets its final stamp just before it is first sent, which requires a verified offset. A
  stamp that is already believable is kept. From then on it must never change.
- Before that, a write leaves the device's unsent edits if a later one of them replaces it: a newer write of the
  same field, or a deletion. So it does not matter whether a device joins its unsent edits or sends each.
- A received write stamped more than `max_hlc_drift` after `now` is **held**: stored unchanged, not
  shown and not used to advance the clock. It is applied when `now` reaches it. It must not be
  rewritten. Deletion vectors have no time and always apply.

Candidate for `max_hlc_drift`: five minutes. *Open.*

## 5. Keys and envelopes

*Tested: [`fixtures/crypto.json`](fixtures/crypto.json). Not independently reviewed.*

Each vault has a new random 32-byte `admin_secret`. Members get `member_secret`.

```text
member_secret = HKDF-SHA256(admin_secret,  info = "ky1/member",      L = 32)
admin_seed    = HKDF-SHA256(admin_secret,  info = "ky1/admin-sign",  L = 32)
member_seed   = HKDF-SHA256(member_secret, info = "ky1/member-sign", L = 32)
data_key      = HKDF-SHA256(member_secret, info = "ky1/data",        L = 32)
```

There is no salt. The seeds are Ed25519 private keys.

```text
envelope  = version_u8 || nonce_24 || ciphertext || tag_16        version = 1
plaintext = codec_u8 || payload_length_u32be || payload || zero_padding
```

The cipher is XChaCha20-Poly1305 with `data_key`. The nonce is new and random for every encryption.
A retry sends the same envelope again.

**Codec.** 0 is no compression. 1 is reserved for raw DEFLATE and not implemented. Any other value
is an error.

**Padding.** With `n` the length of codec, length field and payload together:

- up to 4096 bytes, round up to a multiple of 256;
- above that, round up to a multiple of 2^(floor(log2(n − 1)) − 3), which adds at most one eighth;
- never beyond the size budget. If `n` itself does not fit, the payload is too large.

A receiver must reject a length that exceeds the plaintext, and padding that is not zero.

**Associated data** is an encoded array, so that an envelope cannot be used in another place:

| Kind | Array |
|---|---|
| Batch | `["ky1", "batch", vault_id, generation, operation_id]` |
| Manifest | `["ky1", "manifest", vault_id, generation, snapshot_id]` |
| Page | `["ky1", "page", vault_id, generation, snapshot_id, page_kind, page_number]` |
| Roster | `["ky1", "roster", vault_id, generation, revision]` |

`page_kind` is 0 for data and 1 for index.

*Open:* the payload structure of batches, pages, manifests and rosters; the suite identifier; and
the messages sealed for one recipient.

## 6. Page digests

*Tested: [`fixtures/crypto.json`](fixtures/crypto.json).*

```text
page_digest = SHA-256(stored envelope)
pages_root  = SHA-256(for each data page from 0, then each index page from 0:
                      page_kind_u8 || page_number_u64be || page_digest)
```

## 7. Ordinary sync

*Modelled in [`sim/src/server.rs`](../sim/src/server.rs), with the client side in
[`crates/core/src/sync.rs`](../crates/core/src/sync.rs). The server in
[`crates/server`](../crates/server) is compared with that model. Messages are in section 12.*

A device keeps three things apart: what the service has confirmed through the cursor, held writes,
and its outbox. The app sees the confirmed state with the outbox merged on top.

1. An edit, its operation ID, the clock and the outbox entry are saved together before the app is
   told that the edit was saved.
2. A batch is submitted with the last cursor. If the service recognizes the cursor, it appends the
   batch and returns a bounded run of changes after the cursor, with a receipt.
3. A batch is repeated with the same operation ID and content until its fate is known. The service
   compares only the content, never the cursor. The same ID with other content is an error.
4. New state, cursor and outbox are saved together. The cursor moves to the last entry received, not
   to the newest one that exists.
5. An edit leaves the outbox only when the confirmed state contains it. A receipt is not enough.
6. A cursor that is compacted, unknown or from another history gets `full_required` and changes
   nothing.

A cursor holds a sequence number and a random tag for the entry it names. The service must check
both, so a position in a lost history is not mistaken for one in the current history. On the wire a
cursor is `sequence_u64be || tag_8`. Only the service uses that, apart from the first cursor of a new
vault: its creator makes it with sequence 0 and a random tag.

A repeated batch must be the same to the byte, and sealing it again would change the bytes. So the
sealed batch is saved before it is sent for the first time.

**Full copy.** The device pins the snapshot, stores its pages apart from the live state, then reads
the log up to the head seen when that reading began. Only then does it switch over. Confirmed values
it had that the copy lacks go back into the outbox. If the pin is lost, it discards the pages
and starts again. Edits made meanwhile are kept.

**Compaction.** A device publishes its confirmed state and held writes as a new snapshot, never its
outbox. The service accepts it only if the previous snapshot is still active and the covered cursor
is in the current history. It then drops the log through the oldest snapshot it still keeps, pinned
ones included, and nothing after it.

**No space.** `vault_quota` says that a batch does not fit the allowance (section 10). The batch was never
accepted, so its changes may go into other batches with new operation IDs. The device then

1. sends the deletions in its outbox first, in batches of their own, because they are small. The order in which changes
   arrive does not matter for the result,
2. compacts, since what was deleted takes up space until the next snapshot, and
3. sends the rest.

If not even a deletion fits, a member waits until there is room. An administrator who has deleted something replaces
the vault as in section 8, without removing a device. The new snapshot is what is confirmed, merged with the deletions
in its own outbox and nothing else from there. It keeps every deletion marker, so the other devices bring their edits
along as after any other replacement. This only happens if the content gets smaller, and once for the
same situation, because it sends everything again.

**Not specified: discarding old deletion markers.** They are kept for good. A replacement that simply leaves them out
does not work: the other devices compare the copy with what they had confirmed, and put every missing marker back. It
needs a mark in the replacement's signed note that tells devices to give up what the copy lacks, a rule for edits that were made
before and not sent yet, and one for a service that is restored to a time before it. Until then, a new vault without
old markers comes from leaving the vault and connecting again (section 14).

## 8. Generation changes

*Modelled and tested. The fixtures are in [`control.json`](fixtures/control.json).*

Removing a device creates a successor vault with new secrets. The first vault is generation 0, and
each successor has the generation of its source plus one.

1. The administrator saves the decision: the source, the devices to remove, the successor's ID and
   its secrets. These stay the same until the outcome is known. Another removal has to wait.
2. For each attempt, the administrator reads the source to its head and prepares a snapshot, with a
   new operation ID, snapshot ID and nonces.
3. In one transaction the service checks that the source is open and its head unchanged, activates
   the successor, closes the source and stores a signed note.
4. A device that asks for the source gets the note. It verifies the note with the administrator key
   it has pinned, and either finds a grant and moves on with its outbox, or stops and keeps its
   local copy.

A repeated attempt gets the original result. If the head moved, the administrator prepares again. The
removal is complete when the administrator's device has received the result or the note. Until
then the interface must call it pending.

An unknown source is never replaced, except by the repair in the next section.

### Administrator signatures

Members share the data key, so encryption does not show who decided something. What changes the
membership is signed with the administrator's Ed25519 key over a label, a zero byte and the body. The
labels are `ky1/transition`, `ky1/successor` and `ky1/roster`. Verification must be strict: it refuses
encodings that are not canonical, and keys and points of small order.

Every device keeps the administrator's public key from the moment it joins, and checks against that
key alone. A key that arrives together with a statement proves nothing.

### Transition and note

A **transition** is an array of nine parts:

`[1, "replace", source, successor, generation, op_id, admin_pub, member_pub, grants]`

`generation` and both keys are the successor's. `grants` is an array of `[delivery_pub, grant]`, sorted
by the first part, with no key twice. A **note** is `[transition as bytes, signature]`, signed by the
administrator of the source. It is at most 128 KiB.

A device that receives a note must check all of this before it changes anything:

1. The signature belongs to the administrator key it keeps.
2. `source` is its present vault, and `generation` is one more than its own, or as section 17 says.
3. If there is no grant for its own key, it was removed. It stops, and keeps its local copy.
4. Its grant opens, and the keys derived from the secret inside are `member_pub` and, for an
   administrator, `admin_pub`.

It stores the new vault, secret and administrator key in one step. After several replacements it
follows one note after the other.

### Grants

Every device has an X25519 key pair of its own, the **delivery key**. The public key also names the
device. A grant is `enc || ciphertext` by HPKE (RFC 9180), base mode, with DHKEM(X25519, HKDF-SHA256)
(0x0020), HKDF-SHA256 (0x0001) and ChaCha20-Poly1305 (0x0003), one message for each key, and an empty
`aad`. `info` is the encoded array

`["ky1", "grant", source, successor, generation, delivery_pub]`

The plaintext is one byte, 1 for an administrator and 0 for a member, and the 32 bytes of the
administrator secret or member secret. Base mode does not authenticate the sender. The signature
over the transition does.

### Device list

`signature || envelope`. The envelope is of the kind `roster` (section 5), and its payload is
`[1, [[delivery_pub, name, is_administrator], ...], sheet]`. `sheet` is null, or the recovery sheet of
section 15. The signature covers the envelope's associated data,
then the envelope. The whole is at most 64 KiB. The service sees its revision and its size, and nothing
else.

The first revision is 1. Every change adds one, also a replacement. A device never goes back to a lower
revision than it has seen.

### Service

- *successor* prepares the vault that may take the place of another. The administrator of the source
  signs the request. `proof` is a signature with the successor's administrator key over
  `source || successor || SHA-256(create)`, so nobody can claim someone else's key. `create` has no
  `authorization` and an empty `roster`. This works where creating vaults is closed.
- A prepared vault can only be filled with snapshots. It disappears after 24 hours, and a source has at
  most four of them.
- *replace* closes the source and opens the successor in one transaction, if the source's head and
  roster revision are what the request says. The new list has the next revision. The same request again
  gets the same answer.
- From then on every request for the source gets `closed` with the note. The content of the source is
  deleted, the note is kept.
- An allowance set for the source stays with the successor.
- Replacing the source discards the other successors that were prepared for it. An administrator who gets
  `conflict`, `closed` or `unknown_vault` while preparing or replacing synchronizes first. That shows whether
  another administrator was faster, or the source itself is gone. Then it decides anew.

## 9. Restoring the service

*Modelled.*

After a restore the service has a new restore ID and accepts no writes. **Every response carries the
restore ID.** A device that sees it change forgets its cursor, its batch in progress and its partial
download, and makes a full copy. Its own confirmed values are compared with that copy, and what is
missing is sent again.

An administrator then does one of these:

- confirms that the restored vault is the latest generation; or
- if the service has never heard of the latest generation, hands over the notes that led there and
  creates a successor from the administrator's own copy. *replace* then has no `head`.

`POST /v1/transitions` takes an array of notes and needs no signature of its own. The service accepts a
note if it knows the source's administrator key, from the vault or from an earlier note, and refuses
to close a vault that takes writes. An administrator therefore keeps every note since
the first vault. One that joins later asks for them with *history*.

The service keeps a copy of all notes outside its database, and applies them during a restore. Without
that, a restore would let a removed device in again until an administrator comes along.

A member must never create an unknown vault. Edits that no surviving device has are lost.

## 10. Storage allowance

*The rules are tested in [`crates/core/src/quota.rs`](../crates/core/src/quota.rs) and against the server.
The simulator does not use them.*

- An allowance is a positive number of MiB (1,048,576 bytes). There is no value for "unlimited".
- A vault uses the server's default unless it has a setting of its own. A changed default applies at
  once to every vault without one.
- The active snapshot and the log after it are charged, with padding and overhead.
- An append must fit exactly or fail as a whole. A compaction must fit or make the vault smaller.
- Lowering an allowance never removes data. It only stops growth.
- A successor may take as much as its source holds, also above the allowance.
- Byte counts in responses are decimal strings. `policy_revision` is `"<server>:<vault>"` and is only
  compared for equality.

## 11. Errors

*Tested.*

An error is a status and a CBOR map with `error`, one of the names below. Clients act on the name,
not on the status or any text. `full_required` adds `snapshot`, the active snapshot. `vault_quota`
adds `needed_bytes` and `limit_bytes`. `closed` adds `note` (section 8).

| Status | Name | Client behaviour |
|---|---|---|
| 400 | `bad_request` | A client error. Never retry. |
| 401 | `clock_skew` | Correct the offset from this response and retry once |
| 401 | `bad_signature` | Stop and report |
| 401 | `replayed` | The nonce was used. Sign again with a new one. |
| 403 | `not_allowed` | Stop this action and read the membership again |
| 404 | `not_found` | A client error. Never retry. |
| 404 | `unknown_vault` | Keep the local copy. Only an administrator may repair it. |
| 404 | `snapshot_gone` | Discard the partial copy and start again |
| 409 | `full_required` | Make a full copy, then send what is missing |
| 409 | `conflict` | Read again and prepare again |
| 409 | `compaction_required` | Compact before appending |
| 409 | `operation_reused` | A client error. Never retry. |
| 410 | `closed` | Verify the note, then follow it or stop |
| 413 | `too_large` | Split the request. A single record that is too large is reported to the app. |
| 423 | `read_only` | Keep edits and retry later |
| 429 | `rate_limited` | Like `busy` |
| 500 | `internal` | Like `busy` |
| 503 | `busy` | Back off with jitter, at most five minutes |
| 507 | `vault_quota` | Keep edits. Compact, or ask the operator for space. |
| 507 | `staging_capacity`, `host_disk_full` | Keep edits and retry later |

An answer that is not such a map did not come from the service. A proxy or a login page of a network
may have written it. The client treats it as "offline".

The plan calls the full-copy case `cursor_compacted` on append and `full_required` on read. This
draft uses one name, because the client does the same thing.

## 12. Requests

*Tested. The fixtures are in [`http.json`](fixtures/http.json).*

Messages are HTTP/1.1 or HTTP/2 over TLS. Plain HTTP is allowed only to a loopback address. Bodies are
CBOR (section 3) unless a row below says otherwise. Identifiers and cursors in addresses and headers
are base64url without padding. A page number is decimal without leading zeros.

A service must refuse a message with an unknown or missing field. A client must ignore unknown fields
in an answer.

### Headers of every answer

| Header | Content |
|---|---|
| `Kybisis-Time` | The service's clock in milliseconds since 1970 |
| `Kybisis-Restore-Id` | Base64url of 8 bytes, see section 9 |
| `Kybisis-Policy` | The vault's `policy_revision`, with a *log page* or *usage*. When it changes, a client that was refused for lack of space tries again. |

### Signature

Every request about a vault is signed with the member or administrator key (section 5). The form is
RFC 9421 with the digest of RFC 9530, without any choice:

```text
Content-Digest: sha-256=:<base64 of SHA-256(body)>:
Signature-Input: ky=("@method" "@target-uri" "content-digest");created=<s>;expires=<s>;nonce="<base64url of 16 bytes>";keyid="member";alg="ed25519";tag="ky1"
Signature: ky=:<base64 of the Ed25519 signature>:
```

- `content-digest` is sent and covered exactly for POST and PUT, also when the body is empty.
- `@target-uri` is the public origin of the service, then path and query exactly as sent. A proxy may
  not change them. The service uses the origin it is configured with, not the `Host` header.
- `keyid` is `member` or `admin`, without a value that identifies the device.
- `created` and `expires` are in the service's time, at most 300 seconds apart. The clock may be off
  by 60 seconds. A service that has just started also refuses what was created before that, because it
  no longer knows which nonces were used.
- Each nonce is used once. A retry is a new signature over the same body.

The service checks the signature first, then the time, the nonce and at last the body.

### Calls

All below `/v1/vaults/{vault}` and signed by a member unless the row says something else.

| Call | Body | Answer |
|---|---|---|
| `GET /v1/info`, not signed | | *info* |
| `POST` (administrator) | *create* | Empty |
| `GET ?after={cursor}&wait={s}` | | *log page* |
| `POST /log` | *append* | *log page* with `receipt` |
| `GET /snapshots/{id}` | | *snapshot* |
| `POST /snapshots/{id}/pin` | | *snapshot* with `pinned_until` |
| `GET /snapshots/{id}/pages/{data or index}/{n}` | | The page's envelope |
| `POST /uploads` | *upload* | Empty |
| `PUT /uploads/{id}/pages/{data or index}/{n}` | The page's envelope | Empty |
| `POST /uploads/{id}/commit` | *commit* | Empty |
| `DELETE /uploads/{id}` | | Empty |
| `GET /usage` | | *usage* |
| `POST /confirm` (administrator) | | Empty. The restored vault takes writes again. |
| `GET /roster` | | *roster* |
| `PUT /roster` (administrator) | *roster* | Empty. `conflict` unless the revision is the next one. |
| `POST /successors` (administrator) | *successor* | Empty |
| `POST /replace` (administrator) | *replace* | Empty |
| `POST /move` (administrator) | *departure* | Empty. The vault takes no more writes. |
| `GET /move` (administrator) | | *departure*, or `not_found` |
| `DELETE /move/{attempt}` (administrator) | | Empty. The vault takes writes again. |
| `POST /move/{attempt}/finish` (administrator) | Empty, or an array with the *note* | Empty. From now on the vault is `closed`. |
| `POST /arrival` (its administrator) | *create* | Empty |
| `GET /arrival` (its administrator) | | *arrival* |
| `POST /arrival/activate` (its administrator) | *activate* | Empty |
| `DELETE /arrival` (its administrator) | | Empty |
| `GET /history/{n}` | | An array with the note `n` steps back, 0 being the one that led to this vault. Empty if there is none. |
| `GET /v1/recovery/{cell}/{lookup}`, not signed | | The recovery note (section 15), or `not_found` |
| `POST /v1/transitions`, not signed | An array of notes | Empty |

- Reading without `after` gets `full_required` and so the ID of the active snapshot.
- With `wait` the answer comes when there is something after the cursor, when the vault's allowance
  changes, or after that many seconds, at most `max_wait_s`. It always has the same form.
- Creating, pinning, uploading a page, committing and confirming can be repeated with the same content.
- A pin lasts ten minutes. Pinning again extends it.
- `authorization` in *create* is the one-time value from the operator's link,
  `{origin}/c#setup={base64url of 16 bytes}`. The part after `#` never reaches the server by itself.
  Or it is made from the service's password, if it has one, which works any number of times: the first 16
  bytes of SHA-256(`kybisis/password/v1` || 0x00 || origin || 0x00 || password). A password has 8 to 200
  characters from U+0020 to U+007E, without spaces around it. For `https://sync.example.org` and
  `correct horse` that is `732140f976090eedb0524fda1ed250d1` in hexadecimal. Another service that gets to see
  it cannot use it here. *info* says `key` for such a service. A new vault without a valid link counts against
  the limit of its address, so that nobody can guess for long.
  Without `authorization`, *create* gets `not_allowed`, except where `create` in *info* is `open`. There the service
  limits how many vaults one address makes (`rate_limited`) and how many there are (`not_allowed`). After
  either there is no such vault, because repeating a *create* that had arrived succeeds. A service that has
  no room for more says `key` in *info*.

### Messages

`?` marks a field that can be missing. Byte counts are decimal strings.

| Message | Fields |
|---|---|
| *info* | `versions` (integers), `service` (16 bytes), `cell`, `create` (`key`, `open` or `closed`), `default_vault_bytes`, `max_batch_bytes`, `max_page_bytes` (both integers, for the envelope), `max_wait_s` |
| *create* | `admin_pub`, `member_pub` (32 bytes), `cursor`, `snapshot`, `manifest` (envelope), `roster` (section 8, revision 1), `authorization`? |
| *append* | `after`, `op_id`, `batch` (envelope) |
| *log page* | `entries`: arrays of cursor, operation ID and envelope; `through`, `head`, `snapshot` (the active one), `read_only`, `receipt`?, `moving`? (section 17), `tail_count` (integer), `tail_bytes`, `snapshot_bytes`, `roster_rev` (integer) |
| *snapshot* | `through`, `data_pages`, `index_pages` (integers), `bytes`, `manifest`, `pinned_until`? (ms) |
| *upload* | `snapshot`, `previous`, `through`, `bytes` (all envelopes with the manifest) |
| *commit* | `data_pages`, `index_pages`, `pages_root` (section 6), `manifest` |
| *roster* | `revision` (integer), `roster` (section 8), `recovery`? (section 15, only when writing) |
| *successor* | `vault`, `create` (*create* as bytes), `proof` |
| *replace* | `head`?, `roster_rev` (integer, the source's), `roster`, `snapshot` (the successor's), `note`, `recovery`? (section 15) |
| *departure* | `head`, `roster_rev` (both only in the request), `note`, `roster` (section 17) |
| *activate* | `snapshot`, `roster` |
| *arrival* | `state` (`waiting`, `active` or `withdrawn`), `snapshot`? |
| *usage* | `limit_bytes`, `used_bytes`, `remaining_bytes`, `over_quota`, `inherited`, `policy_revision` |

### Encrypted content

- A **batch** is an array of changes (section 4).
- A **data page** is an array of changes: every record of the snapshot once, then held writes.
- A **manifest** is the array `[1, app, through, data_pages, index_pages, pages_root]`. A client must
  compare it with what the service says about the snapshot, and must check `pages_root` before it
  uses the copy.
- Index pages are reserved. A client that finds any must not use the snapshot.

### Recovery

See section 15.

## 13. Compatibility

- Until the freeze, each draft may break the one before it. Fixtures change with it.
- After the freeze, bytes covered by fixtures do not change. A different format gets a new version
  number, and the old fixtures stay.
- An unknown envelope version, codec or field operation is an error. The device keeps its data and
  asks for an update. It must not skip the change and move its cursor past it.
- Unknown fields and collections of an app are kept and passed on unchanged.

## 14. Connecting devices

*Tested by the implementer. **Not reviewed by anyone else.** Do not rely on it before that. The
fixtures are in [`connect.json`](fixtures/connect.json) and [`spake2.json`](fixtures/spake2.json).*

Two devices meet at a relay, make sure that they talk to each other and to nobody else, and one gives
the other access. The device that shows the QR code or the digits is the **display**, the one that reads or
gets them is the **reader**. Which of them has a vault does not matter for the exchange.

### What it protects against

| Attacker | Outcome |
|---|---|
| The relay, or anyone on the way | Sees sizes and times. It can stop the exchange. It cannot take part, because it does not know the secret in the code. |
| Someone who saw the code | Can take the reader's place at the relay. The real reader then cannot join, or gets no valid answer, and shows no value to compare. The user must not confirm on the display. |
| Someone who made the user scan another code | Can talk to both devices. The two values differ, except with a chance of one in a million for each attempt. |
| Someone with control over one of the two devices | Everything. |
| Someone who guesses the digits, also the relay | Has one attempt for each invitation, and is right once in 100,000. The two values still differ. |
| Someone who tries locators | Can take the reader's place, so that the user needs a new code. |

So the comparison is needed, and a device must not offer a way to skip it.

### Code

The display makes 32 random bytes, the **secret**, and a fresh X25519 key pair. The code is

`{relay origin}/c#connect={base64url(secret || public key)}`

The part after `#` is never sent. Everything here is used for one exchange and at most ten minutes.

`join = HKDF-SHA256(secret, info = "ky1/connect-join", L = 16)` finds the exchange at the relay.

### Digits

For a device without a camera, the display shows digits beside the QR code, such as `000-700-042`. The
**locator** comes first, three to five digits that the relay gives out. The last five are the **secret**: random
in the display, and never sent. All are text, so leading zeros count. Groups of three with hyphens are only
for reading, and a reader ignores spaces and hyphens. It has to know the relay already.

Both sides use SPAKE2 (RFC 9382) with the suite P256-SHA256-HKDF-HMAC. The reader is A, with the
identity `reader`, and the display is B, with the identity `display`. There is no additional data.

- `w` is `HKDF-SHA256(secret as ASCII, no salt, info, L = 48)` as a big-endian number modulo the order of the group.
  `info` is the encoded array `["ky1", "connect-digits", locator]`. The RFC recommends a slow function here,
  against someone who can test many guesses. In SPAKE2 nobody can do that afterwards, and 100,000 possibilities
  would not withstand it with a slow function either.
- `x` and `y` are made from 48 random bytes in the same way.
- Points are sent in their uncompressed form of 65 bytes. Anything else is refused, and so are a point that
  is not on the curve and a `K` that is the unit element.

| | Reader | Display |
|---|---|---|
| 0 | `pA` | `pB` |
| 1 | `cA` | `cB`, only after `cA` was right |

A side stops for good if the other's `c` is wrong, and the display then ends the exchange. An
invitation takes one first message, whether from a code or from digits. One of 65 bytes is `pA`. The first
message from a code is always longer.

After that, each of the three keys below is `HKDF-SHA256(Ke, no salt, info, L = 32)`, with the name in the table as
`info`. The messages below follow with the numbers 2 and up at the relay, while the counter for the nonces
starts at 0. The reader's *hello* then has no `enc`.

The address of the relay is not part of the calculation. The relay is not trusted in any case, and one
service can have several addresses.

### Channel

With a QR code, both sides use HPKE (RFC 9180) with the algorithms of section 8, in mode PSK. The
recipient is the public key in the code, `psk` is the secret, `psk_id` is `ky1/connect`, and `info` is
the encoded array `["ky1", "connect", public key]`. The reader is the sender in the sense of the RFC. No
message is sealed with HPKE itself. Both sides export:

| Exporter context | Length | Use |
|---|---|---|
| `ky1 reader` | 32 | Key for messages from the reader |
| `ky1 display` | 32 | Key for messages from the display |
| `ky1 compare` | 32 | Input to the value |

Message number `n` of a side, counted from 0, is ChaCha20-Poly1305 with that side's key, the nonce `n` as
12 bytes big-endian and no associated data. With a QR code, the reader's message 0 is `enc || ciphertext`. A side accepts
messages in order only, and stops for good at the first that does not open.

### Messages

Each is an encoded array that starts with its name.

| | Reader | Display |
|---|---|---|
| 0 | `["hello", 1, SHA-256(nonce), device]` | `["hello", 1, nonce, device]` |
| 1 | `["open", nonce]` | |

`device` is `[app, name, delivery_pub, holds]`. `holds` is one of

- `[vault ID, generation, gives]` for a device with a vault. `gives` is null for a member, and for an
  administrator true if it offers the administrator role and false if it offers the member role.
- an integer for a device without a vault that could make one: 1 for a device that anyone in the room can
  use, such as a television, and 2 for a phone or a computer. A device says this only if `create` is
  `open` at the service where the two meet.
- null for any other device without a vault.

Each `nonce` is 32 fresh random bytes.

The reader commits to its nonce before it sees the display's, and the display checks that the opened
nonce matches. The reader sends *open* only after a valid *hello* from the display. Without this order,
someone in the middle could try keys until both values are the same.

Then both sides compute

`value = HKDF-SHA256(ikm = compare || reader's nonce || display's nonce, salt = SHA-256(R || D), info = "ky1/connect-value", L = 8)`

where `R` and `D` are both *hello* messages as sent, with `enc`. As a big-endian integer modulo 1,000,000
it gives six digits. Both devices show it, with the name of the other device, the app, and who gives
what to whom.

Then, in any order:

| Message | Meaning |
|---|---|
| `["yes"]` | This side's user has confirmed. |
| `["no"]` | It ends here. |
| `["grant", origin, vault ID, generation, admin_pub, secret, is_administrator]` | Access |
| `["done"]` | The access is stored. |

The giving side sends *grant* only after its own user confirmed and the other side said *yes*. The
receiving side refuses a *grant* before its own user confirmed, or with another role than was
announced in *hello*. The vault can be a successor of the announced one. Before the grant, the giving side adds the device to the device list (section 8).
If *done* does not arrive, the device is on the list and may or may not be connected. The user can see
it there, and try again or remove it.

Access goes from the one side with a vault to the one without, if the first is an administrator.

If neither has a vault, the side with the higher integer makes one, and the reader if both are the
same. Null is lower than any integer. After both users have said yes, that side creates the vault at the
service where they met, with the delivery key from its *hello*, and gives the other the member role. If the
service refuses, it sends *no*.

All other combinations end with an explanation: neither has a vault nor could make one, both have one, or
the only one with a vault is a member. So do different apps.

A device that manages others, whatever their app is, has `*` as its app. If the other one has a vault and is an
administrator, it gives the administrator role, whatever `gives` says. It says so to its user. From then on, the
new device belongs to the app from the other's *hello*. Such a device never makes a vault, so if the other one has none,
it ends with that explanation. Where two devices have the same app, nothing of this applies.

### What a device brings along

A device that is let in can bring its records. They are from another history if the device was never connected or left
another vault. Deletion vectors only mean something in the history they are from: a marker would delete a record
that has the same ID by chance, and a higher counter would replace it as a whole. So before the first request, in one
step with storing the new keys, the device

1. keeps only the states that make up the live records as the app sees them, confirmed, held and in the outbox,
2. empties their deletion vectors, and leaves their stamps and values,
3. drops everything else, also deletion markers and what an earlier deletion has beaten,
4. goes on with a new replica ID, because its counters begin anew.

The rest is the ordinary repair of section 7: what the vault does not have goes to the outbox. A live record in both
is merged field by field. A record that the vault knows as deleted stays deleted, and one that was deleted and
brought back there keeps the vault's fields.

A device remembers the ID of the vault it left. If it comes back to that one, the history is the same, and all of it
counts. After a removal the vault has another ID, so deletions made offline by a removed device are not taken
over when it is let in again. The records then come back on that device.

### Relay

The calls are not signed. Each side makes a random `token` of 16 bytes and proves with it that it is the
same side. A repeated call has the same effect as one.

| Call | Body | Answer |
|---|---|---|
| `POST /v1/connect` | `join`, `token`, `digits` (true or false) | `session` (16 bytes), `expires_s` (integer), and with `digits` also `locator` (text) |
| `POST /v1/connect/join` | `join` (bytes, or the locator as text), `token` | `session` and `expires_s`, or `conflict` if there is a reader already |
| `POST /v1/connect/{session}/{side}/{n}` | The message | Empty |
| `GET /v1/connect/{session}/{side}/{n}?wait={s}` | | The *other* side's message `n`, or empty if it does not come in time |
| `DELETE /v1/connect/{session}/{side}` | | Empty. The exchange is over for both. |

`{side}` is `display` or `reader`, the caller's own. The last three calls need the header `Kybisis-Token`
with the token in base64url. Whatever does not exist, has expired, or has another token is `not_found`,
so nobody learns which it was. A message is at most 4 KiB, and a side sends at most eight. A different
message under a number already used is `conflict`. Too many calls from one address get `rate_limited`.

The relay picks a random locator among those not in use. This one has four digits and at most 4,096 exchanges.
The relay keeps this for ten minutes, and only in memory if it can. If it restarts, the user starts over with a new code.

## 15. Recovery sheet

*Tested by the implementer. **Not reviewed by anyone else.** Do not rely on it before that. The
fixtures are in [`recovery.json`](fixtures/recovery.json).*

With a recovery sheet, the user gets back into a vault when every device is lost. The sheet has a code,
the service's address and the name of the app. The service keeps a sealed **recovery note** that only the
code opens. A vault has at most one sheet.

### What it protects against

| Attacker | Outcome |
|---|---|
| Someone who sees the sheet | Can read and manage the vault. A new sheet ends that. |
| Someone with an earlier sheet, who also kept a copy of its note | Nothing after the new sheet, because the vault got new keys. |
| The service | Cannot open the note, and cannot make one up. It can withhold the note, or return one that is out of date. |
| A device, or a device that was removed, together with the service | Could make up a note that leads to another vault, if the sheet was made while the device was connected. It gets no access to this one. |
| A removed or stolen administrator's device | Has the code if it made the sheet or was connected with it, and can come back with it. The app must say so when such a device is removed, and offer a new sheet. |

A sheet does not replace a backup. If the service has lost the vault, the sheet opens nothing.

### Code

160 bits, in this order: a random **secret** of 128 bits, the **cell** of the vault as 20 bits, and a check
of 12 bits. Each number has its highest bit first. The check is the first 12 bits of
`SHA-256("ky1/recovery-code" || 0x00 || secret || cell as 4 bytes, big-endian)`.

Five bits at a time make 32 characters of the alphabet `0123456789ABCDEFGHJKMNPQRSTVWXYZ`. The sheet shows
them in groups of four with hyphens. Whoever reads a code ignores case, spaces and hyphens, takes O as 0
and I and L as 1, and refuses everything else, also a wrong check.

The QR code on the sheet has `{service origin}/c#recover={32 characters}`.

### Keys

With `HKDF-SHA256(secret, no salt, info, length)`:

| `info` | Length | Name | |
|---|---|---|---|
| `ky1/recovery-lookup` | 16 | `lookup` | Finds the note |
| `ky1/recovery-key` | 32 | | X25519 secret key of `recipient` |
| `ky1/recovery-psk` | 32 | `psk` | Shows that the note was made by a device of the vault |

The device list (section 8) has `sheet = [lookup, recipient, psk]`, so every administrator can renew the
note, and nobody can derive the code. `psk` must not reach the service.

The administrator's device that made the sheet, or was connected with it, keeps the code where it keeps the
administrator secret, so that the user can see it again. It never sends the code to another device, and forgets
it with the vault. Before it shows the code, it compares it with `sheet` in the present list: another administrator
may have replaced it. A device that does not have the code says so.

### Note

`enc || ciphertext` by HPKE with the algorithms of section 8, in mode PSK, to `recipient`. `psk_id` is
`ky1/recovery`, `info` is the encoded array `["ky1", "recovery", lookup]`, and `aad` is empty. The plaintext
is the encoded array `[1, app, vault, generation, administrator secret]`. RFC 9180 asks for a `psk` with 32 bytes
of entropy. This one has 16, like the code it comes from.

`recovery` in *roster* and *replace* is `[lookup, note]`. It has to be there exactly when the list in the
same message names a sheet, and the note leads to the vault the list belongs to. The service replaces
what it had for the vault in the same transaction, or deletes it if `recovery` is missing. So the note
always leads to the present vault. A note is at most 1 KiB. A `lookup` that another vault uses is
`conflict`.

### Making a sheet

The administrator writes a new list with the new `sheet`, reads the note back with the new code, and only
then shows the sheet. An app does this only for the first sheet, or if the user says that somebody else may know the
old one. If there was one before, it also replaces the vault by one with new keys and the
same devices (section 8). Removing a sheet works the same way.

### Using it

1. Get the note with `GET /v1/recovery/{cell}/{lookup}`, the cell in decimal. The service limits the calls
   from each address.
2. Open it. The administrator secret in it gives all keys (section 5).
3. Read the vault. If it is closed, somebody replaced it just now: start again. If the service was
   restored, ask the user before confirming it. Other devices may have newer content.
4. Add the new device to the list as an administrator, with a delivery key of its own.

The code remains valid. The app should list the devices, so the user can remove the lost ones.

After a restore, the service has the note from the time of the backup. An administrator's device puts
the present one back when it confirms or repairs the vault (section 9).

## 16. Exported files

*Tested by the implementer. The fixtures are in [`export.json`](fixtures/export.json) and
[`export.age`](fixtures/export.age).*

An export is a copy of a vault's content that does not need the service, the vault's keys or a device. It
is a binary file in the [age format](https://age-encryption.org/v1), encrypted with a passphrase. That format
detects changes, missing parts and a cut-off end.

The writer makes the passphrase: 28 characters of the alphabet in section 15, which is 140 random bits, in
groups of four with hyphens. The hyphens and capitals belong to it. A reader that is given 28
characters of this alphabet, in any case and with any spaces and hyphens, and with O for 0 and I or L for 1,
restores that form. It takes any other text as it is. Because the passphrase is random, a scrypt work factor of
15 is enough.

The encrypted content is a sequence of frames, `u32be(length) || CBOR`, each at most 1 MiB:

| Frame | |
|---|---|
| `["kybisis-export", 1, app, vault, generation, created_ms]` | First, once. Everything but `app` is only informative. |
| `["page", [change, ...]]` | Any number. Changes as in section 4. |
| `["end", number of pages]` | Last, once. A file without it is refused as a whole. |

The writer includes edits it has not sent yet and leaves out writes that are held back because their stamp
is in the future. It writes to a temporary file, reads that back and only then gives it its name. The file has
no keys, no device list and no recovery sheet.

An import reads the whole file before it changes anything. The values become new edits of the importing device,
with new stamps. The file's stamps and deletions belong to another history and are never merged:

| In the file | Here | Import |
|---|---|---|
| Live | Never seen | Added |
| Live | Live with the same values | Nothing |
| Live | Live with other values, or deleted | Nothing, unless the user asks for the file's version |
| Deleted | Anything | Nothing |

An app shows these numbers first. A file from another `app` is refused.

## 17. Moving to another service

*The rules are modelled: [`sim/src/moving.rs`](../sim/src/moving.rs) goes through every order of events while
nothing is restored. What happens after a restore, and *finish* with a note, are only tested, against real services. The
messages have fixtures in [`control.json`](fixtures/control.json). The service, the
Rust client and, for following, the TypeScript client do it.*

A vault can move to another service, and its devices follow without being connected again. The two services
do not know each other and do not talk to each other. An administrator's device asks both and does one step
after the other.

At most one of the two vaults takes writes at any time. In between there can be none, and then edits
wait on the devices. One case is not covered: the source's service is restored from a backup, and an administrator
accepts what it has although the vault had moved. That ends with *finish* if the device that moved it had
not finished yet. If it had, and the service has also lost its copy of the note, there are two vaults.

### Parts

The vault that is left is the **source**. The other service gets a **new vault** with new secrets and an ID
of its own. An **attempt** fills the new vault with a snapshot. It is named by the ID of that snapshot, because
only one attempt can be the one that counts.

The new vault begins with generation 0. The other service has no notes from before, and needs none.

### Note

As in section 8, with another kind and a tenth part:

`[1, "move", source, successor, 0, attempt, admin_pub, member_pub, grants, origin]`

`origin` is the address of the other service without a path, such as `https://sync.example.org`. The
`generation` is the new vault's, here and in `info` of the grants.

A device must take the address from this note alone, after it has checked the signature with the key it
keeps. A redirect, a header or an unsigned answer never leads to another service. It must refuse an address
that it would not accept from the user (section 12).

### The new vault

1. *arrival* announces it. `create` has an empty `roster`, and it needs the operator's permission like any
   new vault. It is signed by the new vault's administrator.
2. It can be filled with snapshots and read, but takes no other writes.
3. *activate* makes it an ordinary vault, if its active snapshot is the one that is named. It gets
   `roster` as its device list, with revision 1.
4. It is **withdrawn** when its administrator asks for that or after 24 hours, also by restoring
   the service. **A withdrawn vault never comes back.** The service keeps its ID, and refuses to
   announce or activate it again. Otherwise a late request could open it after the source is open again.
   A vault that is active cannot be withdrawn.

Every call can be repeated and then succeeds again. *activate* for another snapshot than the first one, and
*activate* for a withdrawn vault, get `conflict`.

### The source

1. `POST /move` **freezes** it, if its head and the revision of its device list are what the request says.
   So the snapshot has everything that was ever accepted. The service checks the signature of the note
   and keeps it, but shows it to administrators only.
2. A frozen vault can be read. Everything that changes it gets `read_only`, also a replacement and a
   changed device list. *log page* has `read_only` and `moving`.
3. `DELETE /move/{attempt}` opens it again. `POST /move/{attempt}/finish` closes it for good, and publishes the
   note like any other. Both do nothing but answer `conflict` if another attempt froze the vault.

### Order

An administrator asks the source first and then the new vault, and does what follows from the two answers:

| Source | New vault | Moving | Giving up |
|---|---|---|---|
| Open | Unknown | Announce it | Done |
| Open | Withdrawn | Announce another one | Done |
| Open | Waiting | Upload a snapshot for a new attempt, then freeze the source | Withdraw the new vault |
| Frozen | Waiting, with the snapshot of this attempt | Activate it | Withdraw it |
| Frozen | Waiting, with another snapshot | Withdraw it | Withdraw it |
| Frozen | Unknown or withdrawn | Open the source | Open the source |
| Not closed | Active | Finish at the source | Finish at the source |
| Closed | | Done | Done |

- The order of the two questions matters. The other way round, an old answer about the new vault could lead
  to opening the source again after the new vault was activated.
- An answer that got lost is no answer. The administrator asks again. It must never conclude from a
  timeout that something did not happen.
- Everyone can stop at any point and go on later. Any other administrator can go on as soon as the source
  is frozen: `GET /move` has the note, and in it are the address and a grant for each administrator.
- The device that decides stores the new vault's ID and secrets before it sends anything.
- If the source was restored from a backup and is not frozen any longer, the administrator sends the note
  with *finish*. The service checks it as if the vault was being frozen, except for the position: the new vault
  takes writes already, so there is no way back. That also works after another administrator has confirmed the
  backup. What devices have written there since, they bring along. A note from anyone but an administrator's signed
  request must not close a vault that was not restored, because it can belong to an attempt that was given up.
- If the source was replaced after such a restore, the note does not fit any more. The administrator then forgets
  the new vault, which no other device knows.

### Afterwards

- The new vault has no recovery sheet. An earlier one has the address of the old service. The app must
  say so and offer a new sheet.
- The old service only knows the note. A device that comes back after the old service is gone has to be
  connected again.
- The operator of the old service sees where the vault went.

### What a dishonest service can do

The source's service has the note from the moment it freezes the vault. If it shows it to devices too early,
or shows one from an attempt that was given up, those devices arrive at a vault that takes no writes, and
keep their edits. It gains nothing it could not do by refusing to answer.
