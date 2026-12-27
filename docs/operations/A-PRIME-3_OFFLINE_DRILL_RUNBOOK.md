# A′.3 Offline Drill — Operator Runbook (PR-O2, extended by PR-O3)

**Scope:** the offline operator surface is **LIVE** as of A′.3 PR-O2
(`FULL_OFFLINE_SURFACE_READY = true`) — the node mode-seam (`go-offline` /
`go-online`), atomic offline-session open, manual code provisioning
(`seed-codes`), and the **return-online drain** that converges the offline
backlog. The door was gated off in O1 and flipped live in O2 together with the
drain path (ship-together: no live door without a reachable drain).

**Pilot prerequisite — the supervisor MUST run:** the drain / return-online /
convergence loops are spawned by `supervisor::run()`, which only runs when
`supervisor.enabled = true`. A pilot deployment MUST set this (it is also
required for ingress). With it set, `GO_OFFLINE → backlog → GO_ONLINE → drain →
ONLINE` converges automatically on the supervisor tick — no extra wiring.

```toml
[supervisor]
enabled = true
```

---

## ⚠️ Seed ONLY real DPS-issued code ranges

`prro admin seed-codes` populates the FN's offline reserved-number pool. You MUST
seed **only the exact ranges the DPS actually issued for this fiscal number**
(from the DPS cabinet / prior provisioning records). **Never invent numbers.**

**Why this is load-bearing:** offline receipts consume codes from this pool and
are held as `OFFLINE_LOCAL_ACK`. When connectivity returns, the drain sends each
held receipt to DPS carrying its consumed offline number. If a receipt carries a
number DPS never issued, **DPS rejects it, and the drain escalates the shift to
`RequiresManualReconciliation`** — an invented range therefore produces a cascade
of RMR escalations across the whole offline backlog. There is no safe recovery
other than manual reconciliation with the tax authority.

**This command is a pilot-drill affordance, NOT a permanent mechanism.** The
production path is a DPS *ask-codes* request (the named follow-up, co-scoped with
the live campaign): the first live contact with the test DPS fixes the ask-codes
contract, after which a transport-PR replaces manual seeding.

---

## ✅ PR-O3 — offline shift OPEN / CLOSE is LIVE (edges 2/7/9)

Since A′.3 PR-O3 the full offline shift lifecycle is supported (α ruling,
WebCheck-parity). Both operator stories now work without waiting for
connectivity:

- **«Утро без сети»** (the trading day starts with no network): `GO_OFFLINE` →
  offline `SHIFT_OPEN` (the shift rests `OpenedLocalPendingDrain`) → sell
  offline → on reconnect `GO_ONLINE` → drain (the shift-open document drains
  first, strict-sequential) → the shift converges to `Opened` → close online
  as usual.
- **«Полный offline-день»**: `GO_OFFLINE` → offline `SHIFT_OPEN` → sell
  offline → **offline `Z_REPORT` close** (the local-Z aggregates the shift's
  held receipts; the shift rests `ClosingLocalPendingDrain`) → on reconnect
  `GO_ONLINE` → drain of everything (shift-open doc first, the Z document
  last) → the shift converges to `Closed`.

**Numbering:** offline shift documents (`SHIFT_OPEN` and the local `Z_REPORT`)
consume an offline code from the pool exactly like receipts do — budget the
seeded range accordingly (**+2 codes per full offline shift**).

### ⛔ CLPD blocking — day 2 waits for day 1's drain

After an **offline close**, the shift rests `ClosingLocalPendingDrain` until
its backlog (including the Z document) drains. **A new shift can NOT be opened
until that drain completes** — the open is refused (`ShiftClosingInFlight`),
and the shifts unique-index counts a `ClosingLocalPendingDrain` shift as still
active. Consequence for the 36h continuous-offline window (INV-09): the window
spans shifts, but a **second offline day cannot start while day 1 is
undrained** — an honest operational limit, not a hazard. If the outage
persists past a closed-but-undrained shift, trading cannot resume until
connectivity returns and the drain converges (or support escalates).

### ⚠️ WebCheck caveat — offline-Z drain semantics

The offline local-Z drain behaviour (DocType 8/80 offline shift docs consuming
offline numbers; the Z document replayed to DPS last, after all held receipts)
is verified against the WebCheck decompile (4 years of production use), NOT yet
against the live test-DPS. **Live validation of the offline-Z drain is the
FIRST contact item of the live campaign** — treat any drain reject of a local-Z
document as a campaign finding (the shift escalates to
`RequiresManualReconciliation`; collect the DPS response and stop the drill).

---

## Commands

```bash
# Provision the offline code pool (ONLY real DPS-issued ranges).
prro admin seed-codes \
    --config /etc/prro/config.toml \
    --fn 1234567890 \
    --first 100 --last 199 \
    --reason "DPS-issued offline range 100..199 imported from cabinet 2026-07-07"

# Operator-initiate offline (ONLINE → OFFLINE + opens the offline session).
prro admin go-offline --config … --fn 1234567890 --reason "net outage 10:30"
# Operator-initiate return-online (OFFLINE → GOING_ONLINE; supervisor drains).
prro admin go-online  --config … --fn 1234567890 --reason "connectivity restored 11:05"
```

`seed-codes` validates the range (positive, `first <= last`) and **loud-rejects
any overlap** with codes already in the pool. `go-offline` opens the offline
session atomically with the mode flip (no window where the node is offline but
has no session). All three write a Critical audit row.

---

## Drill shapes

**O2 (online-opened shift):** `boot → online SHIFT_OPEN → GO_OFFLINE → offline
SELL/RETURN (→ OFFLINE_LOCAL_ACK) → GO_ONLINE → drain → ACK → online Z_REPORT
(close)`. The return-online drain converges each held receipt to `ACK`, closes
the offline session, and returns the node to `ONLINE`; the closing `Z_REPORT`
aggregates **both** the online-issued and the drained-offline receipts. The
shift stays `Opened` throughout.

**O3 Drill A («утро без сети»):** `boot → GO_OFFLINE → offline SHIFT_OPEN
(→ OpenedLocalPendingDrain) → offline SELLs → GO_ONLINE → drain (shift-open doc
first) → shift Opened → online Z_REPORT (close)`. Pinned by
`pilot_offline_shift_lifecycle_e2e::drill_a_*`.

**O3 Drill B («полный offline-день»):** `boot → GO_OFFLINE → offline SHIFT_OPEN
→ offline SELLs → offline Z_REPORT (local-Z → ClosingLocalPendingDrain) →
GO_ONLINE → drain of everything (Z doc last) → shift Closed`. Since 0.2.5 the
next shift may be opened offline beside the closing one, and both drain. Pinned
by `next_shift_during_an_outage::two_full_offline_days_the_second_shift_opens_and_both_drain`.
