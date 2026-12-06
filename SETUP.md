# SETUP『部署前必做設定』

給要自己架設這支 Telegram 機器人的人，也給協助部署的 AI agent『AI 助手』。
每一節都寫明：要改哪個檔案、改成什麼、怎麼驗證、失敗時怎麼退回。

最後更新：2026-09-29。適用版本：tgbot 0.2.0，已包含模型報錯分類、看圖、提示詞重寫、後端修正、Jev 插話判斷與後端清理，以及上網查詢（SearXNG），詳見 [ACTIVE.md『功能修訂紀錄』](tgbot/Docs/FR/ACTIVE.md)。

---

## 0-A. 倉庫與部署目錄的對應關係

本倉庫的根目錄對應伺服器上的 **`/opt/`**（範例路徑，可自行更換）：

| 倉庫路徑 | 伺服器路徑 |
|---|---|
| `tgbot/` | `/opt/tgbot/` |
| `tgbot-dash/` | `/opt/tgbot-dash/` |
| `SETUP.md`（本文件） | `/opt/SETUP.md` |
| `README.md`、`PACKAGE-NOTES.md` | 倉庫專用，**不需**複製到伺服器 |

所以 `tgbot/README.md` 裡寫的 `../SETUP.md`，在伺服器上就是 `/opt/SETUP.md`。放在別的位置時請一併調整。

---

## 0. 給 AI agent 的執行規則

照這份文件操作時，agent 必須遵守：

| 可以直接做 | 必須先問人 |
|---|---|
| 讀檔、`git status`、`cargo build`、`cargo test` | 任何憑證：TG_TOKEN、LLM_API_KEY、面板密碼。**只能請人自己填進檔案，不可貼到聊天或寫進版本控管** |
| 依本文件複製設定範本、替換 `YOUR_...` 佔位字 | 選第 4 節的哪個方案（A／B／C） |
| `nginx -t`、`systemctl status`、`journalctl` 查看狀態 | 網域 DNS 設定、防火牆規則、開放埠號 |
| 執行 `deploy/test.sh` 自我檢測 | 停止或重啟**正式運作中**的機器人 |
| 備份資料庫（複製檔案） | 刪除任何資料庫、`memory/` 資料夾或 `rm -rf` |
| 用 `curl` 查本機的 SearXNG、`docker ps` 查看狀態 | 在伺服器安裝套件（例如 Docker）或新增常駐服務（例如第 5 節的 SearXNG） |

- 每一步做完先跑該節的「驗證」再往下。驗證失敗就照「退回」處理，不要自行猜測修法。
- 佔位字一律寫成 `YOUR_大寫名稱`。deploy.sh 發現殘留的 `YOUR_` 會拒絕安裝。

---

## 1. 機器人設定檔 `tgbot/.env`

先複製範本，再填值。範本裡每一項都有中文說明。

```bash
cd tgbot && cp .env.example .env && chmod 600 .env
```

### 必填

| 設定 | 要填什麼 | 注意 |
|---|---|---|
| `TG_TOKEN` | 向 @BotFather 申請的機器人金鑰 | 由人自己貼進 `.env` |
| `LLM_API_KEY` | 模型服務的 API 金鑰 | 同上 |
| `LLM_BASE_URL` | 模型服務網址，需相容 OpenAI Chat Completions 介面，例如 `https://api.openai.com/v1` | 結尾不要加 `/chat/completions` |
| `LLM_MODEL` | 回覆用的模型名稱 | **要看圖就必須選支援看圖的模型**，例如 `gpt-4o-mini`；不支援時使用者會看到「目前設定的模型看不了圖片」 |

### 強烈建議

| 設定 | 建議值 | 原因 |
|---|---|---|
| `ALLOWED_CHATS` | 允許的聊天室編號，用逗號分隔，例如 `-100XXXXXXXXXX,123456789` | 留空代表任何人把機器人拉進群就能用，模型費用由你支付 |
| `DATABASE_PATH` | 絕對路徑，例如 `/opt/tgbot/memory/bot.sqlite3` | 相對路徑會隨啟動位置改變。若不是預設位置，第 4 節的面板也要設 `TGBOT_DB` |
| `BOT_UTC_OFFSET` | 使用者所在時區，台灣為 `8` | 機器人回答「現在幾點」時使用 |
| `SYSTEM_PROMPT`、`GROUP_PROMPT` | 私聊人設、群組人設 | 群組管理員可以在 `/settings` 面板覆寫群組人設 |

