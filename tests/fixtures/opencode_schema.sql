CREATE TABLE session_v2(id TEXT,parent_id TEXT,directory TEXT,title TEXT,model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER,time_archived INTEGER);
CREATE TABLE session_message(id TEXT,session_id TEXT,seq INTEGER,type TEXT,data TEXT,time_created INTEGER);
CREATE TABLE session_part(message_id TEXT,session_id TEXT,ordinal INTEGER,data TEXT,time_created INTEGER,time_updated INTEGER);
