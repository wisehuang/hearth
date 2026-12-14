//! Executes the [`Action`]s the AI asks for (PLAN §4, §8), plus 「今天」
//! button taps.
//!
//! Identity rules, checked per action: reading works for anyone; actions
//! that record who did something (or change shared state) need a bound
//! account. Binding itself is an action, so unbound speakers reach the AI.

use anyhow::Result;
use jiff::civil::Weekday;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::snapshot::chore_line;
use crate::AppState;
use crate::domain::chores::{self, local_date};
use crate::domain::identity::{self, BindOutcome, Person};
use crate::domain::reminders::{self, CancelOutcome, Plan, Repeat, ReplaceOutcome};
use crate::domain::{memos, quota};
use crate::line::client::Message;
use crate::memory::ForgetOutcome;
use crate::tools::{Action, ChoreChange, NewChore, NewReminder, ReminderChange};

pub const HELP: &str = "用「hearth」開頭、@我，或回覆我的訊息，直接用說的就好。我問你問題時，3 分鐘內可以直接回答。例如：
・hearth 今天
・hearth 我刷好牙了，順便記一下買飼料
・hearth 飼料買好了／剛剛那個按錯了
・hearth 明天 18:00 提醒我帶維妮看醫生
・hearth 每週三 20:00 提醒倒垃圾，我們輪流
・hearth 新增家務：每天 20:00 洗碗，我們輪流
・hearth 看醫生改到 19:00／不用提醒看醫生了
・hearth 這週六輪到誰？／維妮什麼時候看醫生？
・hearth 記住維妮對雞肉過敏／維妮可以吃什麼？
・hearth 記憶清單／本月推播用量
第一次使用請先說「hearth 我是 vicky」綁定帳號。";

pub(crate) const NO_USER_ID: &str =
    "LINE 沒有提供你的帳號資訊，無法辨識是誰。請更新 LINE App 後再試。";
const MEMORY_OFF: &str = "記憶功能尚未設定（缺少 MEM0_API_KEY）";
const MEMORY_DOWN: &str = "記憶功能暫時無法使用，請稍後再試";
/// How many remembered facts a search gives the model.
const MEMORY_TOP_K: u32 = 8;

/// What came of an action.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Goes to the user exactly as is. Every change is reported this way, so
    /// what they read about it never depends on the model.
    Show(Message),
    /// Facts for the model to answer from.
    Data(String),
    /// Nothing happened, and why; the model explains or tries again.
    Refused(String),
}

fn show(text: impl Into<String>) -> Outcome {
    Outcome::Show(Message::text(text))
}

fn refused(text: impl Into<String>) -> Outcome {
    Outcome::Refused(text.into())
}

