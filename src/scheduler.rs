use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, TimeZone, Timelike, Weekday};
use teloxide::prelude::*;
use tracing::{debug, error};

use crate::config::Config;
use crate::store::{Store, TS_FORMAT};

pub async fn run(bot: Bot, cfg: Config, store: Arc<Store>) {
    loop {
        let now = Local::now();
        tokio::time::sleep(Duration::from_secs(60 - now.second() as u64)).await;

        let now = Local::now();
        send_weekly_report_if_due(&bot, &cfg, &store, now).await;

        if !should_prompt(now, &cfg) {
            continue;
        }
        match store.paused_until() {
            Ok(Some(until)) if pause_active(now, &until) => {
                debug!(until, "paused, skipping prompt");
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                error!("failed to read pause status: {e}");
                continue;
            }
        }
        match store.owner() {
            Ok(Some(owner)) => {
                debug!(owner, "sending prompt");
                if let Err(e) = bot.send_message(ChatId(owner), "Что сделал?").await {
                    error!("failed to send prompt: {e}");
                }
            }
            Ok(None) => debug!("no owner, skipping prompt"),
            Err(e) => error!("failed to read owner: {e}"),
        }
    }
}

pub fn describe(cfg: &Config, paused_until: Option<&str>) -> String {
    let hours = (cfg.work_start..=cfg.work_end)
        .step_by(cfg.interval_hours as usize)
        .map(|h| format!("{h:02}:00"))
        .collect::<Vec<_>>();
    if hours.is_empty() {
        return "Опросы отключены".to_string();
    }
    let mut text = format!("Пн–Пт: {}", hours.join(", "));
    match paused_until.filter(|u| pause_active(Local::now(), u)) {
        Some(until) => text += &format!("\nПауза до {}", format_pause_date(until)),
        None => {
            if let Some(next) = next_prompt(Local::now(), cfg) {
                text += &format!("\nСледующий: {}", next.format("%d.%m %H:%M"));
            }
        }
    }
    text
}

/// Пауза активна, если сегодня не позже включительной даты `until` (`ГГГГ-ММ-ДД`).
fn pause_active(now: DateTime<Local>, until: &str) -> bool {
    match NaiveDate::parse_from_str(until, "%Y-%m-%d") {
        Ok(date) => now.date_naive() <= date,
        Err(e) => {
            error!(until, "invalid pause date: {e}");
            false
        }
    }
}

/// `ГГГГ-ММ-ДД` → `ДД.ММ.ГГГГ`; нераспознанное значение показываем как есть.
fn format_pause_date(until: &str) -> String {
    match NaiveDate::parse_from_str(until, "%Y-%m-%d") {
        Ok(date) => date.format("%d.%m.%Y").to_string(),
        Err(_) => until.to_string(),
    }
}

fn next_prompt<Tz: TimeZone>(now: DateTime<Tz>, cfg: &Config) -> Option<DateTime<Tz>> {
    let hour = now.with_minute(0)?.with_second(0)?.with_nanosecond(0)?;
    (1..=24 * 7)
        .map(|i| hour.clone() + TimeDelta::hours(i))
        .find(|t| should_prompt(t.clone(), cfg))
}

fn should_prompt<Tz: TimeZone>(now: DateTime<Tz>, cfg: &Config) -> bool {
    let weekday = !matches!(now.weekday(), Weekday::Sat | Weekday::Sun);
    let hour = now.hour();
    weekday
        && now.minute() == 0
        && (cfg.work_start..=cfg.work_end).contains(&hour)
        && (hour - cfg.work_start).is_multiple_of(cfg.interval_hours)
}

fn start_of_week(now: DateTime<Local>) -> DateTime<Local> {
    now - TimeDelta::days(now.weekday() as i64)
}

/// Последний пятничный опрос и крайний срок отчёта (не позже конца пятницы).
fn weekly_report_window(
    now: DateTime<Local>,
    cfg: &Config,
) -> Option<(DateTime<Local>, DateTime<Local>)> {
    if now.weekday() != Weekday::Fri {
        return None;
    }
    if cfg.work_end < cfg.work_start {
        return None;
    }
    let last = cfg.work_end - (cfg.work_end - cfg.work_start) % cfg.interval_hours;
    let prompt = now.date_naive().and_hms_opt(last, 0, 0)?;
    let deadline = (prompt + TimeDelta::hours(cfg.weekly_delay_hours as i64))
        .min(now.date_naive().and_hms_opt(23, 59, 0)?);
    Some((
        Local.from_local_datetime(&prompt).earliest()?,
        Local.from_local_datetime(&deadline).earliest()?,
    ))
}

