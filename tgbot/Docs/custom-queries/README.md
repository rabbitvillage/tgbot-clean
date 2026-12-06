# 客製化唯讀查詢

資料庫 `memory/bot.sqlite3` 在機器人首次啟動時建立並持續使用中。以下查詢皆以唯讀模式執行，不會修改資料。

## 如何使用

所需輸入：DATABASE_PATH『資料庫絕對路徑』、chat_id『聊天室數字識別碼』，查指定來源時再提供 fact_id『固定記憶編號』。

用 sqlite3 -readonly『以唯讀模式開啟資料庫的工具指令』開啟指定資料庫。先將下列參數換成真正的數字，再讀取查詢檔；不得把自由文字直接串進查詢。

```text
.parameter init
.parameter set :chat_id -100XXXXXXXXXX
.parameter set :fact_id 42
.read Docs/custom-queries/memory-inspection.sql
```

這些工具指令依序代表初始化暫存參數、指定聊天室、指定記憶，以及讀取 [memory-inspection.sql『只讀記憶查詢』](memory-inspection.sql)。開啟資料庫時必須指定唯讀選項；這個腳本也啟用只讀查詢模式。

## 查詢用途與解讀

| 需求 | 輸出如何解讀 |
|---|---|
| 看這個群有哪些記憶 | 顯示固定編號、主體、關係、內容、狀態與更新時間 |
| 看某筆記憶從哪來 | 顯示來源訊息編號與原句；舊版匯入沒有原始訊息編號 |
| 看人物關係 | 顯示主體、關係、目標人物；只限指定聊天室 |
| 看有沒有排隊卡住 | 狀態 0 是待處理、1 是處理中、2 是本次處理結束；狀態 2 也可能是失敗，需配合程式錯誤紀錄判斷。重新啟動會將狀態 1 放回佇列 |
| 看模型嘗試是否太密集 | 顯示近一小時的背景判斷、已發言、記憶整理次數 |
| 看忘記是否有使舊工作失效 | 顯示記憶世代與整理進度；單看數字不能證明所有外部回覆已停止 |

最近一小時的 check『背景判斷嘗試』包含模型沉默、失敗或名額忙碌；spoken『已成功傳送的自動發言』只記成功發言；memory『記憶整理嘗試』包含失敗。這些數字不是金額帳單。

## 查模型失敗原因（系統紀錄，不是資料庫）

用途：使用者說「機器人回說模型出錯」時，找出實際原因。需要輸入：查詢時間範圍。在部署主機上執行：

```text
journalctl -u tgbot --since "24 hours ago" --no-pager | grep -E '"event":"(reply_failed|interject_failed|photo_skipped)"'
```

解讀：kind『失敗類別』對應聊天室看到的白話原因；quota『額度用完』與 config『金鑰或模型名稱錯誤』需要管理員處理；busy、timeout、unavailable、interrupted 多半是暫時性問題；no_vision 代表目前模型不支援看圖。error『錯誤內容』是供應商原文摘要，可能被截斷到 300 字。photo_skipped 代表圖片下載失敗，該次回答沒有看到那張圖。

有設定備用模型時，另查 `model_fallback`『改用備用模型』與 `model_fallback_failed`『備用模型也失敗』：後者出現時，聊天室顯示的是主模型的失敗原因，備用模型本身的錯誤只在這一行。

## 查上網紀錄（系統紀錄，不是資料庫）

用途：使用者說「機器人查不到」或「來源怪怪的」時，看它實際搜尋了什麼、讀了哪些網頁。需要輸入：查詢時間範圍。在部署主機上執行：

```text
journalctl -u tgbot --since "24 hours ago" --no-pager | grep -E '"event":"(web_lookup|tools_unsupported)"'
```

解讀：tool『工具』是 web_search『搜尋』或 read_webpage『讀網頁』；target『目標』是截斷到 80 字的關鍵字或網址；ok 為 false 時看 error『原因』，例如「搜尋服務拒絕 JSON 格式」代表 SearXNG 設定缺 json，「不讀取內部或保留網段的網址」代表擋下了內部位址；results『結果數』是搜尋回來的筆數，0 代表沒有結果。出現 tools_unsupported 代表目前的模型或模型服務不支援工具呼叫，機器人已改成不上網回答。

網路搜尋結果來自第三方網站，可能過時或錯誤；上網紀錄只能說明機器人查了什麼，不能證明它的回答正確。

## 查本次記憶、插話與貼紙行為

用途：確認重要自述是否進入整理、判斷模型選了什麼、是否發生備援，以及貼圖是否被拒絕。輸入為已授權的部署主機及時間範圍；以下只是保存的查詢，本次未連線正式主機執行。

```sh
journalctl -u tgbot --since "1 hour ago" --no-pager | rg '"event":"(memory_extraction_complete|memory_batch_skipped|jev_decision|jev_fallback|jev_draft_failed|jev_delivery_failed|interject_failed|sticker_failed|sticker_skipped)"'
```

- memory_extraction_complete『記憶整理完成』：input_messages『處理訊息數』、validated_proposals『通過本機來源檢查的候選數』、applied『是否通過世代檢查並提交』。候選數不是新增事實數，也不能證明語意正確。
- jev_decision『有效選擇』：stage『階段』為 route『先選形式』或 delivery『確認完整草稿』；choice『選項』為 silent『沉默』、text『文字』或已設定的貼圖標籤。confidence『信心值』是觀測資料，低值不會自動回退。有效選擇仍可能因新點名或傳送失敗而未送出。
- jev_fallback『不可用後回退』：reason『原因』只記設定缺失／停用、連線／逾時、狀態錯誤或回應不符契約，不含金鑰或伺服器原始錯誤內容。沉默不應出現此事件。
- jev_draft_failed『草稿生成失敗』與 jev_delivery_failed『直接回覆執行失敗』不代表啟用決策備援；自動插話的模型錯誤另查 interject_failed『插話生成失敗』及既有背景工作錯誤紀錄。
- sticker_failed『貼紙發送失敗』、sticker_skipped『貼紙被略過』：需要核對貼紙設定與服務回應。沒有錯誤紀錄不能證明畫面上已成功顯示，仍應在經授權的測試聊天室確認。

本機回歸測試可用 `cargo test --locked --offline refinements`『以鎖定版本及離線套件執行本次功能測試』；它使用合成資料和本機模擬服務，不會傳送真實聊天訊息。

判斷權回歸測試可用 `cargo test --locked --offline decisions`『執行判斷選擇、草稿確認及故障備援案例』。文字路徑通常有兩個判斷階段，不能把事件筆數直接當成回覆次數或帳單。

## 不能用來下單的情況

本專案的記憶來自聊天與模型抽取。來源匹配和 confidence『模型自評信心』都不能核實事實，沒有交易市場資料、即時性保證或風險審批。任何查詢結果都不能直接當成交易、下單、付款或正式資料判斷的依據。
