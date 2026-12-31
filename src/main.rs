mod config;
mod scheduler;
mod store;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use chrono::{Datelike, Local, NaiveDate, TimeDelta};
use teloxide::payloads::{AnswerCallbackQuery, AnswerCallbackQuerySetters};
use teloxide::prelude::*;
use teloxide::requests::{JsonRequest, Request};
use teloxide::types::{InlineKeyboardButton, InlineKeyboardButtonKind, InlineKeyboardMarkup};
use teloxide::utils::command::BotCommands;
use tracing::{debug, error, info};
use tracing_subscriber::EnvFilter;

use config::Config;
use store::{Store, TS_FORMAT};

#[derive(BotCommands, Clone, Debug)]
#[command(rename_rule = "lowercase")]
enum Command {
    #[command(description = "привязать бота к этому чату")]
    Start,
    #[command(description = "записи за сегодня")]
    Today,
    #[command(description = "расписание опросов")]
    Schedule,
    #[command(description = "записи за неделю")]
    Week,
    #[command(description = "пауза до даты: /pause ДД.ММ")]
    Pause,
    #[command(description = "снять паузу досрочно")]
    Resume,
}

/// Срок нажатия кнопок подтверждения долгой паузы.
const CONFIRM_TTL_SECS: i64 = 5 * 60;
/// После этого срока пауза считается долгой и требует подтверждения кнопками.
const LONG_PAUSE_DAYS: i64 = 30;

/// Чаты, где `/pause` без аргумента ждёт дату следующим сообщением (TTL — 5 минут).
/// Состояние намеренно в памяти: рестарт = просто повторить `/pause`.
static PENDING_PAUSE: OnceLock<Mutex<HashMap<i64, Instant>>> = OnceLock::new();

fn pending_set(chat_id: i64) {
    PENDING_PAUSE
        .get_or_init(Default::default)
        .lock()
        .expect("pending mutex poisoned")
        .insert(chat_id, Instant::now());
}

/// Снимает и возвращает флаг ожидания даты; просроченный флаг молча сбрасывает.
fn pending_take(chat_id: i64) -> bool {
    let mut map = PENDING_PAUSE
        .get_or_init(Default::default)
        .lock()
        .expect("pending mutex poisoned");
    match map.get(&chat_id) {
        Some(since) if since.elapsed().as_secs() < CONFIRM_TTL_SECS as u64 => {
            map.remove(&chat_id);
            true
        }
        Some(_) => {
            map.remove(&chat_id);
            false
        }
        None => false,
    }
}

fn pending_clear(chat_id: i64) {
    if let Some(map) = PENDING_PAUSE.get() {
        map.lock().expect("pending mutex poisoned").remove(&chat_id);
    }
}

fn help() -> String {
    Command::descriptions().to_string()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    let cfg = Config::from_env()?;
    let store = Arc::new(Store::open(&cfg.db_path)?);
    let bot = Bot::from_env();
    bot.set_my_commands(Command::bot_commands()).await?;

    info!(db = %cfg.db_path, work_start = cfg.work_start, work_end = cfg.work_end, "bot started");
    tokio::spawn(scheduler::run(bot.clone(), cfg.clone(), store.clone()));

    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .branch(dptree::entry().filter_command::<Command>().endpoint(on_command))
                .branch(dptree::endpoint(on_message)),
        )
        .branch(Update::filter_edited_message().endpoint(on_edit))
        .branch(Update::filter_callback_query().endpoint(on_callback));
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![store, Arc::new(cfg)])
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;

    Ok(())
}

fn is_owner(store: &Store, chat_id: i64, claim: bool) -> bool {
    let owner = if claim {
        store.claim_owner(chat_id).map(Some)
    } else {
        store.owner()
    };
    match owner {
        Ok(Some(id)) => id == chat_id,
        Ok(None) => false,
        Err(e) => {
            error!("failed to read owner: {e}");
            false
        }
    }
}

