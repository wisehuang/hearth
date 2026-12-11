//! Executes the [`Action`] the AI picked for a message addressed to the bot
//! (PLAN §4, §8), answered with free replies, plus 「今天」 button taps.
//!
//! Identity rules, checked per action: reading works for anyone; actions
//! that record who did something (or change shared state) need a bound
//! account. Binding itself is an action, so unbound speakers reach the AI.

use anyhow::Result;
use jiff::civil::Weekday;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use crate::AppState;
use crate::ai::Action;
use crate::domain::chores::{self, local_date};
use crate::domain::identity::{self, BindOutcome, Person};
use crate::domain::reminders::{self, CancelOutcome};
use crate::domain::{memos, quota};
use crate::line::client::Message;
use crate::memory::{self, ForgetOutcome};

pub const HELP: &str = "跟我說話請用「hearth」開頭（或 @我），直接用說的，例如：
hearth 今天：今天的輪值、提醒與備忘
hearth 刷好了：今天的維妮刷牙完成
hearth 記一下買飼料／hearth 備忘清單／hearth 完成 3
hearth 明天 18:00 提醒我帶維妮看醫生／hearth 提醒清單／hearth 取消提醒 5
hearth 每天 08:00 提醒吃藥：每天重複的提醒
hearth 每天 20:00 提醒倒垃圾，輪流，今天我：每天輪流 @ 一個人
hearth 記住維妮對雞肉過敏／hearth 維妮對什麼過敏？
hearth 記憶清單／hearth 忘記 ab12cd34
hearth 額度：本月推播用量
hearth 我是 vicky：綁定帳號／hearth 我是誰";

pub(crate) const NO_USER_ID: &str =
    "LINE 沒有提供你的帳號資訊，無法辨識是誰。請更新 LINE App 後再試。";
const MEMORY_OFF: &str = "記憶功能尚未設定（缺少 MEM0_API_KEY）";
const MEMORY_DOWN: &str = "記憶功能暫時無法使用，請稍後再試";
/// How many remembered facts an answer (or a forget-by-description) lists.
const MEMORY_TOP_K: u32 = 3;

/// The reply to `action`, said by LINE account `user_id` (which LINE does
/// not always include).
pub async fn run(
    state: &AppState,
    user_id: Option<&str>,
    action: Action,
    now: Timestamp,
) -> Result<Message> {
    let pool = &state.db;
    let person = match user_id {
        Some(uid) => identity::person_for(pool, uid).await?,
        None => None,
    };

    let reply = match action {
        Action::Today => return today(state, now).await,
        Action::Help => HELP.to_owned(),
        Action::Clarify { question } => question,
        Action::ListMemos => memo_list(&memos::open(pool).await?, usize::MAX),
        Action::ListReminders => reminder_list(state, now).await?,
        Action::ListMemories => memory_list(state).await,
        Action::Quota => quota_text(state, now).await?,
        Action::Answer { question } => answer(state, &question).await,
        Action::WhoAmI => match (&person, user_id) {
            (Some(p), _) => format!("這個帳號是 {}", p.display_name),
            (None, Some(_)) => bind_hint(state).await?,
            (None, None) => NO_USER_ID.to_owned(),
        },
        Action::Bind { slug } => match user_id {
            None => NO_USER_ID.to_owned(),
            Some(uid) => match identity::bind(pool, uid, &slug).await? {
                BindOutcome::Bound(p) => format!("已綁定：這個帳號是 {}", p.display_name),
                BindOutcome::AlreadyBound(p) => format!(
                    "這個帳號已綁定為 {}，無法自行改綁（需由管理者設定 ACCOUNT_MAP_OVERRIDE）",
                    p.display_name
                ),
                BindOutcome::UnknownPerson => format!(
                    "找不到「{slug}」，可綁定：{}",
                    identity::slugs(pool).await?.join("、")
                ),
            },
        },
        Action::AddMemo { .. }
        | Action::CompleteMemo { .. }
        | Action::Brushed
        | Action::Reminder { .. }
        | Action::CancelReminder { .. }
        | Action::Remember { .. }
        | Action::Forget { .. } => match (&person, user_id) {
            (Some(p), _) => person_action(state, action, p, now).await?,
            (None, Some(_)) => bind_hint(state).await?,
            (None, None) => NO_USER_ID.to_owned(),
        },
    };
    Ok(Message::text(reply))
}

/// Plain chat (not addressed to the bot) from an unbound account gets the
/// binding hint once; bound accounts never match in take_bind_prompt. A DB
/// error stays silent: ordinary chat must never draw an error reply.
pub async fn bind_prompt_once(state: &AppState, user_id: Option<&str>) -> Option<Message> {
    let hint = async {
        match user_id {
            Some(uid) if identity::take_bind_prompt(&state.db, uid).await? => {
                bind_hint(state).await.map(Some)
            }
            _ => Ok(None),
        }
    };
    hint.await
        .unwrap_or_else(|err: anyhow::Error| {
            tracing::warn!(error = %err, "bind hint check failed");
            None
        })
        .map(Message::text)
}

