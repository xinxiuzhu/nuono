ALTER TABLE nuono_ai_models
    ADD COLUMN protocol_override TEXT COLLATE "C" CHECK (protocol_override IS NULL OR protocol_override IN ('openai_compatible', 'responses', 'anthropic', 'gemini')),
    ADD COLUMN reasoning_effort TEXT COLLATE "C" CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'low', 'medium', 'high')),
    ADD COLUMN supports_vision BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN supports_audio BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN supports_video BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN supports_tools BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN max_concurrency INTEGER CHECK (max_concurrency IS NULL OR max_concurrency BETWEEN 1 AND 256),
    ADD COLUMN context_window INTEGER CHECK (context_window IS NULL OR context_window BETWEEN 1024 AND 10000000);