async fn on_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    store: Arc<Store>,
    cfg: Arc<Config>,
) -> ResponseResult<()> {
    debug!(chat_id = msg.chat.id.0, ?cmd, "command");
    if !is_owner(&store, msg.chat.id.0, matches!(cmd, Command::Start)) {
        return Ok(());
    }
    // `/pause` может отвечать inline-клавиатурой — отдельный путь отправки.
    if let Command::Pause = cmd {
        let arg = msg
            .text()
            .unwrap_or_default()
            .split_once(' ')
            .map_or("", |(_, rest)| rest.trim());
        let (text, markup) = if arg.is_empty() {
            // Тап по подсказке отправляет `/pause` сразу — ждём дату следующим
            // сообщением; не-дата запишется как работа (см. on_message).
            pending_set(msg.chat.id.0);
            (
                "Введите дату паузы: ДД.ММ или ГГГГ-ММ-ДД (до даты включительно).\nНераспознанное сообщение отменит простановку.".to_string(),
                None,
            )
        } else {
            match parse_pause_date(arg) {
                Some(date) => pause_for_date(&store, date),
                None => (
                    "Не понял дату. Формат: ДД.ММ или ГГГГ-ММ-ДД".to_string(),
                    None,
                ),
            }
        };
        let mut req = bot.send_message(msg.chat.id, text);
        if let Some(markup) = markup {
            req = req.reply_markup(markup);
        }
        req.await?;
        return Ok(());
    }
    let reply = match cmd {
        Command::Start => format!("Привязан к этому чату.\n{}", help()),
        Command::Today => today(&store),
        Command::Schedule => match store.paused_until() {
            Ok(until) => scheduler::describe(&cfg, until.as_deref()),
            Err(e) => {
                error!("failed to read pause status: {e}");
                format!("{}\nСтатус паузы недоступен", scheduler::describe(&cfg, None))
            }
        },
        Command::Week => week(&store),
        Command::Resume => {
            pending_clear(msg.chat.id.0);
            match store.paused_until() {
                Err(e) => format!("Ошибка чтения паузы: {e}"),
                Ok(None) => "Пауза не активна".to_string(),
                Ok(Some(_)) => match store.resume() {
                    Ok(()) => "Пауза снята".to_string(),
                    Err(e) => format!("Ошибка снятия паузы: {e}"),
                },
            }
        }
        Command::Pause => unreachable!(),
    };
    bot.send_message(msg.chat.id, fit_message(reply)).await?;
    Ok(())
}

/// Разбор аргумента `/pause`: `ГГГГ-ММ-ДД` или `ДД.ММ` (этого года; chrono не
/// разбирает неполные даты в NaiveDate, поэтому `ДД.ММ` парсим вручную). Дата
/// сегодня или в прошлом переносится на следующий год.
fn parse_pause_date(arg: &str) -> Option<NaiveDate> {
    let today = Local::now().date_naive();
    let date = if let Ok(d) = NaiveDate::parse_from_str(arg, "%Y-%m-%d") {
        d
    } else {
        let mut it = arg.split('.');
        match (it.next(), it.next(), it.next()) {
            (Some(d), Some(m), None) => {
                let (Ok(day), Ok(month)) = (d.parse::<u32>(), m.parse::<u32>()) else {
                    return None;
                };
                NaiveDate::from_ymd_opt(today.year(), month, day)?
            }
            _ => return None,
        }
    };
    if date <= today {
        // Перенос на следующий год; 29.02 в невисокосный — невалидная дата.
        NaiveDate::from_ymd_opt(date.year() + 1, date.month(), date.day())
    } else {
        Some(date)
    }
}

/// Пауза до `date`: короткая (≤ 30 дней) ставится сразу, длинная — только после
/// подтверждения кнопками (бессостоятельно: срок и дата зашиты в callback-data).
fn pause_for_date(store: &Store, date: NaiveDate) -> (String, Option<InlineKeyboardMarkup>) {
    let days = (date - Local::now().date_naive()).num_days();
    let pretty = date.format("%d.%m.%Y").to_string();
    if days > LONG_PAUSE_DAYS {
        let until = date.format("%Y-%m-%d").to_string();
        let deadline = Local::now().timestamp() + CONFIRM_TTL_SECS;
        let markup = InlineKeyboardMarkup::new(vec![
            vec![InlineKeyboardButton::new(
                "✅ Поставить паузу",
                InlineKeyboardButtonKind::CallbackData(format!("pc:{deadline}:{until}")),
            )],
            vec![InlineKeyboardButton::new(
                "❌ Отменить",
                InlineKeyboardButtonKind::CallbackData(format!("pcx:{deadline}")),
            )],
        ]);
        return (
            format!("Пауза получится {days} дн. (до {pretty}). Подтвердите в течение 5 минут:"),
            Some(markup),
        );
    }
    match store.set_pause(&date.format("%Y-%m-%d").to_string()) {
        Ok(()) => (format!("Пауза до {pretty}. Снять досрочно: /resume"), None),
        Err(e) => (format!("Ошибка установки паузы: {e}"), None),
    }
}

