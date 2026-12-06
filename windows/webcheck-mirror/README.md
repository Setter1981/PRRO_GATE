# WebCheck mirror

The gateway side of the parallel-run rig. The tee (`windows/webcheck-tee`) records every call
1C makes to WebCheck; this program reads that record and turns each fiscal call into the
command our gateway would receive for the same operation — on a **test** fiscal number.

```
1C ─► tee ─► WebCheck ─► DPS                     (production, untouched)
       │
       └─► spool\calls-YYYYMMDD.jsonl ─► mirror ─► local gateway (TEST fiscal number) ─► DPS
```

**State: dry run only.** `translate` shows what would be sent and why some calls would not be.
Sending to the gateway, the comparison journal and live following of the spool are the next
step and are not in this program yet.

## Use

```
prro-webcheck-mirror translate --fn-map 4000000001=4000162280 calls-20261207.jsonl
prro-webcheck-mirror translate --summary --fn-map 4000000001=4000162280 calls-*.jsonl
```

| Option | |
|---|---|
| `--fn-map PROD=TEST` | The fiscal number in the spool → the test fiscal number of the gateway. Repeatable. **A call for a number that is not listed is never mirrored**, so an empty mapping mirrors nothing. |
| `--pay-map ID=TYPE` | WebCheck payment-form id → `CASH`, `CASHLESS_1`, `CASHLESS_2`, `CASHLESS_3`. Form 1 is cash (built into WebCheck); every other id is a row of that register's own `PayForms` table and has to be listed. |
| `--summary` | Print only the counts. No receipt content — this output can be shared. |

Without `--summary` the output is one JSON line per fiscal call and **contains the receipts**
(goods, sums, cashier tax numbers). Like the spool, it stays on the register PC.

A summary looks like this:

```json
{"summary":{"ignored":412,"mirror:FiscalReceipt":187,"mirror:OpenShift":1,"mirror:ReportZ":1,
 "not_mirrored:NON_NUMERIC_ITEM_CODE":23,"not_mirrored:LINE_SUM_NOT_WHOLE_KOPECKS":9},"unreadable_lines":0}
```

## What is translated

