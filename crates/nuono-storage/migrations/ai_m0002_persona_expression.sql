ALTER TABLE nuono_ai_personas
    ADD COLUMN output_mode TEXT COLLATE "C" NOT NULL DEFAULT 'follow_global' CHECK (output_mode IN ('follow_global', 'complete', 'segmented', 'native')),
    ADD COLUMN quote_reply TEXT COLLATE "C" NOT NULL DEFAULT 'follow_global' CHECK (quote_reply IN ('follow_global', 'always', 'never')),
    ADD COLUMN expression_style TEXT COLLATE "C" NOT NULL DEFAULT 'follow_global' CHECK (expression_style IN ('follow_global', 'precise', 'balanced', 'lively'));