/// Кнопки подтверждения долгой паузы: `pc:<дедлайн>:<дата>` — поставить,
/// `pcx:<дедлайн>` — отменить. Состояния в памяти нет: всё в callback-data.
async fn on_callback(bot: Bot, query: CallbackQuery, store: Arc<Store>) -> ResponseResult<()> {
    let Some(data) = query.data.clone() else {
        return Ok(());
    };
    debug!(?data, "callback");
    // Ответ на callback обязателен, иначе в клиенте остаётся спиннер.
    let answer = |text: Option<&str>, alert: bool| {
        let mut q = AnswerCallbackQuery::new(query.id.clone());
        if let Some(text) = text {
            q = q.text(text);
        }
        if alert {
            q = q.show_alert(true);
        }
        q
    };
    let expired = |deadline: i64| Local::now().timestamp() > deadline;

    let Some(msg) = query.message.as_ref() else {
        // None возможен только в inline-режиме; chat id unknown, отправить некуда.
        let _ = JsonRequest::new(bot, answer(Some("Откройте /pause вручную"), true))
            .send()
            .await;
        return Ok(());
    };
    let chat_id = msg.chat().id;
    let msg_id = msg.id();

    if !is_owner(&store, chat_id.0, false) {
        let _ = JsonRequest::new(bot, answer(None, false)).send().await;
        return Ok(());
    }

    // `pc:<дедлайн>:<дата>` — поставить; `pcx:<дедлайн>` — отменить.
    let (deadline, until) = if let Some(rest) = data.strip_prefix("pc:") {
        let mut parts = rest.splitn(2, ':');
        (
            parts.next().and_then(|s| s.parse::<i64>().ok()),
            parts.next().map(str::to_string),
        )
    } else if let Some(rest) = data.strip_prefix("pcx:") {
        (rest.parse::<i64>().ok(), None)
    } else {
        (None, None)
    };
    if deadline.is_none_or(&expired) {
        let _ = JsonRequest::new(
            bot,
            answer(Some("Пауза устарела, введите /pause заново"), true),
        )
        .send()
        .await;
        return Ok(());
    }

    let text = match until {
        Some(until) => match store.set_pause(&until) {
            Ok(()) => format!(
                "Пауза до {}. Снять досрочно: /resume",
                NaiveDate::parse_from_str(&until, "%Y-%m-%d")
                    .map(|d| d.format("%d.%m.%Y").to_string())
                    .unwrap_or(until)
            ),
            Err(e) => format!("Ошибка установки паузы: {e}"),
        },
        None => "Подтверждение отменено".to_string(),
    };
    if let Err(e) = JsonRequest::new(bot.clone(), answer(None, false))
        .send()
        .await
    {
        error!("failed to answer callback: {e}");
    }
    // Пустая клавиатура снимает кнопки, чтобы их нельзя было нажать повторно.
    if let Err(e) = bot
        .edit_message_text(chat_id, msg_id, text)
        .reply_markup(InlineKeyboardMarkup::default())
        .await
    {
        error!("failed to edit confirmation message: {e}");
    }
    Ok(())
}

async fn on_message(bot: Bot, msg: Message, store: Arc<Store>) -> ResponseResult<()> {
    let Some(text) = msg.text() else {
        return Ok(());
    };
    debug!(chat_id = msg.chat.id.0, msg_id = msg.id.0, len = text.len(), "message");
    if !is_owner(&store, msg.chat.id.0, false) {
        return Ok(());
    }

    let reply = if text.starts_with('/') {
        help()
    } else if pending_take(msg.chat.id.0) {
        // Ждали дату после `/pause`: дата ставит паузу; не-дата отменяет
        // простановку (записью НЕ считается) и просит повторить.
        match parse_pause_date(text) {
            Some(date) => {
                let (reply, markup) = pause_for_date(&store, date);
                let mut req = bot.send_message(msg.chat.id, reply);
                if let Some(markup) = markup {
                    req = req.reply_markup(markup);
                }
                req.await?;
                return Ok(());
            }
            None => {
                "Не понял дату — простановка паузы отменена. Повторите: /pause".to_string()
            }
        }
    } else {
        match store.add(&Local::now().format(TS_FORMAT).to_string(), text, msg.id.0) {
            Ok(()) => "✓".to_string(),
            Err(e) => format!("Ошибка записи: {e}"),
        }
    };
    bot.send_message(msg.chat.id, reply).await?;
    Ok(())
}

