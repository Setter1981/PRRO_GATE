# Adopt a Register from the Tax Service — Runbook

**Audience:** field operators / on-call.
**Scope:** `prro admin adopt-register` and the maintenance page's "Прийняти касу з ДПС" button —
a register that already has documents on the tax service but never issued a document in this
gateway.

> Adoption changes no document and sends nothing to the tax service. It asks two questions
> (`statusRro`, `lastChk`) with the register's own key and, if every check passes, continues
> the gateway's chain of signatures from the tax service's latest document. It is fail-closed:
> any doubt is a refusal that changes nothing.

---

## 1. When it is needed

- **The register worked under another program** (it is moved to this gateway).
- **This gateway's database was lost** and the register is set up again on an empty database.
- **The first shift open was refused with `-12`** (the previous-document hash does not match):
  the register has history on the tax service that this database does not know. The node is
  stopped (`STOP_MODE`) with the shift open held. The way out:
  1. rule the held shift open not accepted —
     `prro admin resolve-operator-pending --config <prro.toml> --fiscal-number <FN>
     --reservation-id <id> --resolution not-accepted` (the node goes back `ONLINE`, the shift
     `CLOSED`; the refused document stays in the ledger as not issued);
  2. adopt (sections 3–4);
  3. open the shift again — it is accepted.

Not for a register that has already issued a document here (refused,
`ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS`), and not a fix for a register BLOCKED by the boot tip guard
(use `recheck-tip`).

## 2. First install, in one step

On a new database the service does not have to be started first:

```
prro migrate      --config <prro.toml>
prro admin add-fn       --config <prro.toml> ...
prro admin add-operator --config <prro.toml> ... --fn <FN>
prro admin adopt-register --config <prro.toml> --fn <FN> --dry-run
prro admin adopt-register --config <prro.toml> --fn <FN> [--next-z-number <N>]
prro serve        --config <prro.toml>
```

With the service stopped and no register state yet, the adopting transaction creates the
register's initial state (`ONLINE`, shift `CLOSED`, local numbering from 1) with the same
initialiser the service's start uses (its `NODE_STATE_INITIALISED` row), then the seed. A run
that refuses or cannot ask creates nothing. The next start finds the state and keeps it
(`NODE_STATE_BOOT_IDEMPOTENT`): the seed and the Z counter are not reset.

## 3. Dry run first

```
prro admin adopt-register --config <prro.toml> --fn <FN> --dry-run [--next-z-number <N>]
```

It asks the same two questions and evaluates **every** check — it does not stop at the first
refusal — then prints one line per check (`ok — …`, `would refuse (CODE): …`,
`not answered (CLASS): …`, `not evaluated — …`) and a verdict: `would adopt`,
`already in step`, `genesis`, `would refuse: CODE[, CODE…]`, or `not answered (CLASS)`. The
first line names the tax-service address asked. It writes nothing (no register state, no audit
row, no transaction) and prints no document content — only lengths, hashes, the parsed kind
and numbers, and the register / taxpayer numbers of the document next to this register's. The
exit code is what the real run would return. Check the address and both number pairs before
the real run.

## 4. The real run

- Command line: `prro admin adopt-register --config <prro.toml> --fn <FN> [--next-z-number <N>]`.
  With the service running the request goes to the service; with it stopped the command runs
  by itself. Either way it runs under the register's write lease.
- Admin page: the register's maintenance page → "Прийняти касу з ДПС" (offered only for a
  register that is `ONLINE`, shift closed, never issued a document) → confirm.

Outcomes (exit code):

| Outcome | Exit | Meaning |
|---|---|---|
| `ADMIN_ADOPT_REGISTER OK` | 0 | the chain now continues from the tax service's latest document |
| `ALREADY_IN_STEP` | 0 | already continues from it; nothing changed, or only the Z number was raised |
| `GENESIS` | 0 | the tax service has no document of this register; the chain starts from the beginning |
| refused | 64 | a check failed (section 5); nothing changed but one WARNING row |
| not asked — unreachable | 75 | the tax service could not be reached; nothing changed; try again later |
| not asked — refused by the tax service | 77 | wrong key / register not registered at this address; retrying will not help |

The real run stops at the first refusal; use the dry run to see all of them.

## 5. Refusal codes

