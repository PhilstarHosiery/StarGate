-- Concurrent webhooks could open two sessions for one contact. Merge any such
-- duplicates into the oldest, then make them impossible.
UPDATE messages
   SET session_id = (SELECT keep.session_id
                       FROM sessions dup
                       JOIN sessions keep ON keep.contact_phone = dup.contact_phone
                                         AND keep.status = 'OPEN'
                      WHERE dup.session_id = messages.session_id
                      ORDER BY keep.rowid
                      LIMIT 1)
 WHERE session_id IN (SELECT session_id FROM sessions WHERE status = 'OPEN');

DELETE FROM sessions
 WHERE status = 'OPEN'
   AND rowid NOT IN (SELECT MIN(rowid) FROM sessions WHERE status = 'OPEN' GROUP BY contact_phone);

CREATE UNIQUE INDEX idx_sessions_one_open ON sessions(contact_phone) WHERE status = 'OPEN';
