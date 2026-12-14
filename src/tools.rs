//! The tools the AI can call, and the [`Action`] each call becomes.
//!
//! The model never touches the database: a call is validated here (strict
//! schemas guarantee the shape, not the sense) and then carried out by
//! `handlers::commands`. A call that makes no sense is answered with an
//! explanation the model can act on, never guessed at.

use jiff::civil::{Date, DateTime, Time, Weekday};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::domain::identity::Person;
use crate::domain::reminders::Repeat;

/// Longest date range [`Action::Chores`] accepts, in days.
const MAX_CHORE_DAYS: i32 = 92;

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    // Shown to the user as the program formats them.
    Today,
    ListMemos,
    ListReminders,
    ListMemories,
    Quota,
    Help,
    WhoAmI,

    // Looked up for the model, which answers in its own words.
    /// Who is (or was) on duty, and who did it, on each date.
    Chores {
        from: Date,
        to: Date,
    },
    SearchMemory {
        query: String,
    },

    // Changes.
    /// The speaker says which person they are (slug, lowercase ASCII).
    Bind {
        slug: String,
    },
    AddMemo {
        text: String,
    },
    EditMemo {
        id: i64,
        text: String,
    },
    CompleteMemo {
        id: i64,
    },
    ReopenMemo {
        id: i64,
    },
    /// Today's chore `id` was done by `by` (a slug), or by the speaker.
    CompleteChore {
        id: i64,
        by: Option<String>,
    },
    UndoChore {
        id: i64,
    },
    AddChore(NewChore),
    EditChore {
        id: i64,
        change: ChoreChange,
    },
    RemoveChore {
        id: i64,
    },
    Reminder(NewReminder),
    EditReminder {
        id: i64,
        change: ReminderChange,
    },
    CancelReminder {
        id: i64,
    },
    /// Store a fact the speaker explicitly asked to be remembered.
    Remember {
        text: String,
    },
    /// Forget the remembered fact whose id starts with this.
    Forget {
        id: String,
    },
}

/// A reminder pushed to the group at local time `at`. `assignees` are person
/// slugs to @, in the order said; with `rotate` they take turns, and an
/// incomplete or empty list is filled in by the handler.
#[derive(Debug, Clone, PartialEq)]
pub struct NewReminder {
    pub at: DateTime,
    pub text: String,
    pub repeat: Repeat,
    pub assignees: Vec<String>,
    pub rotate: bool,
}

/// A daily chore. With `rotate`, members take turns starting with `first`
/// (a slug; the speaker if `None`) today; without, anyone does it.
#[derive(Debug, Clone, PartialEq)]
pub struct NewChore {
    pub name: String,
    pub due: Time,
    pub remind: bool,
    pub rotate: bool,
    pub first: Option<String>,
}

/// What to change about a chore; `None` leaves it as it is. `first` implies
/// taking turns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChoreChange {
    pub name: Option<String>,
    pub due: Option<Time>,
    pub remind: Option<bool>,
    pub rotate: Option<bool>,
    pub first: Option<String>,
}

/// What to change about a reminder; `None` leaves it as it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReminderChange {
    pub at: Option<DateTime>,
    pub text: Option<String>,
    pub repeat: Option<Repeat>,
    pub assignees: Option<Vec<String>>,
    pub rotate: Option<bool>,
}

