//! Text commands (PLAN §4, §8), answered with free replies.
//!
//! Commands must match the whole message, so ordinary chat ("記得帶維妮…",
//! "我是說…") never triggers them. Identity rules: read-only commands work
//! for anyone; commands that record who did something need a bound account.

use anyhow::Result;
use jiff::Timestamp;
use jiff::civil::Weekday;
use jiff::tz::TimeZone;

use crate::AppState;
use crate::domain::chores::{self, local_date};
use crate::domain::identity::{self, BindOutcome, Person};
use crate::domain::reminders::{self, CancelOutcome};
use crate::domain::{memos, quota};

#[derive(Debug, PartialEq)]
pub enum Command {
    Today,
    AddMemo(String),
    ListMemos,
    CompleteMemo(i64),
    Brushed,
    Quota,
    ListReminders,
    CancelReminder(i64),
    Help,
    Bind(String),
    WhoAmI,
}

pub const HELP: &str = "指令：
今天／今日：今天的輪值與待辦備忘
記 <內容>：新增備忘
清單：列出待辦備忘
完成 <編號>：完成備忘（例：完成 3）
刷了：今天的維妮刷牙完成
額度：本月推播用量
提醒清單：還沒送出的提醒
取消提醒 <編號>：取消提醒
hearth <一句話>：用說的設定提醒或備忘（例：hearth 明天 18:00 提醒我帶維妮看醫生）
我是 <名字>：綁定帳號（例：我是 vicky）
我是誰：查看綁定";

pub fn parse(text: &str) -> Option<Command> {
    let t = text.trim();
    match t {
        "今天" | "今日" => return Some(Command::Today),
        "清單" => return Some(Command::ListMemos),
        "刷了" => return Some(Command::Brushed),
        "額度" => return Some(Command::Quota),
        "提醒清單" => return Some(Command::ListReminders),
        "說明" => return Some(Command::Help),
        "我是誰" => return Some(Command::WhoAmI),
        _ => {}
    }
    // "記 <內容>" needs a space after 記, otherwise "記得…" would be a memo.
    if let Some(rest) = t.strip_prefix('記')
        && rest.starts_with(char::is_whitespace)
    {
        return Some(Command::AddMemo(rest.trim().to_owned()));
    }
    if let Some(rest) = t.strip_prefix("取消提醒")
        && let Ok(id) = rest.trim().trim_start_matches('#').parse()
    {
        return Some(Command::CancelReminder(id));
    }
    if let Some(rest) = t.strip_prefix("完成")
        && let Ok(id) = rest.trim().trim_start_matches('#').parse()
    {
        return Some(Command::CompleteMemo(id));
    }
    // Slugs are ASCII; "我是說…" stays chat.
    if let Some(rest) = t.strip_prefix("我是") {
        let slug = rest.trim();
        if !slug.is_empty() && slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(Command::Bind(slug.to_ascii_lowercase()));
        }
    }
    None
}