/// A tap on a 「今天」 完成 button: `data` is `a=done&i=<chore instance id>`.
/// Anything else is not ours and gets no reply. Like brushed, it records
/// who did it, so the account must be bound.
pub async fn postback(
    state: &AppState,
    user_id: Option<&str>,
    data: &str,
    now: Timestamp,
) -> Result<Option<String>> {
    let mut action = None;
    let mut instance_id = None;
    for pair in data.split('&') {
        match pair.split_once('=') {
            Some(("a", v)) => action = Some(v),
            Some(("i", v)) => instance_id = v.parse::<i64>().ok(),
            _ => {}
        }
    }
    let (Some("done"), Some(instance_id)) = (action, instance_id) else {
        tracing::warn!(data, "unknown postback data");
        return Ok(None);
    };
    let Some(uid) = user_id else {
        return Ok(Some(NO_USER_ID.to_owned()));
    };
    let Some(p) = identity::person_for(&state.db, uid).await? else {
        return Ok(Some(bind_hint(state).await?));
    };
    let today = local_date(now, &state.tz);
    let outcome = chores::complete_instance(&state.db, instance_id, today, p.id, now).await?;
    Ok(Some(match outcome {
        chores::CompleteOutcome::Completed(s) | chores::CompleteOutcome::AlreadyDone(s) => {
            done_line(&s, &state.tz)
        }
        chores::CompleteOutcome::NotToday(s) => format!(
            "這是 {}/{} 的{}，只能完成今天的項目（hearth 今天 看最新的）",
            s.date.month(),
            s.date.day(),
            s.name
        ),
        chores::CompleteOutcome::NotFound => "找不到這個項目".to_owned(),
    }))
}

pub(crate) async fn bind_hint(state: &AppState) -> Result<String> {
    let examples: Vec<String> = identity::slugs(&state.db)
        .await?
        .iter()
        .map(|s| format!("「hearth 我是 {s}」"))
        .collect();
    Ok(format!("請先綁定身分：輸入{}", examples.join("或")))
}

/// Actions attributed to (or only allowed for) a bound person.
async fn person_action(
    state: &AppState,
    action: Action,
    p: &Person,
    now: Timestamp,
) -> Result<String> {
    let pool = &state.db;
    let tz = &state.tz;
    Ok(match action {
        Action::AddMemo { text } => match memos::add(pool, &text, p.id).await? {
            Some(m) => format!("已記下 #{}：{}", m.id, m.text),
            None => "內容是空的，想記什麼呢？".to_owned(),
        },
        Action::CompleteMemo { id } => match memos::complete(pool, id).await? {
            memos::CompleteOutcome::Completed(m) => format!("已完成 #{}：{}", m.id, m.text),
            memos::CompleteOutcome::AlreadyDone(m) => format!("#{} 已經完成過了：{}", m.id, m.text),
            memos::CompleteOutcome::NotFound => format!("找不到備忘 #{id}"),
        },
        Action::Brushed => {
            let date = local_date(now, tz);
            match chores::complete_by_key(pool, date, "brush", p.id, now).await? {
                chores::CompleteOutcome::Completed(s) => {
                    format!("{} 完成，記錄為 {}", s.name, p.display_name)
                }
                chores::CompleteOutcome::AlreadyDone(s) => done_line(&s, tz),
                // complete_by_key looks up today's instance, so NotToday can't occur.
                chores::CompleteOutcome::NotToday(_) | chores::CompleteOutcome::NotFound => {
                    "今天沒有刷牙這項".to_owned()
                }
            }
        }
        Action::Reminder {
            at,
            text,
            daily,
            assignees,
            rotate,
        } => {
            let members = identity::persons(pool).await?;
            let mut persons = Vec::new();
            for slug in &assignees {
                match members.iter().find(|m| &m.slug == slug) {
                    Some(m) => persons.push(m.id),
                    None => {
                        let known: Vec<&str> = members.iter().map(|m| m.slug.as_str()).collect();
                        return Ok(format!(
                            "找不到「{slug}」，可以提醒的人：{}",
                            known.join("、")
                        ));
                    }
                }
            }
            if rotate {
                // Decision 2026-12-11: with no one named the speaker starts
                // (today); everyone not named follows in rota order, so a
                // rota always covers everyone.
                if persons.is_empty() {
                    persons.push(p.id);
                }
                for m in &members {
                    if !persons.contains(&m.id) {
                        persons.push(m.id);
                    }
                }
            }
            if daily {
                let r =
                    reminders::schedule_daily(pool, at.time(), &text, &persons, rotate, now, tz)
                        .await?;
                let at: String = r.people.iter().map(|n| format!(" @{n}")).collect();
                let turns = if r.rotate {
                    "，之後每天輪流"
                } else {
                    ""
                };
                format!(
                    "已設定提醒 #{}：{} {}\n下一次 {}{at}{turns}\n每天都會推播一次，會用掉群組每月 {} 則免費訊息的一部分\n（取消：hearth 取消提醒 {}）",
                    r.id,
                    reminder_when(&r, now, tz),
                    r.text,
                    local_datetime_label(r.fire_at, now, tz),
                    quota::MONTHLY_FREE_MESSAGES,
                    r.id
                )
            } else {
                let fire_at = at.to_zoned_datetime(tz.clone())?.timestamp();
                let when = local_datetime_label(fire_at, now, tz);
                if fire_at <= now {
                    format!("{when} 已經過了，要改成什麼時候？")
                } else {
                    let r = reminders::schedule(pool, fire_at, &text, &persons).await?;
                    format!(
                        "已設定提醒 #{}：{when} {}{}\n（取消：hearth 取消提醒 {}）",
                        r.id,
                        r.text,
                        mentions(&r),
                        r.id
                    )
                }
            }
        }
        Action::CancelReminder { id } => match reminders::cancel(pool, id).await? {
            CancelOutcome::Cancelled(r) => format!(
                "已取消提醒 #{}：{} {}",
                r.id,
                reminder_when(&r, now, tz),
                r.text
            ),
            CancelOutcome::NotPending => format!("提醒 #{id} 已經送出或失效，無法取消"),
            CancelOutcome::NotFound => format!("找不到提醒 #{id}"),
        },
        Action::Remember { text } => match &state.memory {
            None => MEMORY_OFF.to_owned(),
            Some(m) => match m.add(&text, &p.slug).await {
                Ok(()) => format!("已記住：{text}"),
                Err(err) => memory_down(err, "add"),
            },
        },
        Action::Forget { target } => forget(state, &target).await,
        _ => unreachable!("only person-scoped actions are routed here"),
    })
}

