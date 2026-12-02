# AgentBlackBox

AgentBlackBox записывает MCP tool interactions, воспроизводит их локально и проверяет бизнес-инварианты перед релизом AI-агента. Версия 0.2 добавляет YAML suites и offline test runner к транспортному MVP. Один Rust crate, CLI `blackbox`, JSONL на диске. Код ядра — MIT.

## Быстрый запуск

Нужны Rust/Cargo и Python 3 для demo. Проверенная среда: macOS arm64, Rust 1.99.1. Минимальная версия Rust пока не установлена. При первой сборке Cargo загружает зависимости; `Cargo.lock` включён.

```sh
cargo build --locked --bins
python3 scripts/demo.py
python3 scripts/refund_demo.py
```

Demo общается с настоящими subprocess через stdio: `initialize`, notifications, `tools/list`, два параллельных `tools/call` с ответами в обратном порядке. Затем запускает `inspect` и новый процесс replay с другими request ID. Создаёт уникальный каталог `work/demo-*`, сохраняет там запись и сообщает путь. Существующие файлы не перезаписываются.

В `examples/session.jsonl` включена sanitized запись проверенного demo: `blackbox inspect --recording examples/session.jsonl` показывает готовность к replay.

## CLI

```sh
blackbox record --out session.jsonl -- <command> [args]
blackbox replay --recording session.jsonl
blackbox inspect --recording session.jsonl
blackbox test --suite examples/refund.yaml
blackbox test --suite examples/refund.yaml --format json
blackbox test --suite examples/refund.yaml --format junit --out report.xml
```

Для запуска из сборки используйте `target/debug/blackbox`, для fixture — `target/debug/mcp-fixture`. При заданном `CARGO_TARGET_DIR` бинарники находятся в нём. Установка CLI: `cargo install --path . --bin blackbox --locked`.

`record` запускается MCP-клиентом вместо исходного сервера; stdin/stdout занимают JSON-RPC сообщения. Например, команда сервера клиента: `blackbox`, аргументы: `record --out /absolute/path/session.jsonl -- /absolute/path/server --server-option`. Никаких shell-строк: команда и аргументы передаются отдельно. Повторный запуск требует нового имени записи.

`replay` подключается тем же клиентом как mock MCP server. В его аргументах только путь к локальной записи. Он не знает команду исходного сервера, не запускает процессы и не обращается к сети. Объекты внутри возвращаемого JSON остаются данными. Это гарантия реализации replay, а не OS sandbox для MCP-клиента.

`inspect` печатает JSON с количеством событий, запросов, redaction и причиной недоступности replay. Payload не выводится. `record` и `replay` никогда не печатают диагностические логи в stdout. Ошибки CLI идут в stderr; произвольный stderr дочернего сервера отбрасывается, чтобы не раскрыть секреты.

## Что проверяет strict replay

- Все входящие сообщения, включая notifications, должны идти в записанном порядке. Повторы занимают отдельные позиции и расходуются ровно один раз.
- Сопоставление сравнивает метод, рекурсивно канонизированные JSON-параметры и остальные поля envelope, исключая только верхний `id`. Порядок ключей объектов не важен; порядок массивов важен. Отсутствующие `params`, `{}` и числовые представления не нормализуются друг в друга.
- Ответы и серверные notifications выдаются в записанном порядке после принятия предшествующих входящих сообщений. Ответ получает текущий ID клиента. Параллельные запросы могут завершаться не по порядку; числовой `2` и строковый `"2"` различаются.
- Неизвестный метод, другие параметры, другой порядок, лишний повтор или повтор ID ещё активного запроса приводят к отказу. Для валидного запроса возвращается JSON-RPC error `-32001`, затем процесс завершается с кодом 1. Для notifications ответ не создаётся. EOF до конца записи также считается ошибкой.
- Неполные записи, неподдерживаемая schema, неверная корреляция, смешанные session id и неоднозначный JSON с дублирующимися ключами отклоняются. Нет fallback к live-серверу.

## Бизнес-инварианты и test runner

`blackbox test` читает YAML suite и проверяет завершённые локальные JSONL-записи. Он не запускает агента или original server, не вызывает tools и не делает сетевых запросов. Это анализ зафиксированного поведения. Для запуска произвольного агента потребуется следующий слой orchestration; автоматический pipeline «agent command → recording → assertions» пока представлен только конкретным refund-demo.

Готовый пример — `examples/refund.yaml`, запись в `examples/refund/recordings/good.jsonl`. Пути recording разрешаются относительно YAML-файла, а не текущего каталога. У каждого кейса — уникальное публичное имя, локальная запись и непустой список правил с уникальными `id`:

```yaml
schema_version: 1
cases:
  - name: approved_refund
    recording: refund/recordings/good.jsonl
    assertions:
      - id: refund_once
        kind: call_count
        tool: issue_refund
        min: 1
        max: 1
      - id: eligible_before_refund
        kind: requires
        tool: issue_refund
        prior:
          tool: check_refund_eligibility
          match_argument: /order_id
        pointer: /eligible
        equals: true
```

Четыре вида правил:

