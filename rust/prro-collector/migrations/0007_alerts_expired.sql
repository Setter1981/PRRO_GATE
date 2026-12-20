-- prro-collector schema 7: an alert is not lost while Telegram is off. Applied in place at the
-- next start; every row kept.
--
-- Before, a collector without a Telegram token flipped its pending rows to 'unsent' at every
-- round, and nothing ever sent an 'unsent' row — not even after a token was set. Now a row stays
-- 'pending' until it is sent; when sending is possible again, the rows older than 24 hours are
-- marked 'expired' (reported in ONE line, readable on the page «Сповіщення») and the younger
-- ones are sent. The rows left 'unsent' by the old rule become 'pending' again, so the first
-- round with a token treats them the same way (old ones expired, young ones sent).

CREATE TABLE alerts_log_new (
    id              INTEGER PRIMARY KEY,
    created_at      TEXT NOT NULL,
    kind            TEXT NOT NULL,
    dedup_key       TEXT NOT NULL UNIQUE,
    text            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'sent', 'expired')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL,
    sent_at         TEXT,
    last_error      TEXT
);
INSERT INTO alerts_log_new (id, created_at, kind, dedup_key, text, status, attempts,
                            next_attempt_at, sent_at, last_error)
    SELECT id, created_at, kind, dedup_key, text,
           CASE status WHEN 'sent' THEN 'sent' ELSE 'pending' END,
           attempts, next_attempt_at, sent_at, last_error
    FROM alerts_log;
DROP TABLE alerts_log;
ALTER TABLE alerts_log_new RENAME TO alerts_log;
CREATE INDEX alerts_log_pending ON alerts_log(status, next_attempt_at);
