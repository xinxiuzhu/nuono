ALTER TABLE nuono_ai_personas
    ADD COLUMN max_output_tokens INTEGER CHECK (max_output_tokens IS NULL OR max_output_tokens > 0);
ALTER TABLE nuono_ai_personas
    ADD COLUMN run_max_tokens INTEGER CHECK (run_max_tokens IS NULL OR run_max_tokens BETWEEN 1000 AND 2000000);
ALTER TABLE nuono_ai_personas
    ADD COLUMN quota_day_tokens INTEGER CHECK (quota_day_tokens IS NULL OR quota_day_tokens > 0);
ALTER TABLE nuono_ai_personas
    ADD COLUMN quota_month_tokens INTEGER CHECK (quota_month_tokens IS NULL OR quota_month_tokens > 0);

ALTER TABLE nuono_ai_usage_events
    ADD COLUMN persona_id TEXT CHECK (persona_id IS NULL OR length(persona_id) <= 64);

CREATE INDEX idx_nuono_ai_usage_events_persona_started ON nuono_ai_usage_events(persona_id, started_at_ms);
