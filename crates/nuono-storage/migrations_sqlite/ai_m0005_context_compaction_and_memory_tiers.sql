ALTER TABLE nuono_agent_memories
    ADD COLUMN tier TEXT NOT NULL DEFAULT 'cold' CHECK (tier IN ('hot', 'cold'));

CREATE INDEX idx_agent_memories_scope_tier
    ON nuono_agent_memories (scope_type, scope_key, tier, enabled, updated_at DESC, id DESC);

CREATE TABLE nuono_agent_session_summaries (
    session_id TEXT PRIMARY KEY,
    summary TEXT NOT NULL,
    compacted_through_message_id INTEGER NOT NULL DEFAULT 0 CHECK (compacted_through_message_id >= 0),
    compacted_message_count INTEGER NOT NULL DEFAULT 0 CHECK (compacted_message_count >= 0),
    updated_at INTEGER NOT NULL,
    CHECK (instr(session_id, char(0)) = 0 AND instr(summary, char(0)) = 0)
) STRICT;
