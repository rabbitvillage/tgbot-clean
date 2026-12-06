# 發布（GitHub）最小說明

貼紙設定檔含真實 Telegram `file_id`，屬於本機／伺服器私有資料，**任何時候都不進倉庫**。

## 貼紙設定檔怎麼部署

```sh
cp STICKERS.example.md STICKERS.md
# 然後把真實 file_id 填進 STICKERS.md（執行期唯讀，缺檔＝沒有標籤，不影響啟動）
```

- `STICKERS.example.md`：入庫的範本，只有標籤示例 `demo_01 =`、`demo_02 =`，不含任何真實 file_id。
- `STICKERS.md`：線上執行實際讀取的檔（`.env` 的 `STICKERS_FILE=STICKERS.md`）。**永遠不提交**，`.gitignore` 已排除。
- `STICKERS.local.md`：本機保留的真實設定（14 個 file_id），同樣被 `.gitignore` 排除，**必須保留、不要提交**。本機要用真實貼紙時：`cp STICKERS.local.md STICKERS.md`。

## `.gitignore` 排除範圍

`STICKERS.md`、`STICKERS.local.md`、`*.db`、`*.sqlite`、`*.log`、`*.bak`、`*.orig`、`*.tmp`、`*~`、`.DS_Store`、`.idea/`、`.vscode/`、`backup/`；
`!Cargo.lock` 保留（`Cargo.lock` 要入庫）。`STICKERS.example.md` **不忽略**（範本要入庫）。

## 提交前 10 秒自查

```sh
git check-ignore -v STICKERS.md STICKERS.local.md   # 有輸出＝已被忽略
git status --short                                   # 不應出現 STICKERS.md / STICKERS.local.md
```
