# hearth

家用 LINE 群組機器人：管理每日家務輪值（例如維妮刷牙）、備忘、定時提醒，以及家庭長期記憶。以 Rust（axum + sqlx + PostgreSQL）撰寫，部署在 Railway。

## 功能

- **聽得懂日常說法**：AI 看得到目前的輪值、提醒和備忘，說「飼料買好了」就會完成對應的備忘，不用報編號；一句話可以交代好幾件事
- **回答問題**：輪值、行程、記住的事都能直接問，也可以閒聊或問一般知識（不能上網，查不到天氣、新聞等即時資訊）
- **今天**：以 Flex 卡片列出今天的輪值、提醒與備忘，未完成的家務附「完成」按鈕
- **家務輪值**：用說的新增、修改、刪除每天的家務（例如「新增家務：每天 20:00 洗碗，我們輪流」），可設定兩人每天輪流或誰做都可以、要不要逾期提醒；內建維妮刷牙。每天自動建立當日家務；逾期 15 分鐘會在群組 tag 負責人。可以代別人回報，按錯可以復原；刪除的家務保留過去紀錄
- **備忘**：新增、修改、完成、改回待辦
- **提醒**：單次、每天、每週（含平日）、每月，可指定要 @ 誰或輪流；可以直接修改時間或內容。提醒以卡片推播，附「完成」按鈕，第一個按的人記為完成（逾期家務的提醒按了就完成該家務）
- **記憶**（選用，Mem0）：明確要求「記住」的事才會儲存，之後可以直接問。你提到值得記的事（過敏、尺寸、東西放哪）時，機器人會問「要我記住嗎？」，你同意才存；忘記前會先列出內容請你確認
- **帳號綁定**：多個 LINE 帳號可歸戶到同一個人

## 使用方式

在群組裡用「hearth」開頭、@機器人，或直接回覆（引用）機器人的訊息，用自然語言說話即可。機器人問你問題後，你 3 分鐘內的下一則訊息不用加「hearth」。沒有固定指令字，例如：

```
hearth 今天
hearth 我刷好牙了，順便記一下買飼料
hearth Vicky 刷好牙了／剛剛那個按錯了
hearth 飼料買好了
hearth 明天 18:00 提醒我帶維妮看醫生
hearth 看醫生改到 19:00／不用提醒看醫生了
hearth 每週三 20:00 提醒倒垃圾，我們輪流
hearth 這週六輪到誰？／維妮什麼時候看醫生？
hearth 記住維妮對雞肉過敏／維妮可以吃什麼？
hearth 記憶清單／額度／我是誰／說明
hearth 我是 vicky
```

- 讀取類動作（今天、清單、提問）不需綁定；記錄或變更類動作需先綁定帳號
- 群組有多個帳號，LINE 推播按人頭計費，因此不主動推每日摘要，改用「今天」查詢（回覆免費）；單次提醒與逾期家務推播每月合計最多 30 次，重複的提醒不受此限，但所有推播都不會超過每月 200 則免費訊息

### 哪些內容會送到 OpenAI

只有在你對機器人說話時才會送出（請求設定 `store: false`，不在 OpenAI 保留對話）：

- 這則訊息，以及最近 2 小時內與機器人的對話
- 家裡現況：成員名字、家務清單（含編號）、前後 7 天的輪值、待送出的提醒、待辦與最近完成的備忘，以及記住的事（最多 50 件）

一般聊天不會送到 OpenAI 或 Mem0。唯一例外：機器人剛問了某人問題時，那個人 3 分鐘內的下一則訊息會送去判斷是不是在回答；如果不是，機器人不會回應，也不會存下來。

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
| `OPENAI_REASONING_EFFORT` | 否 | 推理強度：`none`、`minimal`、`low`、`medium`、`high`、`xhigh`，預設 `medium`。越高越慢，所有模型回合共用 45 秒上限 |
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

# 用真實模型測試日常說法（會產生少量 OpenAI 費用，需要有效的 OPENAI_API_KEY）
cargo test --test live_ai -- --ignored --nocapture --test-threads=1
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
  handlers/         webhook 事件分派、AI 對話迴圈、家裡現況、動作執行
  domain/           家務、備忘、提醒、身分、額度、對話紀錄
  ai.rs             OpenAI Responses API client
  tools.rs          AI 可用的工具與參數驗證
  memory.rs         Mem0 記憶
  scheduler.rs      每 60 秒的排程（建立家務、逾期提醒、推播）
migrations/         PostgreSQL schema
tests/              HTTP 整合測試、真實模型測試
```
