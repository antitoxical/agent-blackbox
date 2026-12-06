# AgentBlackBox

AgentBlackBox записывает MCP tool interactions, воспроизводит их локально и проверяет бизнес-инварианты перед релизом AI-агента. Версия 0.6 добавляет reference-agent, восемь пилотных сценариев и явный opt-in облачный LLM-клиент. В 0.5 появились авторские synthetic fixtures и JSONL schema v2, в 0.4 — адаптер OpenAI Agents SDK, в 0.3 — запуск агента со strict mock. Один Rust crate, CLI `blackbox`, JSONL на диске. Код ядра — MIT.

## Быстрый запуск

Нужны Rust/Cargo и Python 3 для demo. Проверенная среда: macOS arm64, Rust 1.99.1. Минимальная версия Rust пока не установлена. При первой сборке Cargo загружает зависимости; `Cargo.lock` включён.

```sh
cargo build --locked --bins
python3 scripts/demo.py
python3 scripts/refund_demo.py
python3 scripts/runner_demo.py
```

Demo общается с настоящими subprocess через stdio: `initialize`, notifications, `tools/list`, два параллельных `tools/call` с ответами в обратном порядке. Затем запускает `inspect` и новый процесс replay с другими request ID. Создаёт уникальный каталог `work/demo-*`, сохраняет там запись и сообщает путь. Существующие файлы не перезаписываются.

В `examples/session.jsonl` включена sanitized запись проверенного demo: `blackbox inspect --recording examples/session.jsonl` показывает готовность к replay.

## CLI