### 看圖與費用

| 設定 | 預設 | 說明 |
|---|---|---|
| `VISION_ENABLED` | `1` | 設 `0` 就完全不看圖 |
| `VISION_MAX_IMAGES` | `2` | 每次請求最多送幾張圖給模型 |
| `AUTO_CHECKS_PER_HOUR` | `24` | 群聊插話（包含看圖判斷）每群每小時最多呼叫模型幾次，是費用上限的主要旋鈕 |

### 驗證

```bash
cd tgbot && grep -cE '^(TG_TOKEN|LLM_API_KEY)=replace_me' .env
```

輸出必須是 `0`，代表兩個金鑰都已替換。agent 只能看這個數字，不可以把 `.env` 內容印出來。

---

## 2. Telegram 端設定

在 @BotFather 對話中設定，只能由人操作：

1. `/setprivacy` → 選這支機器人 → **Disable**。不關閉的話，機器人在群組只看得到點名它的訊息，自動插話、群聊看圖和長期記憶都不會運作。
2. **改完 privacy 後，要把機器人從群組移除再重新加入**，設定才會生效。
3. 選用：把機器人設為群組管理員。不是必要條件；群組的管理指令是檢查「下指令的人」是不是管理員。

---

## 3. 編譯、安裝與升級機器人

`bin/tgbot` 是舊版預先編譯的檔案，**不含這次的修改，請不要直接部署它**。請在目標 Linux 主機上編譯：

```bash
# 若主機沒有 Rust 工具鏈：
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"

cd /opt/tgbot
cargo test --locked          # 48 個測試（功能 38、單元 10；1 個實網測試預設忽略）應全部通過
cargo build --release --locked
```

### 背景服務

```bash
install -m 644 tgbot.service.example /etc/systemd/system/tgbot.service
systemctl daemon-reload
systemctl enable --now tgbot
```

範本假設專案放在 `/opt/tgbot`。放在別處時，要一起修改 `WorkingDirectory`、`EnvironmentFile`、`ExecStart` 三行。

### 從舊版升級（已經有資料庫）

1. **先備份資料庫**，停機後再複製，避免複製到寫一半的檔案：
   ```bash
   systemctl stop tgbot
   cp -p memory/bot.sqlite3 memory/bot.sqlite3.bak-$(date +%Y%m%d%H%M)
   ```
2. 編譯後重新啟動：`systemctl start tgbot`。
3. 資料庫結構沒有變更，不需要遷移。收訊進度改成每支機器人分開記錄；舊的共用進度紀錄在第一次收訊時會被移除，屬於正常現象。
4. **更換機器人金鑰**（換成另一支機器人）時，不需要手動清資料。新機器人會從頭接收，舊機器人留下的已完成紀錄會自動清掉。

### 驗證

```bash
systemctl is-active tgbot
journalctl -u tgbot -n 30 --no-pager
```

第一行應輸出 `active`。紀錄中應出現 `bot started`，而且沒有 `fatal`。接著私訊機器人說一句話，再傳一張圖，兩者都要得到回覆。

### 退回

停機，把第 1 步的備份複製回 `memory/bot.sqlite3`，改用舊版執行檔後再啟動。

---

## 4. 監控面板的對外存取（三選一，必做）

目前的預設設定 `deploy/nginx-tgbot-dash.conf` 走的是**未加密的 HTTP 80 埠**。管理密碼和所有群組的聊天內容都會以明文經過網路，**不可以直接對外使用**。請選一個方案：

| 方案 | 適合 | 加密 | 需要 |
|---|---|---|---|
| **C. 不對外開放，只用 SSH 通道**（最推薦，最簡單） | 只有你一人在看 | 有，由 SSH 加密 | 能用 SSH 連到主機 |
| **A. HTTPS** | 要給其他人看，或要用手機隨時開 | 有 | 一個網域，並指向主機 IP |
| **B. 限制來源 IP** | 管理者有固定公網 IP，且暫時沒有網域 | **沒有**，只限制誰能連 | 管理者的固定 IP |

B 只能擋掉陌生人，同一條網路路徑上的人仍然看得到密碼。能選 A 或 C 就不要選 B；也可以用 A 並同時限制 IP。

