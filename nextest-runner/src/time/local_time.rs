// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::errors::DisplayErrorChain;
use jiff::{
    Timestamp,
    tz::{Offset, TimeZone},
};
use rfc3339_jiff::Rfc3339Timestamp;
use std::sync::{Once, OnceLock};
use tracing::warn;

/// Returns the current local time.
pub(crate) fn local_now() -> Rfc3339Timestamp {
    let now = Timestamp::now();
    let offset = local_time_zone().to_offset(now);
    Rfc3339Timestamp::new(now, offset).unwrap_or_else(|error| {
        // Warn only once, since this runs for every test event.
        static WARN_ONCE: Once = Once::new();
        WARN_ONCE.call_once(|| {
            warn!(
                "the local time can't be stored in RFC 3339, so recorded and \
                 JUnit timestamps use UTC: {}",
                DisplayErrorChain::new(&error)
            );
        });
        Rfc3339Timestamp::new(now, Offset::UTC)
            .expect("the current time is between years 0 and 9999")
    })
}

/// Returns the local time zone.
///
/// This looks up the time zone once per process, and returns UTC if the time
/// zone is not available.
fn local_time_zone() -> &'static TimeZone {
    static LOCAL_TIME_ZONE: OnceLock<TimeZone> = OnceLock::new();
    LOCAL_TIME_ZONE.get_or_init(|| {
        // We also do negative caching in case of failure, because UTC is always
        // a safe fallback.
        TimeZone::try_system().unwrap_or_else(|error| {
            warn!(
                "failed to determine the system time zone, so recorded and \
                 JUnit timestamps use UTC: {}\n\
                 (check the TZ environment variable and the system time zone)",
                DisplayErrorChain::new(&error)
            );
            TimeZone::UTC
        })
    })
}
