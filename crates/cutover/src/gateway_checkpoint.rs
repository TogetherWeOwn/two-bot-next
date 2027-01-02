use serde::Deserialize;
use serde_json::Value;
use sqlx::PgConnection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trust {
    Whole,
    Gap,
    Replay(u64),
}

impl Trust {
    pub(super) fn on_mismatch(self) -> MismatchTrust {
        match self {
            Self::Whole | Self::Gap => MismatchTrust::Gap,
            Self::Replay(start) => MismatchTrust::Replay(start),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MismatchTrust {
    Gap,
    Replay(u64),
}

impl From<MismatchTrust> for Trust {
    fn from(trust: MismatchTrust) -> Self {
        match trust {
            MismatchTrust::Gap => Self::Gap,
            MismatchTrust::Replay(start) => Self::Replay(start),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CheckedTrust(Trust);

impl CheckedTrust {
    fn from_stored(image: &RowImage, otherwise: MismatchTrust) -> Self {
        let start = image
            .mark
            .as_deref()
            .and_then(|stored| stored.rsplit_once(" replay ")?.1.parse().ok());
        let trust = [Trust::Whole, Trust::Gap]
            .into_iter()
            .chain(start.map(Trust::Replay))
            .find(|trust| {
                image.mark.as_deref()
                    == Some(format_mark(&image.session_id, image.sequence, *trust).as_str())
            })
            .unwrap_or_else(|| Trust::from(otherwise));
        Self(trust)
    }

    fn for_new_row() -> Self {
        Self(Trust::Gap)
    }

    fn for_session(self, stored_session_id: &str, target_session_id: &str) -> Self {
        if stored_session_id == target_session_id {
            self
        } else {
            Self(Trust::Gap)
        }
    }

    fn after_clearing_proofs(self, _cleared: &ClearedProofs) -> Self {
        match self.0 {
            Trust::Gap => Self(Trust::Whole),
            other => Self(other),
        }
    }

    fn downgrade_to_gap(self) -> Option<Self> {
        matches!(self.0, Trust::Whole).then_some(Self(Trust::Gap))
    }

    fn raw(self) -> Trust {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RowImage {
    session_id: String,
    sequence: i64,
    mark: Option<String>,
}

impl RowImage {
    pub(super) fn from_db(session_id: String, sequence: i64, mark: Option<String>) -> Self {
        Self {
            session_id,
            sequence,
            mark,
        }
    }

    pub(super) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(super) fn sequence(&self) -> i64 {
        self.sequence
    }

    pub(super) fn mark(&self) -> Option<&str> {
        self.mark.as_deref()
    }
}

pub(super) struct ClearedProofs(());

pub(super) async fn clear_stay_proofs(
    tx: &mut PgConnection,
    guild_id: &str,
) -> Result<ClearedProofs, sqlx::Error> {
    sqlx::query("UPDATE members SET stay_proven = NULL WHERE guild_id = $1 AND stay_proven")
        .bind(guild_id)
        .execute(tx)
        .await?;
    Ok(ClearedProofs(()))
}

fn format_mark(session_id: &str, sequence: i64, trust: Trust) -> String {
    match trust {
        Trust::Whole => format!("{session_id}:{sequence}"),
        Trust::Gap => format!("{session_id}:{sequence} gap"),
        Trust::Replay(start) => format!("{session_id}:{sequence} replay {start}"),
    }
}

#[derive(Clone, Debug)]
pub(super) struct Held {
    place: i32,
    own: bool,
    image: RowImage,
    trust: CheckedTrust,
}

impl Held {
    pub(super) fn read(place: i32, own: bool, image: RowImage, otherwise: MismatchTrust) -> Self {
        let trust = CheckedTrust::from_stored(&image, otherwise);
        Self {
            place,
            own,
            image,
            trust,
        }
    }

    pub(super) fn place(&self) -> i32 {
        self.place
    }

    pub(super) fn own(&self) -> bool {
        self.own
    }

    pub(super) fn session_id(&self) -> &str {
        &self.image.session_id
    }

    pub(super) fn sequence(&self) -> i64 {
        self.image.sequence
    }

    pub(super) fn mark(&self) -> Option<&str> {
        self.image.mark.as_deref()
    }

    pub(super) fn image(&self) -> &RowImage {
        &self.image
    }

    pub(super) fn trust(&self) -> Trust {
        self.trust.raw()
    }

    pub(super) fn replays(&self) -> bool {
        matches!(self.trust.raw(), Trust::Replay(_))
    }

    pub(super) fn same_mark(&self, stored: Option<&str>) -> bool {
        self.image.mark.as_deref() == stored
    }

    pub(super) fn same_slot(&self, found: &RowImage) -> bool {
        found.session_id() == self.session_id() && self.same_mark(found.mark())
    }
}

#[derive(Debug, Default)]
pub(super) enum Row {
    #[default]
    Unread,
    Held(Held),
    Next(Option<Held>),
}

impl Row {
    pub(super) fn held(&self) -> Option<&Held> {
        match self {
            Self::Held(held) => Some(held),
            Self::Unread | Self::Next(_) => None,
        }
    }

    pub(super) fn begins(&self, session_id: &str, shard_id: i32) -> bool {
        match self {
            Self::Unread => false,
            Self::Held(held) => {
                held.session_id() != session_id && !(held.own && held.place == shard_id)
            }
            Self::Next(_) => true,
        }
    }
}

pub(super) struct ComparedSlot {
    place: i32,
    prior: Option<RowImage>,
    trust: CheckedTrust,
}

impl ComparedSlot {
    pub(super) fn empty(place: i32) -> Self {
        Self {
            place,
            prior: None,
            trust: CheckedTrust::for_new_row(),
        }
    }

    pub(super) fn from_locked(
        place: i32,
        prior: RowImage,
        target_session_id: &str,
        otherwise: MismatchTrust,
    ) -> Self {
        let trust = CheckedTrust::from_stored(&prior, otherwise)
            .for_session(&prior.session_id, target_session_id);
        Self {
            place,
            prior: Some(prior),
            trust,
        }
    }

    pub(super) fn trust(&self) -> Trust {
        self.trust.raw()
    }

    pub(super) fn prior_sequence_for(&self, session_id: &str) -> Option<i64> {
        self.prior
            .as_ref()
            .filter(|prior| prior.session_id == session_id)
            .map(|prior| prior.sequence)
    }
}

#[derive(Deserialize)]
pub(super) struct CheckpointReply {
    previous_sequence: Option<u64>,
    failures: Vec<(i64, String)>,
    created: bool,
}

impl CheckpointReply {
    pub(super) fn previous_sequence(&self) -> Option<u64> {
        self.previous_sequence
    }

    pub(super) fn warn_of_failures(&self) {
        for (row_identity, error_code) in &self.failures {
            tracing::warn!(
                target: "two_bot_cutover::gateway_session",
                table = "events",
                row_identity,
                error_code,
                "rollback_journal record failed; primary gateway batch write kept",
            );
        }
    }
}

pub(super) enum BootMark {
    Unchanged(Held),
    Update(CheckedSave),
}

pub(super) enum SaveMode<'a> {
    FullCommit {
        resume_url: &'a str,
        updated_at_ms: i64,
    },
    FunnelGroup {
        resume_url: &'a str,
        updated_at_ms: i64,
        request: Value,
    },
    Advance {
        resume_url: &'a str,
        updated_at_ms: i64,
    },
    MarkOnly,
}

pub(super) enum SaveOutcome {
    Written(Held),
    WrittenGroup(Held, CheckpointReply),
    CreatedUnexpectedly,
    NotMatched,
}

pub(super) struct CheckedSave {
    place: i32,
    own: bool,
    target: RowImage,
    trust: CheckedTrust,
    expected: Option<RowImage>,
}

impl CheckedSave {
    pub(super) fn from_held(held: &Held, session_id: &str, sequence: i64) -> Self {
        let trust = held.trust.for_session(&held.image.session_id, session_id);
        Self {
            place: held.place,
            own: true,
            target: RowImage {
                session_id: session_id.to_owned(),
                sequence,
                mark: Some(format_mark(session_id, sequence, trust.raw())),
            },
            trust,
            expected: Some(held.image.clone()),
        }
    }

    pub(super) fn for_new_row(place: i32, session_id: &str, sequence: i64) -> Self {
        let trust = CheckedTrust::for_new_row();
        Self {
            place,
            own: true,
            target: RowImage {
                session_id: session_id.to_owned(),
                sequence,
                mark: Some(format_mark(session_id, sequence, trust.raw())),
            },
            trust,
            expected: None,
        }
    }

    pub(super) fn from_slot(
        slot: &ComparedSlot,
        cleared: Option<&ClearedProofs>,
        session_id: &str,
        sequence: i64,
    ) -> Self {
        let trust = match cleared {
            Some(cleared) => slot.trust.after_clearing_proofs(cleared),
            None => slot.trust,
        };
        Self {
            place: slot.place,
            own: true,
            target: RowImage {
                session_id: session_id.to_owned(),
                sequence,
                mark: Some(format_mark(session_id, sequence, trust.raw())),
            },
            trust,
            expected: slot.prior.clone(),
        }
    }

    pub(super) fn for_unverify(place: i32, own: bool, found: RowImage) -> Option<Self> {
        let gap = CheckedTrust::from_stored(&found, MismatchTrust::Replay(0)).downgrade_to_gap()?;
        let mark = format_mark(&found.session_id, found.sequence, gap.raw());
        Some(Self {
            place,
            own,
            target: RowImage {
                session_id: found.session_id.clone(),
                sequence: found.sequence,
                mark: Some(mark),
            },
            trust: gap,
            expected: Some(found),
        })
    }

    pub(super) fn for_boot(place: i32, found: RowImage, this_start: u64) -> BootMark {
        let compared = CheckedTrust::from_stored(&found, MismatchTrust::Replay(this_start));
        let trust = match compared.raw() {
            Trust::Replay(_) => CheckedTrust(Trust::Replay(this_start)),
            _ => compared,
        };
        let mark = format_mark(&found.session_id, found.sequence, trust.raw());
        if found.mark.as_deref() == Some(mark.as_str()) {
            return BootMark::Unchanged(Held {
                place,
                own: false,
                image: found,
                trust,
            });
        }
        BootMark::Update(Self {
            place,
            own: false,
            target: RowImage {
                session_id: found.session_id.clone(),
                sequence: found.sequence,
                mark: Some(mark),
            },
            trust,
            expected: Some(found),
        })
    }

    fn expected_params(&self) -> (bool, Option<&str>, Option<i64>, Option<&str>) {
        match &self.expected {
            Some(expected) => (
                true,
                Some(expected.session_id.as_str()),
                Some(expected.sequence),
                expected.mark.as_deref(),
            ),
            None => (false, None, None, None),
        }
    }

    fn into_held(self) -> Held {
        Held {
            place: self.place,
            own: self.own,
            image: self.target,
            trust: self.trust,
        }
    }

    pub(super) async fn apply(
        self,
        tx: &mut PgConnection,
        guild_id: &str,
        mode: SaveMode<'_>,
    ) -> Result<SaveOutcome, sqlx::Error> {
        match mode {
            SaveMode::FullCommit {
                resume_url,
                updated_at_ms,
            } => {
                let (has_expected, exp_session, exp_seq, exp_mark) = self.expected_params();
                let created: Option<bool> = sqlx::query_scalar(
                    "INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at, verified_checkpoint)
                     VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000), $7)
                     ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                        session_id = EXCLUDED.session_id,
                        seq = EXCLUDED.seq,
                        resume_url = EXCLUDED.resume_url,
                        verified_checkpoint = EXCLUDED.verified_checkpoint,
                        updated_at = CASE WHEN gateway_sessions.session_id = EXCLUDED.session_id
                                          THEN GREATEST(gateway_sessions.updated_at, EXCLUDED.updated_at)
                                          ELSE EXCLUDED.updated_at END
                     WHERE $8
                       AND gateway_sessions.session_id = $9
                       AND gateway_sessions.seq = $10
                       AND gateway_sessions.verified_checkpoint IS NOT DISTINCT FROM $11
                     RETURNING gateway_sessions.xmax = 0",
                )
                .bind(guild_id)
                .bind(self.place)
                .bind(&self.target.session_id)
                .bind(self.target.sequence)
                .bind(resume_url)
                .bind(updated_at_ms)
                .bind(&self.target.mark)
                .bind(has_expected)
                .bind(exp_session)
                .bind(exp_seq)
                .bind(exp_mark)
                .fetch_optional(tx)
                .await?;
                match created {
                    Some(created) if !has_expected || !created => {
                        Ok(SaveOutcome::Written(self.into_held()))
                    }
                    Some(_) => Ok(SaveOutcome::CreatedUnexpectedly),
                    None => Ok(SaveOutcome::NotMatched),
                }
            }
            SaveMode::FunnelGroup {
                resume_url,
                updated_at_ms,
                request,
            } => {
                let (has_expected, exp_session, exp_seq, exp_mark) = self.expected_params();
                let reply = sqlx::query_scalar::<_, sqlx::types::Json<CheckpointReply>>(
                    "WITH gateway_funnel_input AS MATERIALIZED (
                        SELECT set_config('two_bot.gateway_funnel_request', $7::jsonb::text, true),
                               set_config('two_bot.gateway_funnel_lock_mode', 'inline', true)
                     ), saved AS (
                         INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at, verified_checkpoint)
                         SELECT $1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000), $8 FROM gateway_funnel_input
                         ON CONFLICT (guild_id, shard_id) DO UPDATE SET
                            session_id = EXCLUDED.session_id,
                            seq = EXCLUDED.seq,
                            resume_url = EXCLUDED.resume_url,
                            verified_checkpoint = EXCLUDED.verified_checkpoint,
                            updated_at = CASE WHEN gateway_sessions.session_id = EXCLUDED.session_id
                                              THEN GREATEST(gateway_sessions.updated_at, EXCLUDED.updated_at)
                                              ELSE EXCLUDED.updated_at END
                         WHERE $9
                           AND gateway_sessions.session_id = $10
                           AND gateway_sessions.seq = $11
                           AND gateway_sessions.verified_checkpoint IS NOT DISTINCT FROM $12
                         RETURNING coalesce(
                            CASE WHEN current_setting('two_bot.gateway_funnel_lock_mode', true) = 'locked'
                                 THEN nullif(current_setting('two_bot.gateway_funnel_reply', true), '') END,
                            'missing gateway funnel lock or receipt'
                         )::jsonb || jsonb_build_object('created', gateway_sessions.xmax = 0) AS reply
                     )
                     INSERT INTO gateway_starts (singleton, started_at)
                     SELECT TRUE, clock_timestamp() FROM saved
                     ON CONFLICT (singleton) DO UPDATE
                     SET started_at = GREATEST(gateway_starts.started_at, EXCLUDED.started_at)
                     RETURNING (SELECT reply FROM saved)",
                )
                .bind(guild_id)
                .bind(self.place)
                .bind(&self.target.session_id)
                .bind(self.target.sequence)
                .bind(resume_url)
                .bind(updated_at_ms)
                .bind(sqlx::types::Json(request))
                .bind(&self.target.mark)
                .bind(has_expected)
                .bind(exp_session)
                .bind(exp_seq)
                .bind(exp_mark)
                .fetch_optional(tx)
                .await?;
                match reply {
                    Some(sqlx::types::Json(reply)) if !has_expected || !reply.created => {
                        Ok(SaveOutcome::WrittenGroup(self.into_held(), reply))
                    }
                    Some(_) => Ok(SaveOutcome::CreatedUnexpectedly),
                    None => Ok(SaveOutcome::NotMatched),
                }
            }
            SaveMode::Advance {
                resume_url,
                updated_at_ms,
            } => {
                let Some(expected) = &self.expected else {
                    return Ok(SaveOutcome::NotMatched);
                };
                if expected.session_id != self.target.session_id
                    || self.target.sequence <= expected.sequence
                {
                    return Ok(SaveOutcome::NotMatched);
                }
                let advanced = sqlx::query(
                    "WITH saved AS (
                         UPDATE gateway_sessions
                         SET seq = $4,
                             updated_at = GREATEST(updated_at, to_timestamp($5::double precision / 1000)),
                             verified_checkpoint = $6,
                             resume_url = CASE WHEN $9 <> '' THEN $9 ELSE resume_url END
                         WHERE guild_id = $1 AND shard_id = $2
                           AND session_id = $3 AND seq = $7 AND seq < $4
                           AND verified_checkpoint IS NOT DISTINCT FROM $8
                         RETURNING 1
                     )
                     INSERT INTO gateway_starts (singleton, started_at)
                     SELECT TRUE, clock_timestamp() FROM saved
                     ON CONFLICT (singleton) DO UPDATE
                     SET started_at = GREATEST(gateway_starts.started_at, EXCLUDED.started_at)",
                )
                .bind(guild_id)
                .bind(self.place)
                .bind(&self.target.session_id)
                .bind(self.target.sequence)
                .bind(updated_at_ms)
                .bind(&self.target.mark)
                .bind(expected.sequence)
                .bind(&expected.mark)
                .bind(resume_url)
                .execute(tx)
                .await?
                .rows_affected();
                if advanced == 1 {
                    Ok(SaveOutcome::Written(self.into_held()))
                } else {
                    Ok(SaveOutcome::NotMatched)
                }
            }
            SaveMode::MarkOnly => {
                let Some(expected) = &self.expected else {
                    return Ok(SaveOutcome::NotMatched);
                };
                if expected.session_id != self.target.session_id
                    || expected.sequence != self.target.sequence
                {
                    return Ok(SaveOutcome::NotMatched);
                }
                let updated = sqlx::query(
                    "UPDATE gateway_sessions
                     SET verified_checkpoint = $6
                     WHERE guild_id = $1 AND shard_id = $2
                       AND session_id = $3 AND seq = $4
                       AND verified_checkpoint IS NOT DISTINCT FROM $5
                       AND verified_checkpoint IS DISTINCT FROM $6",
                )
                .bind(guild_id)
                .bind(self.place)
                .bind(&expected.session_id)
                .bind(expected.sequence)
                .bind(&expected.mark)
                .bind(&self.target.mark)
                .execute(tx)
                .await?
                .rows_affected();
                if updated == 1 {
                    Ok(SaveOutcome::Written(self.into_held()))
                } else {
                    Ok(SaveOutcome::NotMatched)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(session: &str, seq: i64, mark: Option<&str>) -> RowImage {
        RowImage::from_db(session.to_owned(), seq, mark.map(str::to_owned))
    }

    fn trust(image: &RowImage, otherwise: MismatchTrust) -> Trust {
        CheckedTrust::from_stored(image, otherwise).raw()
    }

    #[test]
    fn stored_position_comparison_rejects_mismatched_seq_and_session() {
        let whole = row("s1", 5, Some("s1:5"));
        assert_eq!(trust(&whole, MismatchTrust::Gap), Trust::Whole);

        let moved = row("s1", 6, Some("s1:5"));
        assert_eq!(trust(&moved, MismatchTrust::Gap), Trust::Gap);
        assert_eq!(trust(&moved, MismatchTrust::Replay(9)), Trust::Replay(9));

        let moved_session = row("s2", 5, Some("s1:5"));
        assert_eq!(trust(&moved_session, MismatchTrust::Gap), Trust::Gap);

        let cleared = row("s1", 5, None);
        assert_eq!(trust(&cleared, MismatchTrust::Replay(7)), Trust::Replay(7));
    }

    #[test]
    fn mismatch_during_limited_replay_keeps_replay_trust() {
        let prior = row("s1", 2, Some("s1:1 replay 42"));
        let slot = ComparedSlot::from_locked(0, prior, "s1", Trust::Replay(42).on_mismatch());
        assert_eq!(slot.trust(), Trust::Replay(42));

        let cleared = ClearedProofs(());
        let save = CheckedSave::from_slot(&slot, Some(&cleared), "s1", 3);
        assert_eq!(save.trust.raw(), Trust::Replay(42));
        assert_eq!(save.target.mark(), Some("s1:3 replay 42"));
    }

    #[test]
    fn new_row_starts_at_gap_and_promotes_only_after_clearing_proofs() {
        let fresh = CheckedSave::for_new_row(0, "s1", 1);
        assert_eq!(fresh.trust.raw(), Trust::Gap);
        assert_eq!(fresh.target.mark(), Some("s1:1 gap"));
        assert_eq!(fresh.expected, None);

        let slot = ComparedSlot::empty(0);
        let without_clear = CheckedSave::from_slot(&slot, None, "s1", 1);
        assert_eq!(without_clear.trust.raw(), Trust::Gap);

        let cleared = ClearedProofs(());
        let with_clear = CheckedSave::from_slot(&slot, Some(&cleared), "s1", 1);
        assert_eq!(with_clear.trust.raw(), Trust::Whole);
        assert_eq!(with_clear.target.mark(), Some("s1:1"));
    }

    #[test]
    fn unverify_only_downgrades_matching_whole_rows() {
        let matching = row("s1", 5, Some("s1:5"));
        let save = CheckedSave::for_unverify(0, true, matching).unwrap();
        assert_eq!(save.target.mark(), Some("s1:5 gap"));

        for bad in [
            row("s1", 6, Some("s1:5")),
            row("s1", 5, Some("s1:5 gap")),
            row("s1", 5, Some("s1:5 replay 1")),
            row("s1", 5, None),
        ] {
            assert!(CheckedSave::for_unverify(0, true, bad).is_none());
        }
    }

    #[test]
    fn boot_mark_keeps_matching_whole_and_gap_and_replays_mismatches() {
        let whole_row = row("s1", 5, Some("s1:5"));
        let BootMark::Unchanged(whole) = CheckedSave::for_boot(0, whole_row, 99) else {
            panic!("matching whole mark should not update");
        };
        assert_eq!(whole.trust(), Trust::Whole);

        let gap_row = row("s1", 5, Some("s1:5 gap"));
        let BootMark::Unchanged(gap) = CheckedSave::for_boot(0, gap_row, 99) else {
            panic!("matching gap mark should not update");
        };
        assert_eq!(gap.trust(), Trust::Gap);

        for bad in [row("s1", 6, Some("s1:5")), row("s1", 5, None)] {
            let expected_seq = bad.sequence();
            let BootMark::Update(save) = CheckedSave::for_boot(0, bad, 99) else {
                panic!("mismatched or cleared mark must enter replay");
            };
            assert_eq!(save.trust.raw(), Trust::Replay(99));
            assert_eq!(
                save.target.mark(),
                Some(format!("s1:{expected_seq} replay 99").as_str())
            );
        }
    }

    #[test]
    fn from_held_carries_exact_expected_row_image() {
        let held = Held::read(0, true, row("s1", 5, Some("s1:5")), MismatchTrust::Gap);
        let save = CheckedSave::from_held(&held, "s1", 6);
        assert_eq!(save.trust.raw(), Trust::Whole);
        assert_eq!(save.target.mark(), Some("s1:6"));
        assert_eq!(save.expected, Some(row("s1", 5, Some("s1:5"))));

        let new_session = CheckedSave::from_held(&held, "s2", 1);
        assert_eq!(new_session.trust.raw(), Trust::Gap);
        assert_eq!(new_session.target.mark(), Some("s2:1 gap"));
        assert_eq!(new_session.expected, Some(row("s1", 5, Some("s1:5"))));
    }

    fn writes_checkpoint_position_or_mark(source: &str) -> bool {
        let source = source.split_whitespace().collect::<Vec<_>>().join(" ");
        if source.contains("INSERT INTO gateway_sessions") {
            return true;
        }
        source.split("UPDATE gateway_sessions").skip(1).any(|tail| {
            let set_clause = tail
                .split("WHERE")
                .next()
                .unwrap_or(tail)
                .replace(" =", "=");
            set_clause.contains("seq=") || set_clause.contains("verified_checkpoint=")
        })
    }

    #[test]
    fn only_gateway_checkpoint_writes_seq_or_verified_checkpoint() {
        assert!(writes_checkpoint_position_or_mark(
            "INSERT INTO gateway_sessions (guild_id) VALUES ($1)"
        ));
        assert!(writes_checkpoint_position_or_mark(
            "UPDATE gateway_sessions SET seq = $4, verified_checkpoint = $6 WHERE guild_id = $1"
        ));
        assert!(writes_checkpoint_position_or_mark(
            "UPDATE gateway_sessions SET verified_checkpoint = $3 WHERE guild_id = $1"
        ));
        assert!(writes_checkpoint_position_or_mark(
            "UPDATE\n gateway_sessions SET seq=2 WHERE shard_id = 0"
        ));
        assert!(!writes_checkpoint_position_or_mark(
            "UPDATE gateway_sessions SET updated_at = now() WHERE verified_checkpoint = $6"
        ));

        for (file, source) in [
            ("gateway_session.rs", include_str!("gateway_session.rs")),
            (
                "gateway_funnel_commit.rs",
                include_str!("gateway_funnel_commit.rs"),
            ),
        ] {
            assert!(
                !writes_checkpoint_position_or_mark(source),
                "{file}: write gateway_sessions.seq and verified_checkpoint only through gateway_checkpoint::CheckedSave::apply"
            );
        }
    }
}
