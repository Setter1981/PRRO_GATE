# First live smoke through the real binary

**Purpose.** One full cycle — open a shift, one sale, close the shift — through the real
`prro serve` and its HTTP ingress, against DPS, on the **test** register. The live cycle of
2026-07-14 ran through the test harness; this exact path has never been driven. Expect it to
find things.

**Who runs it.** The operator, with their own key. Nobody else has the key or its password.

**Status of this document.** Driven once, on 2026-12-06, against the DPS demo server
(`cabinet.tax.gov.ua:9443`), on register `4001601370`, with a cashier key in a PFX container:
`SHIFT_OPEN` → `SELL` 1.00 UAH cash → `Z_REPORT`, all three answered `ACK`, and
`doctor --live` afterwards passed every check (`ledger: IN_SYNC`). What that run found:

- **The register could not fiscalize after `add-fn` + `add-operator` alone.** Every request
  was refused `500 MISSING_PROFILE_BINDING`: `node_state.backend_profile_id` /
  `transport_profile_id` were empty and no command filled them; the run went on only after
  they were set by hand. Fixed: `add-fn` records the register's backend / transport binding and
  every start gives it to a register that has none (`profile_bindings::ensure`) — a register
  provisioned before the fix is repaired by its next start.
- A key file without a certificate inside (PFX, Key-6.dat) was not accepted — fixed: the
  certificate is fetched from the CA and kept beside the key (see `FIRST_RUN_RUNBOOK.md` §2b).
- On a register with no documents yet, `doctor --live` prints `[FAIL] status` (DPS resets the
  `statusRro` call for such a register). After the first document the line is `[OK]`.

If an answer differs from "expect" below — **stop and send the output**; do not improvise.

## Rules

- **Test register only**: FN `4000162280`, `--fiscal-mode test`, endpoint
  `https://cabinet.tax.gov.ua:9443`. Never point this at a production FN.
- **A separate database** for the test register (its own `prro.toml` and `var/` directory).
- **One request = one `idempotency_key`.** If a request times out or the answer is unclear,
  repeat it with the **same** key — the gateway replays its own answer. Never invent a new
  key for the same receipt: DPS does not deduplicate.
- `cashier_id` in every request is the **cashier's ІПН** — the same value given to
  `add-operator --inn`. Any other value is refused `CASHIER_NOT_REGISTERED`.
- If any step answers something other than "expect": stop, run step 9 (status), send
  everything back.

## 0. Build

```bash
cd rust && cargo build -p prro --locked
PRRO=$(pwd)/target/debug/prro      # or wherever CARGO_TARGET_DIR points
$PRRO version
```

## 1. Config and databases

```bash
mkdir -p ~/prro-live-test && cd ~/prro-live-test
cp <repo>/rust/prro/etc/prro.example.toml prro.toml
```

Edit `prro.toml`: in `[[listeners]]` set `fn = "4000162280"`; in `[supervisor.dps]` set
`endpoint = "https://cabinet.tax.gov.ua:9443"`. Leave the rest.

```bash
$PRRO migrate --config prro.toml
$PRRO doctor  --config prro.toml          # expect: == ALL LOCAL CHECKS PASSED ==
```

## 2. Register and operator

```bash
$PRRO admin add-fn --config prro.toml \
    --fn 4000162280 --tax-number 13667753 --fiscal-mode test \
    --org-name "..." --point-name "..." --org-address "..."
# expect: add-fn: OK

$PRRO admin add-operator --config prro.toml \
    --fn 4000162280 --inn <ІПН касира> --name "<ПІБ касира>" \
    --key-path /abs/path/to/key.jks
# asks for the key password twice; expect:
#   key opened; certificate valid until <date>
#   ADMIN_OPERATOR_REGISTERED OK fiscal_number=4000162280
# "the key cannot be opened (...)" = wrong path or password; nothing was registered.

$PRRO admin list-tax-groups --config prro.toml --fn 4000162280
$PRRO admin list-payments   --config prro.toml --fn 4000162280
# note which tax-group number and which payment slot (1 = cash) exist — step 6 uses them.
```

## 3. What DPS says (read-only)

```bash
export PRRO_LIVE_DPS_JKS_PATH=/abs/path/to/key.jks
read -rsp 'key password: ' PRRO_LIVE_DPS_JKS_PASS && echo && export PRRO_LIVE_DPS_JKS_PASS
$PRRO doctor --config prro.toml --live --fn 4000162280
unset PRRO_LIVE_DPS_JKS_PASS
```

Expect `[OK]` on `key`, `reach`, `status`; `status` should say `open_shift=false` — if DPS
reports an open shift on the test register, **stop**: it has to be closed first, and how
depends on who opened it. The `operators` block at the end is the answer the role rules
are waiting for — send it back whatever it says.

