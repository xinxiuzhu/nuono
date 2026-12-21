CREATE TABLE nuono_agent_persona_evolutions (
    persona_id TEXT NOT NULL,
    scope_type TEXT NOT NULL CHECK (scope_type IN ('user', 'group')),
    scope_key TEXT NOT NULL,
    notes TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    history_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(history_json)),
    source_fingerprint TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (persona_id, scope_type, scope_key),
    CHECK (instr(persona_id, char(0)) = 0 AND instr(scope_type, char(0)) = 0 AND instr(scope_key, char(0)) = 0 AND instr(notes, char(0)) = 0 AND instr(history_json, char(0)) = 0 AND instr(source_fingerprint, char(0)) = 0)
) STRICT;

CREATE INDEX idx_persona_evolutions_scope
    ON nuono_agent_persona_evolutions (scope_type, scope_key, updated_at DESC);