/// Tool definitions for the Responses API.
pub fn definitions(members: &[Person]) -> Value {
    let slugs: Vec<&str> = members.iter().map(|p| p.slug.as_str()).collect();
    let person = json!({"type": "string", "enum": slugs});
    let mut person_or_null = slugs.iter().map(|s| json!(s)).collect::<Vec<_>>();
    person_or_null.push(Value::Null);
    let id = json!({"type": "integer"});
    let string = json!({"type": "string"});
    let date = json!({"type": "string", "description": "YYYY-MM-DD"});

    json!([
        tool(
            "show_today",
            "把「今天」卡片（今天的輪值、提醒、待辦備忘，附完成按鈕）直接顯示給使用者。只在使用者要看今天的整體狀況時用",
            json!({})
        ),
        tool(
            "show_memos",
            "把完整的待辦備忘清單直接顯示給使用者",
            json!({})
        ),
        tool(
            "show_reminders",
            "把完整的提醒清單直接顯示給使用者",
            json!({})
        ),
        tool(
            "show_memories",
            "把所有記住的事（含代號）直接顯示給使用者",
            json!({})
        ),
        tool("show_quota", "把本月推播用量直接顯示給使用者", json!({})),
        tool("show_help", "把使用說明直接顯示給使用者", json!({})),
        tool("who_am_i", "顯示說話者的帳號綁定到誰", json!({})),
        tool(
            "get_chores",
            "查某段日期每天各項家務輪到誰、誰在幾點完成。現況裡已有的日期不用查；一次最多 92 天",
            json!({
                "from": date, "to": date
            })
        ),
        tool(
            "search_memory",
            "搜尋家人要你記住的事。現況已列出記住的事；只有現況說還有沒列出的、或暫時讀不到時才需要查",
            json!({
                "query": string
            })
        ),
        tool(
            "complete_chore",
            "記錄今天的一項家務完成（例如刷好牙了）",
            json!({
                "id": {"type": "integer", "description": "現況「家務」裡的編號"},
                "by": {"type": ["string", "null"], "enum": person_or_null,
                       "description": "實際做的人；說話者自己做的填 null"}
            })
        ),
        tool(
            "undo_chore",
            "把今天的一項家務改回未完成（按錯，或要改記給別人時先用這個）",
            json!({"id": id})
        ),
        tool(
            "add_chore",
            "新增每天都要做、要記錄誰做了的家務（例如洗碗、倒垃圾、餵維妮），會出現在「今天」裡。不是每天做的事用提醒",
            json!({
                "name": {"type": "string", "description": "家務名稱，簡短，不含時間和人名"},
                "time": {"type": "string", "description": "每天應該完成的當地時間 HH:MM；沒說就問"},
                "rotate": {"type": "boolean", "description": "成員每天輪流；false 表示誰做都可以"},
                "first": {"type": ["string", "null"], "enum": person_or_null,
                          "description": "輪流時今天輪到誰；「我」是說話者；沒說填 null"},
                "remind": {"type": "boolean",
                           "description": "過了時間 15 分鐘還沒完成就推播提醒（佔每月提醒額度）。沒說不要提醒就填 true"}
            })
        ),
        tool(
            "edit_chore",
            "修改一項家務，編號不變。不改的欄位填 null",
            json!({
                "id": id,
                "name": {"type": ["string", "null"]},
                "time": {"type": ["string", "null"], "description": "HH:MM"},
                "rotate": {"type": ["boolean", "null"]},
                "first": {"type": ["string", "null"], "enum": person_or_null,
                          "description": "從今天起重新輪流，今天輪到誰"},
                "remind": {"type": ["boolean", "null"]}
            })
        ),
        tool(
            "remove_chore",
            "刪除一項家務，從今天起不再出現；之前的紀錄保留",
            json!({"id": id})
        ),
        tool(
            "add_memo",
            "新增一筆沒有時間的待辦",
            json!({"text": string})
        ),
        tool(
            "edit_memo",
            "改寫一筆備忘的內容",
            json!({"id": id, "text": string})
        ),
        tool("complete_memo", "完成一筆備忘", json!({"id": id})),
        tool("reopen_memo", "把已完成的備忘改回待辦", json!({"id": id})),
        tool(
            "set_reminder",
            "新增提醒，時間到會推播到群組",
            json!({
                "at": {"type": "string", "description": "當地時間 YYYY-MM-DDTHH:MM。每天的提醒填今天的日期（今天的時間已過也一樣），除非使用者說從哪天開始；每週、每月的填第一次的時間"},
                "text": {"type": "string", "description": "要提醒的事，簡短、保留原意，不含時間和人名標記"},
                "repeat": {"type": "string", "enum": ["once", "daily", "weekly", "monthly"]},
                "weekdays": {"type": "array", "items": {"type": "integer"},
                             "description": "weekly 才填：1=週一 … 7=週日（平日是 1 到 5）；否則 []"},
                "month_day": {"type": ["integer", "null"],
                              "description": "monthly 才填：1 到 31；月底填 31"},
                "assignees": {"type": "array", "items": person,
                              "description": "要 @ 的人，照說的順序；「我」是說話者，「我們、大家」是所有成員；沒說要提醒誰填 []"},
                "rotate": {"type": "boolean",
                           "description": "輪流，每次只 @ 一人；assignees 第一位是 at 那天輪到的人，沒說就填 []。單次提醒不能輪流"}
            })
        ),
        tool(
            "edit_reminder",
            "修改一筆提醒，編號不變。不改的欄位填 null",
            json!({
                "id": id,
                "at": {"type": ["string", "null"], "description": "新的當地時間 YYYY-MM-DDTHH:MM"},
                "text": {"type": ["string", "null"]},
                "repeat": {"type": ["string", "null"], "enum": ["once", "daily", "weekly", "monthly", null]},
                "weekdays": {"type": ["array", "null"], "items": {"type": "integer"}, "description": "1=週一 … 7=週日"},
                "month_day": {"type": ["integer", "null"]},
                "assignees": {"type": ["array", "null"], "items": person, "description": "新的完整名單；[] 表示不 @ 任何人"},
                "rotate": {"type": ["boolean", "null"]}
            })
        ),
        tool(
            "cancel_reminder",
            "取消一筆提醒（重複的提醒之後都不再提醒）",
            json!({"id": id})
        ),
        tool(
            "remember",
            "長期記住一件事。只在使用者明確要求記住，或你問了「要我記住嗎？」而對方同意時用",
            json!({
                "text": {"type": "string", "description": "完整的一句話，不要用「我」或「明天」這類離開對話就看不懂的說法"}
            })
        ),
        tool(
            "forget_memory",
            "刪除一件記住的事，無法復原。只有在該代號已經顯示給使用者看過、而且使用者確認後才能用",
            json!({
                "id": {"type": "string", "description": "8 碼代號"}
            })
        ),
        tool(
            "bind_account",
            "把說話者的 LINE 帳號綁定到成員。只在使用者明說自己是誰時用",
            json!({
                "name": {"type": "string", "description": "成員代號，英文小寫"}
            })
        ),
    ])
}

