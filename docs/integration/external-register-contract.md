# Обмен кассовой программы со шлюзом ПРРО

Для разработчика кассовой программы. Шлюз принимает от неё операции по HTTP, выдаёт чеки через
налоговую службу и отвечает результатом.

Все примеры запросов на этой странице проверяются автоматически: каждый отправляется в шлюз, и
ответ сравнивается с тем, что здесь написано. Номер кассы, кассиры и товары в примерах вымышленные.

Обозначения: все суммы — целые числа в копейках, количества — целые числа в тысячных долях
(1,5 кг = `1500`).

## 1. Что такое шлюз для кассовой программы

Шлюз — служба, обычно на том же компьютере. Адрес: `http://127.0.0.1:<порт>`. Пока касса настроена как
обычно, она отвечает только программам этого компьютера и ничего у них не спрашивает. Если программа
работает на **другом компьютере** или это **страница в браузере**, кассу надо настроить: тогда нужен
ключ доступа или разрешённый адрес страницы — раздел 11.

**Один порт — одна касса.** Порт виден в настройках кассы в шлюзе; первой кассе по умолчанию даётся
`18080`, следующим — следующие. У двух касс два порта, и операции каждой кассы идут на её порт.

**Имя источника** — последняя часть адреса `POST /v1/ingress/<источник>`: имя вашей программы, здесь
`my-pos`. Имя состоит из строчных латинских букв, цифр, `-` и `_`, длина от 1 до 32 знаков. Шлюз
принимает только имена из своего списка: тот, кто устанавливает шлюз, вписывает ваше имя в файл
настроек (`[ingress]`, `sources`). На имя не из списка шлюз отвечает `404 UNKNOWN_SOURCE` и ничего не
записывает. Имя — только метка: на содержание ответа оно не влияет.

## 2. Четыре адреса

**`POST /v1/ingress/<источник>`** — выполнить операцию: открыть смену, продать, вернуть, внести или
выдать наличные, снять X- или Z-отчёт. Тело — JSON (разделы 3–5), не больше 1 МиБ. Программа присылает
его с заголовком `Content-Type: application/json` или вовсе без `Content-Type`: запрос с типом формы,
который раньше принимался, теперь получает `415` (раздел 11, «Для всех программ»). С параметром
`?print=1` ответ дополнительно содержит готовый для печати текст (раздел 6); `&width=40` задаёт
ширину строки.

**`GET /v1/status/<касса>`** — состояние кассы: можно ли продавать, открыта ли смена, нужен ли человек
(раздел 9). Ничего не меняет.

**`GET /v1/print/<касса>`** — повторная печать: готовый для печати текст уже выданного документа.
Ничего не меняет и не выдаёт. Нужен ровно один параметр выбора:

| Параметр | Что печатать |
|---|---|
| `number=` | документ с этим фискальным номером (`fiscal_id` из ответа) |
| `doc=` | документ с этим `document_id` из ответа |
| `lnd=` | документ с этим локальным номером |
| `last=1` | последний чек продажи или возврата |
| `last_z=1` | последний Z-отчёт |
| `x=1` | X-отчёт открытой смены на сейчас |
| `period_from=2026-01-01&period_to=2026-01-31` | отчёт за период |

`width=` — ширина строки, необязателен. Ответ: `{"ok": true, "schema_version": "1.0", "print": {…}}`,
для Z-отчёта ещё `z_report` с его цифрами. Коды отказов — раздел 7.5.

**`GET /v1/request/<касса>?key=<ключ>`** — чем кончился запрос с этим ключом. Ничего не меняет и не
выдаёт. Нужен после потерянного ответа (раздел 8).

В трёх `GET` в адресе стоит номер той кассы, которой принадлежит порт. Чужой номер — `403 FN_FORBIDDEN`.

## 3. Конверт запроса

Тело `POST` — один JSON-объект. Незнакомое или написанное с ошибкой поле не пропускается молча, а
получает отказ `400 MALFORMED_JSON` — на любом уровне вложенности.

| Поле | Тип | Обязательно | Что это |
|---|---|---|---|
| `schema_version` | строка | да | всегда `"1.0"` |
| `fiscal_number` | строка | да | фискальный номер кассы; должен быть номером кассы этого порта |
| `command_type` | строка | да | операция, список ниже |
| `idempotency_key` | строка | да | ключ операции. Свой, неповторимый для каждой операции кассы — правила в разделе 8. Не может быть пустым или из одних пробелов и начинаться с `offline-reissue-` |
| `cashier_id` | строка или `null` | нет | кассир, как он заведён в шлюзе; от 1 до 128 байт. Если поля нет или в нём `null`: у `SHIFT_OPEN` — кассир кассы по умолчанию (основной), у продажи, возврата, внесения и выдачи — тот, кто открыл смену. `Z_REPORT` и `SHIFT_CLOSE` без кассира подписываются ключом основного кассира, `X_REPORT` не подписывается |
| `return_check_number` | строка или `null` | нет | только для `RETURN`: фискальный номер чека, по которому возврат; до 64 знаков, без пробелов. Есть ли такой чек, шлюз не проверяет |
| `department` | строка или `null` | нет | принимается, но ни на что не влияет |
| `payload` | объект | да | содержание операции, раздел 4 |

`command_type`:

| Значение | Операция |
|---|---|
| `SHIFT_OPEN` | открыть смену |
| `SELL` | продажа |
| `RETURN` | возврат |
| `SERVICE_IN` | служебное внесение наличных |
| `SERVICE_OUT` | служебная выдача наличных |
| `CASH_ADVANCE_EPZ` | выдача наличных держателю карты |
| `X_REPORT` | X-отчёт: обороты открытой смены |
| `Z_REPORT` | Z-отчёт: закрывает смену |
| `SHIFT_CLOSE` | закрыть смену; используйте `Z_REPORT` |

`CASH_WITHDRAWAL` и `PERIODIC_REPORT` шлюз знает, но не выполняет: `422 UNSUPPORTED_COMMAND`. Отчёт за
период даёт `GET /v1/print`.

**Кассир и смена.** Продажи, возвраты, внесения и выдачи принимаются только от кассира, открывшего
смену: названный другой кассир — отказ `422 SIGNER_CASHIER_MISMATCH`, неназванный — это он и есть.
Z-отчёт может снять он же или старший кассир кассы.

## 4. Операции

В `payload` всегда есть `totals` с двумя числами: `sale_kopecks` и `return_kopecks`. Остальные поля —
по операции.

### Открытие смены

В `payload` только нули в `totals`.

