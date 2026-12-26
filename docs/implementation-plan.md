# Kybisis implementation plan

**Draft 6 · 26 December 2026 · Engineering plan for the first implementation**

A person saves a film on a TV. It appears on their laptop. Neither device asks for a username or password. The operator runs one Rust executable with SQLite on local disk. The applications keep usable copies of the data and encrypt changes before sending them.

This document supersedes Draft 5. It describes a proposed protocol and engineering milestones. No production implementation, external security review or capacity benchmark is claimed. The first deliverables are the executable data model, the protocol specification and a working connection flow on real hardware.

## Contents

1. [Scope and decisions](#1-scope-and-decisions)
2. [User experience](#2-user-experience)
3. [Architecture and application boundaries](#3-architecture-and-application-boundaries)
4. [Record semantics and offline edits](#4-record-semantics-and-offline-edits)
5. [Sync, snapshots and repair](#5-sync-snapshots-and-repair)
6. [Configurable storage](#6-configurable-storage)
7. [Data protection and compatibility](#7-data-protection-and-compatibility)
8. [Connecting devices](#8-connecting-devices)
9. [Membership, removal and recovery](#9-membership-removal-and-recovery)
10. [Combining data and moving servers](#10-combining-data-and-moving-servers)
11. [HTTP API](#11-http-api)
12. [SQLite storage](#12-sqlite-storage)
13. [Installation and operation](#13-installation-and-operation)
14. [Capacity and scaling](#14-capacity-and-scaling)
15. [SDKs and first integrations](#15-sdks-and-first-integrations)
16. [Delivery milestones](#16-delivery-milestones)
17. [Verification and release criteria](#17-verification-and-release-criteria)
18. [Dependencies, decisions and references](#18-dependencies-decisions-and-references)

## 1. Scope and decisions

Kybisis synchronizes small structured records such as favourites, bookmarks, reading positions and application preferences. A **vault** is an independently encrypted dataset. A **cell** is one SQLite database file containing many vaults. A **relay** briefly brings two devices together. The relay and the storage server may run at different addresses.

### Requirements

- Local reads and writes work immediately, before connection and during outages.
- No user accounts, email addresses, mandatory passwords or external identity provider.
- Installed clients encrypt content end to end. The operator provides storage, routing, limits and backups.
- A single Rust binary runs with embedded SQLite. Docker, a managed database and a public pairing service are optional.
- A published protocol and common test fixtures let other languages interoperate without linking Rust.
- Routine sync transfers changes. A full vault must fit the supported device's durable storage, with extra space for repair. Larger vaults can be processed in pages.
- A deployment can increase the storage allowance without changing the protocol, resetting the vault or connecting devices again.

Version 1 excludes collaborative text editing, media storage, password management, browser session replication, arbitrary file mirroring and automatic multi-primary operation. A larger allowance supports larger structured datasets. It does not turn a single operation into an unbounded upload.

### Decisions introduced or revised in Draft 6

| Area | Decision | Where to verify |
|---|---|---|
| Generation model | Every generation change (removal, deletion-vector retirement, over-quota maintenance) creates a new same-cell successor vault via `/replace`. Ordinary compaction stays within the same vault and generation. | Sections 5, 6, 9, 11 and 12 |
| Member authority verification | Every member device receives and pins `admin_pub` in its grant and transition records so it can verify rosters, transitions, closures and move forwards. | Sections 7, 9 and 10 |
| Successor creation | Same-cell pending successors are created via `POST /vaults/{V}/successors` with dual source-admin + new-admin authorization, working under `key` and `closed` creation policies without a server creation key. | Sections 9, 11 and 13 |
| Cross-server moves | Re-encrypt pages client-side for the destination vault ID and snapshot ID (preserving strict AAD binding). Activate destination while source is frozen, before publishing permanent forwarding, avoiding unrecoverable freeze deadlocks. | Sections 7 and 10 |
| Relay hardening | Issue opaque per-side capability tokens (`display_token`, `reader_token`) via separate allocate/join endpoints. Use 4+ locator digits on shared relays to resist blind slot hijacking and exhaustion. | Sections 8 and 11 |
| Cryptography profile | Standardize on Curve25519 across the stack by using RFC 9382 `SPAKE2-Ed25519/SHA-256/HKDF/HMAC` alongside Ed25519 and X25519. Apply compression policy at the vault/page boundary. | Sections 7, 8 and 15 |
| CRDT & HLC clarity | Enforce live-only patching at author time while merging reordered patches as partial live states to preserve commutativity. Clamp remote HLC drift and defer immutable stamping for locally invalid clocks prior to first send. | Sections 4 and 17 |
| Snapshots, pins & scale | Make `GET /snapshots/{S}` read-only and separate bounded `POST /snapshots/{S}/pin`; do not promise cross-snapshot ciphertext reuse after pin expiry. Add `owner_role`, `purpose`, page `kind`, `snapshot_pins`, composite `policy_revision` and staggered `seen_month` updates. | Sections 5, 6, 11 and 12 |
| TV-to-TV pairing | Two local-only TVs can pair and create a vault directly without a phone or PC using digit-only entry; the joining TV holds initial admin authority and can later promote a phone/PC and optionally step down to member. | Sections 2, 9, 15 and 17 |
| SDK ergonomics | `put` creates or explicitly recreates a record after user intent; `patch` updates live records only and rejects deleted items. | Section 15 |

## 2. User experience

### First connection

1. On first launch the app works locally. No setup wizard appears.
2. Open **Settings → Sync → Connect a device**. Show a QR, a grouped numeric code and an input field. Give the TV remote a predictable focus order.
3. Scan the QR or type the displayed code on the other device. Either side can have existing data. The screen refreshes expired codes automatically and announces a refresh to assistive technology.
4. Both screens identify the app, the other device and what will be shared. Confirm on each device. On a TV this takes one press of OK.
5. Keep local edits available while the initial copy downloads. Show a count only after the data has been verified and committed, for example **Connected. 42 favourites synced.**

When both sides are local, prefer an admin-capable phone, computer or CLI to create the vault and hold admin authority (giving the TV a member grant). **When both sides are local-only TVs**, allow them to pair and create the vault directly without a phone or computer: one TV displays the grouped numeric code, the other enters the digits via remote number keys or an on-screen digit pad, and the joining (code-entering) TV creates the vault as initial administrator while the displaying TV receives a member grant. (If the configured storage server uses `create = "key"` and neither TV has a creation credential yet, explain that a server setup link/creation key or an already provisioned device is required.) When a phone or computer joins later, offer to promote it to administrator and optionally demote the TV to member.

When only one side has a vault, an authorized administrator (including an admin TV) approves membership. A new or local-only TV can display an invitation for an existing administrator to approve. An existing **member** TV cannot approve new devices; when neither peer has admin authority for an existing vault, direct the user to their enrolled admin device (phone, computer or admin TV) before starting the handshake. When both sides already sync, compare vault identities first. The same vault needs no import. For different vaults offer an explicit preview, then **Combine favourites**.

A device may hold several independent application connections. The control panel presents them together and identifies exactly which apps each action affects. Removing a physical device from three apps is three tracked operations. Show partial completion and offer retry for the remaining apps.

### Messages and behaviour

| Condition | Display or action |
|---|---|
| Local edit persisted | Saved here. |
| Offline | Saved here. Will sync when you're online. |
| Service unavailable | Saved here. We'll keep trying. |
| Invalid or expired code | That code didn't work. Use the new code on the other screen. |
| Different pairing services | Scan the QR code or choose the same connection service on both devices. |
| TV date prevents HTTPS | Check the TV's date and time, then try again. |
| Background transfer | Downloaded 320 of 860 favourites. |
| Conflicting edits | Keep the losing value in Recently changed. Undo creates a fresh edit. |
| Device removed | This device was disconnected. Your local copy is still available. |
| Remote allowance exhausted | Sync storage is full. Changes are saved here. Show usage and a retry action. |
| Local disk full | Couldn't save on this device. Free up space and try again. |
| Server recovery needed | Changes are saved here. An administrator needs to confirm recovery. |
| Recovery unavailable | If you lose all your devices, you may lose this data. Save a recovery code. |

Keep terms such as cursor, vault, token and snapshot out of normal screens. Offer recovery after a second device joins or after three days of connected use. Never block local use on saving a code. Provide English and Hungarian strings, screen-reader labels, remote navigation and an accessible alternative to QR scanning.

### Acceptance targets

| Measurement | Release target |
|---|---|
| TV connection with the 42-item fixture, correct clock and configured relay | Median under 20 seconds from opening the screen to committed data |
| First attempt without help | At least 9 of 10 new participants |
| Remote typing in the standard TV-to-phone/computer flow | Zero characters (digit-only entry on a numeric pad for TV-to-TV pairing) |
| Change visible in a second foreground client | p95 under 2 seconds on the published reference network |
| Simultaneous ordinary edits | Zero decision dialogs |
| Large first copy | Visible progress, interruption and restart within a pinned snapshot without discarding completed pages |

Record setup time separately for a private relay, manual approval and a large first copy. Background clients have a separate delivery schedule.

## 3. Architecture and application boundaries

| Component | Responsibility |
|---|---|
| `crates/core` | Pure Rust state transitions, merge, serialization, connection, recovery and protocol validation. Hosts supply time, entropy, I/O and network results. |
| `crates/server` | HTTP, relay, admission, request verification, SQLite, maintenance, installation and backup. Exclude content decryption routines from the server build. |
| `crates/client` | Native durable store, transport, outbox, export, management and CLI. |
| `crates/ffi` | Versioned C ABI plus Kotlin bindings. Support hosts that supply their own network stack. |
| `spec/` | PROTOCOL.md, compatibility policy, fixtures, error registry and conformance runner. |
| `sim/` | Deterministic scheduler, trace storage, failure reduction and model oracles. |
| `js/` and `extension/` | Independent TypeScript implementation, web component and two browser packages. |
| `integrations/` | Native TV sample, Android sample and optional Home Assistant app. |

Each client keeps a durable local replica, pending operations, checkpoints and a connection registry. HTTP handlers use bounded queues. A waiting read holds no SQLite transaction. One writer owns each cell. The relay uses expiring memory and can restart without damaging stored data.

### Application identity and device management

An app registers a stable reverse-domain identifier and schema version. Bind the identifier to the encrypted manifest, pairing approval, export metadata and local store. An identifier is a namespace. Access requires an independent grant. A vault belongs to exactly one application and data-sharing scope. Use separate vaults for private settings and shared favourites when the device lists differ.

For example, `org.example.rdtnative.favourites` and `org.example.anyonetv.settings` use independent vaults, secrets, quotas and recovery records. These are sample names. Applications choose their production identifiers before publishing data.

A trusted local manager can show connections, device names, roles, last successful sync, pending edits, storage usage, recovery status and migration progress. It obtains this information from explicitly enrolled apps. Keep it optional. Sandboxed applications integrate through platform-approved sharing or a user-approved handoff. A browser extension cannot silently enumerate TV apps. Shared setup can present multiple grants, each separately approved. The server requires no user directory or global device identifier.

## 4. Record semantics and offline edits

A record has a collection, a stable ID and named fields. A film can use its catalogue ID. A browser bookmark needs its own stable ID because a user may save one URL in several folders. Each collection declares its identity and normalization rules. Preserve unknown fields across reads, edits and snapshot rewrites.

### Field updates and HLC bounds

A field carries a value or explicit field-clear marker and a stamp `(milliseconds, logical_counter, replica_id)`. Compare in that order. On an exact stamp tie, compare the deterministic encoded field operation as unsigned bytes. A patch touches only named fields. Missing fields mean unchanged. A stored null and clearing a field have different encodings.

A hybrid logical clock (HLC) orders field updates and advances on received events. Persist its high-water mark with each write. Use a bounded offset estimate (also informed by verified HTTPS server time) and a strict maximum forward drift bound (`max_hlc_drift`, e.g., 5 minutes):

- **Before first transmission:** If the local wall clock is demonstrably implausible (for example 1970 or far in the future relative to last verified time or HTTPS service time), persist local edits immediately as local-only drafts in the outbox and defer assigning their final wire HLC stamp until clock correction or verified offset acquisition.
- **After first transmission:** Once an operation is stamped and submitted to the network, its operation ID and stamp are strictly immutable, including after uncertain network responses.
- **On receiving remote events:** Clamp or quarantine incoming physical timestamps exceeding `local_adjusted_wall_time + max_hlc_drift` so a misconfigured peer cannot permanently advance the vault's HLC into the far future. A clock cannot establish the true wall-time order of unrelated offline edits.

### Record deletion and explicit recreation

Use a **per-record deletion vector**. Each entry is the highest deletion counter observed for one replica for this record. Missing entries mean zero. The initial vector is empty. A live record carries its vector and its field map. A deleted record carries its vector and no live fields. Absence of a record is separate from deletion.

- To delete, increment this replica's counter beyond its observed component in the record's current vector (`V[self] = observed[self] + 1`) while preserving all other observed components, and persist the resulting vector with an empty record. A repeated delivery reuses the recorded counter.
- **Authoring rule for patches:** A client may author an ordinary patch only against a locally live record, carrying that live record's current vector `V`.
- **Recreation rule:** To bring back a deleted item, require an explicit add or undo that observed the deletion. Start a fresh field map with the observed deletion vector `V`. Undo may copy previous fields intentionally.
- **Merge rule (full records, partial patches and deletion markers):** Merge two states by taking the componentwise maximum of their vectors. A live state **or partial patch** contributes its fields if and only if its vector equals that maximum. If neither input is live with a vector equal to the maximum, keep the merged deletion marker. If both qualify, merge their present fields independently by stamp.
- Compare vectors after removing zero components. Persist replica identity and counters atomically. Use a fresh replica ID after restore or cloning. Keep the original identities of already issued operations.

Because a valid replica only authors a patch at vector `V` after observing a live state at `V`, merging a reordered `patch(V, partial_fields)` before `create`/`recreate(V, ...)` produces a partial live state at `V` that converges identically once the remaining operations arrive. A delayed patch from an older vector (`V_old < V_max`) fails equality with `V_max` and is ignored without rebasing. A live state matching a marker's vector represents a recreation that observed that deletion; a concurrent independent deletion adds a component or advances a counter and wins over the older live state. Field timestamps cannot override this rule.

| Scenario | Expected result |
|---|---|
| TV edits a title offline while the phone deletes the item | Deleted, even when the TV clock is ahead |
| Laptop reads the deletion and explicitly adds the item | Live with the new field map |
| A delayed title patch from before deletion arrives | The old title stays absent |
| A patch authored after recreation arrives before the recreation op | Converges identically once both arrive (commutativity preserved) |
| Two devices delete independently and one recreates before seeing the second deletion | Deleted until an explicit add observes both deletions |
| Two devices recreate after seeing the same deletions | Merge the new fields deterministically |

The model must satisfy associativity, commutativity and idempotence for full records, partial patches and markers. Keep a separate local history for Undo. Do not copy it to a newly joined device by default.

### Restoring an earlier time

Added after draft 6, at the user's request. Neither Undo nor the server's backup covers this: Undo has only edits of this device, and a restored server gets back from the devices what its backup lacks.

- Each device keeps restore points of what the user sees, whoever changed it: before the first change of an hour, and before connecting, importing and restoring. When a record changes for the first time after a point, its previous content goes to that point in the same transaction.
- The user picks a time, sees which records were different, and restores all of them or some.
- A restore consists of new edits that observed the present state. It never brings back vectors, stamps, cursors, members or keys.
- It makes a restore point first, so it can be taken back.
- Points stay on the device. The service could not make them, because it cannot read the content.

### Retention

Version 1 retains deletion vectors during ordinary compaction. Expiring history may use immutable date buckets with an agreed retention boundary. Never expire ordinary deletion markers by wall time alone. For long-lived collections, section 6 defines a coordinated generation-change maintenance operation to retire old metadata.

## 5. Sync, snapshots and repair

Each vault has a current head, an active snapshot covering a prefix of changes and an append-only tail. A cursor is opaque to the client. The server associates it with the vault generation, a sequence number and a fresh random tag. Every newly created vault starts with an active initial image at `(through_seq = 0, through_tag = T0)` so the initial empty cursor remains verifiable in `images` after subsequent appends overwrite `vaults.tag`, until the first compaction advances `through_seq`. A new constant-size head tag distinguishes histories that reuse old sequence numbers. A restore also changes the service restore identifier.

### Normal cycle

1. Save a local mutation, its operation ID, clock state and outbox item in one durable transaction. Only then report local success.
2. Submit bounded batches with the last verified cursor (`after`) and read `limit`. If `after` is recognized (either matching the active snapshot's `through` cursor or an existing `log` entry), the server appends accepted changes and returns a bounded page of changes after `after`, including concurrent writes. If `after` has been compacted or is unrecognized, the server rejects the append with `409` (`cursor_compacted`, returning the current snapshot reference) so the client performs full sync and reconciles before retrying.
3. Validate each page before applying it. Persist the merged replica, processed cursor and confirmed outbox changes atomically. A cursor advances only as far as the last processed entry, even when the response advertises a newer head.
4. Retry a request with the same operation ID and write-payload digest. The receipt's `request_digest` covers **only the write batch payload**, never the mutable `after`/`limit` read parameters or HTTP signature timestamps, so retrying a lost reply after advancing the read cursor never causes a false mismatch. Reject reuse with different write content. After receipt expiry, reconcile the relevant state before reissuing. Never clear an outbox solely because a request was sent.
5. While a screen is open, wait up to 25 seconds for changes, with jitter on reconnect. Check the head again after registering a waiter. Release connections on cancellation. Applications with a shorter network timeout must advertise a shorter wait.

### Full sync and compaction

A client without a recognized cursor reads the manifest via `GET /vaults/{V}/snapshots/{S}` (side-effect-free), acquires a bounded pin via `POST /vaults/{V}/snapshots/{S}/pin`, fetches the manifest's index pages (if any) and data pages, and then reads the bounded tail through a fixed high-water mark. Use a staging store and a durable bitmap of received pages. Verify the complete manifest before switching the active local view. Preserve local edits made during the download.

Within the same pinned snapshot, app restarts and transient disconnects resume from the durable bitmap without discarding completed pages. Slow clients may renew an active pin via `POST /vaults/{V}/snapshots/{S}/pin` up to a server-enforced maximum lifetime and per-vault pin cap. Because every new snapshot uses a fresh snapshot ID in page AAD and fresh 24-byte nonces (Section 7), ciphertext pages are **not** reusable across different snapshots: if a snapshot is compacted and its pin expires before download finishes, discard the stale staging pages, fetch the new manifest and restart the staged download while preserving all local edits.

To compact within the **same vault and generation**, take a consistent view of **acknowledged** state through cursor `B`. Reconstruct it separately from pending local edits when necessary. Upload encrypted pages (and any index pages) plus a manifest in a temporary staging session. Publication via `POST /vaults/{V}/uploads/{U}/commit` checks the exact previous snapshot ID, the existence of `B` in the current history, contiguous uploaded pages, the pages root digest and the quota rule. Atomically replace the active manifest and prune only `log` entries through `B`. Preserve every later append. A competing publisher reloads on conflict. No write can be acknowledged by a snapshot alone.

Start compaction near 128 fragments or 64 KiB of tail for small vaults. Scale the byte trigger with snapshot size and measured write rate. At the hard tail bound (`max_tail_entries`), reject new appends with `409` (`compaction_required`) while allowing reads, compaction and admin maintenance. Keep the prior snapshot as `retained` until its retention floor and active bounded pins expire. Reclaim abandoned staging uploads on expiry.

### Recovery decisions

| Observation | Required client behaviour |
|---|---|
| Cursor compacted (`409 cursor_compacted`), current membership and generation verified | Fetch a full view, compare, then send missing authorized state. |
| Server restored from backup | Pause writes until the restored cell has passed the recovery procedure below. |
| Unknown vault (404) | Keep the local copy. Check known moves and successors. Ask an admin to repair if unresolved. |
| Permanent closure (410) | Verify the admin signature with pinned `admin_pub` and follow an authorized successor/forward or stop. |
| Conflicting successors | Preserve branches, suspend writes and require admin reconciliation. Never pick a winner by sorting random IDs. |
| Temporary unavailability | Keep the outbox and retry with exponential backoff and jitter. |

**Restore procedure.** Start the restored cell in maintenance mode with a new restore identifier. Reconcile its closure and movement journal (`transitions`) against an independently retained copy and available admin checkpoints. Establish the latest authorized generation before reopening writes. If a prior removal cannot be resolved, keep that vault closed to writes and let an admin create a fresh successor for confirmed members. A member must never recreate an unknown vault automatically.

For a verified active generation, merge surviving clients' state and republish missing acknowledged values and markers. Equality of current records is the recovery target. Compaction may have discarded individual historical operations. Changes lost from every durable copy are unrecoverable. A fully untrusted server can withhold or roll back information. Offline clients cannot independently prove that they have the latest membership.

## 6. Configurable storage

**1 MiB is the initial policy default only.** An operator can select a larger value at installation, change it later for all inheriting vaults, or override it for one vault. A vault can grow from 1 MiB to 64 MiB or 1 GiB without a format change, key rotation, new pairing or a new server. The examples describe configuration values. Actual capacity depends on measured disk and client resources.

### Operator configuration

```toml
[storage]
default_vault_mib = 1
fragment_kib = 256
snapshot_page_kib = 256
decoded_page_kib = 4096
read_page_kib = 1024
max_tail_entries = 1024
staging_pool_mib = 512
disk_reserve_mib = 1024
```

All names and commands in this plan describe the proposed interface. For a deployment with a 64 MiB default, set `default_vault_mib = 64`. A 1 GiB vault also needs sufficient temporary disk space. For example, raise the staging pool to 2048 MiB if the host can provide it. Check the actual upload reservation before accepting a session.

```sh
kybisis quota show --vault "$V"
kybisis quota set --vault "$V" --mib 256
kybisis quota set --vault "$V" --mib 1024
kybisis quota clear --vault "$V"
kybisis config check
kybisis reload
```

- **Precedence.** An explicit per-vault setting wins over the current server default. Clearing an override resumes inheritance. A changed default affects existing inheriting vaults immediately in O(1) without rewriting per-vault SQLite rows. Apply validated configuration atomically. Reject invalid reloads without changing active limits.
- **Authority.** Only the server operator can raise an allowance through the local management interface. A vault administrator can inspect the effective policy and request more space from the operator out of band; v1 exposes no HTTP endpoint to request or mutate quotas. The client cannot grant itself more storage.
- **Representation.** Use positive, checked 64-bit byte counts in storage and decimal strings for quota fields in HTTP metadata and JavaScript-facing APIs. One MiB is 1,048,576 bytes. Reject zero, negatives and overflow. No magic value disables all resource limits.
- **Accounting.** Charge the encrypted active snapshot manifest, index pages and data pages plus the encrypted live tail, including padding and envelope overhead. Enforce the limit in the writer transaction. Account for metadata, receipts, closed markers, obsolete pinned pages, WAL, backups and temporary uploads separately at the host level. Bound each pool.
- **Discovery.** Public service information advertises defaults and maximum request sizes. An authenticated vault response reports `limit_bytes`, `used_bytes`, `remaining_bytes`, `over_quota`, a composite `policy_revision` (`"<global_policy_rev>:<vault_policy_rev>"`) and whether the allowance is inherited. Changing the server default bumps `global_policy_rev`; changing a per-vault override bumps `vaults.policy_rev`. Show usage and pending local data separately. Refresh after policy changes and capacity errors.
- **Raising a limit.** Resume pending uploads on the next policy refresh. Keep operation IDs and cursors. No client rebuild, dataset conversion or re-enrolment is allowed.
- **Lowering a limit.** Preview the affected vault count. Keep every accepted byte, allow reads, export, removal, closure and size-reducing compaction or maintenance. Pause growth while over quota. Resume once usage fits. Never truncate data to match a new default.

**Example policy change.** A server defaults to 64 MiB. Vault A inherits that setting and vault B has a 256 MiB override. Raising the default to 128 MiB changes only A and bumps `global_policy_rev`. Clearing the override for B bumps B's `vault_policy_rev` and gives it 128 MiB. If B already stores 160 MiB, the service preserves all 160 MiB and reports 32 MiB over quota.

### Avoiding hidden size limits

A fragment limit bounds a single request. A decoded-page limit bounds one decompression operation. A read limit bounds one response. None of these limits caps total vault size. Split batches before encoding and split snapshots at record boundaries. Separate manifest **index pages** (`kind = 'index'`) allow a large snapshot to list more page descriptors than fit in one message. Bound index depth and validate page counts before allocation. Include index pages in accounting.

Because a multi-GiB vault's full list of page digests can exceed `fragment_kib`, `POST /vaults/{V}/uploads/{U}/commit` does **not** inline every page digest. Instead, each `PUT /vaults/{V}/uploads/{U}/pages/{kind}/{P}` verifies and persists its 32-byte digest in `pages`, and the commit request sends `(data_page_count, index_page_count, pages_root_digest)` where `pages_root_digest` is SHA-256 over the ordered `(kind, page_no, digest)` sequence. The server verifies contiguous `0..N-1` pages in SQLite and recomputes `pages_root_digest` without decrypting content.

For v1, an individual encoded record must fit a supported data page and the configured single-record budget. Validate this before admitting a change to the sync outbox and report a record-specific error. The SDK may keep a local-only value with an explicit warning. Applications that need larger logical entities should model them as related records. Stream exports, imports, initial sync, compaction and migration through bounded buffers. Never allocate a buffer sized from the vault quota.

### Making space safely

1. Warn at 80% and 95% of the current allowance. Estimate local storage before downloading a large vault to a TV. Low local disk and remote quota exhaustion require different messages.
2. Compact acknowledged changes first. Reserve physical staging space separately and charge the **post-commit** result. An old and new snapshot may coexist temporarily without consuming twice the logical allowance. Allow compaction commits whenever `new_used_bytes <= limit_bytes` **or** `new_used_bytes < old_used_bytes` so an over-quota vault can shrink incrementally toward its limit.
3. When ordinary appends cannot fit, admit bounded deletion-only maintenance through a separate temporary staging budget. Because the server cannot inspect ciphertext, enforce a strict size bound, an expiration and a final non-growth check (`new_used_bytes < old_used_bytes`). Publish the maintenance result as a **new same-cell successor vault (next generation)** via `POST /vaults/{V}/successors` and `POST /vaults/{V}/replace`, forcing a clean full refresh while keeping the old vault intact on failure. Never smuggle unacknowledged edits into an ordinary compaction snapshot.
4. To discard historical deletion vectors, an admin starts a **same-cell successor generation change** via `/successors` and `/replace` after all retained replicas acknowledge a synchronization barrier and drain their outboxes. Pause new mutations briefly at cutover. Remove an unavailable device only with explicit approval. Retired-generation edits are quarantined for review and cannot silently recreate deleted records. Keep ordinary compaction available without this operation.
5. If maintenance cannot complete, offer encrypted export, a higher allowance or a move to a larger server. A full host disk can still block staging. Preserve the active copy and all pending changes.

A security-related removal must remain available when a vault is over quota. Use reserved maintenance capacity and keep the replacement read-only for growth until its usage fits. If the host cannot safely stage it, report the removal as pending and allow an admin to freeze the source immediately.

Carry explicit quota overrides to same-cell successors. On a different server, preflight its actual policy and available staging space. Do not copy operator privileges or assume the destination will accept the old limit.

## 7. Data protection and compatibility

### Trust boundaries

The service can observe network addresses, timing, vault identifiers, public verification keys, padded sizes, storage use and traffic patterns. Routing and membership messages can reveal approximate device counts. Keep collection names, record IDs, field values, device names and application-specific timestamps inside encrypted content. Exclude sensitive headers, query strings and request bodies from logs, including proxy logs.

Authorized writers can change application data. Separate private and shared datasets. Protect control records independently with administrator Ed25519 signatures verified against pinned `admin_pub`. Installed apps, extensions and the CLI are the primary trust boundary. A hosted web client depends on the integrity of the code its origin serves. Do not promise protection from a compromised endpoint or recovery of an unbacked-up lost device.

### Key roles and proposed profile

| Material | Scope and role |
|---|---|
| Admin secret | Independent 32-byte random value per vault generation. Held by approved administrators. Authorizes membership, closure, moves and recovery policy. |
| Member secret | Derived per generation from `admin_secret`. Allows content access and ordinary sync. Member TVs receive this level (never `admin_secret`). |
| Data key | Derived from `member_secret` for encrypted application content and encrypted roster payload. |
| Admin and member signing keys | Separate Ed25519 keys derived for `admin` and `member` request roles. Admins sign member-role endpoints with `member_seed` and admin-role endpoints with `admin_seed`. The server stores both public keys. |
| Pinned `admin_pub` | Delivered to and durably pinned by **every member device** in its initial grant and every verified transition. Required to verify admin Ed25519 signatures on rosters, same-cell transitions, closures and move forwards (since `data_key` is shared among members). |
| Device delivery key | Device-local X25519 key pair for sealed successor messages. Generate a fresh pair for a new installation. |
| Recovery credential | Independent high-entropy material held by the user. Derives the lookup ID and HPKE key pair that open the sealed recovery record. |

Use maintained implementations of HKDF-SHA-256, XChaCha20-Poly1305, Ed25519, X25519, RFC 9180 HPKE (X25519-HKDF-SHA256) and RFC 9382 SPAKE2 (`Ed25519/SHA-256/HKDF/HMAC`), keeping the entire asymmetric stack on Curve25519. Use the derivation labels below as compatibility candidates and freeze the complete suite identifiers, recovery format, domain separation, recipient authentication and input validation in `spec/PROTOCOL.md`. No production client should invent missing cryptographic steps.

```text
member_secret = HKDF-SHA256(admin_secret,  info="ky1/member",      L=32)
admin_seed    = HKDF-SHA256(admin_secret,  info="ky1/admin-sign",  L=32)
member_seed   = HKDF-SHA256(member_secret, info="ky1/member-sign", L=32)
data_key      = HKDF-SHA256(member_secret, info="ky1/data",        L=32)
envelope      = version_u8 || nonce_24 || ciphertext || tag_16
plaintext     = codec_u8 || payload_length_u32be || payload || zero_padding
```

Use the RFC 5869 absent-salt convention for these four derivations. Generate a fresh 24-byte nonce for every encryption using the host CSPRNG. A network retry resends the already encoded envelope. Bind the protocol version, vault ID, generation, message kind and relevant stable object identifiers as authenticated data (AAD). For pages include snapshot ID, page kind (`data` or `index`) and page index. Authenticate the manifest, coverage cursor, ordered page digests and total size. Reject unexpected kinds, incomplete page sets and malformed padding before applying content.

### Wire rules

- Use RFC 8949 section 4.2.1 core deterministic CBOR. Accept safe integers from −(2^53−1) through 2^53−1. Encode integral numeric values as integers and normalize negative zero to zero. Reject non-finite numbers and unsafe integral values. Represent other values in the shortest floating-point width that round-trips exactly. Test 1.5, 1000000.5 and 1.1 across languages.
- Use valid UTF-8 without implicit normalization. Reject duplicate map keys. Define bytewise comparison once. Keep the physical and logical HLC components separate. Encode cursors as opaque strings.
- Codec 0 is plain CBOR. Codec 1 is raw DEFLATE. Apply compression before padding and encryption. Enforce the negotiated decoded limit **per page** while decoding. Configure compression policy at the **vault level** (or isolate uncompressed collections into dedicated unshared pages) so confidential and untrusted text are never packed into the same DEFLATE stream.
- Round small plaintext payloads to 256-byte boundaries through 4 KiB. Specify the larger padding buckets and exact boundary fixtures before freezing the wire format. Include all framing and padding overhead in the page budget.
- Binary URL and header values use unpadded base64url. Fixed-width integers outside CBOR use big-endian byte order. Reject unknown critical versions and retain unknown application fields.

### Signed HTTP requests

Specify a single HTTP Message Signatures profile using RFC 9421 and RFC 9530 `Content-Digest`. Cover the method, configured public authority and scheme, exact path and query, body digest, operation ID where applicable, creation time, expiry and a per-request nonce. Use the configured external origin behind a proxy. Require endpoint-specific authorization. Verify the signed declaration before accepting a large body and check the actual body before committing.

Use a bounded replay cache over the accepted time window and persistent operation receipts for retryable writes. A retry gets a fresh signature and the original operation ID. Validate time in both directions. A single time-adjusted retry is allowed after a verified HTTPS response reporting clock skew, and the verified offset also feeds the client's bounded HLC clock-offset estimate. Certificate validation stays enabled. If the device clock prevents TLS, provide local guidance before trying to synchronize. Treat route changes as explicit validated routing decisions and sign a fresh request only for a trusted destination.

## 8. Connecting devices

### Discovery before pairing

A numeric code identifies a session **at a known relay**. It cannot identify an arbitrary private server. Choose a relay before displaying a numeric code.

| Mode | How the devices meet | Storage location |
|---|---|---|
| Shared relay | Both apps ship with the same configured relay origin. A publisher or community operator may provide it. | Chosen by the administrator, including a private server |
| Fully self-hosted | Both clients have the private relay origin from deployment configuration, one setup link or an earlier scan. | Usually on the same host as the relay |
| Private QR bootstrap | The displaying device already knows its private relay. Its QR conveys that origin and the invitation to the reader. | Delivered after approval |
| No common relay and no camera | Configure the same relay on one device or use a deployment-specific app build. | No silent third-party fallback |

A shared relay is a deployment option. This plan assumes no public Kybisis service currently exists. A private installation must be able to disable shared relay access completely. Explain that both devices still need a working network route to the selected storage server.

**Example.** A TV and laptop ship with the same publisher relay. The laptop has been provisioned with the operator's private storage address. The TV displays a grouped numeric code. The laptop connects through the common relay and, after approval, supplies the private storage origin, `admin_pub` and a scoped member grant. The relay never needs the storage creation credential.

### Session protocol

1. **Allocate (`POST /connect`).** The displaying device reserves a short-lived session and creates fresh ephemeral material. The relay allocates an internal `session_id`, a unique active locator and an opaque `display_token` (bearer capability for the display side). Device roles for the handshake are determined by display and input, independently of who owns data.
2. **QR path.** Encode the HTTPS relay origin, opaque join token, protocol version and an ephemeral public-key fingerprint in the URL fragment (`https://<relay>/c#...`). The landing page contains no analytics or third-party scripts. The installed reader joins via `POST /connect/join` to obtain its opaque `reader_token`, checks the key against the scan, and completes a reviewed authenticated channel profile with explicit confirmation. A scan alone grants no vault access.
3. **Numeric path.** Split the displayed code into a locator prefix and **five one-time secret digits**, preserving leading zeroes:
   - On a **private relay**, the default is 3 locator digits + 5 secret digits (`NNN-NNNNN`, 1,000 locator slots).
   - On a **shared / public relay**, use at least **4 locator digits + 5 secret digits** (`NNN-NNN-NNN`, 10,000 slots; scaling to 5 locator digits under load) plus strict per-IP/subnet join rate limiting to prevent blind locator scanning from exhausting or hijacking active reader slots.
   - Only the locator goes to `POST /connect/join`, which returns `session_id` and an opaque `reader_token` for the single reader slot. Subsequent `GET`, `POST` and `DELETE` calls on `/connect/{session_id}/{side}` require that side's capability token so no third party knowing only a locator can read, inject or delete the display side's messages.
   - Run a reviewed RFC 9382 SPAKE2 implementation using the **`Ed25519/SHA-256/HKDF/HMAC`** suite with mutual key confirmation. Specify display and reader roles, password processing and transcript binding in `spec/PROTOCOL.md`. Only the last five digits are secret.
4. Bind the session to the app, roles, device identities, requested access and selected origin. Display a matching confirmation value on both screens and ask both users to confirm. A common IP address never waives confirmation. Send no grants or local records before both approvals are authenticated.
5. The administrator commits the device roster update, then delivers scoped credentials (including `admin_pub`) over the established channel. Persist receipt before claiming connection. Resume a lost final acknowledgement through an idempotent enrollment operation. On cancellation after commitment, show the grant in device management and provide removal.

For the numeric flow, allow one SPAKE2 exchange per session, enforce expiry on both clients and apply strict admission limits on both `/connect` and `/connect/join`. Never silently shorten the 5-digit secret or reuse an active locator. Verify UX with leading zeroes and 9-digit shared-relay codes.

Default relay limits are ten minutes, one reader, eight messages per side and 4 KiB per message (or 16 KiB if multi-app shared setup bundles multiple grants; validate limits against real protocol traces). Transfer large datasets directly through storage after connection. Clean up abandoned sessions and cap total memory. Refresh codes before expiry, and only keep an active session open while the pairing screen is visible. Restarting a relay invalidates only outstanding invitations.

### Approval and compatibility

Prefer a supported, reviewed library in every language. Run the official RFC 9382 `SPAKE2-Ed25519` and RFC 9180 HPKE vectors plus cross-client fixtures. If a reviewed numeric path is unavailable, ship a clearly scoped QR-only preview and keep the full TV release blocked. A web page served by the relay cannot provide the same installed-code trust guarantee as a native app.

## 9. Membership, removal and recovery

### Authority

The encrypted device roster is versioned, encrypted under `data_key` and signed with `admin_seed` (verified by all devices using pinned `admin_pub`). It records device delivery keys, roles, display names and a membership revision. Ordinary record merging cannot modify membership. A member can edit shared records and read the verified roster. Only an administrator can approve devices, change roles, move, remove, replace recovery or close a vault. (Member-initiated enrollment requests for third devices are excluded from v1.)

A TV normally receives a **member** grant when paired with a phone, computer or CLI. If a TV is the only local device, retain local edits until another device joins. If **two local-only TVs** pair without a phone or computer, the joining TV creates the vault and holds initial **admin** authority (so the pair can sync, approve additional devices, display the recovery QR/code on screen and remove devices), while the displaying TV receives a member grant. Once a phone or computer later joins and is promoted to administrator, offer to demote the admin TV to member via a same-cell successor transition (rotating `admin_secret` so the TV retains only the new `member_secret` and pinned `admin_pub`) to restore minimal-privilege key posture on TV hardware. Protect the last admin from accidental removal by requiring a confirmed replacement or an explicit permanent shutdown.

### Removal and generation-change state machine

Every generation change—device removal, deletion-vector retirement (Section 6.4) and over-quota deletion-only maintenance (Section 6.3)—uses the same **same-cell successor** state machine. The old vault, its immediate successor, the transition record and the updated recovery mapping must reside in **one SQLite cell**. Allocate successors via `POST /vaults/{V}/successors` (dual-signed by the source admin and new successor admin) so successors work under `create = "key"` and `create = "closed"` without a server creation key. Reserve disk headroom for this operation.

| Durable phase | Action | Retry and failure behaviour |
|---|---|---|
| Planned | Persist operation ID, source generation, exact head, roster revision, removal set and chosen successor ID. | Resume the same plan after restart. |
| Prepared | Create the `pending` successor via `POST /vaults/{V}/successors`, build fresh secrets and a verified state image, upload staged pages, and seal role-appropriate grants (including the new `admin_pub`) only for retained devices and the active recovery credential. | Stage pages privately under the pending successor. The source remains authoritative. |
| Committing | Call `POST /vaults/{V}/replace`. In one cell-writer transaction verify source state, expected head, roster revision and staged successor pages; activate the successor, mark the source `closed`, insert the `transitions` row, rebind `recovery` and persist a receipt. | On stale input, reload and rebuild before committing. An unknown source never authorizes replacement. |
| Committed | Return the receipt only after durable commit. Clients verify the `transitions` note with pinned old `admin_pub`, unseal their grant, pin the new `admin_pub` and move to the successor. | Lost reply returns the same committed result on retry. |
| Settling | Record acknowledgements, retry missing notifications and retain `transitions` records for offline devices. | No rollback to the old generation after commit. |
| Complete | Report removal after the durable cutover. Report outstanding offline devices separately. | Reclaim expired staging pages and old payload under documented policy while retaining compact `transitions`. |

The old admin key authenticates the transition, committing to the new vault ID, new generation, new `admin_pub` and expected prior revision. The successor has fresh admin, member and data material. A member receives no admin secret. Keep a stable operation ID for an unchanged plan. When rebuilding changed inputs, issue a new attempt ID linked to the same user action. A competing operation must first resolve the original receipt.

A retained offline device follows verified transitions in order. It may bring unsent ordinary edits forward only after verifying continued membership and compatible record history. A revoked device receives no successor grant, verifies the closure with its pinned `admin_pub`, finds no sealed grant for its delivery key, and displays the disconnected notice while keeping its local copy. State this plainly in the removal dialog. Unavailable transition history requires explicit reapproval.

**Concurrent administrators.** One compare-and-swap wins. The second admin reads the winner's roster (or verified transition) and re-evaluates the requested change if still authorized. If the second admin was removed, stop. A divergent restored history requires reconciliation under section 5. Never infer authorization from a local edit to the device list.

### Recovery

Offer an optional printable recovery credential, grouped for transcription, with a QR. Target 32 base32 characters carrying 128 random bits, a 20-bit cell locator and a 12-bit transcription checksum (`128 + 20 + 12 = 160 = 32 × 5`). Specify the alphabet, bit ordering, version outside the code and check algorithm in `spec/PROTOCOL.md`. Include the service origin and app identifier on the recovery sheet. A numeric cell alone cannot locate a private deployment.

Treat recovery as a separately authorized recipient. Store the recovery public delivery material and opaque 16-byte lookup ID `R` with the admin-controlled state. Store only a sealed recovery note on the server. An admin can refresh the note for a same-cell successor without retaining the printed secret. Replacing the credential invalidates the previous active mapping (both key and lookup ID `R`) in the same transaction. Keep at most one live recovery mapping per vault in v1.

**Security notice on device removal.** Because an active recovery sheet is automatically rebound to same-cell successors, removing a device does **not** revoke an existing printed recovery sheet, and a revoked administrator who previously read the admin state still knows the lookup ID `R` (allowing unauthenticated existence/rotation probes on `/recovery/{cell}/{R}` even though they cannot decrypt the new note). The removal UI must explicitly warn the administrator that the existing recovery code remains valid and offer one-step recovery rotation whenever a removed device or person may have had access to the recovery sheet or held admin privileges.

On recovery, fetch the note, validate its context and current authority, establish a new device identity and confirm access. Require explicit user confirmation when server restore state makes history ambiguous. A recovery sheet alone cannot reconstruct a lost server database. Keep encrypted exports or operator backups. After a cross-server move, issue and verify an updated recovery sheet before retiring the old location.

## 10. Combining data and moving servers

### Three separate user actions

| Action | Result | Source policy |
|---|---|---|
| Export or import | A portable, versioned data copy | Source remains independent |
| Combine | A reviewed import of one app's records into another compatible connection | Source is unchanged by default |
| Move | Active devices follow the same logical dataset to a new storage service | Old endpoint freezes, then closes with a signed forwarding record |

### Encrypted export

Create a streaming archive containing a versioned manifest, app and schema identifiers, ordered encrypted pages, integrity checks, record IDs, field stamps and deletion metadata. Use an established, reviewed encrypted archive format or library. Offer independent archive recovery material. Exclude live request credentials, device private keys, installation credentials and session tokens. Write to a temporary file, verify, then rename atomically. Test restoring on a clean machine with no access to the original server.

A normal user import creates fresh membership and previews additions, conflicts, deletions and estimated storage. Importing user content from an unrelated history must never silently apply its old tombstones to existing local records. A full disaster restore of a verified common lineage is a separate operation.

### Combine without a distributed transaction

Require admin approval for both sources and compatible application schemas. Pin the source view and record a source cutoff. Preview duplicates using the collection's identity policy. A source from another lineage contributes live values as explicit imports. Independently created records with colliding IDs must be mapped or approved. Retain the destination's device list and recovery policy. Do not silently grant access to either group.

Persist an import ID, source cutoff, record-ID mapping, batch receipts and progress in the initiating client's durable store. Reserve destination space, stage the imported state and compare the current destination head before publication. Publish into the destination vault (appending batched operations or committing a verified compaction snapshot; no key rotation is required because membership did not change). Retry any interrupted step by import ID. Recompute the preview when concurrent changes materially affect it. Never claim that changes after the cutoff were copied. Offer a second import or an explicit migration. Keep the source available until the user separately confirms retirement.

### Move without routine re-pairing

A move uses a persisted job on the admin device and durable job records/receipts at both services. The job includes the source and destination vault IDs, approved origins, checkpoints, manifest digest, phase and per-device delivery status. Because AEAD AAD binds the destination's vault ID (which carries the destination cell number) and snapshot ID (Section 7), the admin client **streams, verifies and re-encrypts pages client-side** through bounded buffers for the destination context. Servers never see plaintext.

| Phase | Durable rule |
|---|---|
| Preflight | Check admin authority, API compatibility, destination creation policy, effective quota, disk headroom, device support and recovery readiness. |
| Copy | Create an inactive `pending` destination vault (with fresh destination secrets and `admin_pub`), stream re-encrypted pinned snapshot pages and catch up the tail. Normal source writes continue. |
| Freeze | Atomically mark the source `frozen` (read-only) at a final cursor and record the move target (`destination_origin`, `destination_vault_id`, `job_id`) in the source job state. Suspend destination staging expiry while the freeze is active. Clients queue edits locally. Re-encrypt and verify the final delta at the destination. |
| Activate | Present the idempotent activation request at the destination (while the source remains `frozen`, guaranteeing at most one writable authority). Activate the destination exactly once and persist the destination receipt. |
| Forward | After verifying the destination activation receipt, atomically close the source and publish an admin-signed forwarding record (in `transitions`, containing the destination origin, destination vault ID, new `admin_pub` and HPKE-sealed grants for retained devices) at the old origin, and distribute the new recovery sheet. Retained devices verify the forward with pinned old `admin_pub`, persist new credentials and upload compatible queued edits. |
| Retire | Verify recovery and acknowledgements. Warn about unreachable devices before deleting the old route. |

**Failure and crash rules:**

- During `Copy` or `Freeze` (before `Activate` is sent), cancel cleanly by deleting the `pending` destination vault and unfreezing the source.
- If `Activate` returns a definite non-activation error (for example destination disk full, expired staging or unreachable host) and querying the destination confirms the destination is **not** active, the admin may either re-stage the final delta while the source remains frozen or explicitly abort by cancelling the pending destination and unfreezing the source.
- If `Activate` times out or crashes with an uncertain reply, **do not reopen the source**: query the destination job receipt on recovery (any authorized admin can inspect the frozen source's job record to locate the destination and resume). If the destination is active, finish `Forward`; only if the destination definitively confirms non-activation (and locks out future activation for that `job_id`) may an admin unfreeze the source.
- Accept a temporary interval with no writable endpoint during `Freeze` → `Activate`. Test every crash boundary. The invariant is at most one writable authority throughout the move without creating an unrecoverable freeze deadlock when a destination fails before activation.

Normal moves preserve enrollment while the previous route or an approved handoff remains reachable. A long-offline device that misses every handoff may need a fresh invitation. A move cannot guarantee seamless discovery after the old domain disappears.

## 11. HTTP API

Use versioned HTTPS endpoints, deterministic CBOR request bodies and stable machine-readable errors. The following table establishes the first implementation surface. Specify complete schemas, signed fields and fixture pairs in `spec/PROTOCOL.md`. A path beginning with `/vaults`, `/connect`, `/jobs` or `/recovery` below has the prefix `/v1`.

| Method and path | Authority | Contract |
|---|---|---|
| GET `/healthz` | Public | Minimal liveness |
| GET `/v1/info` | Public | Versions, time, service identity, restore ID, defaults, request and page budgets, creation modes |
| GET `/c` | Public | Minimal installed-app handoff (invitation stays in URL fragment) |
| POST `/connect` | Rate limited | Allocate relay session, locator and `display_token` |
| POST `/connect/join` | Rate limited | Claim the single reader slot by locator or QR token; return `session_id` and `reader_token` |
| GET, POST, DELETE `/connect/{session_id}/{side}` | Side capability token (`display_token` or `reader_token`) | Receive, send or cancel relay messages for that side |
| POST `/vaults/{V}` | New admin plus creation policy | Create independent pending or active vault with initial manifest (`through_seq = 0`) |
| POST `/vaults/{V}/successors` | Dual-signed: source admin (`V`) + new successor admin | Create a pending same-cell successor linked to `V` (allowed under `key` and `closed` creation policies without a server creation key) |
| GET `/vaults/{V}?after=&wait=&limit=` | Member | Read bounded changes or return `full_required` with current snapshot reference |
| POST `/vaults/{V}/log` | Member | Append a batch (`after`, `limit` and write batch in CBOR body); return bounded changes after `after` and operation receipt; reject compacted `after` with `409 cursor_compacted` |
| GET `/vaults/{V}/usage` | Member | Effective allowance, accounting and composite `policy_revision` |
| GET `/vaults/{V}/snapshots/{S}` | Member | Read-only fetch of snapshot manifest and coverage cursor (no server state mutation) |
| POST `/vaults/{V}/snapshots/{S}/pin` | Member | Acquire or renew a bounded reader pin on snapshot `S` (subject to server TTL and per-vault cap) |
| GET `/vaults/{V}/snapshots/{S}/pages/{kind}/{P}` | Member | Fetch a verified `data` or `index` page |
| POST `/vaults/{V}/uploads` | Member (`compact`) or admin (`initial`, `maintain`) | Reserve staging with purpose, expected size, head and expiry |
| PUT `/vaults/{V}/uploads/{U}/pages/{kind}/{P}` | Upload `owner_role` | Idempotent `data` or `index` page upload with 32-byte digest |
| POST `/vaults/{V}/uploads/{U}/commit` | Member (same-generation compaction) | Atomically publish staged compaction snapshot verifying `data_page_count`, `index_page_count`, `pages_root_digest`, previous image and quota |
| DELETE `/vaults/{V}/uploads/{U}` | Upload `owner_role` | Discard inactive staging session |
| GET, PUT `/vaults/{V}/roster` | Member reads, admin writes | Admin-signed encrypted roster with expected revision |
| POST `/vaults/{V}/replace` | Source admin | Atomically activate a prepared same-cell successor, close `V`, publish `transitions`, rebind `recovery` and save receipt |
| DELETE `/vaults/{V}` | Admin | Permanent closure under retention policy (writes `transitions` `close` note) |
| PUT, DELETE `/vaults/{V}/recovery/{R}` | Admin | Set, rotate or delete sealed recovery mapping |
| GET `/recovery/{cell}/{R}` | Opaque lookup, rate limited | Read a sealed recovery note |
| POST `/vaults/{V}/jobs` | Admin | Start combine, move or maintenance job |
| GET, POST `/jobs/{cell}/{J}` | Authorized job participant | Read status or advance an allowed phase |
| GET `/vaults/{V}/receipts/{O}` | Original role | Resolve an uncertain write (checking `receipts` and retained `transitions`) |

A successful append response contains `through`, `head`, `more`, `entries` and an operation `receipt`. An initial empty vault has an explicit initial cursor `(0, T0)`. Return the current service time and composite `policy_revision` in response headers even for empty reads. Document cache control, preflight and allowed response headers. Support installed clients and configured browser origins. Never depend on cookies for vault authority.

| Response | Behaviour |
|---|---|
| 204 | No changes through the confirmed cursor |
| 401 with clock error | Correct offset and retry once after verified HTTPS |
| 403 | Stop unauthorized action and refresh membership |
| 404 | Unknown resource. Check recovery state before any creation. |
| 409 | Conflict with head, operation, phase, `cursor_compacted` (includes snapshot ref), `compaction_required` (hard tail bound reached), or v2 `route_changed` (signed route update; never reuse HTTP/2 `421`). |
| 410 | Verify `transitions` signed note with pinned `admin_pub`; follow authorized successor/move forward or stop on permanent closure |
| 413 | A request, page or record is too large. Split where possible. |
| 423 | Read-only maintenance or move freeze. Keep edits queued. |
| 429, 503 | Observe `Retry-After` and back off with jitter, capped at five minutes |
| 507 | Distinguish `vault_quota`, `staging_capacity` and `host_disk_full`. Preserve the outbox. |

Do not expose an unauthenticated quota mutation endpoint. Management commands use local OS authorization. Never send a server-wide creation credential as part of ordinary device pairing.

## 12. SQLite storage

Store each cell in a separate SQLite file on a local filesystem. Use WAL, foreign keys on every connection and FULL synchronous commits. Bundle a supported patched SQLite (minimum 3.51.3 on the target release line, or the project's pinned current release). Check the linked runtime version at startup. Allocate a 16-byte vault ID containing a four-byte cell number and 12 random bytes. Restrict v1 cell numbers to the 20-bit range encodable on the recovery sheet.

### Initial migration candidate

This executable schema covers the principal stored objects. Use a migration ledger and add production indexes after measuring representative queries. Store tags as eight-byte blobs to avoid unsigned integer conversion issues. Use `NULL` for an inherited allowance. No table or column imposes a 1 MiB vault ceiling.

```sql
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;

CREATE TABLE vaults (
    vid INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK(length(id) = 16),
    predecessor_id BLOB CHECK(predecessor_id IS NULL OR length(predecessor_id) = 16),
    generation INTEGER NOT NULL CHECK(generation >= 0),
    state TEXT NOT NULL CHECK(state IN ('pending','active','frozen','closed')),
    member_pub BLOB NOT NULL CHECK(length(member_pub) = 32),
    admin_pub BLOB NOT NULL CHECK(length(admin_pub) = 32),
    seq INTEGER NOT NULL CHECK(seq >= 0),
    tag BLOB NOT NULL CHECK(length(tag) = 8),
    roster_rev INTEGER NOT NULL DEFAULT 0 CHECK(roster_rev >= 0),
    roster BLOB NOT NULL,
    quota_bytes INTEGER CHECK(quota_bytes IS NULL OR quota_bytes > 0),
    policy_rev INTEGER NOT NULL DEFAULT 0 CHECK(policy_rev >= 0),
    snapshot_bytes INTEGER NOT NULL DEFAULT 0 CHECK(snapshot_bytes >= 0),
    tail_bytes INTEGER NOT NULL DEFAULT 0 CHECK(tail_bytes >= 0),
    tail_count INTEGER NOT NULL DEFAULT 0 CHECK(tail_count >= 0),
    pending_expires_at INTEGER,
    seen_month INTEGER NOT NULL
) STRICT;
CREATE INDEX pending_vault_expiry ON vaults(pending_expires_at) WHERE state = 'pending';

CREATE TABLE images (
    iid INTEGER PRIMARY KEY,
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    image_id BLOB NOT NULL UNIQUE CHECK(length(image_id) = 16),
    phase TEXT NOT NULL CHECK(phase IN ('staging','active','retained')),
    owner_role TEXT NOT NULL CHECK(owner_role IN ('member','admin')),
    purpose TEXT NOT NULL CHECK(purpose IN ('initial','compact','maintain')),
    through_seq INTEGER NOT NULL CHECK(through_seq >= 0),
    through_tag BLOB NOT NULL CHECK(length(through_tag) = 8),
    manifest BLOB,
    reserved_bytes INTEGER NOT NULL DEFAULT 0 CHECK(reserved_bytes >= 0),
    expires_at INTEGER,
    CHECK(phase <> 'active' OR manifest IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX one_active_image ON images(vid) WHERE phase = 'active';
CREATE INDEX expiring_images ON images(phase, expires_at) WHERE expires_at IS NOT NULL;

CREATE TABLE snapshot_pins (
    pin_id BLOB PRIMARY KEY CHECK(length(pin_id) = 16),
    iid INTEGER NOT NULL REFERENCES images(iid) ON DELETE CASCADE,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX pin_expiry ON snapshot_pins(expires_at);
CREATE INDEX pins_by_image ON snapshot_pins(iid);

CREATE TABLE pages (
    pid INTEGER PRIMARY KEY,
    iid INTEGER NOT NULL REFERENCES images(iid) ON DELETE CASCADE,
    kind TEXT NOT NULL DEFAULT 'data' CHECK(kind IN ('data','index')),
    page_no INTEGER NOT NULL CHECK(page_no >= 0),
    digest BLOB NOT NULL CHECK(length(digest) = 32),
    body BLOB NOT NULL,
    UNIQUE (iid, kind, page_no)
) STRICT;

CREATE TABLE log (
    n INTEGER PRIMARY KEY,
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK(seq > 0),
    tag BLOB NOT NULL CHECK(length(tag) = 8),
    body BLOB NOT NULL,
    UNIQUE (vid, seq)
) STRICT;

CREATE TABLE recovery (
    id BLOB PRIMARY KEY CHECK(length(id) = 16),
    vid INTEGER NOT NULL UNIQUE REFERENCES vaults(vid) ON DELETE CASCADE,
    body BLOB NOT NULL
) STRICT;

CREATE TABLE receipts (
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    op_id BLOB NOT NULL CHECK(length(op_id) = 16),
    request_digest BLOB NOT NULL CHECK(length(request_digest) = 32),
    role TEXT NOT NULL CHECK(role IN ('member','admin')),
    result BLOB NOT NULL,
    expires_at INTEGER,
    PRIMARY KEY (vid, op_id)
) STRICT;
CREATE INDEX receipt_expiry ON receipts(expires_at) WHERE expires_at IS NOT NULL;

CREATE TABLE jobs (
    job_id BLOB PRIMARY KEY CHECK(length(job_id) = 16),
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('remove','combine','move','maintain')),
    phase TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0 CHECK(revision >= 0),
    sealed_state BLOB NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX jobs_by_vault ON jobs(vid, kind, phase);

CREATE TABLE transitions (
    source_id BLOB PRIMARY KEY CHECK(length(source_id) = 16),
    op_id BLOB NOT NULL UNIQUE CHECK(length(op_id) = 16),
    kind TEXT NOT NULL CHECK(kind IN ('replace','move','close')),
    signed_note BLOB NOT NULL,
    committed_at INTEGER NOT NULL
) STRICT;
```

Persist compact `transitions` records (`replace`, `move`, `close`) independently of `vaults` so closure and forwarding proofs survive later payload reclamation. Keep an off-host journal checkpoint as part of the backup workflow. An operator must know the age of that checkpoint before reopening a restored cell. A local transaction cannot guarantee simultaneous delivery to an external backup.

### Writer, quotas and snapshots

- Batch up to 256 ready operations, subject to a byte and latency budget. Use a savepoint for each independent request. A failed outer commit fails all tentative acknowledgements. Notify waiters only after commit.
- On vault creation, always insert an initial `active` row in `images` (`through_seq = 0`, `through_tag = T0`, `purpose = 'initial'`) in the same transaction so empty-vault cursors remain verifiable after appends advance `vaults.seq` and `vaults.tag`.
- For an append, resolve the policy, cursor validity and receipt inside the writer. Compare the encoded size against remaining capacity with checked arithmetic, and reject appends beyond `max_tail_entries` with `409 compaction_required`. Insert the log row and update the head, byte totals, count and receipt atomically. Serialize configuration activation with writes.
- On compaction publication, verify `owner_role`, contiguous `data` and `index` pages (`0..N-1`), `pages_root_digest`, expected previous image and post-commit size (admitting the commit when `new_used_bytes <= limit_bytes` or `new_used_bytes < old_used_bytes`). Calculate the new image plus the tail **after** the covered cursor. Demote the old active image to `retained` before promoting the new one within the same transaction. Reclaim a `retained` image only after both its retention floor and all `snapshot_pins` rows referencing it have expired. An aborted publication leaves the prior image readable.
- Reconcile counters periodically against actual BLOB lengths and manifest bytes. Detect mismatches before applying automatic cleanup. Bound roster size, job state, outstanding reservations, active pin counts, recovery notes and receipt retention independently. Refuse an oversized control operation with a specific error.
- Keep ordinary write receipts at least through the documented retry period. Retain transition records and receipts in `transitions` as long as their routing obligations exist. Put operation IDs in the opaque client history where needed for long-offline reconciliation.
- Keep no-change reads side-effect-free. Buffer `seen_month` updates in memory and flush them in low-priority background batches staggered by `vid % 28` so month rollovers never create a synchronous SQLite write storm on read traffic. Monitor WAL size and checkpoint progress. Isolate long exports from the writer and avoid unbounded reader lifetimes.

## 13. Installation and operation

### Standalone server

```sh
./kybisis
sudo ./kybisis install --domain sync.example.org
./kybisis link
./kybisis status
./kybisis backup /mnt/backup
./kybisis restore --from /mnt/backup --maintenance
```

A bare invocation serves a loopback trial. The installer creates a restricted service user, private data directory, hardened systemd unit and automatic HTTPS configuration. Verify DNS, port accessibility and time before enrollment. Print a short-lived first-device setup link. Distribute Linux x86_64 and aarch64 builds first, then Windows. Provide signed checksums and verify clean installation without Docker.

```toml
origin = "https://sync.example.org"
create = "key"
idle_expiry = "never"

[relay]
mode = "private"
origin = "https://sync.example.org"

[storage]
default_vault_mib = 64
staging_pool_mib = 2048
disk_reserve_mib = 1024
```

The example intentionally uses a larger default. Other settings inherit section 6. Document config file precedence, service account ownership, reload errors and upgrade paths. Re-read settings on the operator's reload command. Keep the last valid configuration if validation fails.

- **Creation policy.** Default to `key` using one-time, scoped creation authorizations for independent new vaults. `closed` disables unrelated new vaults. Both `key` and `closed` allow authorized same-cell successors created via `POST /vaults/{V}/successors` (dual-signed by the existing vault's admin and the successor admin) without a server creation key. `open` requires admission limits, aggregate reservations and disk watermarks. Existing members never receive server-wide creation rights.
- **HTTPS.** Support automatic renewal for DNS names first. Bare-IP certificates are optional after ACME client and renewal tests. A reverse proxy or Cloudflare Tunnel can terminate TLS with `install --behind-proxy`. Require an explicit external origin, trusted proxy boundaries, disabled caching, suitable request timeouts and preservation of signed request components.
- **Containers.** Offer an optional minimal image with persistent data and configuration. Use the same binary and migration path in standalone and packaged deployments.
- **Backups.** Use SQLite Online Backup per cell, include configuration and transition checkpoints, retain one independent off-host copy and test restore into an isolated directory. Run daily by default and capture additional transition checkpoints after authority changes. State the actual recovery point for each backup.
- **Updates.** Back up before schema migration, refuse unknown newer schemas, check free space, perform a dry run and keep a documented rollback path. Closing the service drains bounded writes before exit.
- **Telemetry.** Log route templates, duration, status and random request IDs. Exclude vault IDs, invitation material, raw IP addresses, query strings, headers and content. Restrict metrics and operator controls to local access. Report storage pools, quota refusals, waiter counts, commit latency, WAL size, repair jobs and backup age.

### Home Assistant app (formerly add-on)

Provide an optional Supervisor-managed package in `integrations/home-assistant/`. Include repository metadata, `config.yaml`, a small image wrapper, startup validation, documentation and architecture-specific builds for amd64 and aarch64. Use persistent `/data` for databases, configuration and operator state. Do not require Home Assistant API access to synchronize records.

Expose settings for public origin, private or shared relay, creation mode, default quota, temporary space and backup policy. Map a configurable internal HTTP port to the trusted proxy network. The optional ingress view presents service status and storage settings. External Kybisis clients use a stable HTTPS endpoint routed directly to the API. They must never depend on an interactive Home Assistant browser session.

Test service restart, host reboot, version upgrade, Home Assistant backup and restore, and a Cloudflare Tunnel deployment. Verify that restoration starts with the same authority checks as the standalone server. Keep an independent SQLite backup even when a host backup exists.

## 14. Capacity and scaling

Version 1 runs on one active host with one or more local cells. Place new vaults using measured bytes, free disk, write latency, WAL pressure and queue depth. A count such as 250,000 vaults per cell is a benchmark case. Large overrides can change the appropriate count by orders of magnitude.

### Workload model

Use disjoint client populations for each calculation. Count initial contact and follow-up waits separately. Track empty checks, changes delivered, writes, retries, compaction, backup and enrollment.

| Workload | Assumption | Estimated average |
|---|---|---:|
| App opens | 1 million vaults × 3 devices × 5 opens per day | 174 checks/s |
| Idle foreground waits | 30,000 concurrent waits renewed every 25 s | 1,200 requests/s |
| Background browser clients | 10,000 eligible clients every 300 s | 33 checks/s |
| Background browser clients | 100,000 eligible clients every 300 s | 333 checks/s |
| Background browser clients | 1 million eligible clients every 300 s | 3,333 checks/s |
| Background browser clients | 3 million eligible clients every 300 s | 10,000 checks/s |

The last four rows are alternatives. For a scenario with 1 million eligible background clients, 30,000 additional foreground waiters and the stated open rate, the baseline is about 4,707 requests/s before edits, retries and maintenance. Actual alarms may be delayed or coalesced. Add jitter and measure synchronized wake-ups. Report TLS, verification, bandwidth, memory per waiter, CPU, disk throughput and tail latency separately.

For one million vaults averaging 40 KiB of charged data, the raw payload is about 38.1 GiB. If all one million use 64 MiB, it is about 61 TiB before overhead. A quota limits usage without reserving that space on disk. Publish actual utilization assumptions and a separate plan for indexes, free space, staged copies, WAL, retained versions and backups. Monitor oversubscription and restrict admissions before existing users lose the ability to compact.

### Version 2 routing and failover

Route by cell using an operator-controlled, versioned directory with a single active owner per cell. Validate a signed route update (returned via `409 route_changed`, not HTTP/2 `421`) before trusting another host. Keep a routing epoch so stale owners can be fenced. A cell move takes an online copy, freezes the writer, applies the remaining changes, verifies the destination, disables the previous writer and then switches routing. Include pending jobs, transition history, quota overrides and receipts.

A restored standby stays read-only until the old owner is fenced and the restore procedure completes. Automatic failover requires a proven exclusive-ownership mechanism and independent operational review. If ownership is uncertain, queue client changes. Capacity planning must include the pairing service, the routing service and operational recovery work.

## 15. SDKs and first integrations

### Application API

```ts
const sync = await Kybisis.open({
  app: "org.example.rdtnative.favourites",
  schema: 1,
  server: "https://sync.example.org",
  relay: { mode: "private", origin: "https://sync.example.org" }
});

const favourites = sync.collection("favourites");
await favourites.put("tt0111161", { title: "The Shawshank Redemption" });
const unsubscribe = favourites.subscribe(renderList);
settingsPage.append(sync.ui.panel());

const usage = await sync.storageUsage();
if (usage.connected && usage.overQuota) showStorageHelp(usage);
```

The proposed SDK opens locally without a network round trip. A configured address does not create remote storage until connection.

- `put(id, fullFields)` creates a new record, replaces/updates a live record's fields, **or explicitly recreates a locally known deletion** (reflecting deliberate user "Add" intent such as re-favouriting a film by catalogue ID).
- `patch(id, partialFields)` updates named fields on a **live record only** and fails with a typed error if the record is deleted or absent (never silently recreating).
- `recreate(id, fullFields)` is provided as an explicit intent helper (e.g., for Undo) that asserts the record is currently deleted before reviving it.
- Also support `get`, paged `list`, `clearField`, `delete`, `batch`, `recent`, `undo`, `status`, `storageUsage`, `export`, `previewImport` and `close`. An offline usage result includes its observation time. Local transaction completion and remote confirmation are distinct events.

Define bounded transactions and callbacks for status, progress, membership changes and storage pressure. Provide typed recoverable errors. Include a web component, Compose screens and a TV view model exposing screen text, QR matrix, navigation events and current action. Let apps supply their own UI without changing protocol logic.

### Native C and webOS

Publish `kybisis.h` with opaque handles, explicit object lifetimes, ABI version negotiation, length-delimited UTF-8 strings, cancellation, polling and paired buffer-release functions. Rust panics must not cross the ABI. Document callback threads, reentrancy rules, ownership, shutdown and cancellation races. A host may supply HTTPS, storage, clock and secure randomness via versioned callbacks. Never block the render thread.

Use **rdtnative** as the first native integration candidate. Start with one favourites collection. Keep the existing renderer and navigation. Expose Connect in settings, render the QR, grouped numeric code and remote-friendly digit pad (for TV-to-TV pairing), and prove both TV-to-CLI and direct TV-to-TV sync. When a TV holds initial admin authority from a TV-to-TV pairing, expose minimal remote-navigable admin actions (approve a joining device, show recovery QR/code, promote a joined phone/computer to admin and optionally demote the TV to member, and remove a device). Preserve the existing local list until migration is verified. Test app suspend, process termination, reboot, reinstall, low storage, interrupted initial sync and a revoked device. Validate durable app-private storage and credential protection for each supported TV environment.

### Web and browser extensions

Build an independent TypeScript client with no WebAssembly requirement. Target representative webOS 5.x and webOS 23 hardware, associated with Chromium 68 and 94 respectively. Because WebCrypto in Chromium 68 and 94 lacks Ed25519, X25519, XChaCha20-Poly1305 and `deflate-raw`, bundle pure-JS audited implementations (all on Curve25519 + XChaCha20-Poly1305 + raw DEFLATE) and benchmark CPU, memory, root CA compatibility, IndexedDB durability and TLS on real TV hardware in milestone 0.0/0.4. When a prerequisite is missing, keep local mode usable and explain the limitation.

Build separate Manifest V3 packages for Chrome and Firefox. Use a Chrome extension service worker and the supported Firefox background model. Keep the outbox, cursor, snapshot progress and job receipts in IndexedDB. Use a non-extractable wrapping key where supported. Content scripts receive no vault keys. Bundle executable code locally.

- Request storage and alarms permissions as needed. Justify any unlimited local storage permission independently of server quota. Request bookmarks only when the user enables that integration. Check browser-specific origin permissions against configured hosts.
- Send local writes promptly. Hold a waiting read only while the UI is open. Use five-minute randomized background checks as an initial policy. Recreate missing alarms on startup and reconcile after resume. Treat every background termination as a normal interruption.
- Preserve bookmark folders, duplicate URLs and stable cross-device IDs. Maintain local ID mappings. Suppress feedback from changes applied by the extension. Test moves, reordered siblings, deleted parents, nested folders and replayed events.

### Android and desktop

Use UniFFI for Kotlin, Android Keystore for key protection where available and scheduled background work with an immediate foreground sync. Use the platform credential store on desktops and restrictive file permissions for a documented headless fallback. The CLI is the reference peer for all integration tests. Provide commands for local initialization, pairing, inspecting status, device removal, recovery, transfer, export and import without printing secrets in routine output.

## 16. Delivery milestones

| Version | Work | Exit criterion |
|---|---|---|
| 0.0 | UI prototype, TV feasibility (including pure-JS crypto/CA checks on target webOS engines), protocol draft, dependency selection and initial independent design review | Five people connect without help. Real target hardware completes a protected round trip. Blocking design findings have owners and fixes. |
| 0.1 | Rust core, merge model, simulator, protocol fixtures | Reproducible fault tests, state invariants and trace reduction pass the section 17 gates. |
| 0.2 | SQLite server, standalone installation, HTTP, paging, pins, adjustable quotas, CLI | A clean Linux host serves HTTPS in under five minutes under documented DNS prerequisites. A vault grows beyond 1 MiB while connected. |
| 0.3 | Both connection paths (with capability tokens and `SPAKE2-Ed25519`), device panel, removal (`/successors` + `/replace`), recovery, portable export | Two computers and an offline third device pass the lifecycle, `create = "closed"` successor and restore tests. |
| 0.4 | TypeScript SDK and web UI | Rust and TypeScript agree on fixtures and randomized state. A private relay works without a shared service. |
| 0.5 | Native C ABI and rdtnative pilot | TV pairs with CLI/phone without typing and pairs directly TV-to-TV via digits; retains favourites, pinned `admin_pub` and membership across reboots. |
| 0.6 | Chrome and Firefox extensions | Both browsers and CLI share one list across forced background termination. |
| 0.7 | Android, Compose UI, optional Home Assistant distribution | Phone scans TV. Supervisor install, backup, restore and proxy tests pass. |
| 0.8 | Combine, migration (client-side re-encryption & freeze/activate crash recovery), maintenance and load testing | Crash injection at every cross-service phase preserves data and single-writer authority without freeze deadlocks. Capacity results include large vaults and month-rollover stability. |
| 0.9 | Independent implementation review, recovery drill, release candidate | Critical findings resolved and retested. Compatibility suite and operational runbooks complete. |
| 1.0 | Signed builds, stable protocol and published limits | Section 2 targets and all mandatory release gates pass. |
| 2.0 | Multi-node routing (`409 route_changed`), cell movement, fenced standby | Under-load cell move and failover tests establish exclusive ownership and verified recovery. |

**First pull request.** Create the workspace and CI, the initial protocol vocabulary, a two-replica reference merge model (covering full records, partial patches and deletion markers) and a replayable scheduler. Include the section 4 scenarios and a quota policy test. Keep network I/O out of the model. In parallel with the model, prototype storage and rendering on the target TV using disposable fixtures.

## 17. Verification and release criteria

### Existing evidence

Draft 4 reported the following results from a throwaway model without real encryption, networking or SQLite. The table preserves the historical baseline. The original source, seeds and traces were unavailable for this revision.

| Draft 4 scenario | Reported runs | Reported failures |
|---|---:|---:|
| Normal operation, with and without removal | 100,000 per case | 0 |
| Injected faults without removal | 100,000 | 0 |
| Injected faults with removal | 3,500,000 | 15 |
| Deliberately omit cursor validation | 100,000 | 1,761 |
| Deliberately include pending edits in snapshots | 100,000 | 3,247 |

One failure was attributed to accepting replacement for an unknown vault. The remaining fourteen were unclassified. Preserve every recoverable trace as a regression test. If the original inputs cannot be recovered, record that limitation, reconstruct the described case and systematically enumerate the missing failure classes. Do not mark the fifteen runs as individually reproduced without evidence.

### Checks performed while preparing this draft

- The updated SQL block in section 12 executed in a temporary SQLite 3.49.1 database with foreign keys enabled. The smoke check inserted a vault with a 64 MiB override and initial `(0, T0)` active image, stored eight 256 KiB data pages plus one index page, created a `snapshot_pins` entry and a `jobs` row, verified rejection of a duplicate active image, cleared the quota override, recorded an independent `transitions` note, and deleted the vault verifying full cascade cleanup (including `jobs` and `snapshot_pins`) while preserving `transitions`. Integrity and foreign-key checks passed. This exercises the schema only; no HTTP service or quota enforcement code was run.
- An extended reduced model of the section 4 merge rule covered two deletion counters (`0..1`) and two independent fields (absent or stamped `0..1`), explicitly including deleted markers, full live records and **partial multi-field patches**. All 36 states passed idempotence, all 1,296 ordered pairs passed commutativity and all 46,656 ordered triples passed associativity. This finite check excludes network faults, HLC drift clamping, identity restoration and device removal.

The following standalone Python check reproduces the extended merge result, including partial patches arriving before full records or recreations:

```python
from itertools import product

def merge(left, right):
    la, lb, llive, lf1, lf2 = left
    ra, rb, rlive, rf1, rf2 = right
    i, j = max(la, ra), max(lb, rb)
    l_ok = llive and (la, lb) == (i, j)
    r_ok = rlive and (ra, rb) == (i, j)
    if not l_ok and not r_ok:
        return (i, j, False, -1, -1)
    f1 = max(lf1 if l_ok else -1, rf1 if r_ok else -1)
    f2 = max(lf2 if l_ok else -1, rf2 if r_ok else -1)
    return (i, j, True, f1, f2)

states = []
for a, b in product(range(2), repeat=2):
    states.append((a, b, False, -1, -1))
    for f1, f2 in product((-1, 0, 1), repeat=2):
        if (f1, f2) != (-1, -1):
            states.append((a, b, True, f1, f2))

for x in states:
    assert merge(x, x) == x
for x, y in product(states, repeat=2):
    assert merge(x, y) == merge(y, x)
for x, y, z in product(states, repeat=3):
    assert merge(merge(x, y), z) == merge(x, merge(y, z))
```

### Test programme

Record generator version, seed, operation trace, expected invariant, first divergence and smallest reproducer. Preserve failing traces in CI. Use deterministic exhaustive schedules for small worlds before randomized testing. Require at least ten million aggregate randomized schedules with zero unexplained failures across the published fault matrix. Use deliberately broken rules to prove the tests can observe failures. Counts alone do not prove correctness.

| ID | Scenario | Required assertion |
|---|---|---|
| M01 | Deliver duplicates, reorder partial patches before recreations and snapshots, lose replies, restart clients | Equal complete inputs converge. No acknowledged local changes disappear outside the defined conflict rules. |
| M02 | Concurrent delete, observed recreation, duplicate delete, late old edits and far-future peer HLC timestamp | All section 4 outcomes hold, including a future-dated TV edit; remote drift beyond bound is clamped/quarantined. |
| M03 | Restore a client clone and introduce a fresh replica ID | New deletion counters are independent. Previous operations keep their original IDs. |
| S01 | Clients at 100, server restored to 80, then five authorized edits after recovery | All surviving values and deletion markers converge, including the five new edits. |
| S02 | Append during compaction, crash before/after commit, append with compacted cursor, hit `max_tail_entries`, advance read cursor before lost-reply retry | Complete old or new snapshot remains; compacted append gets `409 cursor_compacted`; hard tail bound gets `409 compaction_required`; retry receipt ignores mutated `after`/`limit`. |
| S03 | Kill a client between page download and cursor persistence, and expire a snapshot pin mid-download | Same-pin restart resumes from bitmap; expired pin cleanly switches to the new manifest without corrupting local edits. |
| R01 | Remove during offline edits, server restore, repeated delivery, `create = "closed"` policy and concurrent admin actions | Same-cell successor works without a creation key; no removed device receives a successor grant; members verify transitions with pinned `admin_pub`; ambiguous authority suspends publishing. |
| R02 | Try replacement of an unknown source, forged roster by a member, or forged transition without `admin_seed` | No operation fabricates an authorized prior generation; members reject unsigned or member-forged control objects. |
| R03 | Lose the commit response, rotate recovery, follow several transitions | The original receipt resolves the operation. Current recovery works and the retired mapping (`R` and key) is inactive. |
| P01 | Different relays, private QR, busy locator pool, unauthorized locator `DELETE`/inject probe, expired/cancelled invitations, and direct local TV-to-TV pairing (followed by later phone admin promotion and optional TV demotion) | Side capability tokens block unauthorized interference; clear discovery feedback and no grant before both approvals; two local TVs create a vault via digits without a phone/PC and merge existing favourites. |
| P02 | TV starts with a 1970 or 2099 system clock | Local edits stay safe as drafts; date guidance appears if TLS fails; corrected clock stamps and syncs cleanly. |
| A01 | Two apps on one physical device, one app removed | Independent keys, data, quotas and permissions. The other app continues. |
| X01 | Import a duplicate, combine two unrelated histories and interrupt every phase | No accidental membership union, double import or source deletion. |
| X02 | Move between two independent servers with different cell numbers; fail before `Activate`, lose reply at `Activate` and `Forward` | Re-encrypted pages pass destination AAD checks; failed pre-activation unfreezes cleanly; uncertain activation never reopens source; at most one writable endpoint throughout. |
| D01 | Disk full, process kill, migration failure, backup during writes | Active data remains recoverable. Failed commits produce no success receipts. |
| C01 | Rust, TypeScript, C host and Android consume the same fixtures | Identical canonical bytes, field outcomes, `SPAKE2-Ed25519` transcripts, approvals and typed errors. |
| L01 | One million mixed-size vaults, 10,000 then 30,000 waiters, reconnect surge and month-boundary rollover | Publish hardware, request mix, throughput, memory, p50/p95/p99, WAL, queue depth and errors; month rollover causes no write spike. |

### Mandatory quota tests

| ID | Test setup | Expected outcome |
|---|---|---|
| Q01 | Start with the 1 MiB default. Fill to the exact charged limit and add one more byte. | The boundary fits. The extra charge fails atomically with a precise error. |
| Q02 | Raise the live vault to 64 MiB with unsent edits. | Pending changes resume without new credentials or loss. An unrelated vault retains its existing allowance. |
| Q03 | Raise the default across a populated cell, keep one explicit override, then clear it. | Existing inheriting vaults follow the default in O(1) via `global_policy_rev`. The overridden vault switches only after clearing. |
| Q04 | Lower a populated 64 MiB allowance below current usage, then run a size-reducing compaction that still exceeds the new limit. | No truncation. Read, export and size-reducing compaction (`new_used_bytes < old_used_bytes`) remain available. Growth pauses. |
| Q05 | Transfer a 16 MiB incompressible dataset through 256 KiB pages. Repeat at 256 MiB and 1 GiB (with index pages and `pages_root_digest` commit) on a capable host. | Bounded memory, restartable download within pin and matching digests. No implicit 1 MiB or 4 MiB total ceiling. |
| Q06 | Race two writers for the final available bytes. Retry an accepted operation. | Transactional accounting prevents overcommit and duplicate charges. |
| Q07 | Compact at quota with sufficient staging space, then repeat with insufficient disk. | Replacement uses final charged size. A physical-space failure preserves the old image. |
| Q08 | Remove a device from a vault with a custom quota and move to a smaller destination. | Same-cell successor inherits the override. An undersized destination blocks the move before source freeze. |
| Q09 | Reload zero, negative and overflowing limits. | Reject invalid settings and keep the last valid configuration. |
| Q10 | Restore a large vault on a TV with insufficient free space. | Offer a clear local capacity error before replacing the usable local copy. |

### Independent review gates

Before the wire format freezes, review the trust model, library choices, accountless discovery, device approval, key storage, recovery, signed control transitions and restore policy. Before public release, independently assess the implemented clients and server, cross-language interoperability, packaging and data handling. Record decisions and retest corrected findings. Review store permissions and user-facing privacy statements against the shipped builds.

## 18. Dependencies, decisions and references

### Decisions still required before protocol freeze

| Owner | Decision and evidence |
|---|---|
| Protocol maintainer | Publish canonical request, envelope, padding, archive, roster and transition fixtures. Resolve every optional field, `max_hlc_drift` and limit negotiation rule. |
| Client maintainers | Select maintained `SPAKE2-Ed25519` and `X25519` HPKE libraries available on the supported platforms (including pure-JS targets). Demonstrate cross-language key confirmation, delivery and recovery. |
| TV maintainer | Establish the minimum supported device matrix, root CA compatibility, local disk headroom, memory budget and fallback behaviour. |
| Operator tooling maintainer | Select an ACME implementation, measure renewal behaviour and define configuration migration rules. |
| Project owner | Select a distribution licence, approve the default relay policy and decide who operates any shared service. Confirm project naming and package availability before publication. |
| Release lead | Secure independent reviewers, publish the test matrix and record how historical failure evidence was handled. |

### Reuse candidates

Draft 4 identified the following projects. Treat the revisions and licence descriptions as historical leads. Verify the actual commit, current maintenance, licence, notices, dependencies and suitability before importing code. No code from these repositories is bundled with this plan.

| Project | Revision cited in Draft 4 | Candidate material |
|---|---|---|
| [Shoal server](https://github.com/emerson-d-lopes/shoal) | `7e78776fd9f7` | HTTP limits, cleanup, migration and integration test patterns |
| [Shoal client](https://github.com/emerson-d-lopes/shoal-client) | `5fbc0324b5fd` | Browser storage, batching, retries and error mapping |
| [SyncBond](https://github.com/cuihairu/syncbond) | `4acc25789524` | Compatibility fixture organization and standards-based pairing integration |

Prefer maintained dependencies to copying cryptographic implementations. Keep an inventory of imported material, source revisions, notices, modifications and compatibility tests. Require a reproducible build and software bill of materials for release.

### Primary references

- [SQLite WAL, concurrency and fixed releases](https://www.sqlite.org/wal.html), [atomicity across attached databases](https://www.sqlite.org/lang_attach.html), [online backup](https://www.sqlite.org/backup.html) and [SQLite replication utility](https://www.sqlite.org/rsync.html).
- [Logical Physical Clocks](https://cse.buffalo.edu/~demirbas/publications/hlc.pdf) and [Rutgers notes on logical clocks](https://people.cs.rutgers.edu/pxk/classes/417/notes/logical-clocks.html).
- [RFC 8949, deterministic CBOR](https://www.rfc-editor.org/rfc/rfc8949.html#section-4.2.1), [RFC 5869, HKDF](https://www.rfc-editor.org/rfc/rfc5869.html), [RFC 9180, HPKE](https://www.rfc-editor.org/rfc/rfc9180.html) and [RFC 9382, SPAKE2](https://www.rfc-editor.org/rfc/rfc9382.html).
- [RFC 9421, HTTP Message Signatures](https://www.rfc-editor.org/rfc/rfc9421.html), [RFC 9530, Digest Fields](https://www.rfc-editor.org/rfc/rfc9530.html) and [RFC 5280, certificate validation](https://www.rfc-editor.org/rfc/rfc5280.html#section-6.1.3).
- [LG webOS TV web engines](https://webostv.developer.lge.com/develop/specifications/web-api-and-web-engine), [Chrome extension worker lifecycle](https://developer.chrome.com/docs/extensions/develop/concepts/service-workers/lifecycle), [Chrome alarms](https://developer.chrome.com/docs/extensions/reference/api/alarms) and [Firefox background configuration](https://developer.mozilla.org/docs/Mozilla/Add-ons/WebExtensions/manifest.json/background).
- [Home Assistant app configuration](https://contributors.home-assistant.io/apps/reference/configuration/) and [Let's Encrypt short-lived and IP certificates](https://letsencrypt.org/2026/01/15/6day-and-ip-general-availability.html).

**Definition of done for 1.0.** A user can connect a TV without typing, edit offline, recover from a tested backup, remove a device, export their data and move to a different server. An operator can deploy one binary and raise an existing vault's capacity while it stays connected. Each claim must be demonstrated by a reproducible test or a recorded usability result.