/// Reply text for a group message, or `None` to stay silent. `user_id` is the
/// sender's LINE account, which LINE does not always include.
pub async fn respond(
    state: &AppState,
    user_id: Option<&str>,
    text: &str,
    now: Timestamp,
) -> Result<Option<String>> {
    let pool = &state.db;
    let Some(cmd) = parse(text) else {
        // Chat from an unbound account gets the binding hint once (bound
        // accounts never match in take_bind_prompt). A DB error here stays
        // silent: ordinary chat must never draw an error reply.
        let hint = async {
            match user_id {
                Some(uid) if identity::take_bind_prompt(pool, uid).await? => {
                    bind_hint(state).await.map(Some)
                }
                _ => Ok(None),
            }
        };
        return Ok(hint.await.unwrap_or_else(|err: anyhow::Error| {
            tracing::warn!(error = %err, "bind hint check failed");
            None
        }));
    };
    // Looked up only by the commands that need to know who is speaking.
    let person = || async {
        match user_id {
            Some(uid) => identity::person_for(pool, uid).await,
            None => Ok(None),
        }
    };

    let reply = match cmd {
        Command::Help => HELP.to_owned(),
        Command::Bind(slug) => {
            let Some(uid) = user_id else {
                return Ok(Some(NO_USER_ID.to_owned()));
            };
            match identity::bind(pool, uid, &slug).await? {
                BindOutcome::Bound(p) => format!("已綁定：這個帳號是 {}", p.display_name),
                BindOutcome::AlreadyBound(p) => format!(
                    "這個帳號已綁定為 {}，無法自行改綁（需由管理者設定 ACCOUNT_MAP_OVERRIDE）",
                    p.display_name
                ),
                BindOutcome::UnknownPerson => format!(
                    "找不到「{slug}」，可綁定：{}",
                    identity::slugs(pool).await?.join("、")
                ),
            }
        }
        Command::WhoAmI => match (&person().await?, user_id) {
            (Some(p), _) => format!("這個帳號是 {}", p.display_name),
            (None, Some(_)) => bind_hint(state).await?,
            (None, None) => NO_USER_ID.to_owned(),
        },
        Command::Today => today(state, now).await?,
        Command::ListMemos => memo_list(&memos::open(pool).await?),
        Command::Quota => quota_text(state, now).await?,
        Command::ListReminders => reminder_list(state, now).await?,
        Command::AddMemo(_)
        | Command::CompleteMemo(_)
        | Command::Brushed
        | Command::CancelReminder(_) => {
            let Some(p) = person().await? else {
                return Ok(Some(match user_id {
                    Some(_) => bind_hint(state).await?,
                    None => NO_USER_ID.to_owned(),
                }));
            };
            person_command(state, cmd, &p, now).await?
        }
    };
    Ok(Some(reply))
}

pub(crate) const NO_USER_ID: &str =
    "LINE 沒有提供你的帳號資訊，無法辨識是誰。請更新 LINE App 後再試。";

pub(crate) async fn bind_hint(state: &AppState) -> Result<String> {
    let examples: Vec<String> = identity::slugs(&state.db)
        .await?
        .iter()
        .map(|s| format!("「我是 {s}」"))
        .collect();
    Ok(format!("請先綁定身分：輸入{}", examples.join("或")))
}

async fn person_command(
    state: &AppState,
    cmd: Command,
    p: &Person,
    now: Timestamp,
) -> Result<String> {
    let pool = &state.db;
    Ok(match cmd {
        Command::AddMemo(text) => match memos::add(pool, &text, p.id).await? {
            Some(m) => format!("已記下 #{}：{}", m.id, m.text),
            None => "內容是空的，格式：記 <內容>".to_owned(),
        },
        Command::CompleteMemo(id) => match memos::complete(pool, id).await? {
            memos::CompleteOutcome::Completed(m) => format!("已完成 #{}：{}", m.id, m.text),
            memos::CompleteOutcome::AlreadyDone(m) => format!("#{} 已經完成過了：{}", m.id, m.text),
            memos::CompleteOutcome::NotFound => format!("找不到備忘 #{id}"),
        },
        Command::Brushed => {
            let date = local_date(now, &state.tz);
            match chores::complete_by_key(pool, date, "brush", p.id, now).await? {
                chores::CompleteOutcome::Completed(s) => {
                    format!("{} 完成，記錄為 {}", s.name, p.display_name)
                }
                chores::CompleteOutcome::AlreadyDone(s) => done_line(&s, &state.tz),
                chores::CompleteOutcome::NotFound => "今天沒有刷牙這項".to_owned(),
            }
        }
        Command::CancelReminder(id) => match reminders::cancel(pool, id).await? {
            CancelOutcome::Cancelled(r) => format!(
                "已取消提醒 #{}：{} {}",
                r.id,
                local_datetime_label(r.fire_at, now, &state.tz),
                r.text
            ),
            CancelOutcome::NotPending => format!("提醒 #{id} 已經送出或失效，無法取消"),
            CancelOutcome::NotFound => format!("找不到提醒 #{id}"),
        },
        _ => unreachable!("only person-scoped commands are routed here"),
    })
}