<!-- request: shift-open -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SHIFT_OPEN",
  "idempotency_key": "till1-000001",
  "cashier_id": "1111111111",
  "payload": {
    "totals": {"sale_kopecks": 0, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: shift-open 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b501",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c601",
  "fiscal_id": "7000000001",
  "fiscal_ts": "2026-12-24 08:00:03",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 0
}
```

### Продажа и возврат: поля

| Поле `payload` | Тип | Обязательно | Что это |
|---|---|---|---|
| `goods` | список | да, не пустой | строки товаров, ниже |
| `payments` | список | присылайте всегда | оплаты, ниже |
| `totals.sale_kopecks` | число ≥ 0 | да | сумма продажи: ровно сумма строк после скидок, до округления. При возврате `0` |
| `totals.return_kopecks` | число ≥ 0 | да | то же для возврата. При продаже `0` |
| `discount` | объект | нет | скидка или наценка на весь чек; шлюз раскладывает её по строкам |
| `cash_rounding_kopecks` | целое число | нет | округление наличных, раздел 5 |
| `direction` | `"SALE"` / `"RETURN"` | нет | ни на что не влияет: продажу от возврата отличает `command_type` |
| `dual_tax_mode` | объект | нет | нужен, только если у строки две налоговые группы: `{"tax_group_1": …, "tax_group_2": …}` |
| `raw_frames` | список | нет | не поддерживается: не присылайте |

**Строка товара** (`goods[]`):

| Поле | Тип | Обязательно | Что это |
|---|---|---|---|
| `name` | строка | да | название в чеке. Табуляция и перевод строки внутри названия становятся пробелом, чек выдаётся. Другой управляющий символ или знак не из windows-1251 — `422 DOCUMENT_TEXT_INVALID`, чек не выдан |
| `article_code` | число или строка | да | код товара, правила ниже |
| `quantity_milli` | целое > 0 | да | количество в тысячных: 1 шт. = `1000`, 0,357 кг = `357` |
| `price_kopecks` | целое > 0 | да | цена за единицу |
| `tax_group_1` | число | да | номер налоговой группы кассы, ниже |
| `tax_group_2` | число | да | вторая группа; если её нет — `0` |
| `discount` | объект | нет | скидка или наценка на строку: `{"direction": "DISCOUNT" или "MARKUP", "name": "…", "amount_kopecks": 50}`. Сумма всегда положительная; `name` обязательно, но в чек не попадает |
| `barcode` | строка | нет | штрихкод |
| `uktzed` | строка | нет | код УКТ ЗЕД; для подакцизного товара обязателен |
| `excise_stamps` | список строк | нет | акцизные марки |

Сумма строки = цена × количество / 1000, до копейки по обычному правилу (половина — вверх), затем
минус скидка или плюс наценка. Если ваша программа считает строку иначе, пришлите разницу скидкой или
наценкой строки: `totals` должен сойтись до копейки.

**`article_code`** — число или строка. `303` и `"303"` — один и тот же код. `"007"` и `7` — разные:
строка идёт в чек как есть. Строка — до 64 знаков, не пустая, не из одних пробелов, без управляющих
символов, только знаки windows-1251; иначе `422 ARTICLE_CODE_INVALID`. Без кода —
`422 MISSING_ITEM_CODE`.

**Налоговые группы** — это номера строк таблицы налоговых групп кассы. Стандартная таблица:

| № | Буква | Налог |
|---|---|---|
| 1 | А | НДС 20 % |
| 2 | Б | без НДС |
| 3 | В | НДС 7 % |
| 4, 5, 6 | ГА, ГБ, ДА | с акцизом |
| 7 | ДБ | запрещена: `422 TAX_GROUP_NOT_ALLOWED` |
| 8, 9 | Е, Ж | другие группы |
| 10 | З | НДС 0 % |
| 11 | К | НДС 14 % |

У кассы может быть своя таблица: спросите номера у того, кто её настраивал. Номер, которого в таблице
нет, ведёт к отказу `500 SIGN_INTERNAL`.

**Подакцизные товары.** Продажа строки с акцизной группой разрешается настройкой кассы (лицензия); без
неё — `422 EXCISE_SALE_NOT_ALLOWED`. Такой строке нужен `uktzed`. Марка — ровно 4 заглавные
латинские буквы и 6 цифр (`ABCD123456`), одна марка — один раз в чеке. Обычному магазину эти поля не
нужны.

**Оплата** (`payments[]`):

| Поле | Тип | Обязательно | Что это |
|---|---|---|---|
| `type` | строка | да | `CASH` — форма 1, наличные; `CASHLESS_1` — форма 2, карта; `CASHLESS_2` — форма 3; `CASHLESS_3` — форма 4; `FORM` — любая форма оплаты кассы по номеру |
| `amount_kopecks` | целое > 0, до `9999999999` | да | сумма. Для наличных в продаже — сколько дал покупатель |
| `form_index` | число | для `FORM` | номер формы оплаты кассы |
| `acquirer_slip` | объект | нет | данные банковского терминала; только для безналичной оплаты |

Правила оплат:

- Продажа: сумма оплат не меньше суммы к оплате. Превышение — сдача; её считает шлюз и отдаёт в
  `change_kopecks`. Сдача даётся только из наличных, из самой большой наличной оплаты.
- Возврат: сумма оплат ровно равна сумме к возврату.
- Наличными по одной продаже — не больше 49 999,99 грн (без сдачи).
- Наличный возврат и выдача — не больше, чем есть в кассе по учёту шлюза.
- Продажа с пустым списком `payments` принимается, но её деньги не попадут ни в наличные, ни в
  карты. Всегда присылайте оплаты.

`acquirer_slip`, если прислан, содержит все поля: `payment_form_index` (номер формы этой оплаты),
`merchant_id`, `terminal_id`, `operation_type`, `pan` (замаскированный номер карты), `approval_code`,
`payment_system`, `transaction_code` — строки, пустая строка = нет данных; `fee_kopecks` — число;
`cashier_signature_placeholder`, `cardholder_signature_placeholder` — `true`/`false`, в чек не идут.

### Продажа за наличные

Две строки, вторая со скидкой; покупатель дал 100,00, сдача 37,50.

<!-- request: sale-cash -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000003",
  "cashier_id": "1111111111",
  "payload": {
    "direction": "SALE",
    "goods": [
      {
        "name": "Яблука",
        "article_code": 303,
        "quantity_milli": 1500,
        "price_kopecks": 4000,
        "tax_group_1": 1,
        "tax_group_2": 0
      },
      {
        "name": "Пакет",
        "article_code": "PKT-1",
        "barcode": "4820000000017",
        "quantity_milli": 1000,
        "price_kopecks": 300,
        "tax_group_1": 1,
        "tax_group_2": 0,
        "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 50}
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 10000}
    ],
    "totals": {"sale_kopecks": 6250, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: sale-cash 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b503",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c603",
  "fiscal_id": "7000000003",
  "fiscal_ts": "2026-12-24 08:05:10",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 6250,
  "return_total_kopecks": 0,
  "change_kopecks": 3750
}
```

### Продажа по карте

<!-- request: sale-card -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000004",
  "cashier_id": "1111111111",
  "payload": {
    "direction": "SALE",
    "goods": [
      {
        "name": "Кава мелена",
        "article_code": 410,
        "quantity_milli": 1000,
        "price_kopecks": 8500,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {
        "type": "CASHLESS_1",
        "amount_kopecks": 8500,
        "acquirer_slip": {
          "payment_form_index": 2,
          "merchant_id": "S0000001",
          "terminal_id": "T0000001",
          "operation_type": "Оплата",
          "pan": "XXXXXXXXXXXX1111",
          "approval_code": "123456",
          "payment_system": "VISA",
          "transaction_code": "000000000001",
          "fee_kopecks": 0,
          "cashier_signature_placeholder": false,
          "cardholder_signature_placeholder": false
        }
      }
    ],
    "totals": {"sale_kopecks": 8500, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: sale-card 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b504",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c604",
  "fiscal_id": "7000000004",
  "fiscal_ts": "2026-12-24 08:07:41",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 8500,
  "return_total_kopecks": 0
}
```

### Продажа: наличные и карта

<!-- request: sale-mixed -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000005",
  "cashier_id": "1111111111",
  "payload": {
    "direction": "SALE",
    "goods": [
      {
        "name": "Чай",
        "article_code": "TEA-02",
        "quantity_milli": 2000,
        "price_kopecks": 6250,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 5000},
      {"type": "CASHLESS_1", "amount_kopecks": 7500}
    ],
    "totals": {"sale_kopecks": 12500, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: sale-mixed 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b505",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c605",
  "fiscal_id": "7000000005",
  "fiscal_ts": "2026-12-24 08:11:27",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 12500,
  "return_total_kopecks": 0
}
```

### Возврат

`return_check_number` — номер чека продажи (`fiscal_id` из её ответа).

<!-- request: return -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "RETURN",
  "idempotency_key": "till1-000006",
  "cashier_id": "1111111111",
  "return_check_number": "7000000003",
  "payload": {
    "direction": "RETURN",
    "goods": [
      {
        "name": "Яблука",
        "article_code": 303,
        "quantity_milli": 500,
        "price_kopecks": 4000,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 2000}
    ],
    "totals": {"sale_kopecks": 0, "return_kopecks": 2000}
  }
}
```

Ответ, HTTP 200:

<!-- answer: return 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b506",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c606",
  "fiscal_id": "7000000006",
  "fiscal_ts": "2026-12-24 08:20:55",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 2000
}
```

### Служебное внесение и выдача наличных

Сумма внесения — в `totals.sale_kopecks`, сумма выдачи — в `totals.return_kopecks`. Смена должна быть
открыта. Нулевую сумму шлюз не отвергает — проверяйте её сами. Обе суммы ответа — нули.

<!-- request: service-in -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SERVICE_IN",
  "idempotency_key": "till1-000002",
  "cashier_id": "1111111111",
  "payload": {
    "totals": {"sale_kopecks": 50000, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: service-in 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b502",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c602",
  "fiscal_id": "7000000002",
  "fiscal_ts": "2026-12-24 08:01:12",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 0
}
```

<!-- request: service-out -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SERVICE_OUT",
  "idempotency_key": "till1-000007",
  "cashier_id": "1111111111",
  "payload": {
    "totals": {"sale_kopecks": 0, "return_kopecks": 20000}
  }
}
```

Ответ, HTTP 200:

<!-- answer: service-out 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b507",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c607",
  "fiscal_id": "7000000007",
  "fiscal_ts": "2026-12-24 08:30:00",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 0
}
```

**Выдача наличных держателю карты** (`CASH_ADVANCE_EPZ`): в `payments` ровно одна безналичная оплата с
суммой выдачи и заполненным `acquirer_slip` (`payment_form_index` не меньше 2); `goods` не нужен.
Форма оплаты проверяется как у продажи: она должна быть включена и быть безналичной.

### X-отчёт

Показывает обороты открытой смены. Чек не выдаёт, ничего не записывает, ключ не занимает. Номер кассы
и версию из тела не проверяет: отвечает касса этого порта.

<!-- request: x-report -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "X_REPORT",
  "idempotency_key": "till1-000012",
  "cashier_id": "1111111111",
  "payload": {
    "totals": {"sale_kopecks": 0, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200 (после всех операций этой страницы, включая раздел 5):

<!-- answer: x-report 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b50c",
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "turnover": {
    "payments": [
      {
        "name": "Готівка",
        "type_code": "0",
        "sum_in_kop": 45200,
        "sum_out_kop": 3000,
        "smip": 19,
        "smom": 13
      },
      {
        "name": "Картка",
        "type_code": "1",
        "sum_in_kop": 21000,
        "sum_out_kop": 0
      }
    ],
    "service_sums": [
      { "name": "SERVICE_IN", "sum_in_kop": 50000, "sum_out_kop": 0 },
      { "name": "SERVICE_OUT", "sum_in_kop": 0, "sum_out_kop": 20000 }
    ],
    "sell_count": 6,
    "return_count": 2,
    "tax_summaries": [
      {
        "tx": 1,
        "txpr": "20.00",
        "dtpr": "0.00",
        "smi": 66181,
        "smo": 3013,
        "txi": 11030,
        "txo": 502,
        "txal": 0,
        "txty": 0,
        "tx_short_form": false
      }
    ]
  },
  "cash_on_hand_kop": 72200
}
```

### Z-отчёт

Закрывает смену. Кассир — тот, кто открыл смену, или старший кассир.

<!-- request: z-report -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "Z_REPORT",
  "idempotency_key": "till1-000013",
  "cashier_id": "1111111111",
  "payload": {
    "totals": {"sale_kopecks": 0, "return_kopecks": 0}
  }
}
```

Ответ, HTTP 200:

<!-- answer: z-report 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b50d",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c60d",
  "fiscal_id": "7000000012",
  "fiscal_ts": "2026-12-24 20:00:09",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 0
}
```

Цифры отчёта в этом ответе не приходят. Их даёт тот же запрос с `?print=1` (текст для печати и поле
`report_xml`) или `GET /v1/print/<касса>?last_z=1` (поле `z_report`).

## 5. Округление наличных

**Округляет кассовая программа.** Шлюз проверяет арифметику присланного округления, но правило не
выбирает и сам не округляет: округление не по таблице Национального банка он тоже примет.

`cash_rounding_kopecks` — насколько изменилась сумма к оплате: плюс — округлили вверх, минус — вниз.
Нет поля и `0` — одно и то же: округления нет. `totals` остаётся суммой товаров **до** округления.

Что проверяет шлюз:

- не больше 50 копеек в любую сторону — иначе `CASH_ROUNDING_TOO_LARGE`;
- в чеке есть наличная оплата — иначе `CASH_ROUNDING_WITHOUT_CASH`;
- округляется **наличная часть**: сумма товаров минус все остальные оплаты. После округления она больше
  нуля (`CASH_ROUNDING_TOTAL_NOT_POSITIVE`) и кратна 10 копейкам (`CASH_ROUNDING_NOT_TEN_KOPECKS`);
- наличная оплата одна. Если их две, округляется доля самой большой.

Безналичная оплата не округляется никогда: чек только по карте оплачивается до копейки.

В ответе у округлённого чека есть `cash_rounding_kopecks` (то, что вы прислали) и `to_pay_kopecks` —
сколько покупатель заплатил по всему чеку, наличными и картой вместе; при возврате — сколько ему
вернули. `sale_total_kopecks` и `return_total_kopecks` остаются суммой товаров. Сдача считается от
`to_pay_kopecks`.

### До 10 копеек

Товаров на 50,57; к оплате 50,60.

<!-- request: rounding-to-10 -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000008",
  "cashier_id": "1111111111",
  "payload": {
    "goods": [
      {
        "name": "Сир",
        "article_code": 510,
        "quantity_milli": 1000,
        "price_kopecks": 5057,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 5060}
    ],
    "totals": {"sale_kopecks": 5057, "return_kopecks": 0},
    "cash_rounding_kopecks": 3
  }
}
```

<!-- answer: rounding-to-10 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b508",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c608",
  "fiscal_id": "7000000008",
  "fiscal_ts": "2026-12-24 08:41:00",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 5057,
  "return_total_kopecks": 0,
  "cash_rounding_kopecks": 3,
  "to_pay_kopecks": 5060
}
```

### До 50 копеек, по таблице Национального банка

Таблица смотрит на копейки наличной суммы: 1–24 → 00, 25–49 → 50, 51–74 → 50, 75–99 → следующая
гривня. Товаров на 238,37; к оплате 238,50; покупатель дал 240,00; сдача 1,50.

<!-- request: rounding-to-50 -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000009",
  "cashier_id": "1111111111",
  "payload": {
    "goods": [
      {
        "name": "Олія",
        "article_code": 511,
        "quantity_milli": 1000,
        "price_kopecks": 23837,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 24000}
    ],
    "totals": {"sale_kopecks": 23837, "return_kopecks": 0},
    "cash_rounding_kopecks": 13
  }
}
```

<!-- answer: rounding-to-50 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b509",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c609",
  "fiscal_id": "7000000009",
  "fiscal_ts": "2026-12-24 08:44:18",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 23837,
  "return_total_kopecks": 0,
  "change_kopecks": 150,
  "cash_rounding_kopecks": 13,
  "to_pay_kopecks": 23850
}
```

