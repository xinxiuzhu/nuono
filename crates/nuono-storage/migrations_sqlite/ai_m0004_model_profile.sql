ALTER TABLE nuono_ai_models
    ADD COLUMN protocol_override TEXT CHECK (protocol_override IS NULL OR protocol_override IN ('openai_compatible', 'responses', 'anthropic', 'gemini'));
ALTER TABLE nuono_ai_models
    ADD COLUMN reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'low', 'medium', 'high'));
ALTER TABLE nuono_ai_models
    ADD COLUMN supports_vision INTEGER NOT NULL DEFAULT 1 CHECK (supports_vision IN (0, 1));
ALTER TABLE nuono_ai_models
    ADD COLUMN supports_audio INTEGER NOT NULL DEFAULT 0 CHECK (supports_audio IN (0, 1));
ALTER TABLE nuono_ai_models
    ADD COLUMN supports_video INTEGER NOT NULL DEFAULT 0 CHECK (supports_video IN (0, 1));
ALTER TABLE nuono_ai_models
    ADD COLUMN supports_tools INTEGER NOT NULL DEFAULT 1 CHECK (supports_tools IN (0, 1));
ALTER TABLE nuono_ai_models
    ADD COLUMN max_concurrency INTEGER CHECK (max_concurrency IS NULL OR max_concurrency BETWEEN 1 AND 256);
ALTER TABLE nuono_ai_models
    ADD COLUMN context_window INTEGER CHECK (context_window IS NULL OR context_window BETWEEN 1024 AND 10000000);
