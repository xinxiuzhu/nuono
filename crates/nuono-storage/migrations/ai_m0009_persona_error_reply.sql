ALTER TABLE nuono_ai_personas
    ADD COLUMN error_reply TEXT CHECK (error_reply IS NULL OR length(error_reply) <= 512);
