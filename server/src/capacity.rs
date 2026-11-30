//! Signups that close themselves: `[registration.capacity]`.
//!
//! An operator on a fixed budget sets a ceiling once, and the server stops taking
//! new accounts on its own when it gets there. That covers open signups, invite
//! codes and the site's recommendations alike, so one viral post or a generous
//! code cannot grow the bill. Raising the limit reopens signups; nothing about
//! being full is stored.

use crate::config::Capacity;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use sqlx::SqliteConnection;
use std::path::Path;

/// Share of `max_accounts` at which the control plane starts warning.
pub const WARN_PERCENT: i64 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    Accounts { count: i64, max: i64 },
    Disk { free: u64, min: u64 },
}

impl Full {
    pub fn sentence(&self) -> String {
        match self {
            Full::Accounts { max, .. } => format!(
                "this homeserver is full ({max} accounts) and is not taking new signups; \
                 choose another homeserver"
            ),
            Full::Disk { .. } => "this homeserver is low on disk space and is not taking new \
                 signups; choose another homeserver"
                .into(),
        }
    }
}

/// Accounts that still hold a place; deleted accounts free theirs.
pub async fn account_count(conn: &mut SqliteConnection) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM accounts WHERE deleted_at IS NULL")
        .fetch_one(conn)
        .await
}

/// Bytes available to unprivileged writers on the filesystem holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        // The media directory may not exist yet on a fresh install; its parent
        // is on the same filesystem in every layout the installer produces.
        let probe = if path.exists() { path } else { path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")) };
        let c = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: c is NUL-terminated and stat points to writable memory.
        if unsafe { libc::statvfs(c.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: statvfs succeeded and filled the buffer.
        let stat = unsafe { stat.assume_init() };
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The pure decision, kept apart from I/O so it can be tested exactly.
pub fn decide(cap: &Capacity, accounts: i64, free: Option<u64>) -> Option<Full> {
    if cap.max_accounts > 0 && accounts >= cap.max_accounts {
        return Some(Full::Accounts { count: accounts, max: cap.max_accounts });
    }
    if cap.min_free_bytes > 0 {
        let min = cap.min_free_bytes as u64;
        // An unreadable filesystem is not evidence of a full one.
        if let Some(free) = free.filter(|free| *free < min) {
            return Some(Full::Disk { free, min });
        }
    }
    None
}

fn limited(cap: &Capacity) -> bool {
    cap.max_accounts > 0 || cap.min_free_bytes > 0
}

pub async fn check_on(conn: &mut SqliteConnection, state: &AppState) -> sqlx::Result<Option<Full>> {
    let cap = &state.cfg.registration.capacity;
    if !limited(cap) {
        return Ok(None);
    }
    let accounts = if cap.max_accounts > 0 { account_count(conn).await? } else { 0 };
    let free = if cap.min_free_bytes > 0 { free_bytes(&state.cfg.media_dir) } else { None };
    Ok(decide(cap, accounts, free))
}

/// For read paths (capabilities, discovery, health). Errors read as "not full":
/// a database hiccup should not advertise a healthy server as closed.
pub async fn current(state: &AppState) -> Option<Full> {
    if !limited(&state.cfg.registration.capacity) {
        return None;
    }
    let mut conn = state.pool.acquire().await.ok()?;
    check_on(&mut conn, state).await.ok().flatten()
}

pub async fn is_full(state: &AppState) -> bool {
    current(state).await.is_some()
}

fn refusal(full: Full) -> ApiError {
    ApiError::Forbidden(full.sentence()).with_code(crate::errcodes::REGISTRATION_CLOSED)
}

/// Early refusal, before any password work is done.
pub async fn enforce(state: &AppState) -> ApiResult<()> {
    match current(state).await {
        Some(full) => Err(refusal(full)),
        None => Ok(()),
    }
}

/// Authoritative check inside the account-creating `BEGIN IMMEDIATE`
/// transaction, so concurrent signups cannot both take the last place.
pub async fn enforce_in(conn: &mut SqliteConnection, state: &AppState) -> ApiResult<()> {
    match check_on(conn, state).await? {
        Some(full) => Err(refusal(full)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(max_accounts: i64, min_free_bytes: i64) -> Capacity {
        Capacity { max_accounts, min_free_bytes }
    }

    #[test]
    fn zero_means_no_limit() {
        assert_eq!(decide(&cap(0, 0), 1_000_000, Some(0)), None);
    }

    #[test]
    fn the_last_place_is_taken_at_exactly_max() {
        assert_eq!(decide(&cap(3, 0), 2, None), None);
        assert_eq!(decide(&cap(3, 0), 3, None), Some(Full::Accounts { count: 3, max: 3 }));
    }

    #[test]
    fn low_disk_closes_but_an_unreadable_disk_does_not() {
        assert_eq!(decide(&cap(0, 100), 0, Some(99)), Some(Full::Disk { free: 99, min: 100 }));
        assert_eq!(decide(&cap(0, 100), 0, Some(100)), None);
        assert_eq!(decide(&cap(0, 100), 0, None), None);
    }
}