async fn today(state: &AppState, now: Timestamp) -> Result<String> {
    let date = local_date(now, &state.tz);
    let mut out = format!(
        "今天 {}/{}（{}）",
        date.month(),
        date.day(),
        weekday_zh(date.weekday())
    );
    for s in chores::day_status(&state.db, date).await? {
        let who = s
            .assignee
            .as_deref()
            .map(|a| format!("（{a}）"))
            .unwrap_or_default();
        let status = match &s.done {
            Some(d) => format!("✅ {} {}", d.by, hhmm(d.at, &state.tz)),
            None => "未完成".to_owned(),
        };
        out.push_str(&format!(
            "\n・{} {}{who}：{status}",
            s.name,
            s.due.strftime("%H:%M")
        ));
    }
    out.push('\n');
    out.push_str(&memo_list(&memos::open(&state.db).await?));
    Ok(out)
}

fn memo_list(open: &[memos::Memo]) -> String {
    if open.is_empty() {
        return "沒有待辦備忘".to_owned();
    }
    let mut out = String::from("待辦備忘：");
    for m in open {
        out.push_str(&format!("\n#{} {}（{}）", m.id, m.text, m.created_by));
    }
    out
}

async fn quota_text(state: &AppState, now: Timestamp) -> Result<String> {
    let used = quota::used_this_month(&state.db, &state.tz, now).await?;
    let line = match state.line.quota_consumption().await {
        Ok(n) => format!("{n}"),
        Err(err) => {
            tracing::warn!(error = %err, "quota consumption lookup failed");
            "查詢失敗".to_owned()
        }
    };
    Ok(format!(
        "本月推播：{used} / {} 則（LINE 統計：{line}）",
        quota::MONTHLY_FREE_MESSAGES
    ))
}

fn done_line(s: &chores::ChoreStatus, tz: &TimeZone) -> String {
    match &s.done {
        Some(d) => format!("{} 已由 {} 在 {} 完成", s.name, d.by, hhmm(d.at, tz)),
        None => format!("{} 尚未完成", s.name),
    }
}

async fn reminder_list(state: &AppState, now: Timestamp) -> Result<String> {
    let upcoming = reminders::upcoming(&state.db).await?;
    if upcoming.is_empty() {
        return Ok("沒有待送出的提醒".to_owned());
    }
    let mut out = String::from("待送出的提醒：");
    for r in upcoming {
        out.push_str(&format!(
            "\n#{} {} {}",
            r.id,
            local_datetime_label(r.fire_at, now, &state.tz),
            r.text
        ));
    }
    Ok(out)
}

/// "12/18（五）18:00" in the business time zone, with the year in front
/// ("2027/1/2（六）09:00") when `t` is not in the same year as `now`, so a
/// reminder in an unexpected year is noticeable.
pub(crate) fn local_datetime_label(t: Timestamp, now: Timestamp, tz: &TimeZone) -> String {
    let z = t.to_zoned_datetime(tz.clone());
    let year = if z.year() == now.to_zoned_datetime(tz.clone()).year() {
        String::new()
    } else {
        format!("{}/", z.year())
    };
    format!(
        "{year}{}/{}（{}）{}",
        z.month(),
        z.day(),
        weekday_zh(z.weekday()),
        z.strftime("%H:%M")
    )
}

fn hhmm(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned_datetime(tz.clone())
        .strftime("%H:%M")
        .to_string()
}

