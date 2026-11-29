DO $$
BEGIN
  ASSERT (SELECT count(*) = 4 FROM voice_spark_events);
  ASSERT (SELECT sum(voice_xp) = 500 FROM member_levels);
  ASSERT (SELECT sum(seasonal_xp) = 500 FROM member_season_xp);
  ASSERT (SELECT sum(xp) = 500 FROM xp_awards WHERE source = 'voice_spark');
  ASSERT NOT EXISTS (
    SELECT FROM voice_spark_events AS event
    CROSS JOIN LATERAL (VALUES (event.starter_id, 75, 'spark_starter'),
                              (event.joiner_id, 50, 'spark_joiner')) AS role(member_id, xp, decision)
    WHERE 1 <> (SELECT count(*) FROM xp_awards AS award
                WHERE award.guild_id = event.guild_id AND award.member_id = role.member_id
                  AND award.channel_id = event.channel_id AND award.occurred_at = event.occurred_at
                  AND award.source = 'voice_spark' AND award.xp = role.xp AND award.decision = role.decision)
  );
  ASSERT NOT EXISTS (
    SELECT FROM (SELECT guild_id, member_id, sum(xp) AS xp FROM xp_awards
                 WHERE source = 'voice_spark' GROUP BY guild_id, member_id) AS award
    LEFT JOIN member_levels AS total USING (guild_id, member_id)
    WHERE total.voice_xp IS DISTINCT FROM award.xp
  );
  ASSERT NOT EXISTS (
    SELECT FROM (
      SELECT guild_id, season_id, role.member_id, sum(role.xp) AS xp
      FROM voice_spark_events
      CROSS JOIN LATERAL (VALUES (starter_id, 75), (joiner_id, 50)) AS role(member_id, xp)
      GROUP BY guild_id, season_id, role.member_id
    ) AS expected
    LEFT JOIN member_season_xp AS total USING (guild_id, season_id, member_id)
    WHERE total.seasonal_xp IS DISTINCT FROM expected.xp
  );
END;
$$;