所有方案共用的前置步驟：設定面板密碼。由人自己執行，密碼不要寫進任何檔案或聊天：

```bash
htpasswd -c /etc/nginx/.tgbot-dash-pass admin   # 會互動式詢問密碼
```

`htpasswd` 由 `apache2-utils` 套件提供，沒有的話先執行 `apt install apache2-utils`。

### 方案 C：只用 SSH 通道

1. 在主機上停用對外網站。這一步只移除網站連結，不刪除任何資料：
   ```bash
   rm /etc/nginx/sites-enabled/tgbot-dash
   nginx -t && systemctl reload nginx
   ```
2. 面板程式本身只監聽 `127.0.0.1:8787`，從外部連不到。要看面板時，在**自己的電腦**上執行：
   ```bash
   ssh -N -L 8787:127.0.0.1:8787 root@YOUR_SERVER_IP
   ```
   然後用瀏覽器開啟 `http://127.0.0.1:8787`。這條連線由 SSH 加密，而且不需要面板密碼。
3. **驗證**：在另一台不在 SSH 通道內的電腦上執行 `curl -m 5 http://YOUR_SERVER_IP/`，應該連不上，或回應的不是面板。
4. **退回**：`ln -s /etc/nginx/sites-available/tgbot-dash /etc/nginx/sites-enabled/tgbot-dash && nginx -t && systemctl reload nginx`。

### 方案 A：HTTPS

1. **DNS（人工）**：在網域商把 `YOUR_DOMAIN`（例如 `dash.example.com`）的 A 記錄指向主機公網 IP。驗證：`dig +short YOUR_DOMAIN` 應輸出主機 IP。
2. **開放埠號**：防火牆需開放 80 和 443。使用 ufw 時執行 `ufw allow 80/tcp && ufw allow 443/tcp`。雲端主機還要在主機商的安全群組中開放。
3. **取得憑證**：申請期間 nginx 會停止約十秒：
   ```bash
   apt install certbot
   certbot certonly --standalone -d YOUR_DOMAIN \
     --pre-hook "systemctl stop nginx" --post-hook "systemctl start nginx"
   ```
   續約已由 certbot 內建的排程自動處理，也會沿用這兩個 hook。驗證：`certbot renew --dry-run` 應顯示成功。
4. **填入網域並安裝**：
   ```bash
   cd /opt/tgbot-dash
   sed -i 's/YOUR_DOMAIN/dash.example.com/g' deploy/nginx-tgbot-dash-https.conf   # 換成你的網域
   NGINX_CONF=deploy/nginx-tgbot-dash-https.conf sh deploy/deploy.sh
   ```
   若要同時限制 IP，先取消範本中 `allow` / `deny` 那幾行的註解，並填入 IP。
5. **驗證**：
   ```bash
   curl -sI http://YOUR_DOMAIN/ | head -1              # 應為 301
   curl -sI https://YOUR_DOMAIN/ | head -1             # 應為 401，代表需要密碼
   DASH_URL=https://YOUR_DOMAIN sh deploy/test.sh      # 依提示輸入密碼
   ```
6. **退回**：`sh deploy/deploy.sh` 會重新安裝原本的 HTTP 設定。

### 方案 B：限制來源 IP

1. 查出管理者的公網 IP：在管理者自己的電腦上執行 `curl -s https://ifconfig.me`。家用網路的 IP 可能會變動，一變動就會被擋在外面。
2. 填入並安裝：
   ```bash
   cd /opt/tgbot-dash
   ADMIN_IP='管理者的真實公網 IP'   # 換成第 1 步查到的 IP
   sed -i "s/YOUR_ADMIN_IP/$ADMIN_IP/" deploy/nginx-tgbot-dash-allowlist.conf
   NGINX_CONF=deploy/nginx-tgbot-dash-allowlist.conf sh deploy/deploy.sh
   ```
   範本已經放行 `127.0.0.1`，所以主機上的自我檢測仍然能運作。有多個管理者時，就多加幾行 `allow`。
3. **驗證**：從管理者電腦開啟 `http://YOUR_SERVER_IP/` 會要求輸入密碼；從其他網路（例如手機關掉 Wi-Fi）開啟應看到 `403 Forbidden`。在主機上執行 `sh deploy/test.sh`。
4. **退回**：`sh deploy/deploy.sh`。

### 面板的其他設定