fn weekday_zh(w: Weekday) -> &'static str {
    match w {
        Weekday::Monday => "一",
        Weekday::Tuesday => "二",
        Weekday::Wednesday => "三",
        Weekday::Thursday => "四",
        Weekday::Friday => "五",
        Weekday::Saturday => "六",
        Weekday::Sunday => "日",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::client::LineClient;
    use sqlx::PgPool;

    #[test]
    fn parses_commands_and_ignores_chat() {
        assert_eq!(parse(" 今天 "), Some(Command::Today));
        assert_eq!(parse("今日"), Some(Command::Today));
        assert_eq!(parse("記 買飼料"), Some(Command::AddMemo("買飼料".into())));
        assert_eq!(
            parse("記　買飼料"),
            Some(Command::AddMemo("買飼料".into())),
            "full-width space"
        );
        assert_eq!(parse("記得帶維妮去看醫生"), None, "chat, not a memo");
        assert_eq!(parse("完成 12"), Some(Command::CompleteMemo(12)));
        assert_eq!(parse("完成#12"), Some(Command::CompleteMemo(12)));
        assert_eq!(parse("完成了嗎"), None);
        assert_eq!(parse("我是 Vicky"), Some(Command::Bind("vicky".into())));
        assert_eq!(parse("我是說今天很冷"), None);
        assert_eq!(parse("我是誰"), Some(Command::WhoAmI));
        assert_eq!(parse("刷了"), Some(Command::Brushed));
        assert_eq!(parse("遛了"), None, "walks are not tracked");
        assert_eq!(parse("提醒清單"), Some(Command::ListReminders));
        assert_eq!(parse("取消提醒 #5"), Some(Command::CancelReminder(5)));
        assert_eq!(parse("取消提醒吧"), None);
    }

    fn state(db: PgPool) -> AppState {
        AppState {
            channel_secret: "s".into(),
            allowed_group_id: Some("C1".into()),
            db,
            // Closed port: LINE lookups fail fast and the reply degrades.
            line: LineClient::with_base_url("t".into(), "http://127.0.0.1:1".into()),
            ai: None,
            tz: TimeZone::get("Asia/Taipei").unwrap(),
            tasks: Default::default(),
        }
    }

    /// 2026-12-12 20:00 Taipei: Vicky's brushing day.
    fn now() -> Timestamp {
        "2026-12-12T12:00:00Z".parse().unwrap()
    }

    async fn say(s: &AppState, uid: Option<&str>, text: &str) -> Option<String> {
        respond(s, uid, text, now()).await.unwrap()
    }

    #[sqlx::test]
    async fn binding_flow(pool: PgPool) {
        let s = state(pool);
        assert!(
            say(&s, Some("U1"), "我是誰")
                .await
                .unwrap()
                .contains("請先綁定")
        );
        assert_eq!(
            say(&s, Some("U1"), "我是 Vicky").await.unwrap(),
            "已綁定：這個帳號是 Vicky"
        );
        assert_eq!(
            say(&s, Some("U1"), "我是誰").await.unwrap(),
            "這個帳號是 Vicky"
        );
        assert!(
            say(&s, Some("U1"), "我是 jonathan")
                .await
                .unwrap()
                .contains("無法自行改綁")
        );
        assert!(
            say(&s, Some("U2"), "我是 bob")
                .await
                .unwrap()
                .contains("可綁定：jonathan、vicky")
        );
    }

    #[sqlx::test]
    async fn unbound_accounts_get_read_only_access_and_one_hint(pool: PgPool) {
        let s = state(pool);
        assert!(
            say(&s, Some("U9"), "說明")
                .await
                .unwrap()
                .starts_with("指令")
        );
        assert!(
            say(&s, Some("U9"), "清單")
                .await
                .unwrap()
                .contains("沒有待辦")
        );
        // Person-scoped commands always explain why they're refused...
        assert!(
            say(&s, Some("U9"), "記 買飼料")
                .await
                .unwrap()
                .contains("請先綁定")
        );
        assert!(
            say(&s, Some("U9"), "記 買飼料")
                .await
                .unwrap()
                .contains("請先綁定")
        );
        // ...plain chat gets the hint only once.
        assert!(
            say(&s, Some("U8"), "晚餐吃什麼")
                .await
                .unwrap()
                .contains("請先綁定")
        );
        assert_eq!(say(&s, Some("U8"), "好啊").await, None);
        // No userId from LINE: can't attribute, can't bind.
        assert!(
            say(&s, None, "刷了")
                .await
                .unwrap()
                .contains("沒有提供你的帳號")
        );
        assert_eq!(say(&s, None, "隨便聊").await, None);
    }

    #[sqlx::test]
    async fn reminder_list_and_cancel(pool: PgPool) {
        let s = state(pool);
        let list = say(&s, None, "提醒清單").await.unwrap();
        assert!(
            list.contains("12/18（五）18:00 記得帶維妮去看醫生"),
            "{list}"
        );
        let id: i64 = list
            .split('#')
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        assert!(
            say(&s, Some("U9"), &format!("取消提醒 {id}"))
                .await
                .unwrap()
                .contains("請先綁定")
        );
        say(&s, Some("Uj"), "我是 jonathan").await;
        assert_eq!(
            say(&s, Some("Uj"), &format!("取消提醒 {id}"))
                .await
                .unwrap(),
            format!("已取消提醒 #{id}：12/18（五）18:00 記得帶維妮去看醫生")
        );
        assert_eq!(say(&s, None, "提醒清單").await.unwrap(), "沒有待送出的提醒");
    }

    #[sqlx::test]
    async fn memo_and_brush_flow(pool: PgPool) {
        let s = state(pool);
        say(&s, Some("Uj"), "我是 jonathan").await;
        say(&s, Some("Uv"), "我是 vicky").await;

        let added = say(&s, Some("Uj"), "記 買飼料").await.unwrap();
        assert!(added.starts_with("已記下 #"), "{added}");
        let id: i64 = added["已記下 #".len()..]
            .split('：')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let today = say(&s, Some("Uv"), "今天").await.unwrap();
        assert!(today.starts_with("今天 12/12（六）"), "{today}");
        assert!(today.contains("維妮刷牙 21:30（Vicky）：未完成"), "{today}");
        assert!(
            today.contains(&format!("#{id} 買飼料（Jonathan）")),
            "{today}"
        );

        // Jonathan brushes on Vicky's day; recorded as him.
        assert_eq!(
            say(&s, Some("Uj"), "刷了").await.unwrap(),
            "維妮刷牙 完成，記錄為 Jonathan"
        );
        assert_eq!(
            say(&s, Some("Uv"), "刷了").await.unwrap(),
            "維妮刷牙 已由 Jonathan 在 20:00 完成",
            "second report shows the first completion"
        );

        assert!(
            say(&s, Some("Uv"), &format!("完成 {id}"))
                .await
                .unwrap()
                .starts_with("已完成")
        );
        assert!(
            say(&s, Some("Uv"), &format!("完成 {id}"))
                .await
                .unwrap()
                .contains("已經完成過")
        );
        assert!(
            say(&s, Some("Uv"), "完成 99999")
                .await
                .unwrap()
                .contains("找不到")
        );
    }

    #[tokio::test]
    async fn chat_stays_silent_when_db_is_down() {
        let down = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(300))
            .connect_lazy("postgres://postgres@127.0.0.1:1/none")
            .unwrap();
        let s = state(down);
        assert_eq!(
            respond(&s, Some("U1"), "晚餐吃什麼", now()).await.unwrap(),
            None
        );
        // Commands still surface the failure (the caller replies with an apology).
        assert!(respond(&s, Some("U1"), "清單", now()).await.is_err());
        assert_eq!(
            respond(&s, None, "說明", now()).await.unwrap().as_deref(),
            Some(HELP)
        );
    }

    #[sqlx::test]
    async fn quota_degrades_when_line_is_unreachable(pool: PgPool) {
        let s = state(pool);
        let text = say(&s, None, "額度").await.unwrap();
        assert_eq!(text, "本月推播：0 / 200 則（LINE 統計：查詢失敗）");
    }
}