/// Отчёт уходит после ответа на последний опрос и паузы `weekly_quiet_minutes`,
/// а без ответа — в крайний срок. Пустая неделя (ни одной записи с понедельника)
/// отчёта не получает — так молчание в отпуск/паузу получается автоматически.
fn weekly_report_due(now: DateTime<Local>, cfg: &Config, store: &Store) -> bool {
    let Some((prompt, deadline)) = weekly_report_window(now, cfg) else {
        return false;
    };
    if now < prompt {
        return false;
    }
    // Граница — полночь понедельника: `start_of_week` сохраняет время суток.
    let week_start = start_of_week(now).format("%Y-%m-%d 00:00:00").to_string();
    match store.last_ts_since(&week_start) {
        Ok(None) => return false,
        Ok(Some(_)) => {}
        Err(e) => {
            error!("failed to read week entries for weekly report: {e}");
            return false;
        }
    }
    if now >= deadline {
        return true;
    }
    let quiet_since = (now - TimeDelta::minutes(cfg.weekly_quiet_minutes as i64))
        .format(TS_FORMAT)
        .to_string();
    match store.last_ts_since(&prompt.format(TS_FORMAT).to_string()) {
        Ok(Some(ts)) => ts <= quiet_since,
        Ok(None) => false,
        Err(e) => {
            error!("failed to read last entry for weekly report: {e}");
            false
        }
    }
}

async fn send_weekly_report_if_due(bot: &Bot, cfg: &Config, store: &Arc<Store>, now: DateTime<Local>) {
    if weekly_report_window(now, cfg).is_none_or(|(prompt, _)| now < prompt) {
        return;
    }
    let week_key = start_of_week(now).format("%Y-%m-%d").to_string();
    match store.weekly_sent(&week_key) {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            error!("failed to check weekly report status: {e}");
            return;
        }
    }
    if !weekly_report_due(now, cfg, store) {
        return;
    }
    let owner = match store.owner() {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            debug!("no owner, skipping weekly report");
            return;
        }
        Err(e) => {
            error!("failed to read owner for weekly report: {e}");
            return;
        }
    };
    let report = crate::fit_message(format!("Недельный отчёт\n{}", crate::week(store)));
    debug!(owner, "sending weekly report");
    if let Err(e) = bot.send_message(ChatId(owner), report).await {
        error!("failed to send weekly report: {e}");
        return;
    }
    if let Err(e) = store.mark_weekly_sent(&week_key, &now.format(TS_FORMAT).to_string()) {
        error!("failed to mark weekly report sent: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            db_path: ":memory:".into(),
            work_start: 10,
            work_end: 19,
            interval_hours: 2,
            weekly_delay_hours: 3,
            weekly_quiet_minutes: 15,
        }
    }

    #[test]
    fn pause_active_inclusive_boundary() {
        // Пауза «до 01.08» включительно: 01.08 активна, 02.08 — нет.
        let day = Local.with_ymd_and_hms(2026, 8, 1, 12, 0, 0).unwrap();
        assert!(pause_active(day, "2026-08-01"), "сегодня == until → активна");
        assert!(
            pause_active(day - TimeDelta::days(1), "2026-08-01"),
            "день до until → активна"
        );
        assert!(
            !pause_active(day + TimeDelta::days(1), "2026-08-01"),
            "день после until → не активна"
        );
    }

    #[test]
    fn empty_week_gets_no_report() {
        // Пятница 31.07.2026 после крайнего срока (21:00); записей нет.
        let store = Store::open(":memory:").unwrap();
        let fri = Local.with_ymd_and_hms(2026, 7, 31, 23, 59, 0).unwrap();
        assert!(!weekly_report_due(fri, &cfg(), &store));
    }

    #[test]
    fn monday_morning_entry_counts_for_report() {
        // Запись в понедельник 09:30 — раньше любого «часового» boundary:
        // граница недели обязана быть полуночью, иначе неделя ложно пуста.
        let store = Store::open(":memory:").unwrap();
        store.add("2026-07-27 09:30:00", "работа", 1).unwrap();
        let fri = Local.with_ymd_and_hms(2026, 7, 31, 23, 59, 0).unwrap();
        assert!(weekly_report_due(fri, &cfg(), &store));
    }
}