| 情況 | 要改的地方 |
|---|---|
| 機器人資料庫不在 `/opt/tgbot/memory/bot.sqlite3` | 在 `deploy/tgbot-dash.service` 取消 `Environment=TGBOT_DB=...` 的註解，填入絕對路徑，然後重新部署 |
| 專案不在 `/opt/tgbot-dash` | 修改 `deploy/tgbot-dash.service` 的 `ExecStart` 和 `WorkingDirectory` |
| 登入失敗太多次會被封鎖 | fail2ban『防暴力破解』預設 10 分鐘內失敗 6 次就封鎖 1 小時，設定在 `deploy/fail2ban-tgbot-dash.conf` |

---

## 5. 上網查詢（SearXNG 自架，選用）

設定後，機器人被問到需要最新資料的問題時，會自己上網搜尋、必要時讀網頁，再附上來源回答。搜尋走你自己架的 SearXNG『開源搜尋轉接服務』，不需要任何搜尋 API 金鑰。不做這一節，機器人就和以前一樣只用模型本身的知識回答。

前提：

- 模型與模型服務要支援工具呼叫（function calling）。不支援時機器人會自動改成不上網回答，日誌記錄 `tools_unsupported`。
- 主機要能執行 Docker『容器執行環境』；SearXNG 大約多用 100～200 MB 記憶體。

### 5-1. 安裝 Docker（安裝套件，需先問人）

```bash
docker --version || apt install -y docker.io
```

### 5-2. 建立 SearXNG 設定檔

```bash
mkdir -p /etc/searxng
cat > /etc/searxng/settings.yml <<'EOF'
use_default_settings: true
server:
  secret_key: "CHANGE_ME"
  limiter: false
  image_proxy: false
search:
  safe_search: 1
  formats:
    - html
    - json
EOF
sed -i "s/CHANGE_ME/$(openssl rand -hex 32)/" /etc/searxng/settings.yml
```

- `formats` 一定要有 `json`，否則機器人會被拒絕，日誌出現「搜尋服務拒絕 JSON 格式」。
- `limiter: false`：這個 SearXNG 只給本機的機器人用、不對外開放，不需要防濫用限流；開啟反而要另外架 Redis／Valkey。
- `secret_key` 必須換成隨機值；SearXNG 看到預設值會拒絕啟動。

### 5-3. 啟動（只綁本機，新增常駐服務，需先問人）

```bash
docker run -d --name searxng --restart unless-stopped \
  -p 127.0.0.1:8888:8080 \
  -v /etc/searxng:/etc/searxng \
  -e SEARXNG_BASE_URL=http://127.0.0.1:8888/ \
  docker.io/searxng/searxng:latest
```

**一定要寫 `127.0.0.1:8888:8080`**。寫成 `-p 8888:8080` 會讓任何人都能拿你的主機搜尋，而且 Docker 開放的埠會繞過 ufw 防火牆規則。

### 5-4. 驗證 SearXNG

```bash
sleep 5
curl -s 'http://127.0.0.1:8888/search?q=taipei&format=json' | head -c 300; echo
ss -ltnp | grep 8888
```

- 第一個指令應輸出以 `{"query": "taipei"` 開頭、含 `"results"` 的 JSON。
- 第二個指令應只看到 `127.0.0.1:8888`，不能是 `0.0.0.0:8888`。
- 看到 `403 Forbidden`：5-2 的 `formats` 沒有 `json`，改完執行 `docker restart searxng`。
- 連不上：執行 `docker logs searxng --tail 50` 看原因，常見的是 `secret_key` 沒換。
- `results` 一直是空的：部分搜尋引擎會擋資料中心的 IP。換關鍵字再試；持續空白時，到 `/etc/searxng/settings.yml` 調整 `engines`（見 SearXNG 官方文件）。

### 5-5. 讓機器人使用

在 `tgbot/.env` 加上：

```bash
SEARXNG_URL=http://127.0.0.1:8888
```

其他 `WEB_*` 設定都有預設值，說明見 `.env.example`。常用的幾項：

| 設定 | 預設 | 說明 |
|---|---|---|
| `WEB_MAX_PER_HOUR` | `30` | 每個聊天室每小時最多上網幾次（搜尋與讀網頁合計） |
| `WEB_SEARCH_LANGUAGE` | 空白 | 例如 `zh-TW`，讓搜尋偏向繁體中文結果 |
| `WEB_READ_PAGES` | `1` | 設 `0` 只看搜尋摘要，不讀整個網頁 |
| `WEB_TOOL_ROUNDS` | `3` | 一次回覆最多幾輪上網；越多越慢 |

