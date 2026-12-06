-- 041 — CA addresses for certificate lookup: the commercial and bank CAs.
--
-- DATA ONLY, no DDL. `ca_endpoints` (baseline) lists where the gateway asks for a
-- certificate by key identifier (IIT CMP, `/services/cmp/`). It was seeded with the two tax
-- service CAs only, which covered renewal of a tax-service key. Cashiers' keys are issued by
-- banks and commercial providers just as often (PrivatBank, monobank, Diia, Vchasno, …), and a
-- key-only container (Key-6.dat, a PFX with just the key bag) from one of those could not get
-- its certificate: no address to ask.
--
-- Source: the CA list IIT ships with its client libraries (`CAs.json`, as installed with
-- WebCheck 6.0.8; read 2026-12-06) — every civil CA that publishes a CMP address. Left out
-- on purpose: the defence / security / law-enforcement CAs (no cashier holds such a key, and
-- the gateway has no business sending lookups there) and the CAs with no CMP address.
--
-- `INSERT OR IGNORE`: `name` is UNIQUE, so an address an operator already added by hand under
-- the same name is kept as it is. Priorities are above the tax-service rows (10, 20): those
-- are asked first, as before.
INSERT OR IGNORE INTO ca_endpoints (name, cmp_url, issuer_pattern, priority) VALUES
    ('acsk.privatbank.ua',    'http://acsk.privatbank.ua/services/cmp/',    'ПРИВАТБАНК', 30),
    ('ca.monobank.ua',        'http://ca.monobank.ua/services/cmp/',        'monobank',   40),
    ('ca.informjust.ua',      'http://ca.informjust.ua/services/cmp/',      'Дія',        50),
    ('ca.vchasno.ua',         'http://ca.vchasno.ua/services/cmp/',         'Вчасно',     60),
    ('ca.depositsign.com',    'http://ca.depositsign.com/services/cmp/',    'ДЕПОЗИТ',    70),
    ('uakey.com.ua',          'http://uakey.com.ua/services/cmp/',          NULL,        100),
    ('masterkey.ua',          'http://masterkey.ua/services/cmp/',          'MASTERKEY', 110),
    ('csk.ukrsibbank.com',    'http://csk.ukrsibbank.com/services/cmp/',    'УКРСИББАНК', 120),
    ('ca.sensebank.com.ua',   'http://ca.sensebank.com.ua/services/cmp/',   'СЕНС',      130),
    ('ca.credit-agricole.ua', 'http://ca.credit-agricole.ua/services/cmp/', 'АГРІКОЛЬ',  140),
    ('pki.pumb.ua',           'http://pki.pumb.ua/services/cmp/',           'ПУМБ',      150),
    ('ca.pravex.com.ua',      'http://ca.pravex.com.ua/services/cmp/',      'ПРАВЕКС',   160),
    ('ca.tascombank.ua',      'http://ca.tascombank.ua/services/cmp/',      'ТАСКОМБАНК', 170),
    ('ca.bankalliance.ua',    'http://ca.bankalliance.ua/cmp',              'АЛЬЯНС',    180),
    ('qca.ukrgasbank.com',    'http://qca.ukrgasbank.com/cmp',              'УКРГАЗБАНК', 190),
    ('amokey.com.ua',         'http://amokey.com.ua/services/cmp/',         'АМО',       200),
    ('ca.edin.ua',            'http://ca.edin.ua/services/cmp/',            'EDIN',      210),
    ('ca.e-life.com.ua',      'http://cmp.e-life.com.ua/api/PKI/CMP',       'eSign',     220),
    ('csk.uz.gov.ua',         'http://csk.uz.gov.ua/services/cmp/',         'Укрзалізниц', 230),
    ('csk.uss.gov.ua',        'http://csk.uss.gov.ua/services/cmp/',        'УСС',       240),
    ('acsk.oree.com.ua',      'http://acsk.oree.com.ua/services/cmp/',      NULL,        250),
    ('canbu.bank.gov.ua',     'http://canbu.bank.gov.ua/services/cmp/',     'Національного банку', 260);