### Наличные и карта

Товаров на 100,37; картой 50,00; наличная часть 50,37 округляется до 50,40; всего по чеку 100,40.

<!-- request: rounding-cash-and-card -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "SELL",
  "idempotency_key": "till1-000010",
  "cashier_id": "1111111111",
  "payload": {
    "goods": [
      {
        "name": "Мед",
        "article_code": 512,
        "quantity_milli": 1000,
        "price_kopecks": 10037,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASHLESS_1", "amount_kopecks": 5000},
      {"type": "CASH", "amount_kopecks": 5040}
    ],
    "totals": {"sale_kopecks": 10037, "return_kopecks": 0},
    "cash_rounding_kopecks": 3
  }
}
```

<!-- answer: rounding-cash-and-card 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b50a",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c60a",
  "fiscal_id": "7000000010",
  "fiscal_ts": "2026-12-24 08:47:02",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 10037,
  "return_total_kopecks": 0,
  "cash_rounding_kopecks": 3,
  "to_pay_kopecks": 10040
}
```

### Возврат

Товара на 10,13; покупателю вернули 10,00.

<!-- request: rounding-return -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "command_type": "RETURN",
  "idempotency_key": "till1-000011",
  "cashier_id": "1111111111",
  "payload": {
    "direction": "RETURN",
    "goods": [
      {
        "name": "Сірники",
        "article_code": 513,
        "quantity_milli": 1000,
        "price_kopecks": 1013,
        "tax_group_1": 1,
        "tax_group_2": 0
      }
    ],
    "payments": [
      {"type": "CASH", "amount_kopecks": 1000}
    ],
    "totals": {"sale_kopecks": 0, "return_kopecks": 1013},
    "cash_rounding_kopecks": -13
  }
}
```

<!-- answer: rounding-return 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b50b",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c60b",
  "fiscal_id": "7000000011",
  "fiscal_ts": "2026-12-24 08:52:33",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 1013,
  "cash_rounding_kopecks": -13,
  "to_pay_kopecks": 1000
}
```

## 6. Ответ

### Что значит HTTP-статус

| HTTP | Что это для кассовой программы |
|---|---|
| 200 | **Выдано.** Чек есть, даже если он выдан без связи с налоговой (`issued_offline: true`) |
| 202 | **Ещё не решено.** Это не отказ и не чек. `IN_PROGRESS` — операция выполняется: спросите через несколько секунд с тем же ключом. `AWAITS_OPERATOR_RULING` — судьбу чека решает человек |
| 400, 403, 404, 413, 422 | **Отказ, чек не выдан.** Причина — в `error_code` |
| 401, 408, 415 | **Запрос не принят**, шлюз его не выполнял. Чем кончился прежний запрос с этим ключом, такой ответ не говорит (раздел 8) |
| 409 | На `POST`: под этим ключом уже есть **другой** запрос (раздел 8). На `GET /v1/print`: документ не выдан, печатать нечего |
| 503 | **Этим ответом чек не выдан**, причина временная. Повторите тот же запрос с тем же ключом |
| 500, ответа нет | **Неизвестно.** Не считайте ни чеком, ни отказом: спросите или повторите с тем же ключом |

Когда повторять с тем же ключом, когда брать новый и когда звать человека — раздел 8. Для незнакомого
`error_code` действует правило его HTTP-статуса: новые коды могут появиться.

### Поля успешного ответа

| Поле | Тип | Что это |
|---|---|---|
| `ok` | `true` | операция выполнена |
| `request_id` | строка | номер запроса в шлюзе, 32 шестнадцатеричных знака; для обращений в поддержку |
| `schema_version` | строка | `"1.0"` |
| `document_id` | строка | внутренний номер документа, 32 шестнадцатеричных знака |
| `fiscal_id` | строка или `null` | фискальный номер чека: от налоговой, а у выданного без связи — офлайн-номер. Он же напечатан в чеке. `null` — не ошибка: чек выдан |
| `fiscal_ts` | строка или `null` | время чека `ГГГГ-ММ-ДД ЧЧ:ММ:СС`, **UTC** |
| `issued_offline` | `true` / `false` | чек выдан без связи с налоговой. Это обычный действительный чек; номер и время потом не меняются |
| `document_state` | строка | `ACK` — налоговая приняла; `OFFLINE_LOCAL_ACK` — выдан без связи, будет передан позже. При повторе может стать `ACK` |
| `sale_total_kopecks` | число | сумма товаров продажи; у остальных операций `0` |
| `return_total_kopecks` | число | сумма товаров возврата; у остальных операций `0` |
| `change_kopecks` | число | сдача; поля нет, если сдачи нет |
| `cash_rounding_kopecks` | целое число | округление; поля нет, если его нет |
| `to_pay_kopecks` | число | оплачено с учётом округления; поля нет, если округления нет |
| `report_xml` | строка | только у Z-отчёта с `?print=1`: отчёт в XML |

Незнакомые поля ответа пропускайте: они могут добавиться.

### Ответ X-отчёта

`cash_on_hand_kop` — наличных в кассе по учёту шлюза. `turnover`:

| Поле | Что это |
|---|---|
| `payments` | по формам оплаты: `name`, `type_code` (`"0"` — наличные, `"1"` — безналичные), `sum_in_kop` — продажи, `sum_out_kop` — возвраты. Округление наличных, поля есть только когда не ноль: `smip` / `smim` — продажи вверх / вниз, `smop` / `smom` — возвраты вверх / вниз |
| `service_sums` | служебные внесения (`SERVICE_IN`, `sum_in_kop`) и выдачи (`SERVICE_OUT`, `sum_out_kop`). **Поля нет**, пока в смене не было ни внесения, ни выдачи |
| `sell_count`, `return_count` | число чеков продажи и возврата |
| `tax_summaries` | по налоговым группам: `tx` — номер группы, `txpr` — ставка НДС, `dtpr` — ставка акциза, `smi` / `smo` — оборот продаж / возвратов, `txi` / `txo` — налог в них. `txal`, `txty`, `tx_short_form` — служебные, пропускайте. **Поля нет**, пока в смене нет оборота ни по одной группе |
| `epz` | выдача наличных держателю карты: `epc` — число операций, `epsm` — сумма в копейках; `epcs` — служебное. **Поля нет**, пока таких операций в смене не было |

`payments`, `sell_count` и `return_count` есть всегда. Поле, которого нет, читайте как пустой список
или ноль: это не ошибка.

### Ответ об отказе

Поля примера есть всегда. Остальные добавляются только у своих кодов: `other_fiscal_number` — у
`CASHIER_SHIFT_OPEN_ELSEWHERE`; `document_id` и, если налоговая дала номер, `server_fiscal_no` — у
`AWAITS_OPERATOR_RULING` и у `Z_QUIESCENCE_PENDING`, когда Z-отчёт ждёт документ, судьбу которого решает
человек; `key` — у `REQUEST_NOT_FOUND`.

<!-- answer: refusal-empty-goods 422 -->
```json
{
  "ok": false,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b5ff",
  "schema_version": "1.0",
  "error_code": "EMPTY_GOODS",
  "error_message": "SELL/RETURN with empty goods — a fiscal receipt must carry at least one item",
  "config_drift": false
}
```

Решайте по `error_code`. `error_message` — пояснение для журнала; его текст может измениться.

### Текст для печати: `?print=1`

`POST /v1/ingress/my-pos?print=1&width=40` добавляет к успешному ответу поле `print`. Ширина — от 18 до
160 знаков; лента 58 мм — 29 знаков, 80 мм — 40. Без `width` берётся настройка кассы. На саму операцию
эти параметры не влияют: повторный запрос может прислать другие.

| Поле `print` | Что это |
|---|---|
| `schema` | `1` |
| `kind` | `SALE`, `RETURN`, `SERVICE_IN`, `SERVICE_OUT`, `CASH_ADVANCE`, `SHIFT_OPEN`, `X_REPORT`, `Z_REPORT`; у `GET /v1/print` ещё `PERIOD_REPORT` |
| `width_chars` | знаков в строке |
| `lines` | готовые строки, каждая ровно `width_chars` знаков: печатайте подряд моноширинным шрифтом |
| `qr_after_line` | после скольких строк печатать QR-код; `null` — кода нет |
| `check_link` | содержимое QR-кода; `null` — кода нет |
| `items` | то же по частям, если вы печатаете сами: список объектов с полем `t` — `text` (`left`, `right`, `align`, `bold`, `wide`), `separator`, `qr` (`content`), `feed` (`lines`), `cut` |
| `fiscal_id`, `issued_offline` | как в ответе |
| `issued_at` | время в чеке, **киевское**, без пояса: `2026-12-24T10:01:12` |
| `doc_hash` | контрольная сумма документа или `null` |

Если текст не построен, чек всё равно выдан: приходит `"print": null` и `print_error` с причиной.
Напечатайте чек позже через `GET /v1/print`. Неверная ширина — `"print_error": "bad_width"`.

Пример — внесение наличных из раздела 4 с `?print=1&width=40` (поле `items` здесь опущено):

<!-- answer: service-in?print=1&width=40 200 -->
```json
{
  "ok": true,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b502",
  "schema_version": "1.0",
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c602",
  "fiscal_id": "7000000002",
  "fiscal_ts": "2026-12-24 08:01:12",
  "issued_offline": false,
  "document_state": "ACK",
  "sale_total_kopecks": 0,
  "return_total_kopecks": 0,
  "print": {
    "schema": 1,
    "kind": "SERVICE_IN",
    "width_chars": 40,
    "lines": [
      "              ІД 12345678               ",
      "----------------------------------------",
      "СЛУЖБОВЕ ВНЕСЕННЯ                 500.00",
      "                              7000000002",
      "24.12.2026                      10-01-12",
      "                                  онлайн",
      "ФН ПРРО                       4000000055",
      "       С Л У Ж Б О В И Й   Ч Е К        ",
      "              ТЕСТОВИЙ ЧЕК              ",
      "               prro_gate                "
    ],
    "qr_after_line": null,
    "check_link": null,
    "fiscal_id": "7000000002",
    "issued_offline": false,
    "issued_at": "2026-12-24T10:01:12",
    "doc_hash": "f9a50fcdc1523d9a3fb9f1243aabaa129c1eaf370ce7c1d8f6255c2b1818996e"
  }
}
```

## 7. Коды отказов

Что делать с ключом операции, видно по HTTP-статусу; подробно — раздел 8:

- **`422` — новый ключ.** Чек не выдан. Устраните причину и пришлите операцию с новым ключом;
- **`503` — тот же ключ.** Чек не выдан, причина временная. Повторите тот же запрос, когда она уйдёт;
- **`500` — сначала узнать.** Повторите тот же запрос с тем же ключом или спросите `GET /v1/request`.

