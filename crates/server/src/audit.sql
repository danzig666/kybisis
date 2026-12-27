-- What has to be true of the running totals and of what belongs together, beyond what SQLite checks by itself.
-- Both services check a copy with this before they use it. Each query names the vaults with a problem, and the
-- line before it says which.

-- : the counted snapshot size is wrong
SELECT v.id FROM vaults v LEFT JOIN images i ON i.vid = v.vid AND i.phase = 'active'
WHERE v.state IN ('active','pending') AND (i.iid IS NULL OR v.snapshot_bytes <> i.stored_bytes OR i.stored_bytes <>
    length(i.manifest) + (SELECT coalesce(sum(length(body)), 0) FROM pages p WHERE p.iid = i.iid));

-- : the counted log size is wrong
SELECT v.id FROM vaults v JOIN images i ON i.vid = v.vid AND i.phase = 'active'
LEFT JOIN log l ON l.vid = v.vid AND l.seq > i.through_seq GROUP BY v.vid
HAVING v.tail_count <> count(l.n) OR v.tail_bytes <> coalesce(sum(length(l.body)), 0)
    OR v.seq <> i.through_seq + count(l.n);

-- : it is closed and nothing says what replaced it, or the other way round
SELECT id FROM vaults v WHERE (state = 'closed') <>
    EXISTS (SELECT source_id FROM transitions t WHERE t.source_id = v.id UNION ALL
            SELECT source_id FROM moves m WHERE m.source_id = v.id AND m.finished);

-- : it waits for its content from another service, and nothing says so, or the other way round
SELECT id FROM vaults v WHERE state = 'pending' AND source_id IS NULL AND
    NOT EXISTS (SELECT 1 FROM arrivals a WHERE a.id = v.id AND a.state = 'waiting')
UNION ALL SELECT id FROM arrivals a WHERE state = 'waiting' AND
    NOT EXISTS (SELECT 1 FROM vaults v WHERE v.id = a.id AND v.state = 'pending');