/// Carries out `action` for LINE account `user_id` (which LINE does not
/// always include).
pub async fn run(
    state: &AppState,
    user_id: Option<&str>,
    action: Action,
    now: Timestamp,
) -> Result<Outcome> {
    let pool = &state.db;
    let person = match user_id {
        Some(uid) => identity::person_for(pool, uid).await?,
        None => None,
    };

    Ok(match action {
        Action::Today => Outcome::Show(today(state, now).await?),
        Action::Help => show(HELP),
        Action::ListMemos => show(memo_list(&memos::open(pool).await?, usize::MAX)),
        Action::ListReminders => show(reminder_list(state, now).await?),
        Action::ListMemories => memory_list(state).await,
        Action::Quota => show(quota_text(state, now).await?),
        Action::Chores { from, to } => {
            let today = local_date(now, &state.tz);
            let lines: Vec<String> = chores::between(pool, from, to)
                .await?
                .iter()
                .map(|d| chore_line(d, today, &state.tz))
                .collect();
            Outcome::Data(lines.join("\n"))
        }
        Action::SearchMemory { query } => search_memory(state, &query).await,
        Action::WhoAmI => match (&person, user_id) {
            (Some(p), _) => show(format!("這個帳號是 {}", p.display_name)),
            (None, Some(_)) => show(bind_hint(state).await?),
            (None, None) => show(NO_USER_ID),
        },
        Action::Bind { slug } => match user_id {
            None => show(NO_USER_ID),
            Some(uid) => show(match identity::bind(pool, uid, &slug).await? {
                BindOutcome::Bound(p) => format!("已綁定：這個帳號是 {}", p.display_name),
                BindOutcome::AlreadyBound(p) => format!(
                    "這個帳號已綁定為 {}，無法自行改綁（需由管理者設定 ACCOUNT_MAP_OVERRIDE）",
                    p.display_name
                ),
                BindOutcome::UnknownPerson => format!(
                    "找不到「{slug}」，可綁定：{}",
                    identity::slugs(pool).await?.join("、")
                ),
            }),
        },
        Action::AddMemo { .. }
        | Action::EditMemo { .. }
        | Action::CompleteMemo { .. }
        | Action::ReopenMemo { .. }
        | Action::CompleteChore { .. }
        | Action::UndoChore { .. }
        | Action::AddChore(_)
        | Action::EditChore { .. }
        | Action::RemoveChore { .. }
        | Action::Reminder(_)
        | Action::EditReminder { .. }
        | Action::CancelReminder { .. }
        | Action::Remember { .. }
        | Action::Forget { .. } => match (&person, user_id) {
            (Some(p), _) => person_action(state, action, p, now).await?,
            (None, Some(_)) => refused(bind_hint(state).await?),
            (None, None) => refused(NO_USER_ID),
        },
    })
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

/// A tap on a 完成 button. `a=done&i=<chore instance id>` comes from 「今天」
/// and overdue-chore pushes, `a=rdone&p=<push id>` from a pushed reminder.
/// Anything else is not ours and gets no reply. Both record who did it, so
/// the account must be bound.
pub async fn postback(
    state: &AppState,
    user_id: Option<&str>,
    data: &str,
    now: Timestamp,
) -> Result<Option<String>> {
    let mut action = None;
    let mut instance_id = None;
    let mut push_id = None;
    for pair in data.split('&') {
        match pair.split_once('=') {
            Some(("a", v)) => action = Some(v),
            Some(("i", v)) => instance_id = v.parse::<i64>().ok(),
            Some(("p", v)) => push_id = v.parse::<i64>().ok(),
            _ => {}
        }
    }
    let target = match (action, instance_id, push_id) {
        (Some("done"), Some(id), _) => Tap::Chore(id),
        (Some("rdone"), _, Some(id)) => Tap::Reminder(id),
        _ => {
            tracing::warn!(data, "unknown postback data");
            return Ok(None);
        }
    };
    let Some(uid) = user_id else {
        return Ok(Some(NO_USER_ID.to_owned()));
    };
    let Some(p) = identity::person_for(&state.db, uid).await? else {
        return Ok(Some(bind_hint(state).await?));
    };
    let instance_id = match target {
        Tap::Chore(id) => id,
        Tap::Reminder(id) => {
            return Ok(Some(
                match reminders::complete_push(&state.db, id, p.id, now).await? {
                    reminders::DoneOutcome::Done { text } => {
                        format!("✅ {} 完成了：{text}", p.display_name)
                    }
                    reminders::DoneOutcome::AlreadyDone { text, by, at } => {
                        format!("{text} 已由 {by} 在 {} 完成", hhmm(at, &state.tz))
                    }
                    reminders::DoneOutcome::NotFound => "找不到這個提醒".to_owned(),
                },
            ));
        }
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

enum Tap {
    Chore(i64),
    Reminder(i64),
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
) -> Result<Outcome> {
    let pool = &state.db;
    let tz = &state.tz;
    let no_memo = |id: i64| refused(format!("找不到備忘 #{id}"));
    Ok(match action {
        Action::AddMemo { text } => match memos::add(pool, &text, p.id).await? {
            Some(m) => show(format!("已記下 #{}：{}", m.id, m.text)),
            None => refused("內容是空的"),
        },
        Action::EditMemo { id, text } => match memos::edit(pool, id, &text).await? {
            Some(m) => show(format!("已修改 #{}：{}", m.id, m.text)),
            None => no_memo(id),
        },
        Action::CompleteMemo { id } => match memos::complete(pool, id).await? {
            memos::CompleteOutcome::Completed(m) => show(format!("已完成 #{}：{}", m.id, m.text)),
            memos::CompleteOutcome::AlreadyDone(m) => {
                show(format!("#{} 已經完成過了：{}", m.id, m.text))
            }
            memos::CompleteOutcome::NotFound => no_memo(id),
        },
        Action::ReopenMemo { id } => match memos::reopen(pool, id).await? {
            Some(m) => show(format!("已改回待辦 #{}：{}", m.id, m.text)),
            None => no_memo(id),
        },
        Action::CompleteChore { id, by } => {
            let members = identity::persons(pool).await?;
            let who = match member_or(by.as_deref(), p, &members) {
                Ok(m) => m,
                Err(outcome) => return Ok(outcome),
            };
            let date = local_date(now, tz);
            match chores::complete(pool, date, id, who.id, now).await? {
                chores::CompleteOutcome::Completed(s) => {
                    show(format!("{} 完成，記錄為 {}", s.name, who.display_name))
                }
                chores::CompleteOutcome::AlreadyDone(s) => show(done_line(&s, tz)),
                // complete looks up today's instance, so NotToday can't occur.
                chores::CompleteOutcome::NotToday(_) | chores::CompleteOutcome::NotFound => {
                    no_chore(id)
                }
            }
        }
        Action::UndoChore { id } => match chores::find(pool, id).await? {
            None => no_chore(id),
            Some(c) => {
                if chores::undo(pool, local_date(now, tz), id).await? {
                    show(format!("已把今天的{}改回未完成", c.name))
                } else {
                    refused(format!("今天的{}本來就還沒完成", c.name))
                }
            }
        },
        Action::AddChore(new) => add_chore(state, new, p, now).await?,
        Action::EditChore { id, change } => edit_chore(state, id, change, p, now).await?,
        Action::RemoveChore { id } => {
            match chores::archive(pool, id, local_date(now, tz), now).await? {
                Some(c) => show(format!(
                    "已刪除家務 #{}：{}（之前的紀錄保留）",
                    c.id, c.name
                )),
                None => no_chore(id),
            }
        }
        Action::Reminder(new) => add_reminder(state, new, p, now).await?,
        Action::EditReminder { id, change } => edit_reminder(state, id, change, p, now).await?,
        Action::CancelReminder { id } => match reminders::cancel(pool, id).await? {
            CancelOutcome::Cancelled(r) => show(format!(
                "已取消提醒 #{}：{} {}",
                r.id,
                reminder_when(&r, now, tz),
                r.text
            )),
            CancelOutcome::NotPending => refused(format!("提醒 #{id} 已經送出或失效，無法取消")),
            CancelOutcome::NotFound => refused(format!("找不到提醒 #{id}")),
        },
        Action::Remember { text } => match &state.memory {
            None => show(MEMORY_OFF),
            Some(m) => match m.add(&text, &p.slug).await {
                Ok(()) => show(format!("已記住：{text}")),
                Err(err) => memory_down(err, "add"),
            },
        },
        Action::Forget { id } => forget(state, &id).await,
        _ => unreachable!("only person-scoped actions are routed here"),
    })
}

fn no_chore(id: i64) -> Outcome {
    refused(format!("找不到家務 #{id}"))
}

/// The person `slug` names, or the speaker.
fn member_or<'a>(
    slug: Option<&str>,
    speaker: &'a Person,
    members: &'a [Person],
) -> Result<&'a Person, Outcome> {
    match slug {
        None => Ok(speaker),
        Some(slug) => members
            .iter()
            .find(|m| m.slug == slug)
            .ok_or_else(|| unknown_person(slug, members)),
    }
}

async fn add_chore(state: &AppState, new: NewChore, p: &Person, now: Timestamp) -> Result<Outcome> {
    let members = identity::persons(&state.db).await?;
    let first = if new.rotate {
        match member_or(new.first.as_deref(), p, &members) {
            Ok(m) => Some(m.id),
            Err(outcome) => return Ok(outcome),
        }
    } else {
        None
    };
    let today = local_date(now, &state.tz);
    let chore = chores::NewChore {
        name: new.name,
        due: new.due,
        remind_if_undone: new.remind,
        first,
    };
    chore_receipt(
        state,
        "已新增家務",
        chores::add(&state.db, &chore, today).await?,
        today,
    )
    .await
}

async fn edit_chore(
    state: &AppState,
    id: i64,
    change: ChoreChange,
    p: &Person,
    now: Timestamp,
) -> Result<Outcome> {
    let pool = &state.db;
    let today = local_date(now, &state.tz);
    let Some(old) = chores::find(pool, id).await? else {
        return Ok(no_chore(id));
    };
    let members = identity::persons(pool).await?;
    let rota = match (change.rotate, change.first.as_deref()) {
        (Some(false), _) => Some(None),
        (None | Some(true), Some(slug)) => match member_or(Some(slug), p, &members) {
            Ok(m) => Some(Some(m.id)),
            Err(outcome) => return Ok(outcome),
        },
        // Already taking turns: nothing to change.
        (Some(true), None) if old.rotates => None,
        // Starting to take turns with no one named: the speaker starts.
        (Some(true), None) => Some(Some(p.id)),
        (None, None) => None,
    };
    let change = chores::ChoreChange {
        name: change.name,
        due: change.due,
        remind_if_undone: change.remind,
        rota,
    };
    chore_receipt(
        state,
        "已修改家務",
        chores::edit(pool, id, &change, today).await?,
        today,
    )
    .await
}

/// "已新增家務 #3：洗碗 每天 20:00，輪流（今天輪到 Vicky），沒做完 20:15 提醒"
async fn chore_receipt(
    state: &AppState,
    head: &str,
    outcome: chores::ChoreOutcome,
    today: jiff::civil::Date,
) -> Result<Outcome> {
    Ok(match outcome {
        chores::ChoreOutcome::Done(c) => {
            let on_duty = chores::day_status(&state.db, today)
                .await?
                .into_iter()
                .find(|s| s.chore_id == c.id)
                .and_then(|s| s.assignee);
            show(format!(
                "{head} #{}：{}",
                c.id,
                chore_summary(&c, on_duty.as_deref())
            ))
        }
        chores::ChoreOutcome::NameTaken => refused("已經有同名的家務了，請換個名字或修改原本那項"),
        chores::ChoreOutcome::NotFound => refused("找不到這項家務"),
    })
}

/// "洗碗 每天 20:00，輪流（今天輪到 Vicky），沒做完 20:15 提醒"
pub(crate) fn chore_summary(c: &chores::Chore, on_duty: Option<&str>) -> String {
    let who = match (c.rotates, on_duty) {
        (true, Some(name)) => format!("輪流（今天輪到 {name}）"),
        (true, None) => "輪流".to_owned(),
        (false, _) => "誰做都可以".to_owned(),
    };
    let remind = if c.remind_if_undone {
        let at = c.due.saturating_add(crate::scheduler::REMIND_AFTER);
        format!("沒做完 {} 提醒", at.strftime("%H:%M"))
    } else {
        "不提醒".to_owned()
    };
    format!(
        "{} 每天 {}，{who}，{remind}",
        c.name,
        c.due.strftime("%H:%M")
    )
}

fn unknown_person(slug: &str, members: &[Person]) -> Outcome {
    let known: Vec<&str> = members.iter().map(|m| m.slug.as_str()).collect();
    refused(format!("找不到「{slug}」，家裡的人：{}", known.join("、")))
}

/// Person ids for `slugs`.
fn who(slugs: &[String], members: &[Person]) -> Result<Vec<i64>, Outcome> {
    let mut ids = Vec::new();
    for slug in slugs {
        match members.iter().find(|m| &m.slug == slug) {
            Some(m) => ids.push(m.id),
            None => return Err(unknown_person(slug, members)),
        }
    }
    Ok(ids)
}

/// Who takes turns, given who was named. Decision 2026-12-11: with no one
/// named the speaker starts; everyone not named follows in rota order, so a
/// rota always covers everyone.
fn rota(mut ids: Vec<i64>, speaker: &Person, members: &[Person]) -> Vec<i64> {
    if ids.is_empty() {
        ids.push(speaker.id);
    }
    for m in members {
        if !ids.contains(&m.id) {
            ids.push(m.id);
        }
    }
    ids
}

async fn add_reminder(
    state: &AppState,
    new: NewReminder,
    p: &Person,
    now: Timestamp,
) -> Result<Outcome> {
    let members = identity::persons(&state.db).await?;
    let persons = match who(&new.assignees, &members) {
        Ok(ids) if new.rotate => rota(ids, p, &members),
        Ok(ids) => ids,
        Err(outcome) => return Ok(outcome),
    };
    let plan = Plan {
        at: new.at,
        text: new.text,
        persons,
        repeat: new.repeat,
        rotate: new.rotate,
    };
    Ok(
        match reminders::create(&state.db, &plan, now, &state.tz).await? {
            Some(r) => show(reminder_receipt("已設定提醒", &r, now, &state.tz)),
            None => past(&plan),
        },
    )
}

async fn edit_reminder(
    state: &AppState,
    id: i64,
    change: ReminderChange,
    p: &Person,
    now: Timestamp,
) -> Result<Outcome> {
    let (pool, tz) = (&state.db, &state.tz);
    let Some(stored) = reminders::find(pool, id, tz).await? else {
        return Ok(refused(format!("找不到待送出的提醒 #{id}")));
    };
    let old = stored.plan;
    let repeat = change.repeat.unwrap_or_else(|| old.repeat.clone());
    // Becoming a one-off or mentioning no one ends the turns; otherwise they
    // go on unless changed.
    let no_one = change.assignees.as_ref().is_some_and(Vec::is_empty);
    let rotate = change.rotate.unwrap_or(old.rotate && !no_one) && repeat != Repeat::Once;
    if change.rotate == Some(true) && !rotate {
        return Ok(refused("單次提醒不能輪流"));
    }
    if repeat == Repeat::Once && old.repeat != Repeat::Once && change.at.is_none() {
        return Ok(refused("改成單次提醒需要日期和時間"));
    }
    let members = identity::persons(pool).await?;
    let named = match &change.assignees {
        None => old.persons.clone(),
        Some(slugs) => match who(slugs, &members) {
            Ok(ids) => ids,
            Err(outcome) => return Ok(outcome),
        },
    };
    let persons = if rotate {
        rota(named, p, &members)
    } else {
        named
    };
    // Naming people says whose turn is next, even if the order stays the same.
    let keep_rota = stored
        .rota_start
        .filter(|_| change.assignees.is_none() && repeat == old.repeat);
    // A new rhythm starts now, not at the old one's next occurrence; and on
    // a day it can still go out, since the first turn is for that day.
    let at = match change.at {
        Some(at) => at,
        None if repeat == old.repeat => old.at,
        None => {
            let at = local_date(now, tz).to_datetime(old.at.time());
            if at.to_zoned_datetime(tz.clone())?.timestamp() > now {
                at
            } else {
                at.date().tomorrow()?.to_datetime(at.time())
            }
        }
    };
    let plan = Plan {
        at,
        text: change.text.unwrap_or(old.text),
        persons,
        repeat,
        rotate,
    };
    Ok(
        match reminders::replace(pool, id, stored.fire_at, &plan, keep_rota, now, tz).await? {
            ReplaceOutcome::Replaced(r) => show(reminder_receipt("已修改提醒", &r, now, tz)),
            ReplaceOutcome::Past => past(&plan),
            ReplaceOutcome::NotPending => {
                refused(format!("提醒 #{id} 剛好正在送出，沒有修改，請再說一次"))
            }
        },
    )
}

fn past(plan: &Plan) -> Outcome {
    refused(format!(
        "{} 已經過了，沒有設定",
        plan.at.strftime("%Y-%m-%d %H:%M")
    ))
}

fn reminder_receipt(head: &str, r: &reminders::Reminder, now: Timestamp, tz: &TimeZone) -> String {
    let what = format!("{head} #{}：{} {}", r.id, reminder_when(r, now, tz), r.text);
    if r.repeat == Repeat::Once {
        return format!("{what}{}", mentions(r));
    }
    let at: String = r.people.iter().map(|n| format!(" @{n}")).collect();
    let turns = match (r.rotate, &r.repeat) {
        (false, _) => "",
        (true, Repeat::Daily) => "，之後每天輪流",
        (true, _) => "，之後每次輪流",
    };
    format!(
        "{what}\n下一次 {}{at}{turns}\n每次推播都會用掉群組每月 {} 則免費訊息的一部分",
        local_datetime_label(r.fire_at, now, tz),
        quota::MONTHLY_FREE_MESSAGES
    )
}

/// The most relevant remembered facts. A semantic search always finds
/// something, so the model is told to judge whether they answer anything.
async fn search_memory(state: &AppState, query: &str) -> Outcome {
    let Some(m) = &state.memory else {
        return Outcome::Data(MEMORY_OFF.to_owned());
    };
    match m.search(query, MEMORY_TOP_K).await {
        Ok(found) if found.is_empty() => Outcome::Data("沒有記住相關的事".to_owned()),
        Ok(found) => {
            let mut out = String::from("最接近的幾件（不一定相關，無關的不要用）：");
            for x in found {
                out.push_str(&format!("\n[{}] {}", x.short_id(), x.memory));
            }
            Outcome::Data(out)
        }
        Err(err) => Outcome::Data(match memory_down(err, "search") {
            Outcome::Show(m) => m.plain_text().to_owned(),
            Outcome::Data(s) | Outcome::Refused(s) => s,
        }),
    }
}

/// Deletes by id prefix only (see `assistant` for the check that the user
/// has seen the id): a semantic match can be the wrong memory.
async fn forget(state: &AppState, prefix: &str) -> Outcome {
    let Some(m) = &state.memory else {
        return show(MEMORY_OFF);
    };
    match m.forget(prefix).await {
        Ok(ForgetOutcome::Forgotten(x)) => show(format!("已忘記：{}", x.memory)),
        Ok(ForgetOutcome::NotFound) => refused(format!("找不到代號 {prefix}")),
        Ok(ForgetOutcome::Ambiguous(list)) => {
            let mut out = format!("代號 {prefix} 對到不只一件，請用完整一點的代號：");
            for x in &list {
                out.push_str(&format!("\n[{}] {}", x.id, x.memory));
            }
            refused(out)
        }
        Err(err) => memory_down(err, "forget"),
    }
}

/// Mem0 failures degrade to a message, like AI failures, rather than the
/// generic error reply.
fn memory_down(err: anyhow::Error, op: &str) -> Outcome {
    tracing::error!(error = format!("{err:#}"), op, "memory call failed");
    show(MEMORY_DOWN)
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
    let due = reminders::on_date(&state.db, date, now, tz).await?;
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

    if !due.is_empty() {
        let mut text = String::from("今天的提醒：");
        for r in &due {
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
async fn memory_list(state: &AppState) -> Outcome {
    let Some(m) = &state.memory else {
        return show(MEMORY_OFF);
    };
    match m.list().await {
        Ok(l) if l.memories.is_empty() => show("目前沒有記住任何事"),
        Ok(l) => {
            let mut out = String::from("記住的事（要刪除請說「忘記」加代號）：");
            for x in &l.memories {
                out.push_str(&format!("\n[{}] {}", x.short_id(), x.memory));
            }
            if l.total > l.memories.len() {
                out.push_str(&format!("\n…還有 {} 件未列出", l.total - l.memories.len()));
            }
            show(out)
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
pub(super) fn mentions(r: &reminders::Reminder) -> String {
    if r.people.is_empty() {
        return String::new();
    }
    let at: Vec<String> = r.people.iter().map(|n| format!("@{n}")).collect();
    let turns = if r.rotate { "，輪流" } else { "" };
    format!("（{}{turns}）", at.join(" "))
}

/// "每天 08:00", "每週一、三 08:00", "每月 5 號 08:00"; a one-off's date and
/// time.
pub(super) fn reminder_when(r: &reminders::Reminder, now: Timestamp, tz: &TimeZone) -> String {
    const WORKDAYS: [Weekday; 5] = [
        Weekday::Monday,
        Weekday::Tuesday,
        Weekday::Wednesday,
        Weekday::Thursday,
        Weekday::Friday,
    ];
    let every = match &r.repeat {
        Repeat::Once => return local_datetime_label(r.fire_at, now, tz),
        Repeat::Daily => "每天".to_owned(),
        Repeat::Weekly(days) if days[..] == WORKDAYS => "平日".to_owned(),
        Repeat::Weekly(days) => {
            let days: Vec<&str> = days.iter().map(|d| weekday_zh(*d)).collect();
            format!("每週{}", days.join("、"))
        }
        Repeat::Monthly(day) => format!("每月 {day} 號"),
    };
    format!("{every} {}", hhmm(r.fire_at, tz))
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

pub(super) fn hhmm(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned_datetime(tz.clone())
        .strftime("%H:%M")
        .to_string()
}

pub(super) fn weekday_zh(w: Weekday) -> &'static str {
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
        match run(s, uid, action, now()).await.unwrap() {
            Outcome::Show(m) => text_of(m),
            Outcome::Data(text) | Outcome::Refused(text) => text,
        }
    }

    fn bind(slug: &str) -> Action {
        Action::Bind { slug: slug.into() }
    }

    /// Set for 2026-12-`day`.
    fn remind(day: i8, hour: i8, text: &str, repeat: Repeat) -> NewReminder {
        NewReminder {
            at: jiff::civil::date(2026, 12, day).at(hour, 0, 0, 0),
            text: text.into(),
            repeat,
            assignees: vec![],
            rotate: false,
        }
    }

    /// The seeded 維妮刷牙 (after walk_am and walk_pm, since removed).
    const BRUSH: i64 = 3;
    const BRUSHED: Action = Action::CompleteChore {
        id: BRUSH,
        by: None,
    };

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
            BRUSHED,
            Action::UndoChore { id: BRUSH },
            Action::RemoveChore { id: BRUSH },
            Action::ReopenMemo { id: 1 },
            Action::CompleteMemo { id: 1 },
            Action::CancelReminder { id: 1 },
            Action::Remember { text: "x".into() },
            Action::Forget {
                id: "ab12cd34".into(),
            },
            Action::Reminder(remind(20, 9, "x", Repeat::Once)),
            Action::EditReminder {
                id: 1,
                change: ReminderChange::default(),
            },
        ] {
            assert!(
                act(&s, Some("U9"), action).await.contains("請先綁定"),
                "person-scoped actions need a bound account"
            );
        }
        assert_eq!(act(&s, None, BRUSHED).await, NO_USER_ID);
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
            Action::Reminder(remind(13, 9, "繳電費", Repeat::Once)),
        )
        .await;
        assert!(
            set.starts_with("已設定提醒 #") && set.contains("：12/13（日）09:00 繳電費"),
            "{set}"
        );
        let past = act(
            &s,
            Some("Uj"),
            Action::Reminder(remind(12, 9, "x", Repeat::Once)),
        )
        .await;
        assert!(past.starts_with("2026-12-12 09:00 已經過了"), "{past}");

        // Daily at a time already past today starts tomorrow, not an error.
        let daily = act(
            &s,
            Some("Uj"),
            Action::Reminder(remind(12, 9, "吃藥", Repeat::Daily)),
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
        let reminder = |daily, assignees: &[&str], rotate| {
            let repeat = if daily { Repeat::Daily } else { Repeat::Once };
            Action::Reminder(NewReminder {
                assignees: assignees.iter().map(|a| a.to_string()).collect(),
                rotate,
                ..remind(12, 21, "幫維妮刷牙", repeat)
            })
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
            set.ends_with("21:00 幫維妮刷牙（@Vicky @Jonathan）"),
            "{set}"
        );

        let list = act(&s, None, Action::ListReminders).await;
        assert!(
            list.contains("每天 21:00 幫維妮刷牙（@Vicky，輪流）"),
            "{list}"
        );
        let today = act(&s, None, Action::Today).await;
        assert!(
            today.contains("今天的提醒：\n21:00 幫維妮刷牙（@Vicky，輪流）\n21:00 幫維妮刷牙（@Jonathan，輪流）\n21:00 幫維妮刷牙（@Vicky @Jonathan）"),
            "{today}"
        );

        assert_eq!(
            act(&s, Some("Uv"), reminder(true, &["bob"], true)).await,
            "找不到「bob」，家裡的人：jonathan、vicky"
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
            act(&s, Some("Uj"), BRUSHED).await,
            "維妮刷牙 完成，記錄為 Jonathan"
        );
        assert_eq!(
            act(&s, Some("Uv"), BRUSHED).await,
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
        let Outcome::Show(Message::Flex { alt_text, contents }) =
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
        let Outcome::Show(Message::Flex { alt_text, contents }) =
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
        s.memory = Some(crate::memory::MemoryClient::new(
            "m".into(),
            Some(mem0.uri()),
        ));

        assert_eq!(
            act(&s, Some("U9"), Action::ListMemories).await,
            "記住的事（要刪除請說「忘記」加代號）：\n[ab12cd34] 維妮對雞肉過敏\n…還有 50 件未列出",
            "read-only: open to unbound accounts"
        );
        assert_eq!(
            act(
                &s,
                Some("U9"),
                Action::SearchMemory {
                    query: "維妮對什麼過敏？".into()
                }
            )
            .await,
            "最接近的幾件（不一定相關，無關的不要用）：\n[ab12cd34] 維妮對雞肉過敏"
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
        let forget = |id: &str| Action::Forget { id: id.into() };
        assert_eq!(
            act(&s, Some("Uv"), forget("ffffffff")).await,
            "找不到代號 ffffffff"
        );
        assert_eq!(
            act(&s, Some("Uv"), forget("ab12cd34")).await,
            "已忘記：維妮對雞肉過敏"
        );
    }

    #[sqlx::test]
    async fn chores_are_set_up_by_talking(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uj"), bind("jonathan")).await;
        let dishes = |first: Option<&str>| {
            Action::AddChore(NewChore {
                name: "洗碗".into(),
                due: jiff::civil::time(20, 30, 0, 0),
                remind: true,
                rotate: true,
                first: first.map(Into::into),
            })
        };
        assert!(
            act(&s, Some("Uj"), dishes(Some("bob")))
                .await
                .contains("找不到「bob」")
        );
        // No one named: the speaker starts.
        assert_eq!(
            act(&s, Some("Uj"), dishes(None)).await,
            "已新增家務 #4：洗碗 每天 20:30，輪流（今天輪到 Jonathan），沒做完 20:45 提醒"
        );
        assert!(
            act(&s, Some("Uj"), dishes(None))
                .await
                .contains("已經有同名的家務")
        );
        assert!(
            act(&s, Some("Uj"), Action::Today)
                .await
                .contains("洗碗 20:30（Jonathan）：未完成")
        );

        let edit = |change| Action::EditChore { id: 4, change };
        assert_eq!(
            act(
                &s,
                Some("Uj"),
                edit(ChoreChange {
                    first: Some("vicky".into()),
                    remind: Some(false),
                    ..Default::default()
                })
            )
            .await,
            "已修改家務 #4：洗碗 每天 20:30，輪流（今天輪到 Vicky），不提醒"
        );
        assert_eq!(
            act(
                &s,
                Some("Uj"),
                edit(ChoreChange {
                    rotate: Some(false),
                    ..Default::default()
                })
            )
            .await,
            "已修改家務 #4：洗碗 每天 20:30，誰做都可以，不提醒"
        );
        assert_eq!(
            act(&s, Some("Uj"), Action::CompleteChore { id: 4, by: None }).await,
            "洗碗 完成，記錄為 Jonathan"
        );
        assert_eq!(
            act(&s, Some("Uj"), Action::RemoveChore { id: 4 }).await,
            "已刪除家務 #4：洗碗（之前的紀錄保留）"
        );
        assert!(
            act(&s, Some("Uj"), Action::CompleteChore { id: 4, by: None })
                .await
                .contains("找不到家務 #4")
        );
        assert!(!act(&s, Some("Uj"), Action::Today).await.contains("洗碗"));
    }

    #[sqlx::test]
    async fn brushing_is_recorded_for_whoever_did_it(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uj"), bind("jonathan")).await;
        let by = |slug: &str| Action::CompleteChore {
            id: BRUSH,
            by: Some(slug.into()),
        };
        assert_eq!(
            act(&s, Some("Uj"), by("vicky")).await,
            "維妮刷牙 完成，記錄為 Vicky"
        );
        assert!(
            act(&s, Some("Uj"), Action::UndoChore { id: BRUSH })
                .await
                .contains("改回未完成")
        );
        assert!(
            act(&s, Some("Uj"), by("bob"))
                .await
                .contains("找不到「bob」")
        );
        assert_eq!(
            act(&s, Some("Uj"), BRUSHED).await,
            "維妮刷牙 完成，記錄為 Jonathan"
        );
    }

    #[sqlx::test]
    async fn reminders_can_be_edited_and_repeat_weekly_or_monthly(pool: PgPool) {
        let s = state(pool);
        act(&s, Some("Uj"), bind("jonathan")).await;
        let weekly = Repeat::Weekly(vec![Weekday::Wednesday]);
        let set = act(
            &s,
            Some("Uj"),
            Action::Reminder(NewReminder {
                rotate: true,
                ..remind(12, 20, "倒垃圾", weekly)
            }),
        )
        .await;
        assert!(
            set.contains("：每週三 20:00 倒垃圾\n下一次 12/16（三）20:00 @Jonathan，之後每次輪流"),
            "{set}"
        );
        let id: i64 = set["已設定提醒 #".len()..]
            .split('：')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let edit = |change| Action::EditReminder { id, change };

        let moved = act(
            &s,
            Some("Uj"),
            edit(ReminderChange {
                repeat: Some(Repeat::Monthly(31)),
                rotate: Some(false),
                assignees: Some(vec![]),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            moved.starts_with(&format!(
                "已修改提醒 #{id}：每月 31 號 20:00 倒垃圾\n下一次 12/31（四）20:00\n"
            )),
            "{moved}"
        );
        let once = edit(ReminderChange {
            repeat: Some(Repeat::Once),
            ..Default::default()
        });
        assert!(act(&s, Some("Uj"), once).await.contains("需要日期和時間"));

        // Back to weekly: this Wednesday, not the first one after 12/31.
        let weekly = act(
            &s,
            Some("Uj"),
            edit(ReminderChange {
                repeat: Some(Repeat::Weekly(vec![Weekday::Wednesday])),
                assignees: Some(vec!["vicky".into()]),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            weekly.contains("下一次 12/16（三）20:00 @Vicky\n"),
            "{weekly}"
        );
        // Taking turns starts with whoever it already mentioned.
        let turns = act(
            &s,
            Some("Uj"),
            edit(ReminderChange {
                rotate: Some(true),
                ..Default::default()
            }),
        )
        .await;
        assert!(turns.contains("@Vicky，之後每次輪流"), "{turns}");
        // 12/16 was Vicky's, so 12/23 is Jonathan's. Naming Vicky gives it to
        // her, although the order of the two stays the same.
        let sent: Timestamp = "2026-12-16T12:00:30Z".parse().unwrap();
        reminders::enqueue_recurring(&s.db, sent, &s.tz)
            .await
            .unwrap();
        let list = act(&s, None, Action::ListReminders).await;
        assert!(list.contains("倒垃圾（@Jonathan，輪流）"), "{list}");
        let named = edit(ReminderChange {
            assignees: Some(vec!["vicky".into()]),
            ..Default::default()
        });
        let Outcome::Show(named) = run(&s, Some("Uj"), named, sent).await.unwrap() else {
            panic!()
        };
        let named = text_of(named);
        assert!(named.contains("下一次 12/23（三）20:00 @Vicky"), "{named}");
        // Made daily after today's time has passed: the first push, which is
        // tomorrow's, goes to the one named.
        let daily = edit(ReminderChange {
            repeat: Some(Repeat::Daily),
            assignees: Some(vec!["vicky".into()]),
            ..Default::default()
        });
        let Outcome::Show(daily) = run(&s, Some("Uj"), daily, sent).await.unwrap() else {
            panic!()
        };
        let daily = text_of(daily);
        assert!(daily.contains("下一次 12/17（四）20:00 @Vicky"), "{daily}");
        // Mentioning no one ends the turns.
        let no_one = act(
            &s,
            Some("Uj"),
            edit(ReminderChange {
                assignees: Some(vec![]),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            !no_one.contains('@') && !no_one.contains("輪流"),
            "{no_one}"
        );
        let missing = Action::EditReminder {
            id: 9999,
            change: ReminderChange::default(),
        };
        assert!(act(&s, Some("Uj"), missing).await.contains("找不到"));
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