### 7.1. Ответы о самом запросе и о повторе

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `IN_PROGRESS` | 202 | операция ещё выполняется | спросить через несколько секунд с тем же ключом |
| `AWAITS_OPERATOR_RULING` | 202 | документ ждёт решения человека: налоговая могла его принять. Текст для кассира — в `error_message`, документ — в `document_id` | не пробивать заново: новый ключ запрещён. Показать текст кассиру, звать администратора; после решения спросить с тем же ключом |
| `IDEMPOTENCY_CONFLICT` | 409 | под этим ключом записан запрос с другим содержанием; этот не выполнен | ошибка программы: у новой операции свой ключ. Прежний запрос остаётся в силе |
| `INBOX_REJECTED` | 422 | запрос с этим ключом закончился отказом, чек по нему не выдан; причину назвал первый ответ | устранить причину, новый ключ |
| `FISCAL_REJECTED` | 422 | налоговая отвергла документ, её код и текст — в `error_message`; в ответе на повтор — ещё и документ, о котором человек решил «не принят» | разобраться с причиной, новый ключ |
| `CALLER_KEY_REQUIRED` | 401 | касса требует ключ доступа, а в запросе его нет | прислать заголовок `Authorization: Bearer <ключ доступа>`, раздел 11 |
| `CALLER_KEY_INVALID` | 401 | это не действующий ключ доступа этой кассы: чужой, отозванный или с ошибкой | проверить ключ; взять новый в шлюзе |
| `ORIGIN_NOT_ALLOWED` | 403 | запрос прислала страница в браузере, а её адреса нет в списке кассы | внести адрес страницы в список, раздел 11 |
| `HOST_NOT_ALLOWED` | 403 | в заголовке `Host` не этот компьютер | обращаться по адресу `127.0.0.1` или `localhost` |
| `CONTENT_TYPE_NOT_ALLOWED` | 415 | у `POST` тип `text/plain`, `application/x-www-form-urlencoded` или `multipart/form-data`: так запрос может прислать форма с любой страницы | прислать `Content-Type: application/json` |
| `REQUEST_BODY_TIMEOUT` | 408 | тело запроса не пришло целиком за минуту | повторить тот же запрос с тем же ключом операции |
| `HTTPS_REQUIRED` | 400 | касса отвечает по HTTPS, а запрос прислан по `http://`; касса его не читала | в адресе кассы написать `https://` и повторить тот же запрос с тем же ключом операции; сертификат — раздел 11 |

### 7.2. Запрос не принят: ключ свободен

Исправьте запрос. Ничего не записано, поэтому здесь годится и прежний ключ, и новый.

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `BAD_REQUEST_KEY` | 400 | ключ пустой или из одних пробелов. У `GET /v1/request` ещё: `key` нет, он прислан дважды или неверно закодирован | прислать ключ этой операции |
| `UNKNOWN_SOURCE` | 404 | имени источника нет в списке шлюза | вписать имя в настройки шлюза |
| `FN_NOT_PROVISIONED` | 503 | касса этого порта не заведена в шлюзе | завести кассу и кассира; повторить с тем же ключом |
| `GATEWAY_STARTING` | 503 | шлюз запускается | повторить тот же запрос через число секунд из заголовка `Retry-After` |
| `GATEWAY_UPDATING` | 503 | шлюз обновляется | то же |
| `MALFORMED_JSON` | 400 | не JSON, нет обязательного поля, лишнее поле или неверный тип | исправить программу |
| `SCHEMA_VERSION_MISMATCH` | 422 | `schema_version` не `"1.0"` | исправить программу |
| `FN_MISMATCH` | 422 | номер кассы не тот, что у этого порта | проверить порт и номер |
| `INVALID_CASHIER_ID` | 400 | `cashier_id` пустой или длиннее 128 байт | исправить |
| `IDEMPOTENCY_KEY_RESERVED` | 422 | ключ начинается с `offline-reissue-` | выбрать другой ключ |
| `UNSUPPORTED_COMMAND` | 422 | команда не выполняется шлюзом | см. список в разделе 3 |
| `RAW_FRAMES_UNSUPPORTED` | 422 | прислан `raw_frames` | убрать поле |
| `RECEIPT_DISCOUNT_NOT_SUPPORTED` | 422 | скидка на чек не в продаже и не в возврате | убрать поле |
| `CASH_ROUNDING_NOT_SUPPORTED` | 422 | округление не в продаже и не в возврате | убрать поле |
| `RETURN_CHECK_NUMBER_NOT_SUPPORTED` | 422 | `return_check_number` не в возврате | убрать поле |
| `RETURN_CHECK_NUMBER_INVALID` | 422 | номер чека пустой, длиннее 64 знаков или с пробелом | исправить номер |
| `EMPTY_GOODS` | 422 | нет ни одной строки товара | исправить |
| `TAX_GROUP_NOT_ALLOWED` | 422 | запрещённая налоговая группа (ДБ) | исправить группу товара |
| `EXCISE_SALE_NOT_ALLOWED` | 422 | касса не настроена на продажу подакцизного | убрать товар или разрешить продажу в настройках кассы |
| `EXCISE_UKTZED_REQUIRED` | 422 | у подакцизного товара нет `uktzed` | заполнить код |
| `EXCISE_STAMP_INVALID` | 422 | марка не вида `ABCD123456` | считать марку заново |
| `EXCISE_STAMP_REPEATED` | 422 | марка в чеке дважды | убрать повтор |
| `EXCISE_STAMP_COUNT_MISMATCH` | 422 | касса настроена на продажу целыми единицами, а марок не столько, сколько единиц | считать недостающие марки |
| `MISSING_ITEM_CODE` | 422 | у товара нет `article_code` | заполнить код |
| `ARTICLE_CODE_INVALID` | 422 | код товара пустой, длиннее 64 знаков или с недопустимым знаком | исправить код |
| `DOCUMENT_TEXT_INVALID` | 422 | в тексте чека (название, штрихкод, УКТ ЗЕД, реквизиты терминала, название формы оплаты) управляющий символ или знак не из windows-1251; поле названо в `error_message`. Табуляция и перевод строки в названии товара или формы оплаты, в `operation_type` и `payment_system` — не отказ: они становятся пробелом; в штрихкоде, УКТ ЗЕД и остальных реквизитах терминала — отказ | убрать знак, новый ключ |
| `ZERO_QUANTITY_LINE` | 422 | количество 0 | убрать строку |
| `ZERO_PRICE_LINE` | 422 | сумма строки 0 | товар с нулевой суммой не продаётся: убрать строку |
| `SECONDARY_TAX_REQUIRES_DUAL_MODE` | 422 | есть `tax_group_2`, но нет `dual_tax_mode` | поставить `tax_group_2: 0` или прислать `dual_tax_mode` |
| `VALUE_OVERFLOW` | 422 | слишком большое число (оплата больше 99 999 999,99 грн, переполнение суммы) | исправить |
| `RECEIPT_DISCOUNT_REFUSED` | 422 | скидка на чек не меньше его суммы, или у строки скидка больше суммы | исправить скидку |
| `DECLARED_TOTAL_MISMATCH` | 422 | `totals` не равен сумме строк после скидок | проверить расчёт строк, раздел 4 |
| `PAYMENT_FORM_INDEX_INVALID` | 422 | у `FORM` нет `form_index`, он `0` или противоречит `type` | исправить |
| `MISSING_PAYMENT_METHOD` | 422 | такой формы оплаты у кассы нет | исправить номер или завести форму в шлюзе |
| `INACTIVE_PAYMENT_METHOD` | 422 | форма оплаты выключена | включить её в шлюзе или выбрать другую |
| `PAYMENT_SLOT_KIND_MISMATCH` | 422 | `CASH` или `CASHLESS_…` указывает на форму другого вида | проверить формы оплаты кассы |
| `ACQUIRER_SLIP_ON_CASH` | 422 | данные терминала у наличной оплаты | убрать `acquirer_slip` |
| `ACQUIRER_SLIP_FORM_MISMATCH` | 422 | `payment_form_index` не равен номеру формы этой оплаты | исправить |
| `ZERO_PAYMENT_AMOUNT` | 422 | оплата на 0 | убрать оплату |
| `UNDERPAYMENT_REFUSED` | 422 | оплат меньше суммы к оплате | исправить оплаты |
| `CHANGE_EXCEEDS_CASH` | 422 | сдача больше наличной оплаты, или наличных нет вовсе | сумма по карте не должна превышать чек |
| `RETURN_PAYMENTS_MISMATCH` | 422 | при возврате оплаты не равны сумме к возврату | исправить |
| `CASH_CAP_EXCEEDED` | 422 | наличными больше 49 999,99 грн | часть суммы принять безналично |
| `CASH_INSUFFICIENT` | 422 | в кассе меньше наличных, чем надо выдать. Без открытой смены наличный возврат и выдача получают этот же код | внести наличные; проверить, открыта ли смена |
| `CASH_ROUNDING_TOO_LARGE` | 422 | округление больше 50 копеек | исправить расчёт, раздел 5 |
| `CASH_ROUNDING_WITHOUT_CASH` | 422 | округление без наличной оплаты | убрать округление |
| `CASH_ROUNDING_TOTAL_NOT_POSITIVE` | 422 | наличная часть после округления не больше нуля | исправить расчёт |
| `CASH_ROUNDING_NOT_TEN_KOPECKS` | 422 | наличная часть после округления не кратна 10 копейкам | исправить расчёт |
| `EPZ_MALFORMED_CARD_LEG` | 422 | в `CASH_ADVANCE_EPZ` не одна оплата с `acquirer_slip` | исправить |
| `EPZ_PAYMENT_ID_TOO_LOW` | 422 | `payment_form_index` меньше 2 | исправить |

Тело больше 1 МиБ получает `413` с текстом, а не JSON.

### 7.3. Касса, смена и кассир

