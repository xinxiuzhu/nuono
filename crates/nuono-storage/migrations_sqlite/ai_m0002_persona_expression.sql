ALTER TABLE nuono_ai_personas
    ADD COLUMN output_mode TEXT NOT NULL DEFAULT 'follow_global' CHECK (output_mode IN ('follow_global', 'complete', 'segmented', 'native'));
ALTER TABLE nuono_ai_personas
    ADD COLUMN quote_reply TEXT NOT NULL DEFAULT 'follow_global' CHECK (quote_reply IN ('follow_global', 'always', 'never'));
ALTER TABLE nuono_ai_personas
    ADD COLUMN expression_style TEXT NOT NULL DEFAULT 'follow_global' CHECK (expression_style IN ('follow_global', 'precise', 'balanced', 'lively'));