## 4. Start the service

In a second terminal:

```bash
cd ~/prro-live-test && $PRRO serve --config prro.toml
# expect: "RS-2 ingress listener bound ... provisioned=true" and no ERROR lines.
# An ERROR "DPS unreachable at boot" means no connection to DPS — stop here.
```

## 5. Status before

```bash
curl -s http://127.0.0.1:8080/v1/status/4000162280
# expect: "node_mode":"ONLINE","shift_state":"CLOSED","next_local_number":<N>,
#         "key_valid_to":"<date>","key_expiry_warning":false
```

`next_local_number` must agree with what DPS expects for this register. If the register
has history on DPS and this is a fresh database, the numbering may not line up — if step 6a
is refused by DPS, stop and send the answer.

## 6. The cycle

Replace `<INN>` with the cashier's ІПН. Amounts are in kopecks.

**6a. Open the shift**

```bash
curl -s -X POST http://127.0.0.1:8080/v1/ingress/webcheck -H 'Content-Type: application/json' -d '{
  "schema_version":"1.0","fiscal_number":"4000162280","command_type":"SHIFT_OPEN",
  "idempotency_key":"smoke-1-open","cashier_id":"<INN>","department":null,
  "return_check_number":null,
  "payload":{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}}'
# expect: HTTP 200, "ok":true, "document_state":"ACK", "fiscal_id":"<DPS number>"
```

**6b. One sale — 1.00 UAH, cash**

```bash
curl -s -X POST http://127.0.0.1:8080/v1/ingress/webcheck -H 'Content-Type: application/json' -d '{
  "schema_version":"1.0","fiscal_number":"4000162280","command_type":"SELL",
  "idempotency_key":"smoke-1-sell-1","cashier_id":"<INN>","department":null,
  "return_check_number":null,
  "payload":{"direction":"SALE",
    "goods":[{"name":"Тест","quantity_milli":1000,"price_kopecks":100,
              "tax_group_1":1,"tax_group_2":0,"article_code":1}],
    "payments":[{"type":"CASH","amount_kopecks":100}],
    "totals":{"sale_kopecks":100,"return_kopecks":0}}}'
# expect: HTTP 200, "ok":true, "document_state":"ACK", "sale_total_kopecks":100
```

`tax_group_1` must be a tax-group number that step 2 listed.

**6c. Close the shift**

```bash
curl -s -X POST http://127.0.0.1:8080/v1/ingress/webcheck -H 'Content-Type: application/json' -d '{
  "schema_version":"1.0","fiscal_number":"4000162280","command_type":"Z_REPORT",
  "idempotency_key":"smoke-1-z","cashier_id":"<INN>","department":null,
  "return_check_number":null,
  "payload":{"direction":"SALE","totals":{"sale_kopecks":0,"return_kopecks":0}}}'
# expect: HTTP 200, "ok":true, "document_state":"ACK"
```

## 7. Status after

```bash
curl -s http://127.0.0.1:8080/v1/status/4000162280
# expect: "shift_state":"CLOSED", "node_mode":"ONLINE",
#         "next_local_number" higher than in step 5,
#         "last_server_fiscal_no" set to a DPS number.
```

## 8. Stop

`Ctrl+C` in the service terminal. Expect it to exit by itself within a few seconds, without
ERROR lines.

## 9. What to send back

- the terminal output of every step, including the service log;
- `curl -s http://127.0.0.1:8080/v1/status/4000162280` taken at the moment something went
  wrong, if it did;
- the last audit rows:

```bash
sqlite3 var/prro.sqlite3 \
  "SELECT created_at, severity, event_type, entity_id FROM audit_log ORDER BY audit_id DESC LIMIT 40;"
```

## If something goes wrong

| What you see | What it means | What to do |
|---|---|---|
| `503 FN_NOT_PROVISIONED` | the listener's FN is not registered | step 2, then restart the service |
| `422 CASHIER_NOT_REGISTERED` | `cashier_id` is not the ІПН given to `add-operator` | fix the request, **same** idempotency key is fine — nothing was fiscalized |
| `422 OPERATOR_KEY_EXPIRING` | the key expires within 36 hours | a shift cannot be opened with it |
| `202 IN_PROGRESS` | the request is still being fiscalized | repeat with the **same** key after a few seconds |
| `"node_mode":"STOP_MODE"` in status | the gateway stopped itself on an answer it could not classify, or an ambiguous send | **stop**. Send the status and the audit rows. Do not restart blindly |
| `422 FISCAL_REJECTED` | DPS refused the document | stop; send the answer and the service log |
| the shift stays `OPENED` after a failed Z | the close did not go through | do not open another shift; send the status |

Not part of this smoke: offline mode, returns, cash in / cash out, several operators. One
thing at a time.