**Отказ записан — новый ключ.** Чек не выдан; прежний ключ занят отказом навсегда.

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `SHIFT_OPEN_MISSING_CASHIER` | 422 | открытие смены без `cashier_id` на кассе, у которой нет кассира по умолчанию | завести кассира в шлюзе, новый ключ |
| `SHIFT_CLOSE_BY_OTHER_CASHIER` | 422 | Z-отчёт снимает не открывший смену и не старший кассир | снять от имени открывшего или старшего, новый ключ |
| `REGISTER_DEREGISTERED` | 422 | касса снята с учёта в налоговой, навсегда: ни один документ на ней больше не будет выдан | не повторять — ни прежний, ни новый ключ не поможет. Звать человека: нужна новая касса с новым номером |
| `NO_OPEN_SHIFT` | 422 | смена не открыта | открыть смену, затем новый ключ. У `X_REPORT` ключа нет — просто повторить |
| `SHIFT_ALREADY_OPEN` | 422 | смена уже открыта | работать дальше; при желании проверить `GET /v1/status` |
| `SHIFT_CLOSING_IN_FLIGHT` | 422 | прежняя смена ещё закрывается: Z-отчёт передан при связи и ждёт ответа налоговой, либо его судьбу решает человек, либо связь есть, а документы без связи ещё не переданы. После Z-отчёта, выданного без связи, пока связи нет, этого ответа на открытие смены нет — новая смена открывается сразу | дождаться закрытия, затем новый ключ |
| `SHIFT_OPEN_PENDING_DRAIN` | 422 | смена открыта без связи, документы ещё передаются в налоговую | подождать и повторить с новым ключом |
| `POST_LOCAL_CLOSE_SALE_REFUSED` | 422 | смена закрыта без связи, закрытие ещё не передано | связи нет — открыть новую смену; связь есть — дождаться передачи |
| `SIGNER_CASHIER_MISMATCH` | 422 | смену открыл другой кассир | прислать операцию от того, кто открыл смену |
| `CASHIER_NOT_REGISTERED` | 422 | этого кассира нет на кассе | завести кассира в шлюзе |
| `CASHIER_KEY_UNAVAILABLE` | 422 | ключ кассира не загрузился | проверить ключ в шлюзе |
| `CASHIER_KEY_CHANGING` | 422 | ключ кассира как раз меняется | открыть смену через несколько секунд |
| `SHIFT_OPENER_KEY_UNAVAILABLE` | 422 | нет связи, а ключ открывшего смену кассира не загружен | проверить ключ в шлюзе |
| `OPERATOR_KEY_EXPIRING` | 422 | смену не открыть: ключ кассира кончается раньше чем через 36 часов | обновить ключ кассира |
| `CASHIER_SHIFT_OPEN_ELSEWHERE` | 422 | у кассира открыта смена на другой кассе; её номер, если известен, — в `other_fiscal_number` | закрыть смену там |
| `CASH_INSUFFICIENT_IN_LEASE` | 422 | наличные успела забрать другая операция | внести наличные |
| `OFFLINE_CODE_POOL_EXHAUSTED` | 422 | связи нет, офлайн-номера кончились | дождаться связи, новый ключ |
| `DOC_ABORTED` | 422 | документ отменён до выдачи: состояние кассы изменилось во время операции | новый ключ |
| `SHIFT_RELEASE_NEEDS_SENIOR_CASHIER`, `SHIFT_RELEASE_NOT_IN_MANUAL_RECONCILIATION`, `SHIFT_RELEASE_NODE_MODE`, `SHIFT_RELEASE_DELIVERY_PENDING`, `SHIFT_RELEASE_SHIFT_OPEN_NOT_ACCEPTED`, `SHIFT_RELEASE_CLOSE_DOCUMENT_PRESENT`, `SHIFT_RELEASE_DOCUMENT_NOT_RULED_OUT`, `SHIFT_RELEASE_NO_RULING`, `SHIFT_RELEASE_SEED_NOT_CHAIN_TIP`, `SHIFT_RELEASE_TIP_DIVERGED`, `SHIFT_RELEASE_NO_SUBMITTED_TIP`, `SHIFT_RELEASE_SESSION_REACHED_TAX_SERVICE`, `SHIFT_RELEASE_SESSION_UNDELIVERED`, `SHIFT_RELEASE_DETACHED_SHIFT_PRESENT` | 422 | Z-отчёт смены, которая остановлена до решения человека | первый код — снять Z-отчёт должен старший кассир; остальные — звать поддержку |

**Временный отказ — тот же ключ.** Чек не выдан: повторите тот же запрос, когда причина уйдёт. Если
повтор ответил `422`, берите новый ключ (раздел 8, «Когда `503` превращается в отказ»).

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `NODE_STOP_MODE`, `NODE_BLOCKED`, `NODE_CRYPTO_DEGRADED` | 503 | касса остановлена, либо (`NODE_BLOCKED`) налоговая отвечает, что касса не зарегистрирована | нужен человек: поддержка или страница шлюза; `GET /v1/status` покажет причину. Потом повторить |
| `NODE_WAITS_TAX_SERVICE` | 503 | касса ждёт ответа налоговой о предыдущем документе; когда налоговая ответит, касса продолжит сама | человек не нужен. Показать кассиру, что касса ждёт налоговую; повторять с тем же ключом. Ничего не пробивать заново с новым ключом |
| `NODE_GOING_ONLINE` | 503 | связь вернулась, касса передаёт накопленные чеки | повторить через минуту |
| `WRITE_GATE_SIBLING_PENDING` | 503 | предыдущий документ кассы ещё не завершён | повторить через минуту |
| `Z_QUIESCENCE_PENDING` | 503 | Z-отчёт рано: судьба одного из чеков смены ещё неизвестна. Касса, которая работает офлайн, такого чека обычно не ждёт: Z-отчёт выдаётся сразу и чек в него входит | повторить через минуту. Если в ответе есть `document_id`, этот чек ждёт решения человека: показать `error_message` кассиру |
| `DPS_UNREACHABLE` | 503 | налоговая недоступна, а без связи касса сейчас работать не может | повторять, пока связь не вернётся |
| `OFFLINE_CODE_RESERVE_HELD` | 503 | связи нет, офлайн-номера кончаются: остаток — на закрытие смены | закрыть смену или дождаться связи |
| `OFFLINE_CODES_TOO_FEW_FOR_SHIFT` | 503 | связи нет, на новую смену не хватит офлайн-номеров | дождаться связи |
| `OFFLINE_CODES_TOO_FEW_TO_CLOSE` | 503 | связи нет, на закрытие смены не хватает офлайн-номеров | дождаться связи |
| `OFFLINE_LIFECYCLE_POOL_EMPTY` | 503 | связи нет, а офлайн-номера для открытия или закрытия смены нет | дождаться связи |
| `OFFLINE_LIFECYCLE_NO_SESSION` | 503 | связи нет, а работа без связи на кассе не начата: смену сейчас не открыть и не закрыть | дождаться связи или звать поддержку |
| `OFFLINE_SESSION_BEGIN_PENDING` | 503 | касса переходит на работу без связи | повторить через минуту |
| `SHIFT_RELEASE_TAX_SERVICE_UNAVAILABLE` | 503 | Z-отчёт смены, которая ждала решения человека, а связи с налоговой нет | повторить, когда связь вернётся |
| `SHIFT_DURATION_LIMIT_EXCEEDED` | 503 | смена длится больше 24 часов | снять Z-отчёт, открыть новую смену |
| `OFFLINE_SESSION_LIMIT_EXCEEDED` | 503 | без связи больше 36 часов подряд: смену можно только закрыть, новую не открыть | закрыть смену; дождаться связи |
| `OFFLINE_MONTH_LIMIT_EXCEEDED` | 503 | без связи больше 168 часов за месяц: смену можно только закрыть, новую не открыть | закрыть смену; дождаться связи |

### 7.4. Ошибка на стороне шлюза: HTTP 500

Сам этот ответ не говорит, выдан ли чек. Повторите тот же запрос **с тем же ключом** или спросите
`GET /v1/request`: `200` — выдан, `202` — подождите, `422` — не выдан, берите новый ключ. Не берите новый
ключ раньше такого ответа. Если `500` повторяется — зовите поддержку.

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `INBOX_LEDGER_DRIFT` | 500 | записи шлюза об этом запросе противоречат друг другу; чек, выданный без связи, может быть уже у покупателя | не пробивать заново; звать поддержку |
| `SIGN_INTERNAL` | 500 | документ не собран. Обычная причина: налоговая группа не из таблицы кассы | повторить; после `422` — исправить товар, новый ключ. Касса продолжает работать |
| `SIGN_FAILED` | 500 | не удалось подписать документ | проверить ключ кассира в шлюзе; повторить, после `422` — новый ключ |
| `SEND_INTERNAL`, `REPLAY_LEDGER_DRIFT` | 500 | сбой во время передачи в налоговую или сразу после неё. **Чек мог быть выдан** | повторить |
| `SHIFT_MANUAL_RECON`, `SHIFT_IN_ERROR` | 500 | смена остановлена до решения человека | звать поддержку |
| `OFFLINE_NO_ACTIVE_SESSION`, `OFFLINE_NODE_ONLINE_RACE`, `OFFLINE_SHIFT_NOT_OPENED`, `OFFLINE_UNSTAMPED_BARE_MAC_ABORTED` | 500 | состояние кассы изменилось, пока чек выдавался без связи | повторить; после `422` — новый ключ |
| `TAX_CONFIG_DRIFT` | 500 | таблица налогов изменилась посреди смены | звать поддержку |
| `INTERNAL`, `INTERNAL_ERROR`, `INBOX_TERMINALISE_FAILED`, `LEDGER_CORRUPTION`, `LEDGER_READ_FAILED`, `PAYMENT_LOOKUP_FAILED`, `SHIFT_INVARIANT_VIOLATION`, `MISSING_PROFILE_BINDING`, `INVALID_PAYLOAD`, `SIGNER_ID_MISSING`, `SHIFT_MISSING_FOR_FISCAL_DOC`, `SHIFT_ID_MISMATCH`, `CROSS_FN_MISMATCH`, `OFFLINE_DOC_STATE_CONFLICT`, `OFFLINE_CROSS_FN_MISMATCH`, `OFFLINE_DOC_NOT_FOUND`, `ACQUIRE_INTERNAL`, `DISPATCH_INTERNAL`, `Z_DISPATCH_INTERNAL` | 500 | внутренняя ошибка | повторить, как описано выше |

### 7.5. Отказы адресов `GET`

| Код | HTTP | Что значит | Что делать |
|---|---|---|---|
| `FN_FORBIDDEN` | 403 | в адресе номер не той кассы | проверить порт и номер |
| `NO_NODE_STATE` | 404 | у шлюза нет записи о состоянии кассы | звать поддержку |
| `BAD_SELECTOR` | 400 | `GET /v1/print`: параметр выбора не один или неверный | исправить |
| `BAD_WIDTH` | 400 | `GET /v1/print`: ширина не от 18 до 160 | исправить |
| `DOCUMENT_NOT_FOUND` | 404 | `GET /v1/print`: такого документа нет | проверить номер |
| `DOCUMENT_NOT_ISSUED` | 409 | `GET /v1/print`: документ есть, но чек не выдан или у него нет печатной формы | печатать нечего; уточнение — в `print_error` |
| `REQUEST_NOT_FOUND` | 404 | `GET /v1/request`: запроса с этим ключом нет | раздел 8 |

`GET /v1/request` отказывает и по самому ключу: `BAD_REQUEST_KEY` и `IDEMPOTENCY_KEY_RESERVED`, раздел 7.2.

### 7.6. Запросы, на которых проверены эти коды

Каждый запрос ниже получает код, стоящий перед ним. Для `NO_OPEN_SHIFT` смена закрыта, для остальных —
открыта кассиром `1111111111`, и примеры разделов 4 и 5 уже выполнены.

<details>
<summary>Показать запросы</summary>

`MALFORMED_JSON` — поле `quantity` вместо `quantity_milli`

<!-- request: refusal-malformed-json -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-01", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity": 1, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`SCHEMA_VERSION_MISMATCH`

<!-- request: refusal-schema-version-mismatch -->
```json
{"schema_version": "2.0", "fiscal_number": "4000000055", "command_type": "SHIFT_OPEN", "idempotency_key": "r-02", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`FN_MISMATCH`

<!-- request: refusal-fn-mismatch -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000056", "command_type": "SHIFT_OPEN", "idempotency_key": "r-03", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`INVALID_CASHIER_ID`

<!-- request: refusal-invalid-cashier-id -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SHIFT_OPEN", "idempotency_key": "r-04", "cashier_id": "",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`BAD_REQUEST_KEY` — ключ из одних пробелов

<!-- request: refusal-bad-request-key -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "   ", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`IDEMPOTENCY_KEY_RESERVED`

<!-- request: refusal-idempotency-key-reserved -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SHIFT_OPEN", "idempotency_key": "offline-reissue-1", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`UNSUPPORTED_COMMAND`

<!-- request: refusal-unsupported-command -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "PERIODIC_REPORT", "idempotency_key": "r-06", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`RAW_FRAMES_UNSUPPORTED`

<!-- request: refusal-raw-frames-unsupported -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SERVICE_IN", "idempotency_key": "r-07", "cashier_id": "1111111111",
 "payload": {"raw_frames": [{"opcode": "A", "body": "B"}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`RECEIPT_DISCOUNT_NOT_SUPPORTED`

<!-- request: refusal-receipt-discount-not-supported -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SERVICE_IN", "idempotency_key": "r-08", "cashier_id": "1111111111",
 "payload": {"discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 100},
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`CASH_ROUNDING_NOT_SUPPORTED`

<!-- request: refusal-cash-rounding-not-supported -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SERVICE_IN", "idempotency_key": "r-09", "cashier_id": "1111111111",
 "payload": {"cash_rounding_kopecks": 3,
             "totals": {"sale_kopecks": 5007, "return_kopecks": 0}}}
```

