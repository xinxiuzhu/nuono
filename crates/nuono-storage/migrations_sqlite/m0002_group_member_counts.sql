ALTER TABLE nuono_groups
    ADD COLUMN member_count INTEGER CHECK (member_count IS NULL OR member_count >= 0);
ALTER TABLE nuono_groups
    ADD COLUMN max_member_count INTEGER CHECK (max_member_count IS NULL OR max_member_count >= 0);
