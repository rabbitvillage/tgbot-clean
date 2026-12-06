#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""tgbot-dash — tgbot 只读监控面板后端（Python 标准库，零依赖）

- 监听 127.0.0.1:8787（仅本机），由 nginx 反代 + Basic 认证对外
- 严格只读：SQLite 以 mode=ro 打开；不修改数据库、不控制任何服务
"""
import json
import os
import sqlite3
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlparse, parse_qs

BASE = Path(os.environ.get("TGBOT_DIR", "/opt/tgbot"))
# Match the bot's DATABASE_PATH when it is not the default location.
DB = Path(os.environ.get("TGBOT_DB", str(BASE / "memory" / "bot.sqlite3")))
WAL = DB.with_name(DB.name + "-wal")
STATIC = Path(__file__).resolve().parent / "static"
PORT = 8787

_cache = {}


def cached(key, fn, ttl):
    now = time.time()
    ent = _cache.get(key)
    if ent and now - ent[0] < ttl:
        return ent[1]
    val = fn()
    _cache[key] = (now, val)
    return val


def run(argv, timeout=12):
    """Run a fixed argument list; never through a shell."""
    try:
        r = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
        return (r.stdout or "").strip()
    except Exception:
        return ""


def q(sql, args=()):
    con = sqlite3.connect("file:%s?mode=ro" % DB, uri=True, timeout=3)
    con.row_factory = sqlite3.Row
    try:
        return [dict(r) for r in con.execute(sql, args).fetchall()]
    finally:
        con.close()


def sys_state():
    up = 0
    try:
        up = int(float(open("/proc/uptime").read().split()[0]))
    except OSError:
        pass
    mem = {}
    try:
        with open("/proc/meminfo") as f:
            for line in f:
                k, v = line.split(":", 1)
                mem[k] = int(v.strip().split()[0])
    except OSError:
        pass
    st = os.statvfs("/")
    total = st.f_frsize * st.f_blocks
    free = st.f_frsize * st.f_bavail
    load = "?"
    try:
        load = " ".join(open("/proc/loadavg").read().split()[:3])
    except OSError:
        pass
    return {
        "uptime_secs": up,
        "load": load,
        "mem_total_mb": mem.get("MemTotal", 0) // 1024,
        "mem_avail_mb": mem.get("MemAvailable", 0) // 1024,
        "disk_total_gb": round(total / 1e9, 1),
        "disk_free_gb": round(free / 1e9, 1),
        "disk_used_pct": round(100 * (total - free) / total) if total else 0,
    }


def bot_state():
    out = ""
    try:
        r = subprocess.run(
            ["systemctl", "show", "tgbot", "-p", "ActiveState", "-p", "SubState",
             "-p", "NRestarts", "-p", "MainPID", "-p", "ActiveEnterTimestamp"],
            capture_output=True, text=True, timeout=8)
        out = r.stdout or ""
    except Exception:
        pass
    d = {}
    for line in out.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            d[k] = v
    pid = int(d.get("MainPID") or 0)
    rss_mb = None
    run_secs = None
    if pid > 0:
        try:
            with open("/proc/%d/status" % pid) as f:
                for line in f:
                    if line.startswith("VmRSS"):
                        rss_mb = round(int(line.split()[1]) / 1024.0, 1)
        except OSError:
            pass
        o = run(["ps", "-o", "etimes=", "-p", str(pid)], 5)
        if o.isdigit():
            run_secs = int(o)
    return {
        "active": d.get("ActiveState", "unknown"),
        "sub": d.get("SubState", ""),
        "since": d.get("ActiveEnterTimestamp", ""),
        "restarts": int(d.get("NRestarts") or 0),
        "pid": pid,
        "rss_mb": rss_mb,
        "run_secs": run_secs,
    }


def db_state():
    out = {}
    for name, p in (("db", DB), ("wal", WAL)):
        try:
            s = p.stat()
            out[name + "_bytes"] = s.st_size
            out[name + "_mtime"] = int(s.st_mtime)
        except OSError:
            out[name + "_bytes"] = None
            out[name + "_mtime"] = None
    return out


def cursor_state():
    rows = q("SELECT key, value FROM meta WHERE key LIKE 'offset%' OR key = 'current_bot'")
    d = {r["key"]: r["value"] for r in rows}
    current = d.pop("current_bot", "")
    # Prefer the bot the program last polled as; older databases lack that marker.
    bot_key = "offset:%s" % current if current and "offset:%s" % current in d else ""
    if not bot_key:
        bot_key = next((k for k in sorted(d) if k != "offset"), "offset")
    return {"all": d, "bot_key": bot_key, "bot_value": d.get(bot_key, "")}


def inbox_state():
    d = {0: 0, 1: 0, 2: 0}
    for r in q("SELECT status, count(*) c FROM inbox GROUP BY status"):
        d[int(r["status"])] = r["c"]
    return {"pending": d[0], "processing": d[1], "done": d[2]}


def msg_stats():
    now = int(time.time())
    total = q("SELECT count(*) c FROM messages")[0]["c"]
    h1 = q("SELECT count(*) c FROM messages WHERE created_at >= ?", (now - 3600,))[0]["c"]
    d1 = q("SELECT count(*) c FROM messages WHERE created_at >= ?", (now - 86400,))[0]["c"]
    return {"total": total, "last_hour": h1, "last_day": d1}


def chats_state():
    return q("""
        SELECT c.chat_id, c.kind, c.last_activity,
               count(m.seq) AS msgs,
               max(m.created_at) AS last_msg
        FROM chats c LEFT JOIN messages m ON m.chat_id = c.chat_id
        GROUP BY c.chat_id
        ORDER BY c.last_activity DESC
    """)


def _journal_summary():
    out = run(["journalctl", "-u", "tgbot", "--since", "24 hours ago", "--no-pager", "-o", "short-iso", "-n", "4000"], 20)
    counters = {"reply_complete": 0, "stalled": 0, "conflict409": 0, "model_empty": 0, "panic": 0}
    last_reply = None
    for line in out.splitlines():
        i = line.find('{"')
        if i >= 0:
            try:
                obj = json.loads(line[i:])
            except ValueError:
                obj = None
            if isinstance(obj, dict) and "event" in obj:
                ev = str(obj["event"])
                counters[ev] = counters.get(ev, 0) + 1
                if ev == "reply_complete":
                    last_reply = {
                        "at": line.split(" ")[0],
                        "total_ms": obj.get("total_ms"),
                        "chat_id": obj.get("chat_id"),
                        "update_id": obj.get("update_id"),
                    }
        if "poll stalled" in line:
            counters["stalled"] += 1
        if "rejected request (409)" in line:
            counters["conflict409"] += 1
        if "model returned empty" in line:
            counters["model_empty"] += 1
        if "panic" in line:
            counters["panic"] += 1
    return {"window": "24h", "counters": counters, "last_reply": last_reply}


def journal_summary():
    return cached("journal", _journal_summary, 15.0)


def overview():
    def build():
        return {
            "ts": int(time.time()),
            "bot": bot_state(),
            "sys": sys_state(),
            "db": db_state(),
            "cursor": cursor_state(),
            "inbox": inbox_state(),
            "msgs": msg_stats(),
            "chats": chats_state(),
            "journal": journal_summary(),
        }
    return cached("overview", build, 5.0)


def recent_messages(chat_id, limit, before_seq=None):
    limit = max(1, min(int(limit or 50), 200))
    if chat_id is not None:
        cid = int(chat_id)
        if before_seq:
            rows = q("""SELECT seq, chat_id, message_id, sender_id, sender_name, role, content, created_at
                        FROM messages WHERE chat_id=? AND seq<? ORDER BY seq DESC LIMIT ?""",
                     (cid, int(before_seq), limit))
        else:
            rows = q("""SELECT seq, chat_id, message_id, sender_id, sender_name, role, content, created_at
                        FROM messages WHERE chat_id=? ORDER BY seq DESC LIMIT ?""", (cid, limit))
    else:
        if before_seq:
            rows = q("""SELECT seq, chat_id, message_id, sender_id, sender_name, role, content, created_at
                        FROM messages WHERE seq<? ORDER BY seq DESC LIMIT ?""", (int(before_seq), limit))
        else:
            rows = q("""SELECT seq, chat_id, message_id, sender_id, sender_name, role, content, created_at
                        FROM messages ORDER BY seq DESC LIMIT ?""", (limit,))
    return list(reversed(rows))


def facts_state(chat_id=None):
    if chat_id is None:
        rows = q("""SELECT f.id, f.chat_id, f.subject, f.predicate, f.value, f.object_entity,
                           f.confidence, f.state, f.updated_at
                    FROM facts f WHERE f.state='active' ORDER BY f.updated_at DESC LIMIT 200""")
    else:
        rows = q("""SELECT f.id, f.chat_id, f.subject, f.predicate, f.value, f.object_entity,
                           f.confidence, f.state, f.updated_at
                    FROM facts f WHERE f.chat_id=? AND f.state='active'
                    ORDER BY f.updated_at DESC LIMIT 200""", (int(chat_id),))
    return rows


def settings_state():
    rows = q("SELECT chat_id, kind, settings, last_activity FROM chats")
    out = []
    for r in rows:
        try:
            s = json.loads(r["settings"] or "{}")
        except ValueError:
            s = {"_raw": r["settings"]}
        safe = {}
        for k, v in s.items():
            lk = k.lower()
            if any(t in lk for t in ("token", "key", "pass", "secret")):
                safe[k] = "***"
            else:
                safe[k] = v
        out.append({"chat_id": r["chat_id"], "kind": r["kind"],
                    "settings": safe, "last_activity": r["last_activity"]})
    return out


def logs_state(lines):
    lines = max(10, min(int(lines or 120), 500))
    out = run(["journalctl", "-u", "tgbot", "--no-pager", "-o", "short-iso", "-n", str(lines)], 15)
    return out.splitlines()


class Handler(BaseHTTPRequestHandler):
    server_version = "tgbot-dash/1.0"

    def log_message(self, fmt, *args):
        pass

    def _send(self, code, ctype, body, cache=None):
        if isinstance(body, str):
            body = body.encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Content-Type-Options", "nosniff")
        if cache:
            self.send_header("Cache-Control", cache)
        self.end_headers()
        try:
            self.wfile.write(body)
        except BrokenPipeError:
            pass

    def _json(self, obj, code=200):
        self._send(code, "application/json; charset=utf-8",
                   json.dumps(obj, ensure_ascii=False, default=str))

    def do_GET(self):
        u = urlparse(self.path)
        path = u.path
        qs = parse_qs(u.query)
        try:
            if path in ("/", "/index.html"):
                idx = STATIC / "index.html"
                self._send(200, "text/html; charset=utf-8", idx.read_bytes(), "no-cache")
            elif path == "/api/overview":
                self._json(overview())
            elif path == "/api/messages":
                cid = qs.get("chat_id", [None])[0]
                cid = int(cid) if cid not in (None, "", "all") else None
                lim = qs.get("limit", ["50"])[0]
                before = qs.get("before", [None])[0]
                self._json({"messages": recent_messages(cid, lim, before)})
            elif path == "/api/facts":
                cid = qs.get("chat_id", [None])[0]
                cid = int(cid) if cid not in (None, "", "all") else None
                self._json({"facts": facts_state(cid)})
            elif path == "/api/settings":
                self._json({"chats": settings_state()})
            elif path == "/api/logs":
                self._json({"lines": logs_state(qs.get("lines", ["120"])[0])})
            elif path == "/api/inbox":
                rows = q("""SELECT update_id, chat_id, priority, status, received_at
                            FROM inbox ORDER BY update_id DESC LIMIT 50""")
                self._json({"inbox": rows})
            elif path == "/healthz":
                self._json({"ok": True})
            else:
                self._send(404, "text/plain; charset=utf-8", "not found")
        except ValueError:
            self._json({"error": "bad request"}, 400)
        except Exception as e:
            # Details go to the service log only; the browser gets no paths or SQL text.
            print("dash error on %s: %r" % (path, e), file=sys.stderr, flush=True)
            self._json({"error": "internal error"}, 500)


def main():
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    srv.daemon_threads = True
    print("tgbot-dash listening on 127.0.0.1:%d" % PORT, flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()