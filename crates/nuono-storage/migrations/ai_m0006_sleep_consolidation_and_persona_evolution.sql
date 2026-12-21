CREATE TABLE nuono_agent_persona_evolutions (
    persona_id TEXT COLLATE "C" NOT NULL,
    scope_type TEXT COLLATE "C" NOT NULL CHECK (scope_type IN ('user', 'group')),
    scope_key TEXT COLLATE "C" NOT NULL,
    notes TEXT COLLATE "C" NOT NULL,
    version BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    locked BOOLEAN NOT NULL DEFAULT FALSE,
    history_json TEXT COLLATE "C" NOT NULL DEFAULT '[]' CHECK (history_json::jsonb IS NOT NULL),
    source_fingerprint TEXT COLLATE "C" NOT NULL DEFAULT '',
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (persona_id, scope_type, scope_key)
);

CREATE INDEX idx_persona_evolutions_scope
    ON nuono_agent_persona_evolutions (scope_type, scope_key, updated_at DESC);
