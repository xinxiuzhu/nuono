-- 将记忆向量缓存表由 JSON 文本列切换为定长二进制列；该表仅为派生检索缓存，重建后按需自动回填。
DROP TABLE IF EXISTS nuono_agent_memory_embeddings;

CREATE TABLE nuono_agent_memory_embeddings (
    memory_id BIGINT NOT NULL REFERENCES nuono_agent_memories(id) ON DELETE CASCADE,
    model_id BIGINT NOT NULL CHECK (model_id > 0),
    model_name TEXT COLLATE "C" NOT NULL CHECK (octet_length(model_name) BETWEEN 1 AND 512),
    model_revision TEXT COLLATE "C" NOT NULL CHECK (octet_length(model_revision) BETWEEN 1 AND 128),
    content_fingerprint TEXT COLLATE "C" NOT NULL CHECK (length(content_fingerprint) = 64),
    dimensions INTEGER NOT NULL CHECK (dimensions BETWEEN 1 AND 4096),
    vector_blob BYTEA NOT NULL CHECK (octet_length(vector_blob) = dimensions * 4),
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (memory_id, model_id)
);
