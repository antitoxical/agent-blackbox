# AgentBlackBox

Локальное регрессионное тестирование AI-агентов через MCP: запись вызовов инструментов, строгое воспроизведение и проверка бизнес-инвариантов перед релизом.

Например: агент обязан проверить право на возврат, вернуть сумму в пределах лимита и не выполнить возврат дважды. AgentBlackBox позволяет обнаружить нарушение этих правил в CI.

Рабочий MVP на Rust. Записи хранятся в JSONL; сервер и база данных для их хранения не нужны.

## Как работает

1. Подготовьте запись MCP-сессии или авторский synthetic fixture с публичными тестовыми данными.
2. Запустите агента против локального mock-сервера, который воспроизводит ожидаемые ответы инструментов.
3. Проверьте фактические вызовы по YAML-правилам и получите текстовый, JSON или JUnit-отчёт.

## Быстрый запуск

Нужны Rust/Cargo — версия закреплена в [rust-toolchain.toml](rust-toolchain.toml) — и Python 3 для демо. Первая сборка загружает зависимости.

```sh
cargo build --locked --bins
python3 scripts/runner_demo.py
```

Демо запускает отдельного агента, принимает правильный сценарий и обнаруживает намеренные ошибки, сбой и зависание. Итоговый `PASS` означает, что ожидаемые проблемы выявлены. Отчёты и очищенные записи появятся в новом `work/run-demo-*`.

**Локальная LLM и API-ключ для этого демо не нужны.**

## CLI

После сборки CLI находится в `target/debug/blackbox` (или в `CARGO_TARGET_DIR`, если он задан). Для установки команды `blackbox`:

```sh
cargo install --path . --bin blackbox --locked
```

| Команда | Назначение |
| --- | --- |
| `blackbox record --out session.jsonl -- <command> [args]` | Stdio MCP proxy: запустить сервер и записать обмен. |
| `blackbox replay --recording session.jsonl` | Обслуживать MCP-клиента только локальной записью. |
| `blackbox inspect --recording session.jsonl` | Показать метаданные и готовность записи к replay. |
| `blackbox fixture build --spec fixture.yaml --out synthetic.jsonl` | Собрать публичные тестовые данные в JSONL. |
| `blackbox test --suite examples/refund.yaml` | Проверить инварианты готовых записей. |
| `blackbox run --suite examples/refund.yaml -- ./scripts/refund_agent.py` | Запустить агента с mock-инструментами и проверить новую запись. |

Для `test` и `run`: формат отчёта — `--format json` или `--format junit`, сохранение — `--out <new-file>`. Коды выхода: **0** — успех, **1** — регрессия, **2** — ошибка выполнения или конфигурации. Файлы записей и отчётов создаются без перезаписи существующих.

Агент для `run` должен читать MCP-ответы из stdin и писать только JSON-RPC в stdout. Для OpenAI Agents SDK есть [готовый адаптер](examples/openai_agents/stdio_mcp.py). Параметры команд: `blackbox <command> --help`.

## Пример на настоящем SDK

[Reference-agent](reference-agent/agent.py) использует OpenAI Agents SDK и восемь сценариев возврата заказа:

```sh
mkdir -p work
python3 -m venv work/reference-venv
work/reference-venv/bin/python -m pip install --no-cache-dir --only-binary=:all: --require-hashes -r reference-agent/requirements.txt
work/reference-venv/bin/python reference-agent/pilot.py
```

По умолчанию ответы модели подставляются локально: это проверка SDK и бизнес-инвариантов, а не качества LLM. Создаются `report.json`, `report.xml` и `pilot.json` в новом `work/reference-agent-*`.

Облачный режим включается явно через `--live --model <model-id>` и требует `OPENAI_API_KEY`. Он делает реальные API-запросы; параметры лимитов и повторов доступны через `work/reference-venv/bin/python reference-agent/pilot.py --help`. Реальный LLM-пилот пока не выполнен.

## Важные ограничения

- Strict replay требует того же порядка и содержания сообщений, кроме верхнего request ID. Неизвестные вызовы отклоняются; исходный сервер не запускается, сетевых запросов из replay нет.
- Секреты и произвольный текст удаляются до записи. Если данные удалены, replay отказывает без подстановок. Для текстовых тестов используйте [synthetic fixture с явными публичными полями](examples/openai_agents/refund-text.fixture.yaml). Redaction не является универсальным PII-сканером.
- `record` запускает настоящий сервер, а `run` — агента. Они могут иметь побочные эффекты; OS sandbox отсутствует. Assertions проверяют вызовы после выполнения.
- Транспорт — stdio MCP. Runner поддерживает Linux/macOS; полный MCP conformance и Windows runner пока не заявляются.

## Разработка

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

CI проверяет Linux/macOS. После успешного CI в `main` собираются архивы CLI с SHA-256; ARM64-пакет cross-компилируется без запуска на Intel runner. GitHub Release и crates.io пока не используются.

Примеры: [YAML suite](examples/refund.yaml), [record/replay demo](scripts/demo.py), [refund demo](scripts/refund_demo.py), [SDK demo](scripts/openai_agents_demo.py), [fixture demo](scripts/fixture_demo.py).

Лицензия: [MIT](LICENSE).
