-- Expand the receipt allowlist. Existing rows already satisfy this superset.
ALTER TABLE internal_idempotency
    DROP CONSTRAINT internal_idempotency_action_check,
    ADD CONSTRAINT internal_idempotency_action_check CHECK (action IN (
        'role.assign', 'guild.add_member', 'announcement.post', 'event.upsert', 'event.cancel', 'event.read',
        'automations.import', 'automations.export', 'settings.get', 'settings.set',
        'moderation.ban', 'moderation.tempban', 'moderation.kick',
        'moderation.timeout', 'moderation.warn', 'moderation.purge',
        'moderation.slowmode', 'moderation.lockdown', 'moderation.unlock', 'leaderboard_opt_out'
    )) NOT VALID;
