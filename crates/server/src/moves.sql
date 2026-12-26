-- Moving to and from other services. Layout 3 adds this to layout 2.

-- Vaults that are leaving. While one is here and not finished, its vault takes no writes. The note of a
-- finished one is kept for good, like the ones in `transitions`.
CREATE TABLE moves (
    source_id BLOB PRIMARY KEY CHECK(length(source_id) = 16),
    -- The snapshot that fills the vault at the other service.
    attempt BLOB NOT NULL CHECK(length(attempt) = 16),
    finished INTEGER NOT NULL CHECK(finished IN (0,1)),
    note BLOB NOT NULL,
    signature BLOB NOT NULL CHECK(length(signature) = 64),
    -- The device list for the other service. Empty once it is finished.
    roster BLOB NOT NULL
) STRICT;

-- Vaults that came from another service, or were announced. Kept for good: one that was withdrawn must
-- never come back, because its source may take writes again.
CREATE TABLE arrivals (
    id BLOB PRIMARY KEY CHECK(length(id) = 16),
    member_pub BLOB NOT NULL CHECK(length(member_pub) = 32),
    admin_pub BLOB NOT NULL CHECK(length(admin_pub) = 32),
    state TEXT NOT NULL CHECK(state IN ('waiting','active','withdrawn')),
    -- The snapshot it was activated with.
    snapshot_id BLOB CHECK((snapshot_id IS NULL) = (state <> 'active'))
) STRICT, WITHOUT ROWID;