async fn on_edit(bot: Bot, msg: Message, store: Arc<Store>) -> ResponseResult<()> {
    let Some(text) = msg.text() else {
        return Ok(());
    };
    debug!(chat_id = msg.chat.id.0, msg_id = msg.id.0, len = text.len(), "edit");
    if text.starts_with('/') || !is_owner(&store, msg.chat.id.0, false) {
        return Ok(());
    }
    let reply = match store.update(msg.id.0, text) {
        Ok(true) => "✎ обновлено".to_string(),
        Ok(false) => return Ok(()),
        Err(e) => format!("Ошибка записи: {e}"),
    };
    bot.send_message(msg.chat.id, reply).await?;
    Ok(())
}

fn today(store: &Store) -> String {
    let start = Local::now().format("%Y-%m-%d 00:00:00").to_string();
    match store.since(&start) {
        Ok(entries) if entries.is_empty() => "Сегодня записей нет".to_string(),
        Ok(entries) => entries
            .iter()
            .map(|(ts, text)| format!("{} — {text}", &ts[11..16]))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => format!("Ошибка чтения: {e}"),
    }
}

/// Telegram rejects messages over 4096 UTF-16 code units; cuts at a line boundary.
fn fit_message(text: String) -> String {
    const MAX_LEN: usize = 4096;
    const SUFFIX: &str = "\n… обрезано";
    if text.encode_utf16().count() <= MAX_LEN {
        return text;
    }
    let budget = MAX_LEN - SUFFIX.encode_utf16().count();
    let mut len = 0;
    let mut end = 0;
    for (i, c) in text.char_indices() {
        len += c.len_utf16();
        if len > budget {
            break;
        }
        end = i + c.len_utf8();
    }
    let cut = text[..end].rfind('\n').unwrap_or(end);
    format!("{}{SUFFIX}", &text[..cut])
}

fn week(store: &Store) -> String {
    let now = Local::now();
    let monday = now - TimeDelta::days(now.weekday() as i64);
    let start = monday.format("%Y-%m-%d 00:00:00").to_string();
    match store.since(&start) {
        Ok(entries) if entries.is_empty() => "За неделю записей нет".to_string(),
        Ok(entries) => entries
            .iter()
            .map(|(ts, text)| format!("{} — {text}", &ts[..19]))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => format!("Ошибка чтения: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pause_date_iso_future_stays() {
        let future = Local::now().date_naive() + TimeDelta::days(10);
        assert_eq!(
            parse_pause_date(&future.format("%Y-%m-%d").to_string()),
            Some(future)
        );
    }

    #[test]
    fn parse_pause_date_day_month() {
        let d = parse_pause_date("25.12").expect("25.12 валидно");
        assert_eq!(d.format("%d.%m").to_string(), "25.12");
    }

    #[test]
    fn parse_pause_date_past_rolls_to_next_year() {
        // 01.01 этого года уже прошёл (кроме самого 01.01) → следующий год.
        let today = Local::now().date_naive();
        if today > NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap() {
            let d = parse_pause_date("01.01").expect("01.01 валидно");
            assert_eq!(d.year(), today.year() + 1);
        }
    }

    #[test]
    fn parse_pause_date_invalid() {
        assert!(parse_pause_date("чепуха").is_none());
        assert!(parse_pause_date("32.13").is_none());
        assert!(parse_pause_date("2026-13-01").is_none());
    }

    #[test]
    fn pause_for_date_short_sets_immediately() {
        let store = Store::open(":memory:").unwrap();
        let date = Local::now().date_naive() + TimeDelta::days(10);
        let (text, markup) = pause_for_date(&store, date);
        assert!(markup.is_none(), "короткая пауза — без кнопок");
        assert!(text.contains("Пауза до"), "{text}");
        assert_eq!(
            store.paused_until().unwrap(),
            Some(date.format("%Y-%m-%d").to_string())
        );
    }

    #[test]
    fn pause_for_date_long_asks_confirmation() {
        let store = Store::open(":memory:").unwrap();
        let date = Local::now().date_naive() + TimeDelta::days(60);
        let (text, markup) = pause_for_date(&store, date);
        assert!(markup.is_some(), "длинная пауза — кнопки подтверждения");
        assert!(text.contains("Подтвердите"), "{text}");
        assert!(store.paused_until().unwrap().is_none(), "без подтверждения пауза не ставится");
    }

    #[test]
    fn pending_flag_take_once() {
        let chat = -999_001;
        pending_clear(chat);
        assert!(!pending_take(chat), "без /pause ожидания нет");
        pending_set(chat);
        assert!(pending_take(chat), "первое сообщение забирает флаг");
        assert!(!pending_take(chat), "повторно флаг не активен");
        pending_clear(chat);
    }
}