/// Matches are listed as stored, not rewritten by the model: nothing
/// remembered is sent back to OpenAI, and nothing can be made up.
async fn answer(state: &AppState, question: &str) -> String {
    let Some(m) = &state.memory else {
        return MEMORY_OFF.to_owned();
    };
    match m.search(question, MEMORY_TOP_K).await {
        Ok(found) if found.is_empty() => "我不記得這件事".to_owned(),
        Ok(found) => {
            let mut out = String::from("我記得：");
            for f in found {
                out.push_str(&format!("\n・{}", f.memory));
            }
            out
        }
        Err(err) => memory_down(err, "search"),
    }
}

/// Deletes only by an id the user typed (from 記憶清單). A description is
/// never acted on directly: it only lists candidates with their ids, since a
/// semantic match can be the wrong memory.
async fn forget(state: &AppState, target: &str) -> String {
    let Some(m) = &state.memory else {
        return MEMORY_OFF.to_owned();
    };
    // Full ids when the short ones are what collided.
    let with_ids = |head: &str, list: &[memory::Memory], full: bool| {
        let mut out = head.to_owned();
        for x in list {
            let id = if full { &x.id } else { x.short_id() };
            out.push_str(&format!("\n[{id}] {}", x.memory));
        }
        out
    };
    let Some(prefix) = memory::as_id_prefix(target) else {
        return match m.search(target, MEMORY_TOP_K).await {
            Ok(found) if found.is_empty() => "我不記得這件事".to_owned(),
            Ok(found) => with_ids("要忘記哪一件？請說「hearth 忘記 <代號>」：", &found, false),
            Err(err) => memory_down(err, "search"),
        };
    };
    match m.forget(&prefix).await {
        Ok(ForgetOutcome::Forgotten(x)) => format!("已忘記：{}", x.memory),
        Ok(ForgetOutcome::NotFound) => format!("找不到代號 {prefix}（hearth 記憶清單 可查）"),
        Ok(ForgetOutcome::Ambiguous(list)) => with_ids(
            &format!("代號 {prefix} 對到不只一件，請用完整一點的代號："),
            &list,
            true,
        ),
        Err(err) => memory_down(err, "forget"),
    }
}

/// Mem0 failures degrade to a message, like AI failures, rather than the
/// generic error reply.
fn memory_down(err: anyhow::Error, op: &str) -> String {
    tracing::error!(error = format!("{err:#}"), op, "memory call failed");
    MEMORY_DOWN.to_owned()
}

