ALTER TABLE nuono_agent_memories
    ADD COLUMN tier TEXT COLLATE "C" NOT NULL DEFAULT 'cold' CHECK (tier IN ('hot', 'cold'));

CREATE INDEX idx_agent_memories_scope_tier
    ON nuono_agent_memories (scope_type, scope_key, tier, enabled, updated_at DESC, id DESC);

CREATE TABLE nuono_agent_session_summaries (
    session_id TEXT COLLATE "C" PRIMARY KEY,
    summary TEXT COLLATE "C" NOT NULL,
    compacted_through_message_id BIGINT NOT NULL DEFAULT 0 CHECK (compacted_through_message_id >= 0),
    compacted_message_count BIGINT NOT NULL DEFAULT 0 CHECK (compacted_message_count >= 0),
    updated_at BIGINT NOT NULL
);
