# tgbot-dash — tgbot Web 监控面板

由 Minis 于 2026-09-27 部署。只读监控，不写数据库、不控制 tgbot 进程。

> 對外開放前必讀 [SETUP.md 第 4 節](../SETUP.md#4-監控面板的對外存取三選一必做)：預設的 HTTP 80 埠不加密，需改用 HTTPS、限制 IP 或 SSH 通道。

## 架构

```
浏览器 ──http://YOUR_SERVER_IP/──▶ nginx :80 (Basic Auth + 日志)
                                      │ reverse proxy
                                      ▼
                            dash.py :8787 (127.0.0.1, Python 标准库)
                                  │ 只读 (sqlite mode=ro / journalctl / systemctl show)
                                  ▼
                        /opt/tgbot/memory/bot.sqlite3
```

- 认证：`admin` / 密码见交付信息（htpasswd 存 `/etc/nginx/.tgbot-dash-pass`）
- 防爆破：fail2ban jail `tgbot-dash`（日志 `/var/log/nginx/tgbot-dash-error.log`，10 分钟 6 次失败封 1 小时）
- 服务：systemd 单元 `tgbot-dash`（enabled，开机自启）

## 文件

| 路径 | 说明 |
|---|---|
| `/opt/tgbot-dash/dash.py` | 后端（勿改端口 8787） |
| `/opt/tgbot-dash/static/index.html` | 前端单页（深色主题，5s 自动刷新） |
| `/opt/tgbot-dash/deploy/deploy.sh` | 幂等部署脚本（重装/更新用） |
| `/opt/tgbot-dash/deploy/test.sh` | 部署自检（stdin 传密码） |

## 常用运维

```sh
systemctl status tgbot-dash          # 状态
systemctl restart tgbot-dash         # 重启面板
sh deploy/deploy.sh                  # 重新部署（幂等）
sh deploy/test.sh'                   # 自检（密码经 stdin）
journalctl -u tgbot-dash -n 50       # 面板日志
```

## API（均需 Basic Auth）

- `GET /api/overview` — 汇总（服务/系统/游标/队列/消息统计/24h 日志计数）
- `GET /api/messages?chat_id=&limit=&before=` — 消息流
- `GET /api/facts?chat_id=` — 活跃记忆事实
- `GET /api/settings` — 各聊天设置（敏感键打码）
- `GET /api/logs?lines=` — tgbot journal 尾部
- `GET /api/inbox` — 收件队列
- `GET /healthz` — 健康检查（仅本机直连可用）

## 更新前端

本地改 `tgbot-dash/static/index.html` → scp 上传到服务器同路径 → 浏览器强刷。