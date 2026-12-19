ALTER TABLE nuono_groups
    ADD COLUMN member_count BIGINT CHECK (member_count IS NULL OR member_count >= 0),
    ADD COLUMN max_member_count BIGINT CHECK (max_member_count IS NULL OR max_member_count >= 0);
