# hearth

家用 LINE 群組機器人：管理每日家務輪值（維妮刷牙）、備忘、定時提醒，以及家庭長期記憶。以 Rust（axum + sqlx + PostgreSQL）撰寫，部署在 Railway。

## 功能

- **今天**：以 Flex 卡片列出今天的輪值、提醒與備忘，未完成的家務附「完成」按鈕
- **刷牙輪值**：每天自動建立當日家務；逾期 15 分鐘會在群組 tag 負責人
- **備忘**：新增、列出、完成備忘
- **提醒**：用自然語言設定時間，到期時推播到群組
- **記憶**（選用，Mem0）：明確要求「記住」的事才會儲存，之後可以直接問
- **帳號綁定**：多個 LINE 帳號可歸戶到同一個人

## 使用方式

在群組裡用「hearth」開頭、@機器人，或直接回覆（引用）機器人的訊息，用自然語言說話即可。意圖由 OpenAI 判斷，沒有固定指令字。例如：

```
hearth 今天
hearth 刷好了
hearth 記一下買飼料／hearth 備忘清單／hearth 完成 3
hearth 明天 18:00 提醒我帶維妮看醫生／hearth 提醒清單／hearth 取消提醒 5
hearth 記住維妮對雞肉過敏／hearth 維妮對什麼過敏？
hearth 記憶清單／hearth 忘記 ab12cd34
hearth 額度
hearth 我是 vicky／hearth 我是誰
hearth 說明
```

- 讀取類動作（今天、清單等）不需綁定；記錄或變更類動作需先綁定帳號
- 一般聊天不會送到 OpenAI 或 Mem0
- 群組有多個帳號，LINE 推播按人頭計費，因此不主動推每日摘要，改用「今天」查詢（回覆免費）；提醒推播每月最多 30 次

## 環境變數

複製 `.env.example` 為 `.env` 後填入（`.env` 不進 git）：

| 變數 | 必填 | 說明 |
| --- | --- | --- |
| `LINE_CHANNEL_SECRET` | 是 | Webhook 驗簽用 |
| `LINE_CHANNEL_ACCESS_TOKEN` | 是 | 呼叫 LINE API（reply / push） |
| `DATABASE_URL` | 是 | PostgreSQL 連線字串 |
| `ALLOWED_GROUP_ID` | 否 | 服務的群組 id（`C` 開頭）。留空為配對模式：機器人被加入群組時回覆該群組 id 並寫入 log，其他訊息一律忽略 |
| `PORT` | 否 | 預設 `8080` |
| `TZ_NAME` | 否 | 預設 `Asia/Taipei`，所有「今天」與到期時間都以此時區計算 |
| `OPENAI_API_KEY` | 否 | 未設定則關閉自然語言輸入（只剩「完成」按鈕可用） |
| `OPENAI_MODEL` | 否 | 預設 `gpt-6-luna` |
| `MEM0_API_KEY` | 否 | 未設定則關閉記憶功能 |
| `MEM0_BASE_URL` | 否 | 預設 `https://api.mem0.ai` |
| `ACCOUNT_MAP_OVERRIDE` | 否 | JSON，`{"U...": "<person slug>"}`；改綁帳號的唯一方式 |
| `RUST_LOG` | 否 | 例如 `info` |

## 本機開發

需求：Rust 1.100.1（見 `rust-toolchain.toml`）、PostgreSQL、`sqlx-cli`。

```bash
# 啟動資料庫（任何 PostgreSQL 皆可），並在 .env 設定 DATABASE_URL
sqlx migrate run

cargo run
cargo clippy --all-targets -- -D warnings
cargo test
```

HTTP 端點：

- `POST /callback`：LINE webhook
- `GET /healthz`：健康檢查（會查詢資料庫）

### 修改 SQL 時

- **不要修改已套用的 migration**（部署時 checksum 會失敗），一律新增 migration
- 修改查詢後執行 `cargo sqlx prepare -- --all-targets`，並 commit `.sqlx/`（Docker build 以 `SQLX_OFFLINE=true` 編譯，不連資料庫）

## 部署（Railway）

使用專案內的 `Dockerfile`（cargo-chef 多階段建置）。啟動時自動執行 migration，`PORT` 由 Railway 注入。

1. 設定上述環境變數，`ALLOWED_GROUP_ID` 先留空
2. 在 LINE Developers 將 webhook URL 設為 `https://<網域>/callback`
3. 把機器人加入群組，從回覆或 log 取得群組 id 後填入 `ALLOWED_GROUP_ID` 並重新部署
4. 在群組裡用「hearth 我是 <名字>」綁定每個人的帳號

## 專案結構

```
src/
  main.rs, lib.rs   啟動、路由、graceful shutdown
  config.rs         環境變數解析
  db.rs             連線池與 migration
  line/             LINE webhook 驗簽與 API client
  handlers/         webhook 事件分派、AI 動作執行
  domain/           家務、備忘、提醒、身分、額度、對話紀錄
  ai.rs             OpenAI 意圖解析
  memory.rs         Mem0 記憶
  scheduler.rs      每 60 秒的排程（建立家務、逾期提醒、推播）
migrations/         PostgreSQL schema
tests/              HTTP 整合測試
```