/// Memos shown in the 「今天」 bubble; 清單 lists them all.
const BUBBLE_MEMOS: usize = 10;
/// Deferred reminders due this recently are shown in 「今天」.
const DEFERRED_WINDOW: SignedDuration = SignedDuration::from_hours(72);
/// LINE's limit on a Flex message's altText, in characters.
const ALT_TEXT_MAX: usize = 1500;

/// Today's chores, reminders the quota held back, and open memos, as a Flex
/// bubble with a 完成 (postback) button per open chore. The altText carries
/// the same content as plain text, for notifications and old clients.
async fn today(state: &AppState, now: Timestamp) -> Result<Message> {
    let tz = &state.tz;
    let date = local_date(now, tz);
    let chores = chores::day_status(&state.db, date).await?;
    let daily = reminders::daily_on(&state.db, date, tz).await?;
    let deferred = reminders::deferred(&state.db, now - DEFERRED_WINDOW).await?;
    let open = memos::open(&state.db).await?;

    let title = format!(
        "今天 {}/{}（{}）",
        date.month(),
        date.day(),
        weekday_zh(date.weekday())
    );
    let mut alt = title.clone();
    let mut body = vec![json!({"type": "text", "text": title, "weight": "bold", "size": "lg"})];

    for s in &chores {
        let who = s
            .assignee
            .as_deref()
            .map(|a| format!("（{a}）"))
            .unwrap_or_default();
        let label = format!("{} {}{who}", s.name, s.due.strftime("%H:%M"));
        let (status, right) = match &s.done {
            Some(d) => {
                let status = format!("✅ {} {}", d.by, hhmm(d.at, tz));
                let right = json!({"type": "text", "text": status, "size": "sm",
                                   "color": "#888888", "flex": 0, "gravity": "center"});
                (status, right)
            }
            None => (
                "未完成".to_owned(),
                json!({"type": "button", "style": "primary", "height": "sm", "flex": 0,
                       "action": {"type": "postback", "label": "完成",
                                  "data": format!("a=done&i={}", s.instance_id)}}),
            ),
        };
        alt.push_str(&format!("\n・{label}：{status}"));
        body.push(json!({"type": "box", "layout": "horizontal", "margin": "md", "spacing": "md",
                         "contents": [{"type": "text", "text": label, "wrap": true, "gravity": "center"}, right]}));
    }

    if !daily.is_empty() {
        let mut text = String::from("每天的提醒：");
        for r in &daily {
            text.push_str(&format!(
                "\n{} {}{}",
                hhmm(r.fire_at, tz),
                r.text,
                mentions(r)
            ));
        }
        alt.push('\n');
        alt.push_str(&text);
        body.push(json!({"type": "separator", "margin": "lg"}));
        body.push(
            json!({"type": "text", "text": text, "wrap": true, "size": "sm", "margin": "lg"}),
        );
    }

    if !deferred.is_empty() {
        let mut text = String::from("額度不足、未推播的提醒：");
        for r in &deferred {
            text.push_str(&format!(
                "\n#{} {} {}",
                r.id,
                local_datetime_label(r.fire_at, now, tz),
                r.text
            ));
        }
        alt.push('\n');
        alt.push_str(&text);
        body.push(json!({"type": "separator", "margin": "lg"}));
        body.push(
            json!({"type": "text", "text": text, "wrap": true, "size": "sm", "margin": "lg"}),
        );
    }

    alt.push('\n');
    alt.push_str(&memo_list(&open, usize::MAX));
    body.push(json!({"type": "separator", "margin": "lg"}));
    body.push(
        json!({"type": "text", "text": memo_list(&open, BUBBLE_MEMOS),
                     "wrap": true, "size": "sm", "margin": "lg"}),
    );

    if alt.chars().count() > ALT_TEXT_MAX {
        alt = alt.chars().take(ALT_TEXT_MAX - 1).collect();
        alt.push('…');
    }
    Ok(Message::Flex {
        alt_text: alt,
        contents: json!({"type": "bubble",
                         "body": {"type": "box", "layout": "vertical", "contents": body}}),
    })
}

/// Open memos, at most `limit` of them (the rest are counted, not listed).
fn memo_list(open: &[memos::Memo], limit: usize) -> String {
    if open.is_empty() {
        return "沒有待辦備忘".to_owned();
    }
    let mut out = String::from("待辦備忘：");
    for m in open.iter().take(limit) {
        out.push_str(&format!("\n#{} {}（{}）", m.id, m.text, m.created_by));
    }
    if open.len() > limit {
        out.push_str(&format!(
            "\n…還有 {} 則（hearth 備忘清單）",
            open.len() - limit
        ));
    }
    out
}