`RETURN_CHECK_NUMBER_NOT_SUPPORTED`

<!-- request: refusal-return-check-number-not-supported -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-10", "cashier_id": "1111111111", "return_check_number": "7000000003",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`RETURN_CHECK_NUMBER_INVALID`

<!-- request: refusal-return-check-number-invalid -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "RETURN", "idempotency_key": "r-11", "cashier_id": "1111111111", "return_check_number": "7000 0003",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 5000}}}
```

`EMPTY_GOODS`

<!-- request: refusal-empty-goods -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-12", "cashier_id": "1111111111",
 "payload": {"goods": [],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`TAX_GROUP_NOT_ALLOWED`

<!-- request: refusal-tax-group-not-allowed -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-13", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Товар", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 7, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`EXCISE_SALE_NOT_ALLOWED`

<!-- request: refusal-excise-sale-not-allowed -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-14", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Пиво", "uktzed": "2203000100", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 4, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`EXCISE_UKTZED_REQUIRED`

<!-- request: refusal-excise-uktzed-required -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "RETURN", "idempotency_key": "r-15", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Пиво", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 4, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 5000}}}
```

`EXCISE_STAMP_INVALID`

<!-- request: refusal-excise-stamp-invalid -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "RETURN", "idempotency_key": "r-16", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Вино", "uktzed": "2204210100", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 4, "tax_group_2": 0, "excise_stamps": ["AB12"]}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 5000}}}
```

`EXCISE_STAMP_REPEATED`

<!-- request: refusal-excise-stamp-repeated -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "RETURN", "idempotency_key": "r-17", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Вино", "uktzed": "2204210100", "article_code": 1, "quantity_milli": 2000, "price_kopecks": 2500, "tax_group_1": 4, "tax_group_2": 0, "excise_stamps": ["ABCD123456", "ABCD123456"]}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 5000}}}
```

`MISSING_ITEM_CODE`

<!-- request: refusal-missing-item-code -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-18", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ARTICLE_CODE_INVALID`

<!-- request: refusal-article-code-invalid -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-19", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": " ", "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ZERO_QUANTITY_LINE`

<!-- request: refusal-zero-quantity-line -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-20", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 0, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`SECONDARY_TAX_REQUIRES_DUAL_MODE`

<!-- request: refusal-secondary-tax-requires-dual-mode -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-21", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 3}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`VALUE_OVERFLOW`

<!-- request: refusal-value-overflow -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-22", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 10000000000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`PAYMENT_FORM_INDEX_INVALID`

<!-- request: refusal-payment-form-index-invalid -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-23", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "FORM", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`MISSING_PAYMENT_METHOD`

<!-- request: refusal-missing-payment-method -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-24", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "FORM", "form_index": 9, "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ACQUIRER_SLIP_ON_CASH`

<!-- request: refusal-acquirer-slip-on-cash -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-25", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000,
                           "acquirer_slip": {"payment_form_index": 1, "merchant_id": "S0000001", "terminal_id": "T0000001", "operation_type": "Оплата",
                                             "pan": "XXXXXXXXXXXX1111", "approval_code": "123456", "payment_system": "VISA", "transaction_code": "000000000001",
                                             "fee_kopecks": 0, "cashier_signature_placeholder": false, "cardholder_signature_placeholder": false}}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ACQUIRER_SLIP_FORM_MISMATCH`

<!-- request: refusal-acquirer-slip-form-mismatch -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-26", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASHLESS_1", "amount_kopecks": 5000,
                           "acquirer_slip": {"payment_form_index": 3, "merchant_id": "S0000001", "terminal_id": "T0000001", "operation_type": "Оплата",
                                             "pan": "XXXXXXXXXXXX1111", "approval_code": "123456", "payment_system": "VISA", "transaction_code": "000000000001",
                                             "fee_kopecks": 0, "cashier_signature_placeholder": false, "cardholder_signature_placeholder": false}}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ZERO_PRICE_LINE`

<!-- request: refusal-zero-price-line -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-27", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Подарунок", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 0, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`RECEIPT_DISCOUNT_REFUSED`

<!-- request: refusal-receipt-discount-refused -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-28", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "discount": {"direction": "DISCOUNT", "name": "Знижка", "amount_kopecks": 6000},
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`ZERO_PAYMENT_AMOUNT`

<!-- request: refusal-zero-payment-amount -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-29", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}, {"type": "CASHLESS_1", "amount_kopecks": 0}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`DECLARED_TOTAL_MISMATCH`

<!-- request: refusal-declared-total-mismatch -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-30", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 4999, "return_kopecks": 0}}}
```

`CASH_ROUNDING_TOO_LARGE`

<!-- request: refusal-cash-rounding-too-large -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-31", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5049, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5100}],
             "totals": {"sale_kopecks": 5049, "return_kopecks": 0},
             "cash_rounding_kopecks": 51}}
```

`CASH_ROUNDING_WITHOUT_CASH`

<!-- request: refusal-cash-rounding-without-cash -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-32", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5057, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASHLESS_1", "amount_kopecks": 5060}],
             "totals": {"sale_kopecks": 5057, "return_kopecks": 0},
             "cash_rounding_kopecks": 3}}
```

`CASH_ROUNDING_TOTAL_NOT_POSITIVE`

<!-- request: refusal-cash-rounding-total-not-positive -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-33", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Сірник", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 20, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 20}],
             "totals": {"sale_kopecks": 20, "return_kopecks": 0},
             "cash_rounding_kopecks": -20}}
```

`CASH_ROUNDING_NOT_TEN_KOPECKS`

<!-- request: refusal-cash-rounding-not-ten-kopecks -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-34", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5057, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5059}],
             "totals": {"sale_kopecks": 5057, "return_kopecks": 0},
             "cash_rounding_kopecks": 2}}
```

`CASH_CAP_EXCEEDED`

<!-- request: refusal-cash-cap-exceeded -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-35", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Телевізор", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000000}],
             "totals": {"sale_kopecks": 5000000, "return_kopecks": 0}}}
```

`UNDERPAYMENT_REFUSED`

<!-- request: refusal-underpayment-refused -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-36", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 4000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`CHANGE_EXCEEDS_CASH`

<!-- request: refusal-change-exceeds-cash -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-37", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASHLESS_1", "amount_kopecks": 6000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`RETURN_PAYMENTS_MISMATCH`

<!-- request: refusal-return-payments-mismatch -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "RETURN", "idempotency_key": "r-38", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 6000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 5000}}}
```

`CASH_INSUFFICIENT`

<!-- request: refusal-cash-insufficient -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SERVICE_OUT", "idempotency_key": "r-39", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 90000000}}}
```

`EPZ_MALFORMED_CARD_LEG`

<!-- request: refusal-epz-malformed-card-leg -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "CASH_ADVANCE_EPZ", "idempotency_key": "r-40", "cashier_id": "1111111111",
 "payload": {"payments": [{"type": "CASHLESS_1", "amount_kopecks": 10000}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`EPZ_PAYMENT_ID_TOO_LOW`

<!-- request: refusal-epz-payment-id-too-low -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "CASH_ADVANCE_EPZ", "idempotency_key": "r-41", "cashier_id": "1111111111",
 "payload": {"payments": [{"type": "CASHLESS_1", "amount_kopecks": 10000,
                           "acquirer_slip": {"payment_form_index": 1, "merchant_id": "S0000001", "terminal_id": "T0000001", "operation_type": "Видача готівки",
                                             "pan": "XXXXXXXXXXXX1111", "approval_code": "123456", "payment_system": "VISA", "transaction_code": "000000000001",
                                             "fee_kopecks": 0, "cashier_signature_placeholder": false, "cardholder_signature_placeholder": false}}],
             "totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`IDEMPOTENCY_CONFLICT` — ключ продажи за наличные из раздела 4

<!-- request: refusal-idempotency-conflict -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "till1-000003", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`SHIFT_ALREADY_OPEN`

<!-- request: refusal-shift-already-open -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SHIFT_OPEN", "idempotency_key": "r-43", "cashier_id": "1111111111",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`SIGNER_CASHIER_MISMATCH` — кассир `2222222222` заведён на кассе, но смену открыл не он

<!-- request: refusal-signer-cashier-mismatch -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-44", "cashier_id": "2222222222",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`CASHIER_NOT_REGISTERED`

<!-- request: refusal-cashier-not-registered -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-45", "cashier_id": "9999999999",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`DOCUMENT_TEXT_INVALID` — знак не из windows-1251 в названии товара

<!-- request: refusal-document-text-invalid -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-50", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Кава ☕", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`SIGN_INTERNAL` — налоговой группы `99` нет в таблице кассы

<!-- request: refusal-sign-internal -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-46", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 99, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

`SHIFT_CLOSE_BY_OTHER_CASHIER` — кассир `2222222222` не старший

<!-- request: refusal-shift-close-by-other-cashier -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "Z_REPORT", "idempotency_key": "r-47", "cashier_id": "2222222222",
 "payload": {"totals": {"sale_kopecks": 0, "return_kopecks": 0}}}
```

`NO_OPEN_SHIFT`

<!-- request: refusal-no-open-shift -->
```json
{"schema_version": "1.0", "fiscal_number": "4000000055", "command_type": "SELL", "idempotency_key": "r-48", "cashier_id": "1111111111",
 "payload": {"goods": [{"name": "Хліб", "article_code": 1, "quantity_milli": 1000, "price_kopecks": 5000, "tax_group_1": 1, "tax_group_2": 0}],
             "payments": [{"type": "CASH", "amount_kopecks": 5000}],
             "totals": {"sale_kopecks": 5000, "return_kopecks": 0}}}
```

</details>

## 8. Тот же ключ, новый ключ или человек

### Что делать после каждого ответа

Таблица одна для первого ответа, для ответа на повтор и для ответа `GET /v1/request`. Строка с кодом
важнее строки с одним статусом.

