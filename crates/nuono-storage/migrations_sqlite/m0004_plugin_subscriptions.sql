CREATE TABLE nuono_plugin_subscriptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    plugin_id TEXT NOT NULL REFERENCES nuono_plugins(plugin_id) ON DELETE RESTRICT CHECK (length(CAST(plugin_id AS BLOB)) BETWEEN 1 AND 64),
    topic TEXT NOT NULL CHECK (length(CAST(topic AS BLOB)) BETWEEN 1 AND 128),
    subject_key TEXT NOT NULL DEFAULT '' CHECK (length(CAST(subject_key AS BLOB)) <= 256),
    subject_label TEXT NOT NULL DEFAULT '' CHECK (length(CAST(subject_label AS BLOB)) <= 256),
    group_id INTEGER REFERENCES nuono_groups(id) ON DELETE RESTRICT,
    owner_user_id INTEGER REFERENCES nuono_users(id) ON DELETE RESTRICT,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('group', 'channel', 'private')),
    platform TEXT NOT NULL CHECK (length(CAST(platform AS BLOB)) BETWEEN 1 AND 64),
    namespace TEXT NOT NULL DEFAULT '' CHECK (length(CAST(namespace AS BLOB)) <= 256),
    native_parent_id TEXT NOT NULL DEFAULT '' CHECK (length(CAST(native_parent_id AS BLOB)) <= 256),
    native_target_id TEXT NOT NULL CHECK (length(CAST(native_target_id AS BLOB)) BETWEEN 1 AND 256),
    preferred_instance_id TEXT CHECK (preferred_instance_id IS NULL OR length(CAST(preferred_instance_id AS BLOB)) BETWEEN 1 AND 128),
    preferred_bot_id TEXT CHECK (preferred_bot_id IS NULL OR length(CAST(preferred_bot_id AS BLOB)) BETWEEN 1 AND 256),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    pause_reason TEXT CHECK (pause_reason IS NULL OR length(CAST(pause_reason AS BLOB)) BETWEEN 1 AND 256),
    data_json TEXT NOT NULL DEFAULT '{}' CHECK (length(CAST(data_json AS BLOB)) <= 65536 AND json_valid(data_json)),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    delivery_cursor TEXT CHECK (delivery_cursor IS NULL OR length(CAST(delivery_cursor AS BLOB)) <= 256),
    last_delivered_at_ms INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    last_error TEXT CHECK (last_error IS NULL OR length(CAST(last_error AS BLOB)) <= 1024),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    CHECK (group_id IS NOT NULL OR owner_user_id IS NOT NULL),
    CHECK ((target_kind = 'private') = (group_id IS NULL)),
    CHECK (target_kind = 'channel' OR native_parent_id = ''),
    CHECK (enabled = 0 OR pause_reason IS NULL),
    CHECK (instr(plugin_id, char(0)) = 0 AND instr(topic, char(0)) = 0 AND instr(subject_key, char(0)) = 0 AND instr(subject_label, char(0)) = 0 AND instr(target_kind, char(0)) = 0 AND instr(platform, char(0)) = 0 AND instr(namespace, char(0)) = 0 AND instr(native_parent_id, char(0)) = 0 AND instr(native_target_id, char(0)) = 0 AND instr(data_json, char(0)) = 0),
    CHECK (preferred_instance_id IS NULL OR instr(preferred_instance_id, char(0)) = 0),
    CHECK (preferred_bot_id IS NULL OR instr(preferred_bot_id, char(0)) = 0),
    CHECK (pause_reason IS NULL OR instr(pause_reason, char(0)) = 0),
    CHECK (delivery_cursor IS NULL OR instr(delivery_cursor, char(0)) = 0),
    CHECK (last_error IS NULL OR instr(last_error, char(0)) = 0)
) STRICT;

CREATE UNIQUE INDEX idx_nuono_plugin_subscriptions_group_unique ON nuono_plugin_subscriptions (plugin_id, topic, subject_key, group_id) WHERE owner_user_id IS NULL;
CREATE UNIQUE INDEX idx_nuono_plugin_subscriptions_user_unique ON nuono_plugin_subscriptions (plugin_id, topic, subject_key, owner_user_id, target_kind, platform, namespace, native_parent_id, native_target_id) WHERE owner_user_id IS NOT NULL;
CREATE INDEX idx_nuono_plugin_subscriptions_plugin_topic ON nuono_plugin_subscriptions (plugin_id, topic, enabled, id);
CREATE INDEX idx_nuono_plugin_subscriptions_group ON nuono_plugin_subscriptions (group_id, plugin_id, id) WHERE group_id IS NOT NULL;
CREATE INDEX idx_nuono_plugin_subscriptions_owner ON nuono_plugin_subscriptions (owner_user_id, plugin_id, id) WHERE owner_user_id IS NOT NULL;

DROP TABLE nuono_feed_subscriptions;
