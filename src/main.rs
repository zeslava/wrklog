mod config;
mod scheduler;
mod store;

use std::sync::Arc;

use chrono::{Datelike, Local, TimeDelta};
use teloxide::prelude::*;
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
        .branch(Update::filter_edited_message().endpoint(on_edit));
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
    let reply = match cmd {
        Command::Start => format!("Привязан к этому чату.\n{}", help()),
        Command::Today => today(&store),
        Command::Schedule => scheduler::describe(&cfg),
        Command::Week => week(&store),
    };
    bot.send_message(msg.chat.id, fit_message(reply)).await?;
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
