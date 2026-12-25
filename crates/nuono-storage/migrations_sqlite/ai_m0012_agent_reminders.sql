CREATE TABLE nuono_ai_reminders (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    platform TEXT NOT NULL CHECK (length(CAST(platform AS BLOB)) BETWEEN 1 AND 64),
    instance_id TEXT NOT NULL CHECK (length(CAST(instance_id AS BLOB)) BETWEEN 1 AND 256),
    bot_id TEXT NOT NULL CHECK (length(CAST(bot_id AS BLOB)) BETWEEN 1 AND 256),
    scope_type TEXT NOT NULL CHECK (scope_type IN ('group', 'private')),
    group_id TEXT CHECK (group_id IS NULL OR length(CAST(group_id AS BLOB)) BETWEEN 1 AND 256),
    user_id TEXT NOT NULL CHECK (length(CAST(user_id AS BLOB)) BETWEEN 1 AND 256),
    user_name TEXT NOT NULL DEFAULT '' CHECK (length(CAST(user_name AS BLOB)) <= 256),
    content TEXT NOT NULL CHECK (length(CAST(content AS BLOB)) BETWEEN 1 AND 1024),
    fire_at_ms INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'fired', 'cancelled', 'failed')),
    error_message TEXT CHECK (error_message IS NULL OR length(CAST(error_message AS BLOB)) <= 1024),
    created_at_ms INTEGER NOT NULL,
    fired_at_ms INTEGER,
    CHECK (
        instr(platform, char(0)) = 0
        AND instr(instance_id, char(0)) = 0
        AND instr(bot_id, char(0)) = 0
        AND instr(scope_type, char(0)) = 0
        AND instr(user_id, char(0)) = 0
        AND instr(user_name, char(0)) = 0
        AND instr(content, char(0)) = 0
        AND instr(status, char(0)) = 0
    ),
    CHECK (group_id IS NULL OR instr(group_id, char(0)) = 0),
    CHECK (error_message IS NULL OR instr(error_message, char(0)) = 0)
) STRICT;

CREATE INDEX idx_nuono_ai_reminders_due
    ON nuono_ai_reminders (status, fire_at_ms);

CREATE INDEX idx_nuono_ai_reminders_owner
    ON nuono_ai_reminders (platform, scope_type, user_id, status, fire_at_ms);