| Code | What to do |
|---|---|
| `ADOPT_NO_NODE_STATE` | The register state is lost but the ledger has documents: start the service — it rebuilds the state from the ledger and blocks the register for the operator. Adoption does not rebuild it. |
| `ADOPT_NODE_MODE` | The register is not `ONLINE`: resolve that first (`resolve-operator-pending`, `reset-stop-mode`, `recheck-tip`, `go-online`). |
| `ADOPT_DELIVERY_PENDING` | A document is on its way or awaits a ruling: `check-held` / `resolve-operator-pending`. |
| `ADOPT_DOCUMENT_IN_FLIGHT` | A document is still in progress: let it finish or resolve it. |
| `ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS` | This ledger already issued a document: adoption is not for this register. |
| `ADOPT_OFFLINE_SESSION_OPEN` | An offline session here is open: `go-online`, let its documents be delivered. |
| `ADOPT_SHIFT_OPEN` | The shift here is not closed: close it. |
| `ADOPT_NEXT_Z_NUMBER_TOO_LOW` | `--next-z-number` is below the register's next Z number: the counter is only raised — give a higher number or none. |
| `ADOPT_SHIFT_OPEN_ON_SERVER` | The tax service has a shift open: close it with a Z report in the program that opened it, then adopt. |
| `ADOPT_OFFLINE_SESSION_ON_SERVER` | The other program's offline session is unfinished: let it deliver its documents and close the session first. |
| `ADOPT_TIP_UNREADABLE` | The latest document could not be read (the step is named: envelope or content): report it; do not trade. |
| `ADOPT_TIP_FOREIGN_REGISTER` | The latest document names another register number (both register / taxpayer pairs are shown): check the key, the tax-service address (test or production) and the register number. |

The checks on the latest document run in this order: readable, an offline session's BEGIN
(`ADOPT_OFFLINE_SESSION_ON_SERVER` — never reported as a foreign register), the register number.

**The taxpayer number is not a refusal.** The latest document's taxpayer number may be the
EDRPOU code, a personal tax number, or the 12-digit VAT number (the other program writes the
VAT number when the taxpayer has one; older versions wrote `0` on shift opens and offline
BEGINs). When it differs from the register's configured number the adoption proceeds; both
numbers are recorded in the CRITICAL row, the command line prints an
`ADMIN_ADOPT_REGISTER NOTE …` line, the page says it in words, and the dry run shows it as a
`note`. Check that it is the same taxpayer.

## 6. The Z number

The register's next Z number is only ever raised, to the highest of: its current value; the
tax service's latest document's Z number + 1 (when that document is a Z report); the
operator's `--next-z-number` (from the last Z report the other program printed). Give the
number when the latest document is not a Z report. It is honoured also when the chain is
already in step or the tax service has no document: then only the Z number is raised (its own
CRITICAL row); without a number nothing is written.

## 7. What is recorded

| Event | Severity | When |
|---|---|---|
| `REGISTER_ADOPTED_FROM_TAX_SERVICE` | CRITICAL | adopted: the address asked, the document's id, kind, numbers and time, the old and new seed, the Z counter before / after / source, the tax service's status, and both taxpayer numbers when they differ |
| `REGISTER_ADOPT_Z_COUNTER_RAISED` | CRITICAL | already in step or genesis, only the Z number raised: before, after, source, the address |
| `REGISTER_ADOPT_REFUSED` | WARNING | a refusal: its code and what was found |
| `REGISTER_ADOPT_NOT_ASKED` | WARNING | a question not answered: which one, the class (`TRANSPORT`, `REFUSED_BY_SERVER`, `UNUSABLE_ANSWER`), the error, the address |
| `REGISTER_ADOPT_ABORTED` | CRITICAL | the write transaction rolled back (the register changed while the tax service was asked, or a database failure): nothing of the adoption was written |
| `REGISTER_ADOPT_NOTHING_TO_DO` | INFO | already in step, nothing changed |
| `REGISTER_CHAIN_START_CONFIRMED` | INFO | once per register: the tax service has no document of it |
| `NODE_STATE_INITIALISED` | INFO | the register state created (first install in one step) |

An adoption that moves the chain also writes an `ADOPTED` row in `chain_seed_transitions`. The
numbers echoed from the other program's document are cut to digits only, at most 20.

## 8. Known limits

- Only a register whose ledger here never issued a document.
- The local document numbering is not changed.
- The other program must have closed its shift and its offline session.
- The seed is taken from the tax service's latest document as it is: if that document was not
  the end of the other program's chain, the first shift open is refused again (`-12`) — rule it
  not accepted and report it.
- If the other program writes to the register again after the adoption, the gateway's next
  document is refused with `-12`. The way out is to adopt again, after the other program's Z
  report (rule the refused document not accepted first, as in section 1). Today this works
  only while the gateway has issued no document of the register: once it has, adoption
  refuses (`ADOPT_LEDGER_HAS_ISSUED_DOCUMENTS`) — do not let two programs write to one
  register.
- The command-line run with the service stopped opens the tax-service channel the way the
  service does; when the address cannot be reached that writes the channel's own
  `SUPERVISOR_DPS_UNREACHABLE_AT_BOOT` row (also in a dry run).
- Free offline codes the other program left are not carried over.