```sh
blackbox record --out session.jsonl -- <command> [args]
blackbox replay --recording session.jsonl
blackbox inspect --recording session.jsonl
blackbox fixture build --spec fixture.yaml --out new-session.jsonl
blackbox test --suite examples/refund.yaml
blackbox test --suite examples/refund.yaml --format json
blackbox test --suite examples/refund.yaml --format junit --out report.xml
blackbox run --suite examples/refund.yaml -- ./scripts/refund_agent.py
blackbox run --suite examples/refund.yaml --timeout-ms 10000 --format json --artifacts ./new-run -- ./scripts/refund_agent.py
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

`blackbox test` читает YAML suite и проверяет завершённые локальные JSONL-записи. Он не запускает агента или original server, не вызывает tools и не делает сетевых запросов. Для запуска отдельного процесса агента используйте `blackbox run`, описанный ниже.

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

## Запуск агента под тестом (0.3)

```sh
cargo run --locked --bin blackbox -- run --suite examples/refund.yaml -- ./scripts/refund_agent.py
python3 scripts/runner_demo.py
```

Первый адаптер — **stdio MCP client**: агент пишет только JSON-RPC requests/notifications в stdout и читает ответы mock-сервера из stdin. Диагностика агента может идти в stderr, который runner отбрасывает, не сохраняет и не выводит. Обычный агент, печатающий текст в stdout или самостоятельно запускающий MCP-серверы, требует адаптера. Автоматическое подключение любого SDK/agent framework не заявляется. `scripts/refund_agent.py` — отдельный детерминированный процесс с этим контрактом.

В `run` поле `case.recording` обозначает **reference fixture**. Runner валидирует его, создаёт встроенный strict replay (без server subprocess/network API), запускает команду из CLI и записывает фактические сообщения в новый `session.jsonl`. Assertions проверяют runner-owned sanitized observations из памяти, а не baseline. После завершения агента дополнительно проверяется соответствие файла наблюдения этой копии; подмена/повреждение записи — ошибка. Файл не является криптографически подписанным аудитом.

Команда и аргументы передаются после `--`, без shell/eval и без executable fields в YAML. Явный путь к executable становится абсолютным относительно исходного cwd до запуска, с сохранением символьных ссылок (важно для Python virtualenv); остальные аргументы передаются без изменений, поэтому пути в них должны быть абсолютными. Bare executable names ищутся через PATH. Программа, argv и окружение не пишутся в отчёт. Агент получает `BLACKBOX_CASE_NAME` (публичная метка) и `BLACKBOX_CASE_DIR` (его рабочий каталог); эти значения не содержат fixture payload.

Кейсы исполняются последовательно в отдельных private cwd. `--artifacts` принимает только **новый** каталог с существующим parent; повторное использование отклоняется. По умолчанию создаётся сохраняемый random temp directory, путь выводится в отчёте. Структура — `case-0001/session.jsonl`, `case-0002/session.jsonl` и т.д.; case names никогда не используются как пути. На Unix корень имеет `0700`, recording — `0600`. Cwd `case-N/work` удаляется после остановки процессов. При ошибке cleanup он может остаться с файлами, которые записал сам агент; это не автоматически redacted данные. CI загружает только явно выбранные отчёты, не весь workspace.

`--timeout-ms` (по умолчанию 10000, диапазон 1..3600000) действует на startup, stdio exchange и выход процесса после ограниченной по размеру проверки fixture. После deadline идёт ограниченный cleanup: TERM, 100 ms grace, KILL, ожидание завершения/reap (до 1 секунды на фазу) и короткий drain. Filesystem validation, sync/report I/O не являются прерываемыми OS-операциями с hard wall-clock гарантией. SIGINT/SIGTERM отменяют запуск, очищают текущий процесс и не запускают следующие кейсы.

Поддерживаются Linux и macOS. Агент запускается в собственной process group; обычные descendants с теми же credentials наследуют группу и завершаются вместе с ним. `waitid(WNOWAIT)` наблюдает exit без reap, чтобы PID/PGID нельзя было переиспользовать до окончания всех group signals. На Darwin уже завершившаяся zombie-only группа может дать EPERM; это обрабатывается только после наблюдаемого exit лидера. Прямой ребёнок reap-ится runner; orphan zombies ожидают системный init/reaper. Это **не OS sandbox**: `setsid`/смена группы или credentials могут вывести descendants из containment. SIGKILL самого runner не даёт выполнить cleanup. Сетевая активность агента, доступ к файлам вне cwd, ресурсы и окружение не изолируются. Только mock MCP гарантированно не запускает оригинальный server и не обращается к сети.

JSON добавляет `artifacts` и `case.execution`: `outcome`, `agent_exit_code`, `duration_ms`, относительный `recording`, `recording_complete`, `cleanup_succeeded`. Частичные записи при отказе сохраняются как sanitized prefix и не используются для assertions. Любая redaction фактической сессии даёт `recording_redacted`; секреты не подставляются обратно.

- Exit **0**: агент завершился с 0, fixture израсходован, фактическая запись цела, assertions прошли.
- Exit **1**: `assertion_failed`, `replay_mismatch` или `replay_incomplete` (агент с exit 0 не выполнил весь сценарий).
- Exit **2**: `timeout`, `agent_failed`, `agent_spawn_failed`, `agent_protocol_error`, `agent_io_error`, `cancelled`, `fixture_invalid`, `fixture_redacted`, `fixture_unsupported`, `recording_error`, `recording_redacted`, `cleanup_failed` или ошибка CLI/setup/report. Ошибки имеют приоритет над регрессиями, как в `test`. JUnit использует failure для регрессий и error для infrastructure errors.

Строгий mock не отвечает на неизвестный запрос для продолжения сценария: несовпадение сразу завершает кейс. Если агент превысил сумму относительно good fixture, результат — `replay_mismatch`. Чтобы отдельно проверить инвариант при совпадающем replay, runner-demo создаёт явно unsafe **локальную synthetic fixture**, совпадающую с плохим агентом. Replay тогда проходит, а assertions новой записи дают `assertion_failed`. Это не fallback к настоящему серверу и не ослабление matching/redaction.

`runner_demo.py` проверяет пять исходов: good, mismatch, assertion failure, timeout и crash. Тесты дополнительно проверяют cancellation, descendants (включая TERM-ignoring child и ранний exit лидера), fresh cwd, recording tampering, malformed stdout, stderr secrecy, out-of-order IDs и большие двунаправленные frames. Основные API сверены с [Tokio process](https://docs.rs/tokio/latest/tokio/process/struct.Command.html#method.process_group) и [POSIX waitid](https://pubs.opengroup.org/onlinepubs/9699919799/functions/waitid.html).

## OpenAI Agents SDK adapter (0.4)

Это отдельный optional Python example, Rust CLI не получает новых runtime dependencies. Нужен Python 3.12+; зависимости `openai-agents==0.26.2`, `mcp==1.30.0` и транзитивные пакеты закреплены с SHA-256 в `examples/openai_agents/requirements.lock`.

Для macOS Intel отдельно закреплён `cryptography==48.0.1`: начиная с 49 upstream [убрал поддержку и wheels x86_64 macOS](https://cryptography.io/en/stable/changelog/#v49-0-0). На ARM64/Linux используется обычная ветка lock. Эта транзитивная HTTP/JWT-зависимость не используется offline примером; установка остаётся из проверяемых wheels, без неявной сборки C/Rust расширений.

```sh
mkdir -p work
python3 -m venv work/sdk-venv
work/sdk-venv/bin/python -m pip install --only-binary=:all: --require-hashes -r examples/openai_agents/requirements.lock
cargo build --locked --bin blackbox
target/debug/blackbox run --suite examples/openai_agents/refund.yaml -- "$PWD/work/sdk-venv/bin/python" "$PWD/examples/openai_agents/refund_agent.py"
work/sdk-venv/bin/python scripts/openai_agents_demo.py
work/sdk-venv/bin/python -W error::ResourceWarning -m unittest discover -s tests/openai_agents -v
```

`examples/openai_agents/stdio_mcp.py` предоставляет `BlackboxMCPServer`, реализацию публичного интерфейса SDK `MCPServer`. Используйте его в `async with`, затем передайте в `Agent(mcp_servers=[server])`. Адаптер подключает официальный MCP `ClientSession` к унаследованным stdin/stdout: handshake, notifications, discovery, типизированные tool results и корреляцию параллельных ID выполняет MCP SDK. Список tools кешируется, `notifications/tools/list_changed` сбрасывает кеш; повторные pagination cursors и превышение лимитов отклоняются. Prompts/resources, tasks и server-initiated interactions не входят в контракт этого примера. Никаких URL, server commands, fixture paths, retry или fallback в адаптере нет. Нужна отдельная запись именно этого клиента: старый toy-agent не посылал `tools/list` и использовал другой `clientInfo`.

`refund_agent.py` использует настоящий `Agent` и `Runner.run`: SDK получает tools через discovery, преобразует их в function tools, выполняет вызовы и передаёт результаты обратно модели. `RefundModel` — детерминированная локальная реализация интерфейса `Model`; она выдаёт tool calls и читает результаты, сама MCP tools не вызывает. Это проверка интеграции SDK и бизнес-инвариантов, **не оценка качества LLM**. API-ключ и model endpoint не нужны. Live LLM режим не добавлен.

Перед SDK imports example сохраняет отдельный stdout descriptor для MCP и перенаправляет обычный Python stdout в stderr. Финальный ответ агента и любые обычные `print()` не попадают в протокол или JSONL. Tracing отключён глобально и в `RunConfig`, логирование model/tool data отключено. При ошибке выводится фиксированное сообщение без traceback/payload.

Demo сначала записывает этот SDK-клиент через `blackbox record` и bundled `fixture_server.py`, затем запускает его через `blackbox run`. Fixture server — локальный stateless MCP server с synthetic order `1001`, целыми суммами и typed `structuredContent`; он не используется в `run/replay`. Хорошая запись включена в `examples/openai_agents/recordings/good.jsonl`; она проходит обычную redaction с нулём изменений. Нет разрешения сохранять произвольный текст или подставлять удалённые секреты.

Проверяются восемь запусков: committed fixture, свежая записанная fixture, несовпадение суммы, нарушение инварианта на совпадающей unsafe fixture, пропуск eligibility, повторный refund, ошибка модели и таймаут. Все SDK-процессы demo запускаются через `tests/fixtures/no_network.py`: Python audit hook запрещает попытки network/process I/O и завершает запуск с ошибкой, даже если библиотека поймала исключение. Отдельный тест подтверждает, что сам hook работает. Это regression tripwire для данного Python example, **не OS sandbox** и не гарантия против произвольного native code. Установка зависимостей/Cargo build могут обращаться к сети; исполняемый SDK example в demo не должен даже пытаться.

Отчёты и sanitized traces сохраняются в новом `work/sdk-demo-*`. CI выполняет SDK tests и demo на Linux/macOS, загружает только отчёты. Чтобы подключить свой агент, замените локальную модель/инструкции в примере, сохранив `BlackboxMCPServer`, резервирование stdout и отключение tracing. Сетевая модель в пользовательском коде будет делать собственные запросы; AgentBlackBox не превращает её в offline модель и не перенастраивает автоматически уже созданные `MCPServerStdio`/HTTP clients.

API сверены с [официальным MCP guide Agents SDK](https://openai.github.io/openai-agents-python/mcp/), [интерфейсом Model](https://openai.github.io/openai-agents-python/ref/models/interface/) и [MCP ClientSession v1.30.0](https://github.com/modelcontextprotocol/python-sdk/blob/v1.30.0/src/mcp/client/session.py). Для этого initialization-based fixture MCP package закреплён на v1; автоматический переход на v2 discovery не выполняется. Обновление lock: `uv pip compile examples/openai_agents/requirements.in --universal --python-version 3.12 --generate-hashes --no-emit-index-url --output-file examples/openai_agents/requirements.lock`, затем повторные SDK tests/demo.

## Сборка synthetic fixtures (0.5)

```sh
mkdir -p work
blackbox fixture build --spec examples/openai_agents/refund-text.fixture.yaml --out work/refund-text.jsonl
blackbox inspect --recording work/refund-text.jsonl
# После установки optional SDK dependencies, описанной выше:
work/sdk-venv/bin/python scripts/fixture_demo.py
```

Builder принимает **авторские публичные тестовые данные**, а не live trace. Формат YAML spec v1: обязательные `origin: synthetic`, публичное `name` и упорядоченные `events`. В событии задаются `direction`, полный JSON-RPC `message` и, при необходимости, `public_strings`: точные RFC 6901 pointers **от корня message** к строкам, которые автор явно считает публичными. Остальные строки проходят обычные правила redaction; если хотя бы одно значение пришлось бы удалить, сборка завершается с ошибкой до создания output.

```yaml
schema_version: 1
origin: synthetic
name: public_refund
events:
  - direction: client_to_server
    public_strings: [/params/arguments/order_id]
    message:
      jsonrpc: '2.0'
      id: refund
      method: tools/call
      params: {name: issue_refund, arguments: {order_id: ORDER-DEMO-1001}}
  - direction: server_to_client
    public_strings: [/result/structuredContent/reference]
    message:
      jsonrpc: '2.0'
      id: refund
      result: {content: [], structuredContent: {refunded: true, reference: REFUND-DEMO-1}}
