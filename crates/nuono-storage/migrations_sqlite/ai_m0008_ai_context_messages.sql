CREATE TABLE nuono_ai_context_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    session_id TEXT NOT NULL CHECK (length(CAST(session_id AS BLOB)) BETWEEN 1 AND 1024),
    role TEXT NOT NULL CHECK (role IN ('user', 'user_context', 'assistant', 'system')),
    content TEXT NOT NULL DEFAULT '',
    turn_id TEXT CHECK (turn_id IS NULL OR length(CAST(turn_id AS BLOB)) BETWEEN 1 AND 64),
    occurred_at_ms INTEGER NOT NULL,
    CHECK (instr(session_id, char(0)) = 0 AND instr(role, char(0)) = 0 AND instr(content, char(0)) = 0),
    CHECK (turn_id IS NULL OR instr(turn_id, char(0)) = 0)
) STRICT;

CREATE INDEX idx_nuono_ai_context_messages_session
    ON nuono_ai_context_messages (session_id, id);

CREATE INDEX idx_nuono_ai_context_messages_occurred
    ON nuono_ai_context_messages (occurred_at_ms);

CREATE INDEX idx_nuono_ai_context_messages_turn
    ON nuono_ai_context_messages (turn_id)
    WHERE turn_id IS NOT NULL;