/// Strict mode needs every property required and no others allowed.
fn tool(name: &str, description: &str, properties: Value) -> Value {
    let required: Vec<&String> = properties
        .as_object()
        .map(|p| p.keys().collect())
        .unwrap_or_default();
    json!({
        "type": "function",
        "name": name,
        "description": description,
        "strict": true,
        "parameters": {
            "type": "object",
            "required": required,
            "properties": properties,
            "additionalProperties": false
        }
    })
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

#[derive(Deserialize)]
struct Id {
    id: i64,
}

#[derive(Deserialize)]
struct RawReminder {
    at: Option<String>,
    text: Option<String>,
    repeat: Option<String>,
    weekdays: Option<Vec<i8>>,
    month_day: Option<i8>,
    assignees: Option<Vec<String>>,
    rotate: Option<bool>,
}

#[derive(Deserialize)]
struct RawChore {
    name: Option<String>,
    time: Option<String>,
    rotate: Option<bool>,
    first: Option<String>,
    remind: Option<bool>,
}

/// Longest chore name, in characters: it is a label on a card.
const MAX_CHORE_NAME: usize = 30;

/// The [`Action`] for a tool call, or what is wrong with it (for the model).
pub fn parse_call(name: &str, arguments: &str) -> Result<Action, String> {
    Ok(match name {
        "show_today" => Action::Today,
        "show_memos" => Action::ListMemos,
        "show_reminders" => Action::ListReminders,
        "show_memories" => Action::ListMemories,
        "show_quota" => Action::Quota,
        "show_help" => Action::Help,
        "who_am_i" => Action::WhoAmI,
        "get_chores" => {
            #[derive(Deserialize)]
            struct Range {
                from: String,
                to: String,
            }
            let range: Range = args(arguments)?;
            let (from, to) = (local_date(&range.from)?, local_date(&range.to)?);
            let days = from.until(to).map_err(|e| e.to_string())?.get_days();
            if !(0..MAX_CHORE_DAYS).contains(&days) {
                return Err(format!("日期區間要在 1 到 {MAX_CHORE_DAYS} 天之間"));
            }
            Action::Chores { from, to }
        }
        "search_memory" => {
            #[derive(Deserialize)]
            struct Query {
                query: String,
            }
            Action::SearchMemory {
                query: filled(args::<Query>(arguments)?.query)?,
            }
        }
        "complete_chore" => {
            #[derive(Deserialize)]
            struct Done {
                id: i64,
                by: Option<String>,
            }
            let done: Done = args(arguments)?;
            Action::CompleteChore {
                id: done.id,
                by: done.by.map(|s| s.to_ascii_lowercase()),
            }
        }
        "undo_chore" => Action::UndoChore {
            id: args::<Id>(arguments)?.id,
        },
        "add_chore" => {
            let raw: RawChore = args(arguments)?;
            let rotate = raw.rotate.unwrap_or_default();
            let first = raw.first.map(|s| s.to_ascii_lowercase());
            if first.is_some() && !rotate {
                return Err("first 只在輪流時填；不輪流就是誰做都可以".into());
            }
            Action::AddChore(NewChore {
                name: chore_name(raw.name.unwrap_or_default())?,
                due: clock(raw.time.as_deref().unwrap_or_default())?,
                remind: raw.remind.unwrap_or(true),
                rotate,
                first,
            })
        }
        "edit_chore" => {
            let id = args::<Id>(arguments)?.id;
            let raw: RawChore = args(arguments)?;
            let change = ChoreChange {
                name: raw.name.map(chore_name).transpose()?,
                due: raw.time.as_deref().map(clock).transpose()?,
                remind: raw.remind,
                rotate: raw.rotate,
                first: raw.first.map(|s| s.to_ascii_lowercase()),
            };
            if change.rotate == Some(false) && change.first.is_some() {
                return Err("不輪流就不能指定 first".into());
            }
            if change == ChoreChange::default() {
                return Err("沒有要修改的欄位".into());
            }
            Action::EditChore { id, change }
        }
        "remove_chore" => Action::RemoveChore {
            id: args::<Id>(arguments)?.id,
        },
        "add_memo" => Action::AddMemo {
            text: filled(args::<Text>(arguments)?.text)?,
        },
        "edit_memo" => Action::EditMemo {
            id: args::<Id>(arguments)?.id,
            text: filled(args::<Text>(arguments)?.text)?,
        },
        "complete_memo" => Action::CompleteMemo {
            id: args::<Id>(arguments)?.id,
        },
        "reopen_memo" => Action::ReopenMemo {
            id: args::<Id>(arguments)?.id,
        },
        "set_reminder" => {
            let raw: RawReminder = args(arguments)?;
            let at = local_time(raw.at.as_deref().unwrap_or_default())?;
            let repeat =
                repeat(raw.repeat.as_deref(), raw.weekdays, raw.month_day)?.unwrap_or(Repeat::Once);
            let rotate = raw.rotate.unwrap_or_default();
            if rotate && repeat == Repeat::Once {
                return Err("單次提醒不能輪流，請問使用者要 @ 誰".into());
            }
            Action::Reminder(NewReminder {
                at,
                text: filled(raw.text.unwrap_or_default())?,
                repeat,
                assignees: slugs(raw.assignees.unwrap_or_default()),
                rotate,
            })
        }
        "edit_reminder" => {
            let id = args::<Id>(arguments)?.id;
            let raw: RawReminder = args(arguments)?;
            let change = ReminderChange {
                at: raw.at.as_deref().map(local_time).transpose()?,
                text: raw.text.map(filled).transpose()?,
                repeat: repeat(raw.repeat.as_deref(), raw.weekdays, raw.month_day)?,
                assignees: raw.assignees.map(slugs),
                rotate: raw.rotate,
            };
            if change == ReminderChange::default() {
                return Err("沒有要修改的欄位".into());
            }
            Action::EditReminder { id, change }
        }
        "cancel_reminder" => Action::CancelReminder {
            id: args::<Id>(arguments)?.id,
        },
        "remember" => Action::Remember {
            text: filled(args::<Text>(arguments)?.text)?,
        },
        "forget_memory" => {
            #[derive(Deserialize)]
            struct MemoryId {
                id: String,
            }
            let id = args::<MemoryId>(arguments)?.id;
            Action::Forget {
                id: crate::memory::as_id_prefix(&id)
                    .ok_or("id 要是 8 碼代號，先用 search_memory 查")?,
            }
        }
        "bind_account" => {
            #[derive(Deserialize)]
            struct Name {
                name: String,
            }
            let name = filled(args::<Name>(arguments)?.name)?;
            // Slugs are ASCII (persons.slug); anything else is no name we know.
            if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err("name 要是成員代號（英文小寫）".into());
            }
            Action::Bind {
                slug: name.to_ascii_lowercase(),
            }
        }
        _ => return Err(format!("沒有 {name} 這個工具")),
    })
}

