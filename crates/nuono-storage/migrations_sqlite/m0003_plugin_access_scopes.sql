ALTER TABLE nuono_plugins
    ADD COLUMN group_scope TEXT NOT NULL DEFAULT 'all' CHECK (group_scope IN ('all', 'selected', 'none'));
ALTER TABLE nuono_plugins
    ADD COLUMN direct_scope TEXT NOT NULL DEFAULT 'all' CHECK (direct_scope IN ('all', 'selected', 'none'));

CREATE TABLE nuono_plugin_scope_targets (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    plugin_id TEXT NOT NULL REFERENCES nuono_plugins(plugin_id) ON DELETE RESTRICT CHECK (length(CAST(plugin_id AS BLOB)) BETWEEN 1 AND 64),
    user_id INTEGER REFERENCES nuono_users(id) ON DELETE RESTRICT,
    group_id INTEGER REFERENCES nuono_groups(id) ON DELETE RESTRICT,
    rule TEXT NOT NULL CHECK (rule IN ('allow', 'deny')),
    created_at_ms INTEGER NOT NULL,
    CHECK ((user_id IS NULL) <> (group_id IS NULL)),
    UNIQUE (plugin_id, user_id, rule),
    UNIQUE (plugin_id, group_id, rule),
    CHECK (instr(plugin_id, char(0)) = 0 AND instr(rule, char(0)) = 0)
) STRICT;

CREATE INDEX idx_nuono_plugin_scope_targets_plugin ON nuono_plugin_scope_targets (plugin_id, rule);
CREATE INDEX idx_nuono_plugin_scope_targets_group ON nuono_plugin_scope_targets (group_id) WHERE group_id IS NOT NULL;
CREATE INDEX idx_nuono_plugin_scope_targets_user ON nuono_plugin_scope_targets (user_id) WHERE user_id IS NOT NULL;