| Ответ | Чек | Что делает программа |
|---|---|---|
| `200` | выдан | **ничего**: этот ответ и есть результат |
| `202` `IN_PROGRESS` | ещё не известно | **тот же ключ**: спросить позже — повторить `POST` или `GET /v1/request` |
| `202` `AWAITS_OPERATOR_RULING` | ждёт решения человека | **человек** решает на странице шлюза. Пробивать заново запрещено: чек может оказаться настоящим. После решения спросить снова с прежним ключом |
| `422`, любой код | не выдан; одно исключение — ниже | **новый ключ**: исправить запрос, если код этого требует, и прислать |
| `404` `REQUEST_NOT_FOUND`, только у `GET` | запроса с этим ключом нет | **тот же ключ**: запрос можно прислать. Спрашивайте, когда потерянное соединение уже закрыто: запрос, который ещё в пути, может прийти после вашего вопроса |
| `503`, любой код | этим ответом не выдан | **тот же ключ**: повторить тот же запрос |
| `500` или ответа нет | не известно | **тот же ключ**: спросить `GET /v1/request` или повторить. Другой ключ не брать, пока ответ не известен |
| `500` `INBOX_LEDGER_DRIFT` | не известно | **человек**: звать поддержку |
| `401`, любой код | этим ответом не выдан | **тот же ключ** операции: исправить ключ доступа и повторить тот же запрос |
| `408` `REQUEST_BODY_TIMEOUT` | этим ответом не выдан | **тот же ключ**: повторить тот же запрос |
| `415` `CONTENT_TYPE_NOT_ALLOWED` | этим ответом не выдан | **тот же ключ**: исправить заголовок и повторить тот же запрос |

`400`, `403`, `413` и `404` с другим кодом — запрос не принят, ключ свободен: исправьте запрос или адрес.
Отказы `400 HTTPS_REQUIRED`, `401`, `403 ORIGIN_NOT_ALLOWED`, `403 HOST_NOT_ALLOWED`, `408` и `415` ничего
не говорят о прежнем запросе с тем же ключом: если его ответ был потерян, чек мог быть выдан. Поэтому и
после них ключ операции не меняйте.
`409` — программа взяла ключ, который уже занят другой операцией.

**`202 IN_PROGRESS` может длиться долго.** Если связь пропала, когда документ уже отправлен в налоговую,
его запрос отвечает `202 IN_PROGRESS`, пока налоговая не ответит, — иногда всё время обрыва; новый ключ
для этой операции всё это время запрещён. Остальные запросы кассы в это время получают
`503 NODE_WAITS_TAX_SERVICE` (или чек без связи, если касса может его выдать).

**«Человек»** — не пробивать заново, а показать кассиру, что надо звать администратора или поддержку.

**Касса снята с учёта** (`422 REGISTER_DEREGISTERED`, `node_mode` `DEREGISTERED`). Это навсегда: ни
прежний, ни новый ключ на этой кассе больше ничего не выдаст. Запрос, который отвечал `202`, так и
останется без ответа — не ждите и не спрашивайте дальше. Показать кассиру, что нужна новая касса; что делать
с такими чеками, решает человек.

**Налоговая ответила, что касса не зарегистрирована** (`REGISTRATION_NOT_CONFIRMED` в `attention`).
Это ещё не конец кассы: такой ответ бывает ошибкой самой налоговой, и она проходит. Пока он в силе,
касса на связи (`node_mode` `ONLINE`) отвечает на каждый документ `503 NODE_BLOCKED` — чек не выдан,
**тот же ключ** годится потом. Человек может перевести кассу на работу без связи (или это сделает
настройка шлюза): тогда чеки выдаются как обычно без связи — `200`, — и программе ничего делать не
надо. Когда налоговая подтвердит регистрацию, касса вернётся к обычной работе и сама передаст
накопленные чеки. Сам шлюз кассу с учёта никогда не снимает — только человек.

**Почему после `422` нужен новый ключ.** Отказ остаётся за ключом навсегда: повтор с ним снова получит
отказ, даже когда причина устранена, и такую продажу с прежним ключом не пробить никогда. Это верно и для
`422 INBOX_REJECTED`: так шлюз отвечает на повтор запроса, который раньше закончился отказом. Из
отказов `422` не записываются только отказы раздела 7.2: там прежний ключ тоже годится.

**Отказ не бывает неопределённым.** Пока судьбу документа решает человек, шлюз отвечает не отказом, а
`202 AWAITS_OPERATOR_RULING` — и на первый запрос, и на повтор. Если такой чек был выдан без связи,
ответ — `200`, как при выдаче: чек уже у покупателя. После решения прежний ключ получит `200`, если чек
принят, и `422 FISCAL_REJECTED`, если не принят. Ответ, пока решения нет:

<!-- answer: a sale that waits for a person 202 -->
```json
{
  "ok": false,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b503",
  "schema_version": "1.0",
  "error_code": "AWAITS_OPERATOR_RULING",
  "error_message": "Документ очікує рішення адміністратора. Повторно не пробивайте.",
  "config_drift": false,
  "document_id": "019b4f0c2f6b7d42b6e1d2f3a4b5c603",
  "server_fiscal_no": "7000000002"
}
```

**Исключение: ключ, на который уже приходил `200`.** Чек, выданный без связи, человек может потом признать
непринятым или отменить. Тогда прежний ключ отвечает `422 FISCAL_REJECTED`,
хотя чек у покупателя. Не пробивайте такую продажу заново сами: это тоже решает человек.

**Когда `503` превращается в отказ.** Обычно после `503` ничего не записано, и повтор выполняется как
первый запрос. Но иногда шлюз успевает создать документ, отменяет его и только потом отвечает `503`. Чек
не выдан и тогда, но прежний ключ уже занят: повтор получит `422 INBOX_REJECTED`. Так бывает, когда:

- `WRITE_GATE_SIBLING_PENDING` — незавершённый предыдущий документ обнаружился при подписании нового;
- `NODE_…` — касса остановилась после подписи, но до отправки в налоговую;
- `NODE_…` — касса ушла из работы без связи раньше, чем чек без связи был записан;
- `DPS_UNREACHABLE` — документ так и не ушёл в налоговую, а выдать его без связи касса не может;
- любой `503` — документ не ушёл, шлюз стал выдавать чек заново без связи и получил отказ.

Различать эти случаи не нужно. Правило одно: **после `503` повторите с тем же ключом; если повтор ответил
`422`, возьмите новый ключ.**

### Ключ операции

`idempotency_key` — защита от второго чека. Запишите ключ у себя **до** отправки запроса. Повтор с тем же
ключом второго чека не выдаёт: шлюз отвечает тем же чеком.

**Ключ — один на операцию.** Новая операция — новый ключ, даже если содержание то же. Пустой ключ и ключ
из одних пробелов шлюз не принимает: `400 BAD_REQUEST_KEY` — и на `POST`, и на `GET /v1/request`.

Что сравнивается при повторе: касса, ключ и содержание чека — товары, оплаты, сумма, округление, номер
чека возврата. Порядок полей и пробелы в JSON, `303` или `"303"` в `article_code`, имя скидки не важны.

**Не сравниваются** `command_type`, `cashier_id` и `department`. Возврат с ключом продажи и теми же
товарами и оплатами получит в ответ **чек продажи**, а возврата не будет. Поэтому ключи разных операций
не должны совпадать никогда — ни у продажи с возвратом, ни у смен, ни у отчётов.

Тот же ключ с другим содержанием — `409 IDEMPOTENCY_CONFLICT`; первый запрос остаётся в силе. Такой же
ответ получит точный повтор, если между попытками в шлюзе переименовали форму оплаты этого чека.

Шлюз помнит ключ не меньше 30 дней (сейчас — без ограничения срока). Но и после этого срока не используйте
ключ для другого чека — никогда.

### Как спросить, чем кончился запрос

`GET /v1/request/<касса>?key=<ключ>` отвечает то же, что ответил бы сейчас повтор этого запроса, но
ничего не выдаёт. Ключ в адресе кодируется процентами: пробел — `%20`; `+` остаётся плюсом. С
`print=1` приходит и текст для печати.

Если запроса с таким ключом нет — HTTP 404 и код `REQUEST_NOT_FOUND`:

<!-- answer: GET /v1/request 404 -->
```json
{
  "ok": false,
  "request_id": "019b4f0c2f6a7c31a5d0c1f2e3a4b5fe",
  "schema_version": "1.0",
  "error_code": "REQUEST_NOT_FOUND",
  "error_message": "Запиту з таким ключем немає, чек за ним не видано.",
  "config_drift": false,
  "key": "till1-000099"
}
```

- Сравните `key` в ответе с тем, что спрашивали. Не совпал — ключ закодирован неверно, ответ не о вашем
  запросе.
- «Не найден» узнавайте только по коду `REQUEST_NOT_FOUND`, никогда — по одному статусу `404`. `404` без
  этого кода, в том числе с пустым телом, — шлюз старой версии, у которого нет этого адреса: ничего не
  известно.
- После `202 IN_PROGRESS` может прийти и `REQUEST_NOT_FOUND`: запрос получил временный отказ, и ключ
  освободился.

### Что делать, если ответ потерян

1. Спросить `GET /v1/request/<касса>?key=<ключ>`.
2. Любой ответ, кроме `REQUEST_NOT_FOUND`, — по таблице в начале раздела.
3. `REQUEST_NOT_FOUND` — спросить ещё раз через 10 секунд после того, как потерянное соединение закрыто:
   запрос мог ещё идти к шлюзу.
4. Снова `REQUEST_NOT_FOUND` — повторить запрос **с тем же ключом**, не с новым. Срока, после которого
   потерянный запрос «уже точно не придёт», нет; тот же ключ защищает и тогда.

Если шлюз старый и адреса нет — сразу повторяйте тот же запрос с тем же ключом: это тоже безопасно.

### Особые случаи

- **База шлюза восстановлена из старой копии.** Тогда `REQUEST_NOT_FOUND` ничего не доказывает: чек мог
  быть выдан после снятия копии. Сверьтесь с кабинетом налоговой.
- **X-отчёт не записывается никогда.** По его ключу всегда `REQUEST_NOT_FOUND`. Просто запросите его снова.
- **Повтор может прийти с другим `document_state`**: чек, выданный без связи, позже становится `ACK`.
  `fiscal_id`, `fiscal_ts` и `issued_offline` не меняются.

## 9. Состояние кассы

`GET /v1/status/<касса>`:

<!-- answer: GET /v1/status 200 -->
```json
{
  "schema_version": "1.0",
  "fiscal_number": "4000000055",
  "fiscal_mode": "test",
  "node_mode": "ONLINE",
  "shift_state": "OPENED",
  "current_shift_id": "019b4f0c2f6c7e53c7f2e3a4b5c6d701",
  "next_local_number": 3,
  "next_z_report_number": 1,
  "last_server_fiscal_no": "7000000002",
  "offline_session": null,
  "key_valid_to": "2027-10-20T08:00:00Z",
  "key_expiry_warning": false,
  "offline_backlog": 0,
  "manual_reconciliation": 0,
  "offline_codes_free": 20,
  "offline_month_seconds_used": 0,
  "offline_month_seconds_limit": 604800,
  "attention": [],
  "pending_restart": null
}
```

**Можно ли продавать сейчас.** `node_mode` — `ONLINE`, `OFFLINE` или `GOING_OFFLINE`, и смена открыта.
Одно исключение: `ONLINE`, а в `attention` есть `REGISTRATION_NOT_CONFIRMED` — на связи касса сейчас
документов не выдаёт. При `GOING_ONLINE` подождать: касса передаёт накопленные чеки. `STOP_MODE`, `BLOCKED`,
`CRYPTO_DEGRADED` — касса остановлена; нужен ли для этого человек, говорит `attention`. `DEREGISTERED` —
касса снята с учёта в налоговой: это навсегда, продавать на ней больше нельзя.

**Открыта ли смена.** `shift_state`:

| Значение | Смысл |
|---|---|
| `OPENED` | открыта |
| `OPENED_LOCAL_PENDING_DRAIN` | открыта без связи; продавать можно, пока `node_mode` — `OFFLINE` или `GOING_OFFLINE` |
| `CREATED`, `CLOSED` | закрыта, можно открывать |
| `OPENING`, `CLOSING` | открывается / закрывается: подождать |
| `CLOSING_LOCAL_PENDING_DRAIN` | закрыта без связи, закрытие ещё не передано |
| `REQUIRES_MANUAL_RECONCILIATION`, `ERROR` | нужен человек |

**Нужен ли человек.** `attention` — список причин; пустой список — человек не нужен. Работа без связи
причиной не считается. Покажите кассиру, что надо звать поддержку, и сами коды. Исключение —
`WAITS_TAX_SERVICE`: если в списке только он, звать никого не надо, покажите, что касса ждёт налоговую.

| Код в `attention` | Причина |
|---|---|
| `NODE_STOP_MODE`, `NODE_BLOCKED`, `NODE_CRYPTO_DEGRADED` | касса остановлена |
| `REGISTRATION_NOT_CONFIRMED` | налоговая ответила, что касса не зарегистрирована; иногда это её ошибка. На связи документы не выдаются (`503 NODE_BLOCKED`), без связи касса работает как обычно. Шлюз переспрашивает сам и вернёт кассу к обычной работе, когда налоговая подтвердит регистрацию. Проверить регистрацию кассы в Электронном кабинете; снять кассу с учёта может только человек, на странице шлюза |
| `REGISTER_DEREGISTERED` | касса снята с учёта в налоговой, навсегда (это подтвердил человек): нужна новая касса с новым номером |
| `WAITS_TAX_SERVICE` | касса ждёт ответа налоговой о документе и продолжит сама; человек не нужен |
| `DELIVERY_HELD_SELLING_OFFLINE` | один из чеков не передаётся; касса продаёт без связи |
| `SHIFT_REQUIRES_MANUAL_RECONCILIATION`, `SHIFT_ERROR`, `DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION` | смена или чеки ждут решения человека |
| `SHIFT_DURATION_LIMIT_NEAR` | смене 23 часа или больше: пора снять Z-отчёт |
| `NO_SIGNING_KEY` | ключ кассира не загружен |
| `KEY_EXPIRING` | ключ кассира скоро кончится |
| `NO_OFFLINE_CODES` | нет офлайн-номеров: при обрыве связи касса не сможет продавать |
| `OFFLINE_MONTH_LIMIT_REACHED` | исчерпаны 168 часов работы без связи за месяц |
| `AUTO_REPLENISH_STOPPED`, `CODES_REQUEST_PENDING_CHECK` | не пополняются офлайн-номера |
| `TAX_ANSWER_BEHIND` | налоговая отвечает с опозданием: документ ждёт подтверждения |
| `DOCUMENT_NOT_CONFIRMED` | налоговая не подтвердила документ: нужна проверка |
| `OFFLINE_SESSION_END_REFUSED` | налоговая отказала закрыть период работы без связи: касса остаётся в `GOING_ONLINE` и не продаёт, пока человек не устранит причину. Код отказа налоговой — `offline_session.end_refused_code` |
| `OFFLINE_SESSION_END_NOT_SIGNED` | ключ кассира не подписал закрытие периода работы без связи: касса остаётся в `GOING_ONLINE` и не продаёт, пока ключ не заработает; после этого шлюз сам завершает период при ближайшей передаче. Нужен человек — проверить ключ кассира |
| `OFFLINE_SESSION_FINALIZE_REFUSED` | чеки, выданные без связи, переданы, но закрыть период работы без связи шлюз не может: касса остаётся в `GOING_ONLINE` и не продаёт. Нужен человек — поддержка |
| `TLS_CERTIFICATE_EXPIRES` | сертификат, с которым касса отвечает по HTTPS, кончается через 60 дней или раньше либо уже кончился; касса продаёт, но с истёкшим сертификатом ваша программа откажется соединяться сама. Нужен новый сертификат, и ваша программа должна начать ему доверять (раздел 11) |
| `HEADER_INCOMPLETE` | в шапке чека не хватает названия предприятия, названия точки, адреса или налогового номера; касса продаёт |

Полезно ещё: `offline_backlog` — сколько чеков ждёт передачи в налоговую; `key_expiry_warning` — ключ
кончается меньше чем через 15 дней; `fiscal_mode` — `test` или `prod`, тестовая или рабочая касса;
`pending_restart` — не `null`, если шлюз ждёт удобного момента для перезапуска. Поле `detached_shifts`
появляется, когда есть закрытые без связи смены, которые ещё не переданы. Поле `ruled_out_documents`
появляется, когда есть документы, которые человек признал непринятыми: с ними уже ничего делать не надо.
Неизвестные поля пропускайте.

`GET /v1/status` — снимок. Решает всё равно ответ на саму операцию.

## 10. Чего шлюз не делает за вас

- Не выбирает правило округления и не округляет — только проверяет присланное.
- Не печатает на вашем принтере и не присылает текст чека, если не попросить `?print=1`.
- Не делит оплату на наличные и карту: сколько чем — присылаете вы. Считает только сдачу.
- Не работает с банковским терминалом: оплата картой проводится до продажи, а её данные вы присылаете.
- Не проверяет, что возвращаемый товар был в чеке, номер которого вы прислали.
- Не придумывает ключ операции и не узнаёт повтор без него: две одинаковые продажи с разными ключами —
  два чека.

## 11. Вызов с другого компьютера и со страницы в браузере

Всё в этом разделе настраивает для каждой кассы тот, кто обслуживает шлюз. Запросы и ответы остаются теми
же, что в разделах 2–9.

### Программа на другом компьютере

Кассе разрешают отвечать по сети, и её адрес для вас — `http://<адрес компьютера со шлюзом>:<порт кассы>`.
С этого времени касса требует **ключ доступа** в каждом запросе на всех четырёх адресах — и от программ
на своём компьютере тоже:

```
Authorization: Bearer prro_4f1c…
```

- Ключ доступа выдают в шлюзе для вашей программы и показывают один раз. Он действует только на той кассе,
  для которой выдан: у двух касс два порта и два ключа.
- Ключ доступа — это не `idempotency_key`. Первый говорит, кто спрашивает; второй — какая это операция.
- Без ключа — `401 CALLER_KEY_REQUIRED`, с чужим, отозванным или неверным — `401 CALLER_KEY_INVALID`; в обоих
  ответах есть заголовок `WWW-Authenticate: Bearer`. Операция не выполнена, ключ операции не занят.
- Чтобы сменить ключ без остановки, берут второй, вписывают его в программу и только потом отзывают первый.

**Без настройки связь не шифруется.** Шлюз отвечает по обычному HTTP: кто видит сеть, видит и чеки, и ключ
доступа. Включайте это только в своей закрытой сети. Нужно шифрование — есть два способа:

- кассе включают HTTPS (ниже);
- HTTPS принимает ваш собственный обратный прокси на компьютере со шлюзом и передаёт запросы кассе на
  `127.0.0.1`. Кассу тогда по сети **не** открывают, а включают ей требование ключа доступа: для неё все
  запросы через прокси выглядят своими. Заголовок `Authorization` прокси должен передавать как есть.

### HTTPS

По умолчанию выключен; включают его для каждой кассы отдельно. Порт остаётся тем же, меняется начало
адреса: `https://<адрес компьютера со шлюзом>:<порт кассы>`. Запросы и ответы те же, **ключ доступа нужен как
и раньше**: HTTPS прячет запрос от чужих глаз, но не говорит, кто спрашивает. Касса отвечает или по HTTP,
или по HTTPS, но не по обоим: на `http://` она ответит `400 HTTPS_REQUIRED`, и запрос не будет выполнен.

Обычно сертификат шлюз делает сам, и ни одна программа ему заранее не доверяет. Тот, кто обслуживает шлюз,
даёт вам файл сертификата (PEM; он не секретный) или его отпечаток SHA-256. Дальше — одно из двух:

- **доверять этому сертификату**: добавить его в список доверенных вашей программы или компьютера, на
  котором она работает;
- **сверять отпечаток**: принимать только сертификат, у которого SHA-256 (от его двоичной формы, DER) равен
  выданному.

Проверяет сертификат **ваша программа**, шлюз за неё этого сделать не может. Если проверку выключить,
любой в сети сможет выдать себя за кассу и получить ваш ключ доступа.

- Обращайтесь к кассе по имени или адресу, которые есть в сертификате: в нём `localhost`, `127.0.0.1`, имя и
  адреса компьютера со шлюзом на день, когда сертификат сделан, и имена, которые добавили при этом. Адрес
  компьютера сменился — нужен новый сертификат.
- Сертификат, сделанный шлюзом, действует 10 лет. За 60 дней до конца и после него в `attention`
  (раздел 9) есть `TLS_CERTIFICATE_EXPIRES`. Новому сертификату программа должна начать доверять заново.
- Поддерживаются TLS 1.2 и 1.3, HTTP/1.1. На установление защищённого соединения есть 10 секунд.
- Файла сертификата нет или он испорчен — касса не отвечает совсем, по обычному HTTP тоже.
- Странице в браузере нужен сертификат, которому доверяет сам браузер; ответ `HTTPS_REQUIRED` она прочитать
  не может, для неё это «ответа нет».

### Страница в браузере

Кассовая программа, которая сама — страница в браузере, должна быть в списке разрешённых страниц кассы.
Страницу узнают по началу её адреса: `https://shop.example` или `http://192.0.2.7:8080`, без пути. Это
нужно и на том же компьютере.

- Со страницы не из списка — `403 ORIGIN_NOT_ALLOWED`. Так касса защищена от чужих страниц, открытых в
  браузере на этом компьютере.
- Странице из списка шлюз разрешает читать ответ и присылать заголовки `authorization` и `content-type`;
  предварительный запрос браузера (`OPTIONS`) он принимает сам. Файлы cookie не используются.
- `POST` присылайте с `Content-Type: application/json`.
- Если касса требует ключ доступа, он нужен и странице. Всё, что есть на странице, видит её посетитель:
  не кладите ключ на страницу, открытую посторонним.
- Пока шлюз запускается или обновляется, его ответ `503` страница прочитать не может: для неё это «ответа
  нет». Действуйте по разделу 8.

### Для всех программ

- `POST` с типом формы (`text/plain`, `application/x-www-form-urlencoded`, `multipart/form-data`) получает
  `415 CONTENT_TYPE_NOT_ALLOWED`. Некоторые средства ставят такой тип сами, если его не указать: проверьте,
  что ваша программа присылает `application/json`. Запрос вовсе без `Content-Type` принимается.
- Касса, которая не требует ключа, отвечает только на обращение по адресу `127.0.0.1`, `localhost` или
  `[::1]`; другое имя в заголовке `Host` — `403 HOST_NOT_ALLOWED`.
- Заголовки запроса должны прийти за 2 минуты, тело — ещё за минуту. Соединение, по которому 2 минуты
  ничего не спрашивали, шлюз закрывает. На сам ответ ограничения нет: ждите его столько, сколько нужно.
- У одной кассы обслуживается до 128 соединений сразу; следующие ждут. Программам на других компьютерах
  из них достаётся до 112 вместе и до 32 на один адрес; лишнее соединение шлюз закрывает сразу, без
  ответа. Закрывайте соединения, которые вам больше не нужны.