然後重啟機器人（重啟正式運作中的機器人，需先問人）：

```bash
systemctl restart tgbot
journalctl -u tgbot -n 20 --no-pager | grep '"event":"startup"'
```

startup 那一行應出現 `"web":true`。

### 5-6. 實際測試

私訊機器人：「今天有什麼重要新聞？」

- 預覽訊息會先出現「（正在上網：搜尋「…」…）」，接著出現答案，最後一行是「來源：」加網址。
- 查紀錄：`journalctl -u tgbot --since "10 min ago" --no-pager | grep web_lookup`，應看到 `"ok":true`。
- 出現 `tools_unsupported`：目前的模型或模型服務不支援工具呼叫，要換模型才能上網。

### 5-7. 退回

刪掉 `.env` 裡的 `SEARXNG_URL` 再重啟機器人，就回到不上網的狀態。連 SearXNG 一起停用：`docker rm -f searxng`（設定檔 `/etc/searxng/` 保留，不刪除）。

---

## 6. 上線後檢查清單

- [ ] 私聊文字、私聊傳圖都有回覆。
- [ ] 群組點名有回覆，而且語氣是群組人設。
- [ ] 群組內一般聊天偶爾會插話（需要第 2 節的 privacy 設為 Disable）。
- [ ] 故意把 `LLM_MODEL` 改成不存在的名稱並重新啟動：點名時應看到「模型服務設定有誤（金鑰或模型名稱）」。確認後改回來。
- [ ] 面板只能用第 4 節選定的方式開啟，而且需要密碼或 SSH。
- [ ] 若做了第 5 節：私訊問一則最新消息，會看到「正在上網」與「來源：」。
- [ ] 查模型失敗原因、上網紀錄的方法見 [custom-queries『客製化查詢』](tgbot/Docs/custom-queries/README.md)。

---

## 7. 已知限制

- 模型錯誤分類是依供應商錯誤訊息的關鍵字判斷。非 OpenAI 的供應商措辭不同時，可能會歸成「服務連不上」或「設定錯誤」，原文仍會寫進 `journalctl`『系統紀錄』。
- 相簿被 Telegram 拆成兩次送達時，後半部可能各自得到回覆。
- 圖片只送給模型，不存進資料庫；對話紀錄中只記「[圖片] 說明文字」。
- 原始聊天訊息會一直保存在本機資料庫，沒有自動清除期限。
- 面板服務以 root 執行，因為它要讀取 root 擁有的資料庫與系統紀錄。服務設定已加上唯讀系統保護；若想改成專用帳號，需要同時調整資料庫檔案權限，而且機器人預設以 0600 權限建立資料庫。
- 上網查詢由模型自己判斷要不要查：可能該查不查，也可能查了仍然答錯。「來源：」的網址由模型填寫，可能不完整。
- 要執行 JavaScript 才會顯示內容的網頁讀不到；非 UTF-8 編碼的網頁不讀；只讀 80、443 埠的公開網址。
- 讀網頁只限本次搜尋結果與使用者訊息裡的網址，這是刻意的限制：避免網頁內容誘導模型把資料送到任意網址。

---

## 8. 資料會送到哪裡

| 對象 | 送出的內容 | 什麼時候 |
|---|---|---|
| 模型服務（`LLM_BASE_URL`） | 人設、近期對話、相關記憶、圖片、上網查到的內容 | 每次回覆、插話、開話題、記憶整理 |
| Jev（啟用時） | 最近 10～14 則訊息內容（每則最多 220 字），發言者換成 A、B、C 代號 | 插話與開話題前的判斷 |
| SearXNG，再轉到公開搜尋引擎 | 模型決定的搜尋關鍵字 | 被問到且模型決定上網時 |
| 被讀取的網站 | 伺服器的 IP 與網址請求 | 模型讀網頁時 |
| 本機資料庫與系統紀錄 | 原始訊息與記憶存在 SQLite；系統紀錄含召喚訊息開頭約 80 字、搜尋關鍵字與網址（各自截斷） | 持續保存，沒有自動清除期限 |
