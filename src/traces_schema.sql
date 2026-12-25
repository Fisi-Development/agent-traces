CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE watermarks(
    source_key TEXT PRIMARY KEY, session_id TEXT NOT NULL, host TEXT NOT NULL,
    mode TEXT NOT NULL, byte_offset INTEGER NOT NULL, tail_hash TEXT NOT NULL,
    source_version TEXT NOT NULL, next_seq INTEGER NOT NULL,
    scope TEXT NOT NULL, started_at TEXT, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL
);
CREATE INDEX watermark_session ON watermarks(session_id);
CREATE TABLE sessions(
    session_id TEXT PRIMARY KEY, scope TEXT NOT NULL, host TEXT NOT NULL, harness TEXT NOT NULL,
    cwd TEXT, repo TEXT, branch TEXT, title TEXT, t3_thread_id TEXT, parent_session_id TEXT,
    started_at TEXT, updated_at TEXT, model TEXT, first_prompt TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
    turn_count INTEGER NOT NULL DEFAULT 0, tool_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE session_hosts(
    session_id TEXT NOT NULL REFERENCES sessions(session_id), host TEXT NOT NULL,
    source_key TEXT NOT NULL, last_ts TEXT NOT NULL, PRIMARY KEY(session_id,host)
);
CREATE TABLE events(
    event_key TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(session_id),
    host TEXT NOT NULL, seq INTEGER NOT NULL, ts TEXT NOT NULL, role TEXT NOT NULL,
    kind TEXT NOT NULL, tool_name TEXT, tool_use_id TEXT, is_error INTEGER NOT NULL, exit_code INTEGER,
    duration_ms INTEGER, model TEXT, phase TEXT, text TEXT NOT NULL, tool_input TEXT,
    blob_omitted INTEGER NOT NULL, scope TEXT NOT NULL
);
CREATE INDEX events_session_seq ON events(session_id,host,seq);
CREATE INDEX events_ts ON events(ts DESC);
CREATE INDEX events_calls ON events(session_id,host,tool_use_id,role);
CREATE INDEX events_personal_signals ON events(session_id,seq,is_error,tool_name,scope) WHERE scope = 'personal' AND (is_error OR tool_name IS NOT NULL);
CREATE VIRTUAL TABLE events_fts USING fts5(text, tool_input, content='events', content_rowid='rowid', tokenize='unicode61');
CREATE TRIGGER events_ai AFTER INSERT ON events BEGIN
  INSERT INTO events_fts(rowid,text,tool_input) VALUES(new.rowid,new.text,new.tool_input);
END;
CREATE TRIGGER events_ad AFTER DELETE ON events BEGIN
  INSERT INTO events_fts(events_fts,rowid,text,tool_input) VALUES('delete',old.rowid,old.text,old.tool_input);
END;
CREATE TRIGGER events_au AFTER UPDATE ON events BEGIN
  INSERT INTO events_fts(events_fts,rowid,text,tool_input) VALUES('delete',old.rowid,old.text,old.tool_input);
  INSERT INTO events_fts(rowid,text,tool_input) VALUES(new.rowid,new.text,new.tool_input);
END;
CREATE TABLE session_files(
    event_key TEXT NOT NULL REFERENCES events(event_key) ON DELETE CASCADE,
    session_id TEXT NOT NULL, scope TEXT NOT NULL, path TEXT NOT NULL, op TEXT NOT NULL,
    PRIMARY KEY(event_key,path,op)
);
CREATE TABLE session_commits(
    event_key TEXT NOT NULL REFERENCES events(event_key) ON DELETE CASCADE,
    session_id TEXT NOT NULL, scope TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY(event_key,sha)
);
CREATE TABLE session_skills(
    event_key TEXT NOT NULL REFERENCES events(event_key) ON DELETE CASCADE,
    session_id TEXT NOT NULL, scope TEXT NOT NULL, skill_name TEXT NOT NULL,
    path TEXT NOT NULL, source TEXT NOT NULL DEFAULT 'tool', PRIMARY KEY(event_key,skill_name,path)
);
CREATE INDEX files_session ON session_files(session_id);
CREATE INDEX commits_session ON session_commits(session_id);
CREATE INDEX skills_session ON session_skills(session_id);
CREATE TABLE t3_aliases(
    t3_thread_id TEXT NOT NULL, provider TEXT NOT NULL, native_session_id TEXT NOT NULL,
    parent_t3_thread_id TEXT, status TEXT, title TEXT, scope TEXT NOT NULL,
    parent_scope TEXT NOT NULL, updated_at TEXT,
    PRIMARY KEY(t3_thread_id,provider,native_session_id)
);
CREATE INDEX aliases_provider ON t3_aliases(provider,native_session_id);
CREATE TABLE memory_docs(
    doc_id TEXT PRIMARY KEY, scope TEXT NOT NULL, path TEXT, title TEXT, text TEXT NOT NULL, modified_at TEXT
);
CREATE VIRTUAL TABLE memory_docs_fts USING fts5(title,text,content='memory_docs',content_rowid='rowid',tokenize='unicode61');
CREATE TRIGGER memory_docs_ai AFTER INSERT ON memory_docs BEGIN
  INSERT INTO memory_docs_fts(rowid,title,text) VALUES(new.rowid,new.title,new.text);
END;
CREATE TRIGGER memory_docs_ad AFTER DELETE ON memory_docs BEGIN
  INSERT INTO memory_docs_fts(memory_docs_fts,rowid,title,text) VALUES('delete',old.rowid,old.title,old.text);
END;
CREATE TRIGGER memory_docs_au AFTER UPDATE ON memory_docs BEGIN
  INSERT INTO memory_docs_fts(memory_docs_fts,rowid,title,text) VALUES('delete',old.rowid,old.title,old.text);
  INSERT INTO memory_docs_fts(rowid,title,text) VALUES(new.rowid,new.title,new.text);
END;
-- A journal of committed changes. Watermarks, rows, and changes commit together.
CREATE TABLE delta_log(
    revision INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
    host TEXT NOT NULL, op TEXT NOT NULL, first_seq INTEGER NOT NULL, last_seq INTEGER NOT NULL
);
CREATE INDEX delta_session ON delta_log(session_id,host);
