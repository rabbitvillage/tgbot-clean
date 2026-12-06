#!/bin/sh
# tgbot-dash 部署自检（用法: sh test.sh '管理密码'）
P="${1:-$(cat)}"
# HTTPS 版（選項 A）請指定網域，例如 DASH_URL=https://dash.example.com sh test.sh
B="${DASH_URL:-http://127.0.0.1}"
U="${DASH_USER:-admin}"
AUTH="$U:$P"
BAD_AUTH="$U:wrong$P"
date -u; hostname
echo "-- health direct:"; curl -sS -m 5 http://127.0.0.1:8787/healthz; echo
echo "-- index noauth:"; curl -sS -m 6 -o /dev/null -w "%{http_code}\n" $B/
echo "-- index auth:"; curl -sS -m 6 -u "$AUTH" -o /dev/null -w "%{http_code}\n" $B/
echo "-- overview:"; curl -sS -m 8 -u "$AUTH" $B/api/overview | head -c 400; echo
echo "-- messages:"; curl -sS -m 8 -u "$AUTH" "$B/api/messages?limit=3" | head -c 300; echo
echo "-- facts:"; curl -sS -m 8 -u "$AUTH" $B/api/facts | head -c 200; echo
echo "-- settings:"; curl -sS -m 8 -u "$AUTH" $B/api/settings | head -c 200; echo
echo "-- logs:"; curl -sS -m 8 -u "$AUTH" "$B/api/logs?lines=3" | head -c 200; echo
echo "-- wrongpass:"; curl -sS -m 6 -u "$BAD_AUTH" -o /dev/null -w "%{http_code}\n" $B/
echo "-- f2b regex test:"; fail2ban-regex /var/log/nginx/tgbot-dash-error.log /etc/fail2ban/filter.d/nginx-http-auth.conf 2>&1 | tail -4
echo "-- f2b jail:"; fail2ban-client status tgbot-dash 2>&1 | head -8
echo TEST_DONE