- `call_count`: общее количество запросов указанного tool, включая неуспешные попытки, должно попадать в `[min, max]`. Оба предела обязательны. Для запрета вызова задайте `min: 0, max: 0`.
- `requires`: для каждого целевого вызова находит последний предыдущий запрос `prior.tool` с точно тем же значением `prior.match_argument` в arguments. Его успешный ответ обязан завершиться **до** целевого запроса. `pointer` внутри `result.structuredContent` должен существовать и точно равняться `equals`. Новый pending/отрицательный ответ не позволяет использовать старое разрешение.
- `argument_limit`: та же привязка к последнему prerequisite и его завершению. `argument` выбирает сумму из arguments целевого вызова, `limit` — максимум из prerequisite `result.structuredContent`. Оба значения должны быть unsigned integer (`u64`), сумма не больше лимита. Используйте целые центы: float, отрицательные, null и отсутствующие значения отклоняются. Это лимит каждого вызова; суммарный лимит серии пока не реализован.
- `result_equals`: собственный успешный ответ каждого целевого tool должен содержать указанное значение `pointer` в `result.structuredContent`. Ответы коррелируются по request sequence, в том числе при параллельных вызовах.

`isError: true` и JSON-RPC errors не являются успешными ответами. JSON pointers используют RFC 6901 (`~0`, `~1`), типы не приводятся друг к другу. Привязка prerequisite поддерживает один scalar argument pointer с одинаковым путём в обоих вызовах; cross-field/composite joins пока отсутствуют. Все правила, кроме `call_count`, условны: при отсутствии целевого вызова они проходят. Для обязательного действия добавляйте `call_count` с `min: 1`.

Exit codes: **0** — все кейсы прошли; **1** — нарушен хотя бы один инвариант; **2** — ошибка suite/записи, redaction или вывода отчёта. Если есть и нарушения, и ошибки, приоритет у 2. Кейсы исполняются независимо, ошибка одного не скрывает остальные. Отчёт содержит assertion ID, tool, request sequence и фиксированный reason code; аргументы, ожидаемые/фактические значения и payload не печатаются. `--out` создаёт только новый файл, на Unix с `0600`. JSON включает полный `failure_count` и до 100 деталей на кейс (`truncated`); текст/JUnit также ограничены этими деталями.

