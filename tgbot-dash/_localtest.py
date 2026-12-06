#!/usr/bin/env python3
# 本地冒烟测试：用假库验证 dash.py 各函数（不影响服务器）
import os, sqlite3, sys
base = '/tmp/dashtest'
dbdir = base + '/memory'
os.makedirs(dbdir, exist_ok=True)
dbp = dbdir + '/bot.sqlite3'
for f in (dbp, dbp + '-wal', dbp + '-shm'):
    if os.path.exists(f):
        os.remove(f)
con = sqlite3.connect(dbp)
con.executescript('''
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE chats (
  chat_id INTEGER PRIMARY KEY, kind TEXT NOT NULL DEFAULT 'unknown',
  settings TEXT NOT NULL DEFAULT '{}', context_floor INTEGER NOT NULL DEFAULT 0,
  memory_cursor INTEGER NOT NULL DEFAULT 0, memory_epoch INTEGER NOT NULL DEFAULT 0,
  memory_retry_at INTEGER NOT NULL DEFAULT 0, last_activity INTEGER NOT NULL DEFAULT 0,
  last_proactive INTEGER NOT NULL DEFAULT 0);
CREATE TABLE messages (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
  sender_id INTEGER, sender_name TEXT NOT NULL DEFAULT '', role TEXT NOT NULL,
  content TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(chat_id, message_id, role));
CREATE TABLE facts (
  id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL, subject TEXT NOT NULL,
  predicate TEXT NOT NULL, value TEXT NOT NULL, object_entity TEXT, confidence REAL NOT NULL,
  state TEXT NOT NULL DEFAULT 'active', supersedes INTEGER,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE inbox (
  update_id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL, priority INTEGER NOT NULL,
  payload TEXT NOT NULL, status INTEGER NOT NULL DEFAULT 0, received_at INTEGER NOT NULL);
''')
con.execute("INSERT INTO meta VALUES('offset','155245900')")
con.execute("INSERT INTO meta VALUES('offset:1234567890','155245930')")
con.execute("INSERT INTO chats(chat_id,kind,settings,last_activity) VALUES(?,?,?,?)",
            (-100_1234567890, 'private', '{"auto_join":true}', 1790500000))
con.execute("INSERT INTO messages(chat_id,message_id,sender_id,sender_name,role,content,created_at) VALUES(?,?,?,?,?,?,?)",
            (-100_1234567890, 10, 5, 'tester', 'user', '测试消息', 1790500000))
con.execute("INSERT INTO facts(chat_id,subject,predicate,value,confidence,created_at,updated_at) VALUES(?,?,?,?,?,?,?)",
            (-100_1234567890, 'bot', '喜好', '简洁', 0.9, 1790500000, 1790500000))
con.execute("INSERT INTO inbox VALUES(1,?,0,'{}',2,1790500000)", (-100_1234567890,))
con.commit(); con.close()

os.environ['TGBOT_DIR'] = base
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import dash

o = dash.overview()
assert o['cursor']['bot_value'] == '155245930', o['cursor']
assert o['inbox']['done'] == 1, o['inbox']
assert len(dash.recent_messages(None, 5, None)) == 1
assert len(dash.facts_state()) == 1
assert dash.settings_state()[0]['settings']['auto_join'] is True
assert isinstance(dash.logs_state(5), list)
print('LOCAL TESTS PASSED')