-- rollback-compatible: Existing checkpoint writes have no request and pass through.
-- Runtime invokes this only through existing checkpoint DML. All nested writes
-- run with the invoker's privileges and the same transaction and table locks.
CREATE FUNCTION gateway_apply_funnel() RETURNS trigger
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog, pg_temp AS $gateway$
DECLARE
    request text := nullif(current_setting('two_bot.gateway_funnel_request', true), '');
    payload jsonb;
    previous_session text;
    previous_sequence bigint;
    suppressed_members text[];
    disabled_families text[];
    event_ids bigint[];
    event_id bigint;
    journal_id bigint;
    appended_count bigint;
    failures jsonb := '[]'::jsonb;
BEGIN
    IF request IS NULL THEN
        RETURN NEW;
    END IF;
    PERFORM set_config('two_bot.gateway_funnel_request', '', true);
    PERFORM set_config('search_path', format('pg_catalog, %I, pg_temp', TG_TABLE_SCHEMA), true);
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'gateway funnel writes require read committed' USING ERRCODE = '0A000';
    END IF;

    -- The caller already holds the opt-out table locks. Acquire the shard
    -- lock before starting the reads below, each with a fresh snapshot in
    -- this VOLATILE function under the runtime's READ COMMITTED isolation.
    PERFORM pg_advisory_xact_lock(hashtextextended('gateway:' || NEW.guild_id || ':' || NEW.shard_id, 0));
    SELECT saved.session_id, saved.seq INTO previous_session, previous_sequence
    FROM gateway_sessions AS saved WHERE saved.guild_id = NEW.guild_id AND saved.shard_id = NEW.shard_id;
    IF previous_session IS DISTINCT FROM NEW.session_id THEN
        previous_sequence := NULL;
    ELSIF previous_sequence >= NEW.seq THEN
        RETURN NULL;
    END IF;

    payload := request::jsonb;
    IF EXISTS (
        SELECT FROM jsonb_array_elements(payload->'events') AS effect
        WHERE (effect->>'sequence')::bigint > coalesce(previous_sequence, -1)
          AND effect->>'guild_id' IS DISTINCT FROM NEW.guild_id
        UNION ALL
        SELECT FROM jsonb_array_elements(payload->'touches') AS effect
        WHERE (effect->>'sequence')::bigint > coalesce(previous_sequence, -1)
          AND effect->>'guild_id' IS DISTINCT FROM NEW.guild_id
    ) THEN
        RAISE EXCEPTION 'gateway funnel effect belongs to another guild' USING ERRCODE = '22023';
    END IF;
    SELECT ARRAY(SELECT member_id FROM privacy_opt_outs WHERE guild_id = NEW.guild_id)
        INTO suppressed_members;
    SELECT ARRAY(
        SELECT family FROM guild_analytics_settings AS settings
        CROSS JOIN LATERAL (VALUES
            ('presence_enabled', settings.presence_enabled),
            ('activity_enabled', settings.activity_enabled),
            ('voice_enabled', settings.voice_enabled)
        ) AS toggles(family, enabled)
        WHERE settings.guild_id = NEW.guild_id AND NOT enabled
    ) INTO disabled_families;

    WITH event_input AS MATERIALIZED (
        SELECT event->>'idempotency_key' AS key, event->>'member_id' AS member_id,
               event->>'kind' AS kind, (event->>'occurred_at')::timestamptz AS at,
               event->>'source' AS source,
               CASE WHEN event->>'inviter_id' = ANY(suppressed_members)
                    THEN event->>'scrubbed_metadata' ELSE event->>'metadata' END AS metadata, ord
        FROM jsonb_array_elements(payload->'events') WITH ORDINALITY AS input(event, ord)
        WHERE (event->>'sequence')::bigint > coalesce(previous_sequence, -1)
          AND NOT coalesce(event->>'member_id' = ANY(suppressed_members), false)
          AND NOT coalesce(event->>'family' = ANY(disabled_families), false)
    ), inserted AS (
        INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
        SELECT kind, member_id, NEW.guild_id, at, source, metadata, key
        FROM event_input
        ORDER BY ord
        ON CONFLICT (idempotency_key) DO NOTHING
        RETURNING id, idempotency_key, member_id, event_type, occurred_at, source
    ), first_occurrence AS (
        SELECT key, min(ord) AS ord FROM event_input GROUP BY key
    ), effects AS (
        -- Among candidates with the same key, ordered INSERT gives the first
        -- input row the first chance to insert. Conflicts with existing rows
        -- are absent from RETURNING and cannot contribute any projection.
        SELECT inserted.member_id, inserted.event_type AS kind, inserted.occurred_at AS at,
               inserted.source, first_occurrence.ord
        FROM inserted
        JOIN first_occurrence ON first_occurrence.key = inserted.idempotency_key
        WHERE inserted.member_id IS NOT NULL
        UNION ALL
        SELECT touch->>'member_id', 'activity_touch', (touch->>'occurred_at')::timestamptz, NULL, NULL
        FROM jsonb_array_elements(payload->'touches') AS touch
        WHERE (touch->>'sequence')::bigint > coalesce(previous_sequence, -1)
          AND NOT coalesce(touch->>'member_id' = ANY(suppressed_members), false)
          AND NOT coalesce(touch->>'family' = ANY(disabled_families), false)
    ), projection AS (
        -- Join and leave overwrite state in effect order, milestones keep
        -- their first value, and recency only moves forward.
        SELECT member_id,
            (array_agg(at ORDER BY ord DESC) FILTER (WHERE kind = 'member_join'))[1] AS joined_at,
            (array_agg(source ORDER BY ord DESC) FILTER (WHERE kind = 'member_join'))[1] AS join_source,
            (array_agg(at ORDER BY ord) FILTER (WHERE kind = 'gate_cleared'))[1] AS gate_cleared_at,
            (array_agg(at ORDER BY ord) FILTER (WHERE kind = 'first_message'))[1] AS first_message_at,
            (array_agg(at ORDER BY ord) FILTER (WHERE kind = 'third_message'))[1] AS third_message_at,
            (array_agg(at ORDER BY ord) FILTER (WHERE kind = 'first_voice_session'))[1] AS first_voice_at,
            (array_agg(CASE WHEN kind = 'member_leave' THEN at END ORDER BY ord DESC)
                FILTER (WHERE kind IN ('member_join', 'member_leave')))[1] AS left_at,
            (array_agg(CASE WHEN kind = 'member_inactive' THEN at END ORDER BY ord DESC)
                FILTER (WHERE kind IN ('member_join', 'member_inactive')))[1] AS inactive_flagged_at,
            max(at) FILTER (WHERE kind IN (
                'first_message', 'second_message', 'third_message', 'first_voice_session', 'activity_touch'
            )) AS last_active_at
        FROM effects
        GROUP BY member_id
    ), projected AS (
        INSERT INTO members (
            guild_id, member_id, joined_at, join_source, gate_cleared_at, first_message_at,
            third_message_at, first_voice_at, left_at, inactive_flagged_at, last_active_at
        )
        SELECT NEW.guild_id, member_id, joined_at, join_source, gate_cleared_at, first_message_at,
               third_message_at, first_voice_at, left_at, inactive_flagged_at, last_active_at
        FROM projection
        ORDER BY member_id
        ON CONFLICT (guild_id, member_id) DO UPDATE SET
            joined_at = COALESCE(EXCLUDED.joined_at, members.joined_at),
            join_source = COALESCE(EXCLUDED.join_source, members.join_source),
            gate_cleared_at = COALESCE(members.gate_cleared_at, EXCLUDED.gate_cleared_at),
            first_message_at = COALESCE(members.first_message_at, EXCLUDED.first_message_at),
            third_message_at = COALESCE(members.third_message_at, EXCLUDED.third_message_at),
            first_voice_at = COALESCE(members.first_voice_at, EXCLUDED.first_voice_at),
            left_at = CASE WHEN EXCLUDED.joined_at IS NOT NULL THEN EXCLUDED.left_at
                           ELSE COALESCE(EXCLUDED.left_at, members.left_at) END,
            inactive_flagged_at = CASE WHEN EXCLUDED.joined_at IS NOT NULL THEN EXCLUDED.inactive_flagged_at
                                       ELSE COALESCE(EXCLUDED.inactive_flagged_at, members.inactive_flagged_at) END,
            last_active_at = GREATEST(members.last_active_at, EXCLUDED.last_active_at)
        WHERE EXCLUDED.joined_at IS NOT NULL
           OR EXCLUDED.left_at IS NOT NULL
           OR EXCLUDED.inactive_flagged_at IS NOT NULL
           OR members.gate_cleared_at IS NULL AND EXCLUDED.gate_cleared_at IS NOT NULL
           OR members.first_message_at IS NULL AND EXCLUDED.first_message_at IS NOT NULL
           OR members.third_message_at IS NULL AND EXCLUDED.third_message_at IS NOT NULL
           OR members.first_voice_at IS NULL AND EXCLUDED.first_voice_at IS NOT NULL
           OR EXCLUDED.last_active_at IS NOT NULL AND
              (members.last_active_at IS NULL OR members.last_active_at < EXCLUDED.last_active_at)
    )
    SELECT coalesce(array_agg(id ORDER BY id), '{}'::bigint[]) INTO event_ids FROM inserted;

    -- Keep journal failure isolated just as in the original savepoint path.
    -- If a bulk append fails, retry each ID so healthy evidence still commits.
    IF cardinality(event_ids) > 0 THEN
        BEGIN
            WITH appended AS (
                INSERT INTO rollback_journal (table_name, row_identity, op, pre_image)
                SELECT 'events', row_id::text, 'insert', NULL
                FROM unnest(event_ids) WITH ORDINALITY AS input(row_id, ordinal)
                ORDER BY ordinal
                RETURNING id
            ), advanced AS (
                INSERT INTO rollback_watermarks (table_name, last_journal_id, updated_at)
                SELECT 'events', max(id), date_trunc('milliseconds', now()) FROM appended
                HAVING count(*) > 0
                ON CONFLICT (table_name) DO UPDATE SET
                    last_journal_id = greatest(rollback_watermarks.last_journal_id, EXCLUDED.last_journal_id),
                    updated_at = EXCLUDED.updated_at
            )
            SELECT count(*) INTO appended_count FROM appended;
            IF appended_count <> cardinality(event_ids) THEN
                RAISE EXCEPTION 'rollback journal append count did not match';
            END IF;
        EXCEPTION WHEN OTHERS OR query_canceled OR assert_failure THEN
            FOREACH event_id IN ARRAY event_ids LOOP
                BEGIN
                    INSERT INTO rollback_journal (table_name, row_identity, op, pre_image)
                    VALUES ('events', event_id::text, 'insert', NULL)
                    RETURNING id INTO STRICT journal_id;
                    INSERT INTO rollback_watermarks (table_name, last_journal_id, updated_at)
                    VALUES ('events', journal_id, date_trunc('milliseconds', now()))
                    ON CONFLICT (table_name) DO UPDATE SET
                        last_journal_id = greatest(rollback_watermarks.last_journal_id, EXCLUDED.last_journal_id),
                        updated_at = EXCLUDED.updated_at;
                EXCEPTION WHEN OTHERS OR query_canceled OR assert_failure THEN
                    failures := failures || jsonb_build_array(jsonb_build_array(event_id, SQLSTATE));
                END;
            END LOOP;
        END;
    END IF;
    PERFORM set_config(
        'two_bot.gateway_funnel_reply',
        jsonb_build_object('previous_sequence', previous_sequence, 'failures', failures)::text,
        true
    );
    RETURN NEW;
END;
$gateway$;

REVOKE ALL ON FUNCTION gateway_apply_funnel() FROM PUBLIC;

CREATE TRIGGER gateway_apply_funnel
BEFORE INSERT ON gateway_sessions FOR EACH ROW EXECUTE FUNCTION gateway_apply_funnel();
