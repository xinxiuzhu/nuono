ALTER TABLE nuono_ai_personas
    ADD COLUMN quota_exceeded_reply TEXT CHECK (quota_exceeded_reply IS NULL OR length(quota_exceeded_reply) <= 512);
