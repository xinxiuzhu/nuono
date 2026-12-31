-- 将记忆向量缓存表由 JSON 文本列切换为定长二进制列；该表仅为派生检索缓存，重建后按需自动回填。
DROP TABLE IF EXISTS nuono_agent_memory_embeddings;

CREATE TABLE nuono_agent_memory_embeddings (
    memory_id INTEGER NOT NULL REFERENCES nuono_agent_memories(id) ON DELETE CASCADE,
    model_id INTEGER NOT NULL CHECK (model_id > 0),
    model_name TEXT NOT NULL CHECK (length(CAST(model_name AS BLOB)) BETWEEN 1 AND 512),
    model_revision TEXT NOT NULL CHECK (length(CAST(model_revision AS BLOB)) BETWEEN 1 AND 128),
    content_fingerprint TEXT NOT NULL CHECK (length(content_fingerprint) = 64),
    dimensions INTEGER NOT NULL CHECK (dimensions BETWEEN 1 AND 4096),
    vector_blob BLOB NOT NULL CHECK (length(vector_blob) = dimensions * 4),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (memory_id, model_id),
    CHECK (instr(model_name, char(0)) = 0 AND instr(model_revision, char(0)) = 0 AND instr(content_fingerprint, char(0)) = 0)
) STRICT;
