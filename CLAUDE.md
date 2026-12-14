# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

hearth is a LINE group bot for one household: daily chores with an optional two-person rota, added and changed by talking to the bot (seeded with Winnie's tooth brushing), memos, timed and daily reminders, and optional long-term memory (Mem0). It is written in Rust (axum + sqlx + PostgreSQL) and deployed on Railway from the `Dockerfile`. User-facing text and README.md are in Traditional Chinese.

## Commands

The toolchain is pinned to Rust 1.100.1 (`rust-toolchain.toml`). The Dockerfile builder image and `Cargo.toml` `rust-version` must stay in step with it.

```bash
sqlx migrate run                          # needs DATABASE_URL (from .env)
cargo run                                 # loads .env if present
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo test                                # unit tests + tests/http.rs
cargo test trigger_rules                  # one test, by name filter
cargo test --test http                    # integration tests only
cargo test --test live_ai -- --ignored --nocapture --test-threads=1  # real model, costs money
cargo sqlx prepare -- --all-targets       # after changing any query! macro
```

Many tests are `#[sqlx::test]`. They need `DATABASE_URL` pointing at a Postgres server where the role can create databases. sqlx creates a throwaway database per test and applies `migrations/`. Tests that use plain `#[test]` or `#[tokio::test]` need no database.

## SQL rules

- Never edit a migration that has already been applied: the checksum check fails on deploy. Add a new file in `migrations/` instead.
- Queries use the compile-time `sqlx::query!` macros. After changing SQL, run `cargo sqlx prepare -- --all-targets` and commit `.sqlx/`. The Docker build compiles with `SQLX_OFFLINE=true` and has no database.
- `sqlx.toml` maps `TIMESTAMPTZ`/`DATE`/`TIME` to `jiff_sqlx` types. Convert with `.to_sqlx()` / `.to_jiff()`. The project uses jiff everywhere, not chrono.
- Migrations run on every startup (`db::connect`). Once a migration is applied, an older build that lacks it refuses to start, so rolling back a deploy needs its `_sqlx_migrations` row dealt with first.

## Architecture

**Request flow.** `POST /callback` (`handlers::callback`) verifies the HMAC signature on the raw body, answers 200 at once, and processes events in a background task on `AppState.tasks` (a `TaskTracker`). Shutdown drains that tracker, because LINE does not redeliver events that were already acknowledged. `dispatch` applies the single-group allow-list (`route`) and dedupes on `webhook_event_id` through `processed_events`. If the dedupe check fails, the event is dropped (fail closed).

**Pairing mode.** When `ALLOWED_GROUP_ID` is unset, the bot only reacts to a join event and replies with the group id.

**AI assistant, no command words.** A text message is for the bot if it starts with `hearth` (as a whole ASCII word), @-mentions the bot, quotes a message the bot sent, or is the next message (within 3 minutes) from someone the bot just asked a question (`conversation::take_awaited`), unless that message quotes someone else. An unaddressed message taken as an answer may still be plain chat (`Request::maybe_chat`), so it must never draw an error or help reply. Other chat is never sent to OpenAI or Mem0.

`handlers::assistant::respond` runs a tool loop: it sends the recent conversation plus a household snapshot (`handlers::snapshot`: rota, reminders, memos) to `ai::AiClient::step`, and carries out the tool calls until the model answers. `tools::parse_call` validates each call into a `tools::Action`, and `handlers::commands::run` executes it. Rules to keep:
- Each action returns an `Outcome`. `Show` reaches the user word for word, and every change must be reported that way, so the user never depends on the model's claim. `Data` and `Refused` go only to the model (refusals are shown if the model says nothing).
- If the model fails after some calls succeeded, the reply still reports what was done.
- Binding requires the name in the message itself. Forgetting a memory requires its id to have been shown to the user earlier (`Work::may`).
- All model turns share a 45-second limit, because a LINE reply token expires after about a minute. No tool call starts after it.
- Within one request, only calls that added something are deduplicated (`Work::added`). A failed call, or one like recording brushing, may be repeated.
- `now` is when the user spoke, except for `EditReminder`, which uses the actual time so an occurrence that went out meanwhile is not set again.

To add a tool, add it to `tools::definitions`, `tools::parse_call` and the `Action` enum, then handle it in `commands::run`. The compiler does not catch two more places in `assistant.rs`: a tool that adds something belongs in the `adds` match in `Work::call`, and a new wording for reporting a change belongs in `REPORTS`, which catches the model claiming changes it did not make. Mutating actions require a bound account; read-only ones do not.

**Identity.** LINE accounts map to `persons` (slug, rota order). An account binds itself once with "我是 <slug>". The slug must appear literally in the message (`assistant::Work::may` enforces this). Only `ACCOUNT_MAP_OVERRIDE`, applied at every startup, can rebind an account. An unknown slug in it fails the deploy.

**Chores** (`domain::chores`). Chores are daily; one either rotates through all persons in rota order from an anchor (`rota_start_date`, `rota_start_person_id`) or has no assignee. Tools refer to a chore by id, listed in the snapshot. Removing one sets `archived_at` and deletes today's open instance; past instances stay, and `between` shows an archived chore only on days that have an instance. Active names are unique. Re-anchoring a rota also reassigns today's open instance.

**Scheduler** (`scheduler.rs`). A 60-second in-process tick does the following:
- ensures today's chore instances exist
- queues overdue-chore reminders (15 minutes past due)
- queues recurring reminders (daily, weekly, monthly; rules live in `daily_reminders`)
- delivers due pushes
- prunes old `processed_events` and conversation rows

Every push goes through the `scheduled_pushes` table. A row is claimed with a lease, and each row reuses one LINE retry key, so a crash, a duplicate tick or overlapping deploys cannot double-send. Push payloads store person ids; these are resolved to LINE mentions only at send time. A push is a Flex card with a 完成 postback button, preceded by a textV2 line of mentions when anyone has an account (Flex cannot mention; LINE bills per request, so the extra message is free). The button is `a=done&i=<chore instance>` for overdue chores (`payload.chore_instance`) and `a=rdone&p=<push id>` otherwise, recorded in `scheduled_pushes.done_at/done_by`.

**Push budget** (`domain::quota`). The LINE free plan allows 200 messages a month, and a group push costs one message per member. Replies are free. Reminder pushes are capped at 30 a month. Recurring reminders are deliberately excluded from that cap and are bounded only by the 200-message limit. For this reason the bot has no proactive daily summary: users ask for 「今天」 instead.

**"Today" is business-local.** All dates use `AppState.tz` (`TZ_NAME`, default `Asia/Taipei`). Use `chores::local_date(now, tz)`. Chore reads and completions call `ensure_day` first, so nothing depends on a midnight job having run. Handlers take `now: Timestamp` as a parameter, so tests can fix the time.

**Optional integrations.** `AppState.ai` and `AppState.memory` are `None` when their API keys are unset, and features degrade gracefully. Mem0 stores only facts someone explicitly asks the bot to remember, or agrees to when the bot offers 「要我記住嗎？」 (`MEMORY_RULES`, added to the instructions only when Mem0 is on). The first page of memories (up to 50) goes into every household snapshot, with a 3-second limit so a slow Mem0 can't eat the reply window. Everything is kept verbatim (`infer: false`) under one household scope, and every read and delete is filtered by that scope.

**Layout.** `domain/` holds the DB logic per concept, as free functions that take `&PgPool`. `handlers/` holds webhook dispatch, AI execution and reply formatting (including Flex cards). `line/` holds signature verification, webhook types and the API client.

## Testing patterns

- `hearth::app(state)` builds the router, so `tests/http.rs` drives it with `tower::ServiceExt::oneshot`.
- External APIs (LINE, OpenAI, Mem0) are mocked with `wiremock`. To point a client at the mock, use `LineClient::with_base_url` or `AiClient::with_base_url`, or pass the base URL to `MemoryClient::new`.
- `ai::testing` scripts model turns (tool calls and answers) for unit tests. After changing the prompt or the tools, run `tests/live_ai.rs` (needs a valid `OPENAI_API_KEY`), which checks everyday phrases against the real model.
- Signature test vectors are computed independently with `openssl dgst` (see the comment in `tests/http.rs`).