fn args<T: DeserializeOwned>(arguments: &str) -> Result<T, String> {
    serde_json::from_str(arguments).map_err(|e| format!("參數格式錯誤：{e}"))
}

fn filled(text: String) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("內容是空的，請問使用者".into());
    }
    Ok(text.to_owned())
}

fn local_time(s: &str) -> Result<DateTime, String> {
    DateTime::strptime("%Y-%m-%dT%H:%M", s)
        .map_err(|_| "at 要是 YYYY-MM-DDTHH:MM；時間不明確就問使用者".into())
}

fn clock(s: &str) -> Result<Time, String> {
    Time::strptime("%H:%M", s).map_err(|_| "time 要是 HH:MM；時間不明確就問使用者".into())
}

fn chore_name(name: String) -> Result<String, String> {
    let name = filled(name)?;
    if name.chars().count() > MAX_CHORE_NAME {
        return Err(format!("家務名稱太長，請縮短到 {MAX_CHORE_NAME} 字內"));
    }
    Ok(name)
}

fn local_date(s: &str) -> Result<Date, String> {
    Date::strptime("%Y-%m-%d", s).map_err(|_| "日期要是 YYYY-MM-DD".into())
}

/// `None` when nothing about repeating was said.
fn repeat(
    kind: Option<&str>,
    weekdays: Option<Vec<i8>>,
    month_day: Option<i8>,
) -> Result<Option<Repeat>, String> {
    let weekdays = weekdays.filter(|d| !d.is_empty());
    let kind = match (kind, &weekdays, month_day) {
        (Some(kind), _, _) => kind,
        (None, Some(_), _) => "weekly",
        (None, None, Some(_)) => "monthly",
        (None, None, None) => return Ok(None),
    };
    Ok(Some(match kind {
        "once" => Repeat::Once,
        "daily" => Repeat::Daily,
        "weekly" => {
            let mut days = weekdays.ok_or("weekly 要有 weekdays")?;
            days.sort_unstable();
            days.dedup();
            let days: Vec<Weekday> = days
                .into_iter()
                .map(Weekday::from_monday_one_offset)
                .collect::<Result<_, _>>()
                .map_err(|_| "weekdays 只能是 1 到 7")?;
            if days.len() == 7 {
                Repeat::Daily
            } else {
                Repeat::Weekly(days)
            }
        }
        "monthly" => match month_day {
            Some(day @ 1..=31) => Repeat::Monthly(day),
            _ => return Err("monthly 要有 month_day（1 到 31）".into()),
        },
        _ => return Err("repeat 只能是 once、daily、weekly、monthly".into()),
    }))
}

