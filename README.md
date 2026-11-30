# DTEK Power Outage Parser

Бібліотека та боти для парсингу графіків відключень електроенергії DTEK.

## Можливості

- **Графіки всіх черг** одним запитом (зараз ДТЕК публікує черги 1.1 … 18.1; кількість і поділ визначаються автоматично)
- **Пошук за адресою**: черга будинку, аварійні/екстрені відключення та орієнтовний час відновлення (те, що сайт показує в жовтій рамці)
- **Підписки на черги та адреси** з редактором (видалення неактуальних черг)
- **Сповіщення**: зміни графіка (лише нові/змінені дні), початок/зняття/оновлення відключення за адресою, перенесення будинку в іншу чергу; зміна лише часу оновлення інформації не турбує користувача
- **Одне джерело даних**: тільки один процес опитує сайт (воркер або бот у режимі `direct`), решта читає спільну SQLite
- **Telegram бот** (HTML-розмітка, пагінація черг) і **Discord бот** (автодоповнення адрес, DM-сповіщення)

## Встановлення

### З релізів

Завантажте бінарники з [Releases](https://github.com/AlexMelanFromRingo/dtek-parse/releases).

### Збірка з коду

```bash
# Звичайна збірка
cargo build --release

# З підтримкою headless browser (100% обхід Incapsula)
cargo build --release --features browser
```

## CLI

```bash
./dtek-cli list-groups                          # черги з поточного графіка
./dtek-cli group 14.1                           # графік черги
./dtek-cli address "Дніпро" "Конотопська" 27    # черга будинку + аварійні відключення
./dtek-cli address "Дніпро" "Конотопська"       # усі будинки вулиці з чергами
./dtek-cli test-bypass                          # діагностика доступу до сайту
```

## Telegram бот

```bash
cp .env.example .env   # вкажіть TELOXIDE_TOKEN
./dtek-telegram-bot
```

**Команди:** `/start` — меню, `/groups` — графік за чергою, `/address` — пошук за адресою
(можна одразу `/address Дніпро, Конотопська, 27`), `/my` — графіки за підписками,
`/subs` — редагувати підписки, `/status` — стан бота. У приватному чаті можна просто написати адресу або номер черги.

## Discord бот

```bash
DISCORD_TOKEN=... ./dtek-discord-bot
```

**Команди:** `/dtek`, `/dtek_група`, `/dtek_адреса` (автодоповнення міста/вулиці/будинку),
`/dtek_підписки`, `/dtek_встановити`, `/dtek_моя`, `/dtek_статус`, `/dtek_очистити` (адміни).

## Режими джерела даних

| Режим | Налаштування | Хто опитує сайт |
|-------|--------------|-----------------|
| Один бот (за замовч.) | нічого | сам бот, дані в його `DATABASE_URL` |
| Воркер + боти | `dtek-schedule-service` з `SCHEDULE_DB_URL=X`; боти з `DTEK_SOURCE=db`, `SCHEDULE_DB_URL=X` | воркер |
| TG бот — джерело для DS бота | TG як зазвичай; DS з `DTEK_SOURCE=db`, `SCHEDULE_DB_URL=<БД TG бота>` | TG бот |

Пошук адрес у режимі `db` бот не робить сам: ставить запит у чергу в БД, а воркер/TG бот його виконує.

## Конфігурація

| Змінна | Опис | За замовч. |
|--------|------|------------|
| `TELOXIDE_TOKEN` / `DISCORD_TOKEN` | токен бота | — |
| `DATABASE_URL` | власна БД бота (підписки) | `sqlite:dtek_bot.db` / `sqlite:discord_bot.db` |
| `DTEK_SOURCE` | `direct` або `db` | `direct` |
| `SCHEDULE_DB_URL` | спільна БД даних ДТЕК | — |
| `SCHEDULE_REFRESH_MINUTES` | повне оновлення сторінки | `CACHE_DURATION_MINUTES` або `30` |
| `UPDATE_CHECK_MINUTES` | легка перевірка `checkDisconUpdate` | `5` |
| `ADDRESS_REFRESH_MINUTES` | оновлення вулиць із підписками на адреси | `10` |
| `STALE_GROUP_GRACE_MINUTES` | через скільки хвилин відсутності черги підписникам приходить повідомлення | `30` |

Детальна документація: `docs/` (mdBook).

## Як бібліотека

```rust
use dtek_parse::DTEKParser;

fn main() -> anyhow::Result<()> {
    let mut parser = DTEKParser::new()?;

    // Графік для однієї групи
    let schedule = parser.get_group_schedule("GPV1.1")?;
    println!("{}", schedule.format_telegram());

    // Всі групи одним запитом (ефективно!)
    let all = parser.get_all_schedules()?;
    for (group, data) in &all {
        println!("{}: {} днів", group, data.schedules.len());
    }

    Ok(())
}
```

## Доступ до сайту

Сайт захищений Incapsula. Звичайний `curl` (з власним User-Agent) проходить, а клієнти,
що видають себе за браузер без відповідного TLS-відбитка, блокуються. Тому всі запити йдуть
через `curl` зі спільним cookie-jar і CSRF-токеном сторінки. `curl-impersonate` використовується,
якщо встановлений; `--features browser` додає headless Chrome як останній варіант.

## Гілки / Branches

| Гілка | Статус | Опис |
|-------|--------|------|
| `claude/complete-rewrite-tg-ds-bots` | **АКТУАЛЬНА** | TG + DS боти, CLI, бібліотека |
| `master` | Merged | Зліто в актуальну |
| `main` | Stale | Тільки початковий коміт |
| `claude/rust-port-curl-only-xllUi` | Застаріла | Замінено повним переписуванням |
| `claude/discord-bot-final-xllUi` | Застаріла | Замінено повним переписуванням |
| `claude/main-reorganization-xllUi` | Застаріла | Стара документація |
| `claude/discord-bot-cache-xllUi` | Застаріла | Стара версія DS бота |
| `claude/analyze-outage-schedule-location-xllUi` | Архів | Legacy Python парсер |

## Ліцензія

MIT