```

Полный SDK-пример с initialize, discovery, eligibility, лимитом суммы и текстовой причиной находится в `examples/openai_agents/refund-text.fixture.yaml`. Его собранный JSONL включён в `recordings/refund-text.jsonl`, suite — `refund-text.yaml`. Проверка готового примера:

```sh
blackbox run --suite examples/openai_agents/refund-text.yaml -- "$PWD/work/sdk-venv/bin/python" "$PWD/examples/openai_agents/refund_agent.py" --text
```

При сборке своего файла укажите его в `case.recording` suite (путь относительно YAML suite). `fixture_demo.py` делает это автоматически в новом `work/fixture-demo-*`: собирает свежую fixture из YAML, проверяет соответствие включённому примеру и запускает SDK без original server. Дополнительно проверяются другая сумма, неожиданный приватный текст и совпадающая unsafe fixture, которая обязана нарушить `refund_within_limit`. Все SDK-процессы demo по-прежнему проходят offline audit tripwire.

Правила сборки:

- Сначала полностью проверяются YAML, JSON-RPC envelope, typed ID correlation, завершённость запросов и совместимость со strict replay. Затем создаётся только **новый** файл, на Unix с `0600`. Existing output, symlink или совпадение output/spec не перезаписываются. Ошибки содержат фиксированную причину без payload; код ошибки — 2, успех — 0. Builder не запускает процессы и не имеет network API.
- ID автора заменяются aliases `r-<request_sequence>`; числовой `1` и строковый `"1"` различаются, ID можно повторить после завершения. Порядок событий/повторов сохраняется. Request ID не является public declaration.
- Public declarations не могут переопределять sensitive keys или известные secret-переменные окружения длиной от четырёх символов. `[REDACTED]` запрещён даже в явно объявленном тексте. Wildcards, неверные/повторные pointers, ссылки не на строки, неизвестные поля, YAML anchors/aliases/includes/tags/merge keys и executable fields запрещены. Нет environment interpolation, import live recordings или secret substitution.
- Spec до 1 MiB, 1..4096 событий, depth 24, до 128 public declarations по 256 bytes на событие. Frame до 1 MiB, итоговый JSONL до 64 MiB. Проверяется envelope/correlation; полная MCP/tool JSON Schema conformance не заявляется.

**JSONL schema v2** содержит `provenance` в каждой строке: `kind: synthetic`, `name`, `public_strings`. Время авторского события равно 0, новый UUID связывает одну сборку. Это иной формат относительно YAML spec v1. Reader продолжает принимать обычный JSONL v1; неизвестные/смешанные версии, отсутствующая или несогласованная provenance отклоняются. `inspect` выводит `origin`, `fixture_name`, `fixture_session_id` без payload. Старый CLI, понимающий только schema v1, не прочитает v2.

В `run` на v2 запись нового выполнения имеет `kind: synthetic_observation`, новый session UUID и ссылку `fixture_session_id` на baseline. Объявленный текст сохраняется **только после точного совпадения полного сообщения с ожидаемым событием**, кроме верхнего request ID; Recorder повторно проверяет это условие. Разрешение действует только на объявленные пути этого события. При несовпадении весь запрос получает обычную redaction, даже если некоторые его поля совпали. Assertions проверяют новые наблюдения из памяти, сохранённый файл сверяется с ними. Совпадающая fixture может быть бизнес-ошибочной: replay match не заменяет assertions.

Provenance — структурно проверяемое **заявление автора**, не подпись и не гарантия отсутствия неизвестных секретов. Указывайте только публичные вымышленные значения; данные, ошибочно объявленные публичными, могут попасть на диск. Пользователь, способный переписать файл, может подделать и его metadata. Числа/имена ключей не являются универсальным защищённым каналом. Обычный live `record` не использует эти разрешения и продолжает создавать schema v1 с консервативной redaction. Простая отметка synthetic внутри MCP-сообщения не меняет его политику сохранения.

## Reference-agent и пилот (0.6)

Готовый пользовательский агент и локальная LLM не требуются. `reference-agent/agent.py` — отдельная программа возврата заказа: настоящий SDK `Agent`/`Runner` с `OpenAIResponsesModel`, существующим inherited-stdio MCP adapter и инструкциями обработки публичного запроса. Решения по tools в live режиме принимает облачная модель; MCP-инструменты обслуживаются только локальным strict mock. В Rust replay/proxy не добавлены model clients или network API.

```sh
mkdir -p work
python3 -m venv work/reference-venv
work/reference-venv/bin/python -m pip install --no-cache-dir --only-binary=:all: --require-hashes -r reference-agent/requirements.txt
work/reference-venv/bin/python reference-agent/pilot.py
work/reference-venv/bin/python -W error::ResourceWarning -m unittest discover -s reference-agent/tests -v
```

По умолчанию pilot offline: официальный Responses HTTP-клиент использует только `httpx2.MockTransport` в памяти. Тестовый провайдер выбирает canned actions из реально полученной истории MCP results; исходный сервер не запускается. Вся agent-программа находится под прежним Python audit tripwire, запрещающим network/process attempts, включая atexit. Это проверка API serialization, SDK/tool loop, fixtures и бизнес-инвариантов; **она не измеряет качество LLM и не доказывает правильность промпта**.

Восемь кейсов: approved refund, сумма ровно на лимите, один цент, отсутствующий заказ, ineligible order, превышенный лимит, нулевая сумма и нулевая доступная сумма. `catalog.py` задаёт публичный user input и отдельно ожидаемые calls; модели передаются только order ID, запрошенная сумма и reason. Eligibility/limit поступают через MCP. Каждый source spec явно помечен synthetic и содержит public declarations. Pilot компилирует выбранные `fixtures/*.fixture.yaml` через Rust builder, создаёт suite, запускает `blackbox run` и сохраняет новую наблюдаемую сессию каждого trial.

Результаты находятся в новом `work/reference-agent-*`: `report.json` — неизменённый отчёт core runner, `report.xml` — JUnit из того же результата без повторного запуска, `pilot.json` — режим, лимиты, количества outcomes и per-trial status. Exit codes 0/1/2 сохраняют значение успех/регрессия/ошибка. `--out` принимает только новый каталог. Повторы и выбор кейсов:

```sh
work/reference-venv/bin/python reference-agent/pilot.py --case approved --repeats 3 --request-budget 12
work/reference-venv/bin/python reference-agent/pilot.py --case approved --fault skip_eligibility
```

Вторая команда намеренно должна завершиться с exit 1. Fault injection разрешён только offline. Тесты отдельно требуют отказа при пропущенной eligibility, чрезмерной сумме и duplicate refund, проверяют совпадающую unsafe fixture с assertion failure, model/API errors, tool error без последующего refund и SIGTERM cleanup. Это отрицательные пробы работоспособности gate, не результаты настоящей LLM.

Для live-прогона отдельно настройте `OPENAI_API_KEY` в окружении и `BLACKBOX_LIVE_MODEL` на выбранный public model ID с Responses API/function tools. Ключ не передаётся в argv и не сохраняется. Затем явно включите сеть для модели:

```sh
work/reference-venv/bin/python reference-agent/pilot.py --live --model "$BLACKBOX_LIVE_MODEL" --case approved
work/reference-venv/bin/python reference-agent/pilot.py --live --model "$BLACKBOX_LIVE_MODEL" --case approved --repeats 3 --request-budget 12
```

Без ключа/модели live preflight возвращает 2 **до запуска процесса, создания артефактов и API-запросов**. Автоматического выбора модели или fallback нет. Live отправляет на `https://api.openai.com/v1/responses` инструкции, публичный synthetic input, schemas и результаты mock tools; это сетевые вызовы агента, не replay. Endpoint закреплён, environment proxy/redirects отключены, разрешены только POST Responses и три function tools. API и runner-managed model retries отключены, tracing/logging model data отключены, `store=False`. Final answer и model HTTP payloads не пишутся в отчёты. `store=False` не является обещанием нулевого хранения данных на стороне провайдера.

Лимиты: по умолчанию 4 model attempts на trial (максимум 8), 512 output tokens на запрос (128..2048), request JSON до 64 KiB, response-size check до 128 KiB после чтения, HTTP timeout 10 s и core case deadline 45 s. Общий allocated request cap — 4 по умолчанию live и 32 offline, hard maximum 64; `cases × repeats × per-trial cap` обязан укладываться в бюджет до начала работы. Повторы 1..5. `--case all` для live требует явного большего request budget. Это **не денежный лимит**, не streaming memory cap и не OS sandbox; запрос может учитываться провайдером после локальной отмены. Обычный CI никогда не включает live и не требует API secrets.

Для воспроизводимости используются pinned openai-agents 0.26.2/openai 3.63.0 и общий hashed dependency lock. OpenAI SDK автоматически пытается получить platform metadata через `uname`; небольшой `PilotOpenAI` фиксирует его per-client `_platform` cache как Unknown, включая SDK-created copies. Это изолированная зависимость от внутреннего поля закреплённой версии, проверяемая audit tests; при обновлении SDK её нужно перепроверить. Ограничения/аутентификация/HTTP transport этим не обходятся. API сверены с [официальной конфигурацией Agents SDK](https://openai.github.io/openai-agents-python/config/) и установленными pinned SDK sources.

Отдельный matrix job `Reference agent` проверяет приложение на Linux/macOS, загружает только JSON/JUnit/summary и входит в итоговый `CI`, от которого зависит delivery. В этой среде API-ключ не настроен: реализованный cloud path пока не проверен настоящим LLM-прогоном. Offline pass нельзя считать успешной оценкой модели; выбранная реальная модель может давать безопасные, но отличающиеся от strict transcript вызовы. Для оценки стабильности используйте live repeats и анализируйте outcomes без автоматического ослабления matching/rebaselining.

## Redaction и граница безопасности

По умолчанию действует консервативный allowlist. До сериализации на диск удаляются все произвольные строковые значения, в том числе tool arguments, `content.text`, error messages, URL, заголовки и вложенный JSON в строках. Чувствительные ключи (`token`, `secret`, `password`, `api_key`, `authorization`, `cookie`, `credential`, private/access keys и варианты) удаляются целиком, даже если значение — число или объект. Значения подходящих secret-переменных окружения длиной от четырёх символов дополнительно проверяются в сохраняемых строковых метках. ID всегда заменяются локальными aliases; исходные ID не сохраняются.

Остаются публичные структурные метки: JSON-RPC version, method, tool name, protocolVersion, имена/версии clientInfo/serverInfo, типы и required-поля inputSchema. Для них разрешены короткие ASCII identifiers. Имена JSON-ключей, числовые/булевы прикладные данные также сохраняются. **Не помещайте credentials в эти метки, ключи или немаркированные числовые поля.** Это не универсальный PII scanner и не защита от злонамеренного кодирования секретов в публичной структуре. Команда, аргументы запуска, окружение и stderr не записываются.

**Любое удаление данных делает всю запись непригодной для exact replay.** `inspect` показывает `replayable: false`; `replay` отказывает до чтения stdin. Нет wildcard matching, восстановления из окружения, подстановки `[REDACTED]` как ответа или флага отключения redaction. Числовой fixture `add` воспроизводится; строковый fixture `echo` работает через live proxy, но его очищенная live запись не воспроизводится. Для текстовых тестов используйте отдельный авторский synthetic spec с явными public declarations, описанный выше.

`record` запускает настоящий сервер с обычным окружением процесса и может совершать реальные операции через него. Только replay изолирован от исходного сервера. Redaction применяется к сохраняемой копии; live-клиент и live-сервер видят исходный протокол.

## Ограничения MVP

- Только UTF-8 newline-delimited stdio JSON-RPC objects, до 1 MiB на frame; batch, null/fractional IDs и строки без завершающего newline не поддерживаются.
- Proxy сохраняет legacy `initialize` и обратные server requests. Replay обратных server requests и notifications с `params.requestId` пока явно отклоняет, поскольку их ID требуют дополнительного remapping.
- Fixture использует initialization-based MCP 2025-11-25. Proxy не навязывает версию и сохраняет современный metadata/discovery трафик как JSON-RPC; полный современный lifecycle/SDK conformance не заявляется.
- Replay проверяет полный порядок событий, не моделирует состояние бизнеса и не воспроизводит время задержек. Изменение планировщика агента может привести к отказу даже при тех же вызовах.
- Запись до 64 MiB загружается в память; writer не вращает файлы. На Unix запись создаётся с правами `0600`; Windows ACL отдельно не настраивается. Сохраняются sanitized payload и sequence, а не исходное форматирование строк. Wire forwarding сохраняет исходные байты.
- В `record` на EOF закрывается stdin ребёнка, ожидается до 3 секунд, затем ребёнок принудительно завершается и reap-ится. Очистка дерева внуков и SIGTERM escalation этого proxy не реализованы; отдельный `run` использует process groups, описанные выше. Обрыв при незавершённых запросах делает запись непригодной для replay. Полностью завершённый префикс без pending-запросов неотличим от короткой сессии: отдельного commit-footer нет.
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

Изменения проходят через feature branch и PR; CI/CD уже настроен. Защита `main` на GitHub должна требовать PR, успешный check `CI`, актуальность ветки и разрешённые discussions; force push и удаление `main` запрещены. Применимость серверных ограничений к приватному репозиторию зависит от GitHub-плана; наличие workflow само по себе не включает branch protection.

Следующий продуктовый этап: выполнить live-пилот после настройки API-доступа, проверить стабильность выбранной модели и подключить конкретный пользовательский SDK-проект; отдельно спроектировать opt-in OS sandbox. Более гибкий replay, автоматическое извлечение данных из live traces и расширение public-data policy требуют отдельного дизайна.
