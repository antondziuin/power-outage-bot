# power-outage-bot

**Українська** | [English](README.en.md)

Pure-Rust Telegram-бот сповіщень про відключення електроенергії, Telegram Mini App та генератор регіональних знімків графіків для України (бекенди ДТЕК, обленерго та Power API).

## Архітектура

Репозиторій є єдиним Cargo workspace, що збирає три бінарники поверх шести бібліотечних крейтів, спільних HTML-шаблонів рендера та Telegram Mini App на чистому JS без збирачів:

| Компонент | Шлях | Призначення |
| --- | --- | --- |
| Воркер-демон і CLI | `apps/dtek-worker` | Telegram long-polling, адресні та канальні підписки, синхронізація графіків і виявлення змін, AI-асистент, операторські CLI-утиліти |
| API Telegram Mini App | `apps/dtek-webapp` | Axum HTTP-сервер для вибору адреси, налаштувань поста, студії кастомних HTML-шаблонів, живого прев’ю PNG та AI-асистента шаблонів |
| Генератор знімків | `apps/dtek-snapshot` | Headless-збір регіональних графіків, рендер PNG та публікація в git-репозиторій даних |
| Доменна логіка й автентифікація | `crates/dtek-core` | Завантаження конфігурації, моделі графіків, порівняння змін, криптографія `initData` і підписаних launch-токенів Telegram |
| Сховище SQLite | `crates/dtek-storage` | WAL-бази SQLite для підписок, історії розв’язаних графіків, чернеток, грантів і політики ретеншну |
| Мережа та Telegram | `crates/dtek-net` | Клієнт Telegram Bot API, черги й ліміти надсилання, клієнт Data API, колектори Миколаїв/ДТЕК/ОЕ, примусове проксування |
| HTML/PNG рендерер | `crates/dtek-render` | Валідатор HTML/CSS за суворим allowlist, вбудовані й кастомні рендерери шаблонів, пул `chrome-headless-shell` через CDP |
| AI та MCP клієнти | `crates/dtek-ai` | Клієнт OpenAI, Q&A-асистент на базі Power MCP із перевіркою доказів та AI-асистент студії шаблонів |
| Логіка бота | `crates/dtek-bot-logic` | Обробники команд і FSM, публікація в канали, керування спільними адресами Data API, адмін-панель |
| End-to-end тести | `crates/dtek-integration-tests` | Повностекові інтеграційні тести воркера, Mini App, рендерера, сховища та генератора знімків |
| Шаблони графіків | `templates/html/` | Вбудовані HTML/CSS/SVG/JS шаблони карток графіків (одна черга, усі черги, числові, Миколаїв) |
| Фронтенд Mini App | `web/wwwroot/` і `web/tests/` | UI Telegram Mini App (майстер адреси, налаштування поста, візуальний/кодовий редактор шаблонів) і Node-тести |

## Основні можливості

- У боті й Mini App для Миколаївщини залиште mykolaiv_obl з джерелом https://off.energy.mk.ua/. Список груп і адреси надає оператор. Усі шість графіків [eos_ua](https://github.com/oldevnet/eos_ua) залишено для звірки в Power API. Не додавайте їх до RegionSources або дозволів бота без підтвердження даних оператором.
- Відстежуйте адресу, окрему чергу або вибрані черги регіону. Для сповіщень про аварії можна налаштувати автоматичне видалення.
- У приватному чаті помічник приймає запитання про графік текстом або голосом. Він перевіряє збережену адресу чи чергу й пропонує вибір, якщо варіантів кілька.
- У шаблоні можна вибрати рамку або підкреслення змін і додати список змінених інтервалів під графіком.
- **Графічні позначки змін**: візуальне підсвічування доданих, скасованих і змінених півгодинних слотів та опціональний індикатор поточного часу як на зображеннях, так і в підписах.
- **Telegram Mini App і студія шаблонів**: інтерактивний вибір адреси, налаштування вигляду поста для кожної підписки, візуальний/кодовий HTML-редактор із живим PNG-прев’ю, суворою allowlist-валідацією та опціональним AI-асистентом.
- **Рендер через headless Chromium**: формування чітких PNG-карток через `chrome-headless-shell` по CDP без потреби в Node.js чи Playwright у рантаймі.
- **Інтеграція з Data API та MCP**: опціональне підключення до центрального сервісу Power API для спільних підписок, стрічок змін і Q&A-асистента поверх MCP.

Оператор бота може окремо ввімкнути розпізнавання голосу й пошук адрес через зовнішні сервіси. Тоді аудіо може надсилатися до AssemblyAI або через OpenRouter, а текст запиту може містити адресу. Перевірте налаштування приватності й витрат перед увімкненням цих функцій.

## Вимоги

- **Rust** (`rust-toolchain.toml` фіксує `1.100.0` з `clippy` та `rustfmt`)
- **Node.js 20+** (лише для запуску фронтенд-тестів у `web/tests/`)
- **Chromium / `chrome-headless-shell`** (у рантаймі для рендера PNG)

## Швидкий старт

1. Скопіюйте приклади конфігурацій і заповніть секрети локально (ніколи не комітьте їх):

   ```bash
   cp config/worker.example.json worker.json
   cp config/web.example.json web.json
   ```

2. Зберіть і протестуйте Rust-воркспейс:

   ```bash
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo test --locked --workspace -- --test-threads=2
   cargo build --locked --release --bins
   ```

3. Запустіть JavaScript-тести Mini App та шаблонів:

   ```bash
   node --test web/tests/*.test.cjs
   ```

4. Перевірте параметри CLI та запустіть сервіси:

   ```bash
   ./target/release/dtek-worker --help
   ./target/release/dtek-webapp --help
   ./target/release/dtek-snapshot --help
   ```

   Запуск воркера та Mini App із локальними конфігами:

   ```bash
   DTEK_CONFIG_FILE=./worker.json ./target/release/dtek-worker
   DTEK_CONFIG_FILE=./web.json ./target/release/dtek-webapp --contentRoot ./web --urls http://127.0.0.1:8091
   ```

## Розгортання

Захищені шаблони `systemd`-юнітів та приклади файлів середовища доступні тут:

- `config/worker.env.example` і `config/web.env.example`
- `deploy/systemd/dtek-bot.service.example`
- `deploy/systemd/dtek-bot-web.service.example`

## Ліцензія

Ліцензовано за **GNU General Public License v3.0 only** (`GPL-3.0-only`).
Повний текст дивіться у [`LICENSE`](./LICENSE).