/// Remembered facts with the id prefix forget takes.
async fn memory_list(state: &AppState) -> String {
    let Some(m) = &state.memory else {
        return MEMORY_OFF.to_owned();
    };
    match m.list().await {
        Ok(l) if l.memories.is_empty() => "目前沒有記住任何事".to_owned(),
        Ok(l) => {
            let mut out = String::from("記住的事（刪除：hearth 忘記 <代號>）：");
            for x in &l.memories {
                out.push_str(&format!("\n[{}] {}", x.short_id(), x.memory));
            }
            if l.total > l.memories.len() {
                out.push_str(&format!("\n…還有 {} 件未列出", l.total - l.memories.len()));
            }
            out
        }
        Err(err) => memory_down(err, "list"),
    }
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
    let upcoming = reminders::upcoming(&state.db, &state.tz).await?;
    if upcoming.is_empty() {
        return Ok("沒有待送出的提醒".to_owned());
    }
    let mut out = String::from("待送出的提醒：");
    for r in upcoming {
        out.push_str(&format!(
            "\n#{} {} {}{}",
            r.id,
            reminder_when(&r, now, &state.tz),
            r.text,
            mentions(&r)
        ));
    }
    Ok(out)
}

/// Who an occurrence tags: "（@Vicky，輪流）", "（@Jonathan @Vicky）", or
/// nothing when it tags no one.
fn mentions(r: &reminders::Reminder) -> String {
    if r.people.is_empty() {
        return String::new();
    }
    let at: Vec<String> = r.people.iter().map(|n| format!("@{n}")).collect();
    let turns = if r.rotate { "，輪流" } else { "" };
    format!("（{}{turns}）", at.join(" "))
}

