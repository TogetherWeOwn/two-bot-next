use super::*;

pub(super) fn id(value: u64) -> Id {
    Id(NonZeroU64::new(value).unwrap())
}

pub(super) fn now() -> WireTime {
    WireTime(OffsetDateTime::parse("2026-11-21T03:00:00+01:00", &Rfc3339).unwrap())
}