Suite ограничен 256 KiB, 64 кейсами, 64 правилами на кейс; trace — 64 MiB и 10000 tool calls. YAML anchors/aliases, merge keys, includes, неизвестные поля/правила, дубликаты ключей и неподдерживаемые tags отклоняются. Нет shell/eval, environment interpolation или tag-driven object execution. Используется [serde-saphyr 2.2 с ограничениями parser budget](https://docs.rs/serde-saphyr/2.2.0/serde_saphyr/struct.Options.html), без features include/properties/robotics. Входные файлы должны быть regular files. Проверка не является OS sandbox против одновременной подмены локальных файлов.

Любая redaction делает запись ошибкой runner, даже если изменённые поля не относятся к правилу. Нет wildcard-подстановки удалённых значений. Числовые synthetic fixtures позволяют продемонстрировать полный путь без ослабления политики секретов.

## Refund demo

```sh
python3 scripts/refund_demo.py
```

Детерминированный toy-agent общается через настоящий `blackbox record` и stdio с локальным stateless MCP fixture. Только synthetic order `1001`, суммы в центах, никаких платежей или AI API. Fixture намеренно принимает unsafe requests: ошибки ловит offline runner. Хороший агент проверяет order/eligibility и возвращает 2500 из разрешённых 5000 центов. Три регрессии отдельно пропускают eligibility, возвращают 5001 цент или делают два refund.

Demo сохраняет новые записи и JSON/JUnit-отчёты в уникальном `work/refund-demo-*`. Он требует exit 0 у хорошего кейса и exit 1 с **конкретными assertion ID** у каждого плохого. Завершающий PASS означает, что все ожидаемые регрессии обнаружены; плохие кейсы runner при этом остаются failed. В CI отдельно запускаются committed good suite и этот demo на Linux/macOS.

## Redaction и граница безопасности

По умолчанию действует консервативный allowlist. До сериализации на диск удаляются все произвольные строковые значения, в том числе tool arguments, `content.text`, error messages, URL, заголовки и вложенный JSON в строках. Чувствительные ключи (`token`, `secret`, `password`, `api_key`, `authorization`, `cookie`, `credential`, private/access keys и варианты) удаляются целиком, даже если значение — число или объект. Значения подходящих secret-переменных окружения длиной от четырёх символов дополнительно проверяются в сохраняемых строковых метках. ID всегда заменяются локальными aliases; исходные ID не сохраняются.

Остаются публичные структурные метки: JSON-RPC version, method, tool name, protocolVersion, имена/версии clientInfo/serverInfo, типы и required-поля inputSchema. Для них разрешены короткие ASCII identifiers. Имена JSON-ключей, числовые/булевы прикладные данные также сохраняются. **Не помещайте credentials в эти метки, ключи или немаркированные числовые поля.** Это не универсальный PII scanner и не защита от злонамеренного кодирования секретов в публичной структуре. Команда, аргументы запуска, окружение и stderr не записываются.

**Любое удаление данных делает всю запись непригодной для exact replay.** `inspect` показывает `replayable: false`; `replay` отказывает до чтения stdin. Нет wildcard matching, восстановления из окружения, подстановки `[REDACTED]` как ответа или флага отключения redaction. Намеренно строгий компромисс первого среза: числовой fixture `add` воспроизводится; строковый fixture `echo` работает через proxy, но его запись не воспроизводится. Для реальных текстовых MCP-инструментов нужен следующий, отдельно спроектированный механизм безопасных synthetic fixtures.

`record` запускает настоящий сервер с обычным окружением процесса и может совершать реальные операции через него. Только replay изолирован от исходного сервера. Redaction применяется к сохраняемой копии; live-клиент и live-сервер видят исходный протокол.

## Ограничения MVP

- Только UTF-8 newline-delimited stdio JSON-RPC objects, до 1 MiB на frame; batch, null/fractional IDs и строки без завершающего newline не поддерживаются.
- Proxy сохраняет legacy `initialize` и обратные server requests. Replay обратных server requests и notifications с `params.requestId` пока явно отклоняет, поскольку их ID требуют дополнительного remapping.
- Fixture использует initialization-based MCP 2025-11-25. Proxy не навязывает версию и сохраняет современный metadata/discovery трафик как JSON-RPC; полный современный lifecycle/SDK conformance не заявляется.
- Replay проверяет полный порядок событий, не моделирует состояние бизнеса и не воспроизводит время задержек. Изменение планировщика агента может привести к отказу даже при тех же вызовах.
- Запись до 64 MiB загружается в память; writer не вращает файлы. На Unix запись создаётся с правами `0600`; Windows ACL отдельно не настраивается. Сохраняются sanitized payload и sequence, а не исходное форматирование строк. Wire forwarding сохраняет исходные байты.
- На EOF закрывается stdin ребёнка, ожидается до 3 секунд, затем ребёнок принудительно завершается и reap-ится. Очистка дерева внуков, SIGTERM escalation и восстановление после crash не реализованы. Обрыв при незавершённых запросах делает запись непригодной для replay. Полностью завершённый префикс без pending-запросов неотличим от короткой сессии: отдельного commit-footer нет.
- Нет Web UI, облака, PostgreSQL, runtime policy enforcement, AI-анализа и stateful simulator. Assertions проверяют transcript после выполнения, а не предотвращают live side effects.

## Проверки

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Интеграционные тесты запускают реальные процессы и проверяют запись/replay, параллельную корреляцию, порядок и повторы, другой ID, redaction, запрет перезаписи, отказ при несовпадении, EOF/shutdown, большие двунаправленные сообщения, legacy reverse requests и отсутствие повторного запуска исходного сервера. Подробные локальные Markdown-документы не включены в Git-репозиторий по выбранной политике публикации.

## GitHub flow и CI/CD

Изменения разрабатываются в коротких ветках, загружаются через pull request в `main` и проходят review и проверку `CI`. После merge ветку можно удалить. Для одиночного владельца обязательный approving review не включается, чтобы не блокировать работу саморевью; PR и успешный CI остаются точкой проверки.

GitHub Actions запускает отдельные проверки форматирования и Clippy, а также тесты и настоящий subprocess demo на `ubuntu-24.04` и `macos-15-intel`. Intel runner используется из-за нехватки hosted macOS ARM64 runners: очередь arm64 способна завершиться отменой job без запуска тестов. Итоговый check `CI` успешен только при успехе всех проверок. Rust закреплён в `rust-toolchain.toml`; зависимости — в Cargo.lock; используемые actions закреплены полными commit SHA. Токен workflow имеет только `contents: read`, credentials checkout не сохраняются, PR не получает publish permissions. Dependabot предлагает обновления Cargo и Actions через отдельные PR.

После успешного CI в `main` delivery jobs собирают нативные release-бинарники Linux x86_64 и macOS x86_64, проверяют их запуск и создают архивы с README, MIT LICENSE и SHA-256. На macOS дополнительно cross-компилируется ARM64-архив; на Intel runner его запуск не проверяется, и это явно указывается в логе. Исходный срез прошёл ARM64-тесты локально; нативная ARM64-проверка каждого нового изменения в CI пока не гарантируется. Архивы доступны как Actions artifacts 14 дней. Команда для локальной проверки упаковки: `python3 scripts/package.py` (Python 3.12+). Публикация GitHub Release, crates.io и развёртывание сервиса в этом этапе не выполняются.

Первоначальная загрузка существующего коммита — bootstrap `main`. CI/CD добавляется следующим PR. Защита `main` на GitHub должна требовать PR, успешный check `CI`, актуальность ветки и разрешённые discussions; force push и удаление `main` запрещены. Применимость серверных ограничений к приватному репозиторию зависит от GitHub-плана; наличие workflow само по себе не включает branch protection.

Следующий продуктовый этап: универсальный agent command runner с deadlines и изоляцией тестов, более удобные безопасные synthetic fixtures и интеграция с реальным агентом. Изменения strict replay/redaction требуют отдельного дизайна.
