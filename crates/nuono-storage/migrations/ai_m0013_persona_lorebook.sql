ALTER TABLE nuono_ai_personas
    ADD COLUMN lorebook TEXT COLLATE "C" NOT NULL DEFAULT '[]'
    CHECK (jsonb_typeof(lorebook::jsonb) = 'array');