| WebCheck call | Gateway command | Notes |
|---|---|---|
| `OpenShift` | `SHIFT_OPEN` | The cashier is `OperatorID` — the cashier's tax number. It is remembered as the shift's cashier. |
| `FiscalReceipt`, `operationtype=0` | `SELL` | Lines, derived discount/markup, payments, total. |
| `FiscalReceipt`, `operationtype=1` | `RETURN` | The reference to the original receipt (`idcancel`) is **not sent** — the gateway refuses one. Noted on the line. |
| `ReportX` | `X_REPORT` | |
| `ReportZ` | `Z_REPORT` | Sent under the `OperatorID` 1C named (WebCheck itself ignores it and signs as the shift's opener). If `shiftCashInOut="1"`: first "take all cash out", as WebCheck does. Closes the remembered shift. |
| `CashInOut` | `SERVICE_IN` / `SERVICE_OUT` | `SumIn` is tested first, as in WebCheck. |
| everything else | — | Status reads, settings, dialogs: ignored. |

**Both ways into WebCheck are understood.** When 1C uses the equipment driver
(`AddIn.vk_WebCheck`), the tee records `AddIn.Call` lines. The add-in itself converts 1C's
driver-format parameters into the XML above and writes it back into its parameters, so the
mirror takes that XML from the recorded after-call parameters and translates it exactly as
above — add-in methods 5 `OpenShift`, 6 `CloseShift` (→ `ReportZ`), 7 `CashInOutcome`
(→ `CashInOut`), 14 `ProcessCheck` (→ `FiscalReceipt`, or `EPZtoCash`), 18 `PrintXReport`
(→ `ReportX`); the numbers are those of WebCheck 6.0.8. In the summary such calls are counted
as `mirror:<call> (add-in)`.

Receipts carry no cashier in WebCheck: every command after `OpenShift` goes under the shift's
cashier until the Z report.

A call WebCheck itself refused (returned `false` or threw) is never mirrored: no document was
made on the production side.

## What is not translated — and is counted instead

The rule: where a call cannot be translated **faithfully**, nothing is guessed. The call is
reported as `not_mirrored` with a code. The counts per code over real days are a result of the
parallel run in their own right: they measure how much real traffic the gateway's ingress
cannot express today.

| Code | Meaning | Whose limit |
|---|---|---|
| `LINE_SUM_NOT_WHOLE_KOPECKS` | quantity × price of a line is not a whole number of kopecks (weighed goods: 0.357 × 45.90). WebCheck rounds; the gateway refuses such a line (`SUM_NOT_DIVISIBLE`). | gateway |
| `NON_NUMERIC_ITEM_CODE` | The line's `code` is not a number. The gateway's item code is numeric and mandatory. | gateway |
| `EXCISE_TAX_GROUP_NOT_MAPPED` | Tax groups ГА / ГБ / ДА (VAT + excise). How the gateway wants them is not settled. | mirror |
| `SERVICE_RECEIPT_NOT_MAPPED` | `operationtype` ±8. | mirror |
| `EPZ_NOT_MAPPED` | `EPZtoCash` — cash advance from a card. | mirror |
| `ADVANCE_LINE_NOT_MAPPED` | A line with `avans`. | mirror |
| `PAYMENT_FORM_NOT_MAPPED` | A payment form id that is not in `--pay-map`. | configuration |
| `FN_NOT_MAPPED` | A fiscal number that is not in `--fn-map`. | configuration |
| `NO_SHIFT_SEEN` | The spool has no `OpenShift` for this register before the call (recording started mid-shift). | — |
| `TOO_PRECISE` | A price or sum with more than 2 significant decimals (quantity: 3). WebCheck would round; which way is not guessed. | mirror |
| `MODE_SWITCH_NOT_MIRRORED` | `OnlineToOffline` / `OfflineToOnline`: the gateway decides its mode itself. | by design |
| `WEBCHECK_REFUSED` | WebCheck did not accept the call. | by design |
| `BAD_NUMBER`, `BAD_LINE`, `BAD_PAYMENT`, `TAX_GROUP_UNKNOWN`, `OPERATION_TYPE_UNKNOWN`, `XML_NOT_WELL_FORMED`, `UNEXPECTED_ROOT`, `MISSING_FN`, `MISSING_OPERATOR`, `NO_ARGUMENT`, `NO_AMOUNT` | The call does not look like what WebCheck accepts. Should not happen for a call WebCheck accepted; if it does, the translator has a gap. | mirror |

Known simplifications of what IS sent:

- The tax group is WebCheck's own group number (А=1, Б=2, В=3, Е=8, Ж=9, З=10, К=11, Л=12).
  What rate that number means on the gateway side is the register's tax mapping there.
- Header and footer text lines, the amount tendered (`smb`), cash rounding and acquirer data on
  an ordinary sale are not sent.
- Idempotency key = `wcmirror:<ts>:<pid>:<n>` of the recorded call, so replaying a spool
  repeats the same keys.

## Build and test

A standalone package — not a member of the gateway workspace under `rust/`.

```
cd windows/webcheck-mirror
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release      # target\release\prro-webcheck-mirror.exe on Windows
```

## Verified / not verified

Verified (2026-12-06):

- 36 tests on Linux and on Windows (`x86_64-pc-windows-msvc`), locally and in CI: each
  translation pinned as exact JSON; every `not_mirrored` code; the add-in path; the program
  driven as a binary.
- The seven command kinds the mirror produces were fed once to the gateway's real request
  types (`CanonicalCommand`, `deny_unknown_fields`, then `to_canonical_fiscal_command`): all
  parsed and mapped, with the totals the mirror computed. This was a one-off check with a
  throwaway test — it is **not pinned in CI**.

**Not verified:**

- Against a real spool. Every input here is invented from the decompiled WebCheck source; what
  1C actually sends may differ (attribute spelling, extra elements, number formats). The first
  real `--summary` will say.
- Against a running gateway: nothing has been sent yet. Whether the gateway then *accepts* the
  commands (tax mapping, payment slots, cash on hand) is unknown.
- That `RETURN` totals belong in `return_kopecks` was read off the gateway's mapping, not off
  a return that reached DPS.
