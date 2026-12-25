//! Bounded LFG lifecycle maintenance through the shared jobs supervisor.

use std::{sync::Arc, time::Duration};
use tokio::sync::OnceCell;
use two_bot_core::{activation::LiveCapability, lfg_list::canonical_snowflake, FeatureGates};
use two_bot_discord::lfg_interactions::{LfgError, LfgInteractions, LFG_SWEEP_MAX_ROWS};

use crate::{
    activation::BootActivation,
    jobs::{self, ErrorClass, Job},
    website_jobs::Context,
};

pub(crate) const NAME: &str = "lfg_sweep";
const CADENCE: Duration = Duration::from_secs(60);

/// Runs wherever members can create LFG posts: with announcements on, or in the
/// pilot. The supervisor owns cadence, single-flight, timeout and shutdown; no
/// private task is spawned.
pub(crate) fn register(context: Arc<Context>, activation: &BootActivation) -> Option<Job> {
    let gates = FeatureGates::from_env().ok()?;
    let pilot_channel = std::env::var("TWO_LFG_PILOT_CHANNEL_ID").ok();
    register_fenced(gates, pilot_channel.as_deref(), context, activation)
}

/// Identity can only narrow the env gates: the sweep refreshes posts under the
/// token's identity, exactly like the LFG commands the router refuses there. The
/// pilot check is the one in `InteractionRouter::enable_lfg_pilot`. Split from
/// [`register`] so tests pin the fence without racing the process environment.
pub(crate) fn register_fenced(
    gates: FeatureGates,
    pilot_channel: Option<&str>,
    context: Arc<Context>,
    activation: &BootActivation,
) -> Option<Job> {
    let pilot = pilot_channel.is_some_and(canonical_snowflake)
        && activation.permitted(LiveCapability::LfgPilot);
    if !activation.constrain_features(gates).announcements && !pilot {
        return None;
    }
    let state = Arc::new(OnceCell::<(LfgInteractions, u64)>::new());
    Some(Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(CADENCE, rand::random()),
        timeout: Duration::from_secs(120),
        action: Arc::new(move || {
            let context = context.clone();
            let state = state.clone();
            Box::pin(async move {
                let (service, bot_user) = state
                    .get_or_try_init(|| async {
                        let service = LfgInteractions::new(context.pool().await?.clone());
                        let bot_user = context
                            .rest
                            .current_bot_user_id()
                            .await
                            .map_err(|_| ErrorClass::Rest)?;
                        Ok::<_, ErrorClass>((service, bot_user))
                    })
                    .await?;
                service
                    .sweep_lifecycle(
                        &context.rest,
                        &context.guild,
                        *bot_user,
                        time::OffsetDateTime::now_utc(),
                        LFG_SWEEP_MAX_ROWS,
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| match error {
                        LfgError::Database(_) | LfgError::Audit(_) | LfgError::Definition(_) => {
                            ErrorClass::Database
                        }
                        LfgError::Discord(_) => ErrorClass::Rest,
                        LfgError::Uncertain => ErrorClass::RecoveryRequired,
                        LfgError::Invalid(_) | LfgError::Busy | LfgError::CoolingDown => {
                            ErrorClass::Configuration
                        }
                    })
            })
        }),
    })
}
