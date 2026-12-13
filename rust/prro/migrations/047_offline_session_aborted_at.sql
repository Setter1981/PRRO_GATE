-- 047 — add aborted_at to offline_sessions: an ABORTED session's own end mark
--
-- WHY
-- ---
-- The 168-hours-a-month offline budget (`time_budget::compute_budgets_for_fn`) sums every
-- offline session's [opened_at, end) overlap with the current calendar month. A CLOSED session
-- ends at `closed_at`. An ABORTED session has NO `closed_at` — operator pin (M3b W5): ABORTED
-- stamps `reason_abort` only, the absence of `closed_at` is the structural sign of an abnormal
-- exit, and `offline_session_state_machine.rs` pins it. With no end, the recompute clamped the
-- session to `now`: a session aborted today counted [first of the month, now) in this month AND
-- in every month after it, for ever — from the 8th of every month the register read its 168 h
-- as used up and was refused offline. Operator ruling 2026-12-12: an ABORTED session gets its
-- own end mark; `closed_at` stays NULL on ABORTED.
--
-- From this migration on `offline_sessions::transition_state` stamps `aborted_at` on the
-- `→ ABORTED` edge, from the clock and in the form of `opened_at` / `closed_at` (Rust
-- `Utc::now()`, RFC 3339).
--
-- BACKFILL (rows already ABORTED)
-- -------------------------------
-- Source: the `OFFLINE_SESSION_ABORTED` audit row of that session. Every production writer of
-- ABORTED (`shift_release::release_after_ruling`, `OfflineSessionService::abort_session`) appends
-- it in the SAME transaction as the transition, with `entity_type = 'offline_session'` and
-- `entity_id` = the lower-case hex of the session id (`lower(hex(offline_session_id))` in SQL);
-- `audit_log` is append-only (never pruned) and indexed on (entity_type, entity_id). Its
-- `created_at` is the DB clock at that commit (`CURRENT_TIMESTAMP`, UTC, second granularity) —
-- the abort's own time. It is rewritten to RFC 3339 (`…T…+00:00`) so the column holds one form.
--
-- NOT `offline_sessions.updated_at`: nothing maintains it (no trigger, no writer sets it on a
-- transition), so it equals `created_at` — the session's OPENING time; it would make every
-- legacy ABORTED session zero-length, the loosening direction.
--
-- A row with no such audit row (none is known to exist) stays NULL; the budget reader then ends
-- it at `opened_at` + 36 h (the continuous-session limit) — the conservative bound.
--
-- STRICT TABLE NOTE
-- -----------------
-- `offline_sessions` is STRICT (001_baseline). ALTER TABLE ADD COLUMN of a nullable TEXT column
-- needs no table rebuild (mirror of 039): existing rows receive NULL, TEXT affinity enforced on
-- new writes.
--
-- BACKWARD COMPATIBILITY
-- ----------------------
-- Additive nullable column + a one-time UPDATE of ABORTED rows only. No index, trigger or other
-- column is touched; OPENING / OPEN / DRAINING / CLOSED rows are not written.

ALTER TABLE offline_sessions ADD COLUMN aborted_at TEXT;

UPDATE offline_sessions
   SET aborted_at = (
       SELECT strftime('%Y-%m-%dT%H:%M:%S+00:00', MIN(a.created_at))
         FROM audit_log a
        WHERE a.entity_type = 'offline_session'
          AND a.entity_id = lower(hex(offline_sessions.offline_session_id))
          AND a.event_type = 'OFFLINE_SESSION_ABORTED'
   )
 WHERE state = 'ABORTED'
   AND aborted_at IS NULL;
