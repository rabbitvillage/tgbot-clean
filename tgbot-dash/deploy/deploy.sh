#!/bin/sh
# tgbot-dash 部署/更新脚本（幂等，可重复运行）
set -e
cd "$(dirname "$0")/.."

install -m 644 deploy/tgbot-dash.service /etc/systemd/system/tgbot-dash.service
# Which nginx template to install; see SETUP.md 第 4 節. Default keeps the original HTTP-only site.
NGINX_CONF="${NGINX_CONF:-deploy/nginx-tgbot-dash.conf}"
[ -f "$NGINX_CONF" ] || { echo "NGINX_CONF not found: $NGINX_CONF"; exit 1; }
if grep -v '^[[:space:]]*#' "$NGINX_CONF" | grep -q 'YOUR_'; then echo "Fill in the YOUR_... placeholders in $NGINX_CONF first"; exit 1; fi
install -m 644 "$NGINX_CONF" /etc/nginx/sites-available/tgbot-dash
ln -sf /etc/nginx/sites-available/tgbot-dash /etc/nginx/sites-enabled/tgbot-dash
install -m 644 deploy/fail2ban-tgbot-dash.conf /etc/fail2ban/jail.d/tgbot-dash.conf

systemctl daemon-reload
systemctl enable --now tgbot-dash
systemctl restart tgbot-dash

if ! nginx -t; then
  rm -f /etc/nginx/sites-enabled/tgbot-dash
  echo "NGINX CONFIG FAILED - symlink rolled back"
  exit 1
fi
systemctl reload nginx

fail2ban-client reload || fail2ban-client restart || true
sleep 1.5

echo "== unit =="; systemctl is-active tgbot-dash
echo "== health =="; curl -sS -m 5 http://127.0.0.1:8787/healthz || true
echo
echo "== f2b =="; fail2ban-client status tgbot-dash 2>&1 | head -4 || true
echo DEPLOY_OK