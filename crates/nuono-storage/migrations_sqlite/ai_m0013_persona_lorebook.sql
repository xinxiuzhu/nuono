ALTER TABLE nuono_ai_personas
    ADD COLUMN lorebook TEXT NOT NULL DEFAULT '[]'
    CHECK (json_valid(lorebook) AND json_type(lorebook) = 'array' AND instr(lorebook, char(0)) = 0);
