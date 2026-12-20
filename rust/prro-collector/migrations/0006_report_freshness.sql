-- prro-collector schema 6: how fresh an installation's reports are. Additive: applied in place at
-- the next start; existing rows get NULL until their next report (or the monitor's next tick).

-- When the newest report (the highest seq so far) was received. A register or a companion whose
-- own time (`registers.updated_at`, `companions.received_at`) is older was not in that report:
-- it is shown «не в останньому звіті», not with its old state. NULL until the next report: every
-- stored row counts as current until then.
ALTER TABLE installations ADD COLUMN latest_report_at TEXT;

-- The "reports stalled" episode (the monitor): the time of the newest report when the pulses
-- kept coming and the reports did not (`[silence] reports_stalled_after_minutes`) — set when it
-- begins (one alert), cleared when a report is fresh again (one line). NULL: no episode.
ALTER TABLE installations ADD COLUMN reports_stalled_since TEXT;