/// "每天 08:00" for a daily reminder, else its date and time.
fn reminder_when(r: &reminders::Reminder, now: Timestamp, tz: &TimeZone) -> String {
    if r.daily {
        format!("每天 {}", hhmm(r.fire_at, tz))
    } else {
        local_datetime_label(r.fire_at, now, tz)
    }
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

    fn state(db: PgPool) -> AppState {
        AppState {
            channel_secret: "s".into(),
            allowed_group_id: Some("C1".into()),
            db,
            // Closed port: LINE lookups fail fast and the reply degrades.
            line: LineClient::with_base_url("t".into(), "http://127.0.0.1:1".into()),
            ai: None,
            memory: None,
            tz: TimeZone::get("Asia/Taipei").unwrap(),
            tasks: Default::default(),
        }
    }

    /// 2026-12-12 20:00 Taipei: Vicky's brushing day.
    fn now() -> Timestamp {
        "2026-12-12T12:00:00Z".parse().unwrap()
    }

    /// The reply as text; for Flex, its altText (which has the same content).
    fn text_of(m: Message) -> String {
        match m {
            Message::Text { text } | Message::TextV2 { text, .. } => text,
            Message::Flex { alt_text, .. } => alt_text,
        }
    }

    async fn act(s: &AppState, uid: Option<&str>, action: Action) -> String {
        text_of(run(s, uid, action, now()).await.unwrap())
    }

    fn bind(slug: &str) -> Action {
        Action::Bind { slug: slug.into() }
    }

    fn memo(text: &str) -> Action {
        Action::AddMemo { text: text.into() }
    }

    async fn tap(s: &AppState, uid: Option<&str>, data: &str, at: Timestamp) -> Option<String> {
        postback(s, uid, data, at).await.unwrap()
    }

    #[sqlx::test]
    async fn binding_flow(pool: PgPool) {
        let s = state(pool);
        assert!(
            act(&s, Some("U1"), Action::WhoAmI)
                .await
                .contains("「hearth 我是 jonathan」")
        );
        assert_eq!(
            act(&s, Some("U1"), bind("vicky")).await,
            "已綁定：這個帳號是 Vicky"
        );
        assert_eq!(
            act(&s, Some("U1"), Action::WhoAmI).await,
            "這個帳號是 Vicky"
        );
        assert!(
            act(&s, Some("U1"), bind("jonathan"))
                .await
                .contains("無法自行改綁")
        );
        assert!(
            act(&s, Some("U2"), bind("bob"))
                .await
                .contains("可綁定：jonathan、vicky")
        );
        assert_eq!(act(&s, None, bind("bob")).await, NO_USER_ID);
    }

    #[sqlx::test]
    async fn unbound_accounts_can_read_but_not_record(pool: PgPool) {
        let s = state(pool);
        assert_eq!(act(&s, Some("U9"), Action::Help).await, HELP);
        assert!(
            act(&s, Some("U9"), Action::ListMemos)
                .await
                .contains("沒有待辦")
        );
        assert!(act(&s, None, Action::Today).await.starts_with("今天 12/12"));
        for action in [
            memo("買飼料"),
            Action::Brushed,
            Action::CompleteMemo { id: 1 },
            Action::CancelReminder { id: 1 },
            Action::Remember { text: "x".into() },
            Action::Forget {
                target: "ab12cd34".into(),
            },
            Action::Reminder {
                at: jiff::civil::date(2026, 12, 20).at(9, 0, 0, 0),
                text: "x".into(),
                daily: false,
                assignees: vec![],
                rotate: false,
            },
        ] {
            assert!(
                act(&s, Some("U9"), action).await.contains("請先綁定"),
                "person-scoped actions need a bound account"
            );
        }
        assert_eq!(act(&s, None, Action::Brushed).await, NO_USER_ID);
    }

    #[sqlx::test]
    async fn plain_chat_gets_the_bind_hint_once(pool: PgPool) {
        let s = state(pool.clone());
        let first = bind_prompt_once(&s, Some("U8")).await.map(text_of);
        assert!(first.unwrap().contains("請先綁定"));
        assert_eq!(bind_prompt_once(&s, Some("U8")).await, None);
        assert_eq!(bind_prompt_once(&s, None).await, None);
        identity::bind(&pool, "Uj", "jonathan").await.unwrap();
        assert_eq!(bind_prompt_once(&s, Some("Uj")).await, None, "bound");
    }

    #[sqlx::test]
    async fn reminders_schedule_list_and_cancel(pool: PgPool) {
        let s = state(pool);
        let list = act(&s, None, Action::ListReminders).await;
        assert!(
            list.contains("12/18（五）18:00 記得帶維妮去看醫生"),
            "{list}"
        );
        let vet: i64 = list
            .split('#')
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        act(&s, Some("Uj"), bind("jonathan")).await;
        assert_eq!(
            act(&s, Some("Uj"), Action::CancelReminder { id: vet }).await,
            format!("已取消提醒 #{vet}：12/18（五）18:00 記得帶維妮去看醫生")
        );
        assert_eq!(
            act(&s, None, Action::ListReminders).await,
            "沒有待送出的提醒"
        );

        let set = act(
            &s,
            Some("Uj"),
            Action::Reminder {
                at: jiff::civil::date(2026, 12, 13).at(9, 0, 0, 0),
                text: "繳電費".into(),
                daily: false,
                assignees: vec![],
                rotate: false,
            },
        )
        .await;
        assert!(
            set.starts_with("已設定提醒 #") && set.contains("：12/13（日）09:00 繳電費"),
            "{set}"
        );
        let past = act(
            &s,
            Some("Uj"),
            Action::Reminder {
                at: jiff::civil::date(2026, 12, 12).at(9, 0, 0, 0),
                text: "x".into(),
                daily: false,
                assignees: vec![],
                rotate: false,
            },
        )
        .await;
        assert_eq!(past, "12/12（六）09:00 已經過了，要改成什麼時候？");

        // Daily at a time already past today starts tomorrow, not an error.
        let daily = act(
            &s,
            Some("Uj"),
            Action::Reminder {
                at: jiff::civil::date(2026, 12, 12).at(9, 0, 0, 0),
                text: "吃藥".into(),
                daily: true,
                assignees: vec![],
                rotate: false,
            },
        )
        .await;
        assert!(
            daily.contains("：每天 09:00 吃藥\n下一次 12/13（日）09:00\n"),
            "{daily}"
        );
        let list = act(&s, None, Action::ListReminders).await;
        assert!(list.ends_with(" 每天 09:00 吃藥"), "{list}");
    }

    #[sqlx::test]
    async fn reminders_mention_people_and_rotate(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uv"), bind("vicky")).await;
        let reminder = |daily, assignees: &[&str], rotate| Action::Reminder {
            at: jiff::civil::date(2026, 12, 12).at(21, 0, 0, 0),
            text: "幫維妮刷牙".into(),
            daily,
            assignees: assignees.iter().map(|a| a.to_string()).collect(),
            rotate,
        };

        // Vicky says 「輪流」 without a start: she is today's (12/12, 09:00
        // now, so tonight's push is hers), Jonathan tomorrow.
        let set = act(&s, Some("Uv"), reminder(true, &[], true)).await;
        assert!(
            set.contains("：每天 21:00 幫維妮刷牙\n下一次 12/12（六）21:00 @Vicky，之後每天輪流\n"),
            "{set}"
        );
        // Naming only who starts still includes everyone.
        let set = act(&s, Some("Uv"), reminder(true, &["jonathan"], true)).await;
        assert!(
            set.contains("下一次 12/12（六）21:00 @Jonathan，之後每天輪流"),
            "{set}"
        );

        let set = act(
            &s,
            Some("Uv"),
            reminder(false, &["vicky", "jonathan"], false),
        )
        .await;
        assert!(
            set.contains("21:00 幫維妮刷牙（@Vicky @Jonathan）\n"),
            "{set}"
        );

        let list = act(&s, None, Action::ListReminders).await;
        assert!(
            list.contains("每天 21:00 幫維妮刷牙（@Vicky，輪流）"),
            "{list}"
        );
        let today = act(&s, None, Action::Today).await;
        assert!(
            today.contains("每天的提醒：\n21:00 幫維妮刷牙（@Vicky，輪流）\n21:00 幫維妮刷牙（@Jonathan，輪流）"),
            "{today}"
        );

        assert_eq!(
            act(&s, Some("Uv"), reminder(true, &["bob"], true)).await,
            "找不到「bob」，可以提醒的人：jonathan、vicky"
        );
    }

    #[sqlx::test]
    async fn memo_and_brush_flow(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uj"), bind("jonathan")).await;
        act(&s, Some("Uv"), bind("vicky")).await;

        let added = act(&s, Some("Uj"), memo("買飼料")).await;
        assert!(added.starts_with("已記下 #"), "{added}");
        let id: i64 = added["已記下 #".len()..]
            .split('：')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let today = act(&s, Some("Uv"), Action::Today).await;
        assert!(today.starts_with("今天 12/12（六）"), "{today}");
        assert!(today.contains("維妮刷牙 21:30（Vicky）：未完成"), "{today}");
        assert!(
            today.contains(&format!("#{id} 買飼料（Jonathan）")),
            "{today}"
        );

        // Jonathan brushes on Vicky's day; recorded as him.
        assert_eq!(
            act(&s, Some("Uj"), Action::Brushed).await,
            "維妮刷牙 完成，記錄為 Jonathan"
        );
        assert_eq!(
            act(&s, Some("Uv"), Action::Brushed).await,
            "維妮刷牙 已由 Jonathan 在 20:00 完成",
            "second report shows the first completion"
        );

        assert!(
            act(&s, Some("Uv"), Action::CompleteMemo { id })
                .await
                .starts_with("已完成")
        );
        assert!(
            act(&s, Some("Uv"), Action::CompleteMemo { id })
                .await
                .contains("已經完成過")
        );
        assert!(
            act(&s, Some("Uv"), Action::CompleteMemo { id: 99999 })
                .await
                .contains("找不到")
        );
    }

    #[sqlx::test]
    async fn today_is_a_flex_bubble_with_done_buttons(pool: PgPool) {
        let s = state(pool.clone());
        // Quota held back the vet reminder (due 12/18); shown while recent.
        sqlx::query!("UPDATE scheduled_pushes SET deferred_at = fire_at")
            .execute(&pool)
            .await
            .unwrap();
        let on_18th: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
        let Message::Flex { alt_text, contents } =
            run(&s, None, Action::Today, on_18th).await.unwrap()
        else {
            panic!("expected Flex");
        };
        assert!(
            alt_text.contains("額度不足、未推播的提醒：\n#"),
            "{alt_text}"
        );
        assert!(alt_text.contains("記得帶維妮去看醫生"), "{alt_text}");

        let id = chores::day_status(&s.db, jiff::civil::date(2026, 12, 18))
            .await
            .unwrap()[0]
            .instance_id;
        let row = &contents["body"]["contents"][1];
        assert_eq!(row["contents"][0]["text"], "維妮刷牙 21:30（Vicky）");
        assert_eq!(
            row["contents"][1]["action"],
            serde_json::json!({"type": "postback", "label": "完成", "data": format!("a=done&i={id}")})
        );
    }

    #[sqlx::test]
    async fn bubble_lists_ten_memos_and_counts_the_rest(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uj"), bind("jonathan")).await;
        for i in 0..12 {
            act(&s, Some("Uj"), memo(&format!("項目{i}"))).await;
        }
        let Message::Flex { alt_text, contents } =
            run(&s, None, Action::Today, now()).await.unwrap()
        else {
            panic!("expected Flex");
        };
        assert!(alt_text.contains("項目11"), "altText lists every memo");
        let memo_text = contents["body"]["contents"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(memo_text.contains("項目9") && !memo_text.contains("項目10"));
        assert!(
            memo_text.ends_with("…還有 2 則（hearth 備忘清單）"),
            "{memo_text}"
        );
    }

    #[sqlx::test]
    async fn done_button_flow(pool: PgPool) {
        let s = state(pool);
        let id = chores::day_status(&s.db, jiff::civil::date(2026, 12, 12))
            .await
            .unwrap()[0]
            .instance_id;
        let data = format!("a=done&i={id}");

        assert!(
            tap(&s, Some("Uv"), &data, now())
                .await
                .unwrap()
                .contains("請先綁定")
        );
        assert!(
            tap(&s, None, &data, now())
                .await
                .unwrap()
                .contains("沒有提供你的帳號")
        );
        assert_eq!(tap(&s, Some("Uv"), "a=nope&i=1", now()).await, None);
        assert_eq!(tap(&s, Some("Uv"), "a=done&i=x", now()).await, None);

        act(&s, Some("Uv"), bind("vicky")).await;
        act(&s, Some("Uj"), bind("jonathan")).await;
        assert_eq!(
            tap(&s, Some("Uv"), &data, now()).await.unwrap(),
            "維妮刷牙 已由 Vicky 在 20:00 完成"
        );
        // A second tap (any account, any time) reports the first completion.
        let later: Timestamp = "2026-12-12T13:00:00Z".parse().unwrap();
        assert_eq!(
            tap(&s, Some("Uj"), &data, later).await.unwrap(),
            "維妮刷牙 已由 Vicky 在 20:00 完成"
        );
        assert!(
            act(&s, None, Action::Today)
                .await
                .contains("✅ Vicky 20:00")
        );

        // Another day's button does nothing today.
        let next = chores::day_status(&s.db, jiff::civil::date(2026, 12, 13))
            .await
            .unwrap()[0]
            .instance_id;
        assert!(
            tap(&s, Some("Uj"), &format!("a=done&i={next}"), now())
                .await
                .unwrap()
                .starts_with("這是 12/13 的維妮刷牙")
        );
        assert_eq!(
            tap(&s, Some("Uj"), "a=done&i=999999", now()).await.unwrap(),
            "找不到這個項目"
        );
    }

    #[sqlx::test]
    async fn memory_actions(pool: PgPool) {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let mem0 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v3/memories/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "count": 51,
                "results": [{"id": "ab12cd34-0000", "memory": "維妮對雞肉過敏"}]
            })))
            .mount(&mem0)
            .await;
        Mock::given(method("POST"))
            .and(path("/v3/memories/search/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"id": "ab12cd34-0000", "memory": "維妮對雞肉過敏", "score": 0.9}]
            })))
            .mount(&mem0)
            .await;
        Mock::given(method("POST"))
            .and(path("/v3/memories/add/"))
            .and(body_partial_json(
                serde_json::json!({"metadata": {"by": "vicky"}, "infer": false}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"event_id": "e"})),
            )
            .expect(1)
            .mount(&mem0)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/v1/memories/ab12cd34-0000/"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&mem0)
            .await;
        let mut s = state(pool);
        assert_eq!(act(&s, None, Action::ListMemories).await, MEMORY_OFF);
        s.memory = Some(memory::MemoryClient::new("m".into(), Some(mem0.uri())));

        assert_eq!(
            act(&s, Some("U9"), Action::ListMemories).await,
            "記住的事（刪除：hearth 忘記 <代號>）：\n[ab12cd34] 維妮對雞肉過敏\n…還有 50 件未列出",
            "read-only: open to unbound accounts"
        );
        assert_eq!(
            act(
                &s,
                Some("U9"),
                Action::Answer {
                    question: "維妮對什麼過敏？".into()
                }
            )
            .await,
            "我記得：\n・維妮對雞肉過敏"
        );

        act(&s, Some("Uv"), bind("vicky")).await;
        assert_eq!(
            act(
                &s,
                Some("Uv"),
                Action::Remember {
                    text: "維妮對雞肉過敏".into()
                }
            )
            .await,
            "已記住：維妮對雞肉過敏"
        );
        let forget = |target: &str| Action::Forget {
            target: target.into(),
        };
        // A description only lists candidates; nothing is deleted.
        assert_eq!(
            act(&s, Some("Uv"), forget("過敏那件")).await,
            "要忘記哪一件？請說「hearth 忘記 <代號>」：\n[ab12cd34] 維妮對雞肉過敏"
        );
        assert_eq!(
            act(&s, Some("Uv"), forget("ffffffff")).await,
            "找不到代號 ffffffff（hearth 記憶清單 可查）"
        );
        assert_eq!(
            act(&s, Some("Uv"), forget("[AB12CD34]")).await,
            "已忘記：維妮對雞肉過敏"
        );
    }

    #[tokio::test]
    async fn db_errors_surface_to_the_caller() {
        let down = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(300))
            .connect_lazy("postgres://postgres@127.0.0.1:1/none")
            .unwrap();
        let s = state(down);
        // Plain chat stays silent; actions fail (the caller apologizes).
        assert_eq!(bind_prompt_once(&s, Some("U1")).await, None);
        assert!(run(&s, Some("U1"), Action::ListMemos, now()).await.is_err());
    }

    #[sqlx::test]
    async fn quota_degrades_when_line_is_unreachable(pool: PgPool) {
        let s = state(pool);
        assert_eq!(
            act(&s, None, Action::Quota).await,
            "本月推播：0 / 200 則（LINE 統計：查詢失敗）"
        );
    }
}
