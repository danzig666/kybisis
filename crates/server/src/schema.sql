CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value ANY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE vaults (
    vid INTEGER PRIMARY KEY,
    id BLOB NOT NULL UNIQUE CHECK(length(id) = 16),
    state TEXT NOT NULL CHECK(state IN ('pending','active','frozen','closed')),
    -- Closed to writes until an administrator confirms the restored generation.
    held INTEGER NOT NULL DEFAULT 0 CHECK(held IN (0,1)),
    member_pub BLOB NOT NULL CHECK(length(member_pub) = 32),
    admin_pub BLOB NOT NULL CHECK(length(admin_pub) = 32),
    -- What the vault was created with, to recognize a repeated request.
    create_digest BLOB NOT NULL CHECK(length(create_digest) = 32),
    seq INTEGER NOT NULL CHECK(seq >= 0),
    tag BLOB NOT NULL CHECK(length(tag) = 8),
    -- NULL inherits the server default.
    quota_bytes INTEGER CHECK(quota_bytes IS NULL OR quota_bytes > 0),
    policy_rev INTEGER NOT NULL DEFAULT 0 CHECK(policy_rev >= 0),
    -- The active snapshot, and the log after the position it covers.
    snapshot_bytes INTEGER NOT NULL CHECK(snapshot_bytes >= 0),
    tail_bytes INTEGER NOT NULL DEFAULT 0 CHECK(tail_bytes >= 0),
    tail_count INTEGER NOT NULL DEFAULT 0 CHECK(tail_count >= 0)
) STRICT;

CREATE TABLE images (
    iid INTEGER PRIMARY KEY,
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    image_id BLOB NOT NULL UNIQUE CHECK(length(image_id) = 16),
    -- 'dropped' images are deleted a few pages at a time, so they never hold up writes.
    phase TEXT NOT NULL CHECK(phase IN ('staging','active','retained','dropped')),
    -- The active image an upload was prepared against.
    previous_id BLOB CHECK(previous_id IS NULL OR length(previous_id) = 16),
    through_seq INTEGER NOT NULL CHECK(through_seq >= 0),
    through_tag BLOB NOT NULL CHECK(length(through_tag) = 8),
    manifest BLOB,
    data_pages INTEGER NOT NULL DEFAULT 0 CHECK(data_pages >= 0),
    index_pages INTEGER NOT NULL DEFAULT 0 CHECK(index_pages >= 0),
    -- Pages and manifest.
    stored_bytes INTEGER NOT NULL DEFAULT 0 CHECK(stored_bytes >= 0),
    reserved_bytes INTEGER NOT NULL DEFAULT 0 CHECK(reserved_bytes >= 0),
    -- End of an upload, or of the last reader's pin. Milliseconds since 1970.
    expires_at INTEGER NOT NULL DEFAULT 0,
    CHECK(phase NOT IN ('active','retained') OR manifest IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX one_active_image ON images(vid) WHERE phase = 'active';
CREATE INDEX images_by_vault ON images(vid, phase);
CREATE INDEX expiring_images ON images(phase, expires_at) WHERE phase <> 'active';

CREATE TABLE pages (
    pid INTEGER PRIMARY KEY,
    iid INTEGER NOT NULL REFERENCES images(iid) ON DELETE CASCADE,
    kind INTEGER NOT NULL CHECK(kind IN (0,1)),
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
    op_id BLOB NOT NULL CHECK(length(op_id) = 16),
    body BLOB NOT NULL,
    UNIQUE (vid, seq)
) STRICT;

CREATE TABLE receipts (
    vid INTEGER NOT NULL REFERENCES vaults(vid) ON DELETE CASCADE,
    op_id BLOB NOT NULL CHECK(length(op_id) = 16),
    body_digest BLOB NOT NULL CHECK(length(body_digest) = 32),
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (vid, op_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX receipt_expiry ON receipts(expires_at);

-- One-time permissions to create a vault, from setup links.
CREATE TABLE authorizations (
    token_digest BLOB PRIMARY KEY CHECK(length(token_digest) = 32),
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
