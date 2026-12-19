-- prro-collector schema 3: the PC clock as the pulses show it. Additive: applied in place at
-- the next start; existing rows get NULL until their next pulse.

-- The newest pulse's `sent_at` minus the collector's time of receiving it, in milliseconds:
-- how far the PC clock is AHEAD of the collector's (negative: behind), less the pulse's travel
-- time (a pulse is never queued; its exchange is cut at 5 s, usually well under one), to the
-- second (`sent_at` has whole seconds). NULL until a pulse whose `sent_at` reads.
-- (`clock_skew_ms` stays what the gateway itself measured against the tax service, when it
-- could: a report's `pc_clock`.)
ALTER TABLE installations ADD COLUMN pulse_clock_skew_ms INTEGER;
