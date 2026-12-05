//! Shared website context constructor for the live settings fixtures.

#![cfg(test)]

use super::*;

impl Context {
    pub(crate) fn live_settings_fixture(
        pool: PgPool,
        rest: ActionExecutor,
        guild: &str,
    ) -> Arc<Self> {
        Arc::new(Self::for_tests(String::new(), pool, rest, guild.into()))
    }
}