/// Lowercased, without blanks or repeats, in the order given.
fn slugs(raw: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in raw {
        let s = s.trim().to_ascii_lowercase();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn parse(name: &str, args: Value) -> Result<Action, String> {
        parse_call(name, &args.to_string())
    }

    fn reminder(extra: Value) -> Value {
        let mut v = json!({"at": "2026-12-14T08:00", "text": "吃藥", "repeat": "once",
                           "weekdays": [], "month_day": null, "assignees": [], "rotate": false});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    }

    /// Every tool offered must be one we can carry out, in strict form.
    #[test]
    fn definitions_are_strict_and_all_handled() {
        let person = Person {
            id: 1,
            slug: "vicky".into(),
            display_name: "Vicky".into(),
        };
        let defs = definitions(&[person]);
        for t in defs.as_array().unwrap() {
            let p = &t["parameters"];
            assert_eq!(t["strict"], true);
            assert_eq!(p["additionalProperties"], false);
            assert_eq!(
                p["required"].as_array().unwrap().len(),
                p["properties"].as_object().unwrap().len()
            );
            let name = t["name"].as_str().unwrap();
            if let Err(e) = parse_call(name, "{}") {
                assert!(!e.contains("沒有"), "{name} is offered but unknown: {e}");
            }
        }
        assert!(parse_call("rm_rf", "{}").is_err());
    }

    #[test]
    fn reminders_parse_every_repeat() {
        let set = |extra| match parse("set_reminder", reminder(extra)).unwrap() {
            Action::Reminder(r) => r,
            other => panic!("{other:?}"),
        };
        let r = set(json!({"assignees": ["Vicky", "jonathan", "vicky"]}));
        assert_eq!(r.at, date(2026, 12, 14).at(8, 0, 0, 0));
        assert_eq!(r.repeat, Repeat::Once);
        assert_eq!(r.assignees, ["vicky", "jonathan"]);
        assert_eq!(
            set(json!({"repeat": "weekly", "weekdays": [3, 1, 3]})).repeat,
            Repeat::Weekly(vec![Weekday::Monday, Weekday::Wednesday])
        );
        assert_eq!(
            set(json!({"repeat": "weekly", "weekdays": [1, 2, 3, 4, 5, 6, 7]})).repeat,
            Repeat::Daily
        );
        assert_eq!(
            set(json!({"repeat": "monthly", "month_day": 31})).repeat,
            Repeat::Monthly(31)
        );
    }

    #[test]
    fn senseless_calls_are_explained_not_guessed() {
        for (name, args) in [
            ("set_reminder", reminder(json!({"at": "明天晚上"}))),
            ("set_reminder", reminder(json!({"text": " "}))),
            ("set_reminder", reminder(json!({"rotate": true}))),
            ("set_reminder", reminder(json!({"repeat": "weekly"}))),
            (
                "set_reminder",
                reminder(json!({"repeat": "weekly", "weekdays": [8]})),
            ),
            (
                "set_reminder",
                reminder(json!({"repeat": "monthly", "month_day": 32})),
            ),
            ("edit_reminder", json!({"id": 1})),
            ("add_memo", json!({"text": ""})),
            (
                "add_chore",
                json!({"name": "洗碗", "time": "晚上", "rotate": true, "first": null, "remind": true}),
            ),
            (
                "add_chore",
                json!({"name": "洗碗", "time": "20:00", "rotate": false, "first": "vicky", "remind": true}),
            ),
            (
                "add_chore",
                json!({"name": " ", "time": "20:00", "rotate": false, "first": null, "remind": true}),
            ),
            (
                "edit_chore",
                json!({"id": 1, "name": null, "time": null, "rotate": null, "first": null, "remind": null}),
            ),
            (
                "edit_chore",
                json!({"id": 1, "name": null, "time": null, "rotate": false, "first": "vicky", "remind": null}),
            ),
            ("complete_memo", json!({})),
            ("forget_memory", json!({"id": "過敏那件"})),
            ("bind_account", json!({"name": "維琪"})),
            (
                "get_chores",
                json!({"from": "2026-12-12", "to": "2026-12-01"}),
            ),
            (
                "get_chores",
                json!({"from": "2026-01-01", "to": "2026-12-01"}),
            ),
        ] {
            assert!(parse(name, args.clone()).is_err(), "{name} {args}");
        }
    }

    #[test]
    fn edits_only_carry_what_changes() {
        assert_eq!(
            parse(
                "edit_reminder",
                json!({"id": 5, "at": null, "text": null, "repeat": null, "weekdays": [6],
                       "month_day": null, "assignees": [], "rotate": null})
            )
            .unwrap(),
            Action::EditReminder {
                id: 5,
                change: ReminderChange {
                    repeat: Some(Repeat::Weekly(vec![Weekday::Saturday])),
                    assignees: Some(vec![]),
                    ..Default::default()
                }
            }
        );
    }

    #[test]
    fn chores_parse() {
        assert_eq!(
            parse(
                "add_chore",
                json!({"name": " 洗碗 ", "time": "20:30", "rotate": true, "first": "Vicky", "remind": false})
            )
            .unwrap(),
            Action::AddChore(NewChore {
                name: "洗碗".into(),
                due: jiff::civil::time(20, 30, 0, 0),
                remind: false,
                rotate: true,
                first: Some("vicky".into()),
            })
        );
        assert_eq!(
            parse(
                "edit_chore",
                json!({"id": 4, "name": null, "time": "21:00", "rotate": null, "first": null, "remind": null})
            )
            .unwrap(),
            Action::EditChore {
                id: 4,
                change: ChoreChange {
                    due: Some(jiff::civil::time(21, 0, 0, 0)),
                    ..Default::default()
                }
            }
        );
        assert_eq!(
            parse("complete_chore", json!({"id": 3, "by": "Vicky"})).unwrap(),
            Action::CompleteChore {
                id: 3,
                by: Some("vicky".into())
            }
        );
    }
}
