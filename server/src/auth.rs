use crate::error::{ApiError, Coded};
use crate::state::AppState;
use crate::util::{hash_token, now_ms};
use axum::extract::FromRequestParts;
use axum::http::{request::Parts, Method};

fn bearer(parts: &Parts) -> Result<String, ApiError> {
    parts
        .headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::Unauthorized("missing bearer token".into()))
}

fn bot_bearer(parts: &Parts) -> Result<String, ApiError> {
    parts
        .headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bot "))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::Unauthorized("missing bot token".into()))
}

#[derive(Debug, Clone)]
pub struct HomeAuth {
    pub user_id: String,
    pub device_id: String,
}

impl HomeAuth {
    pub async fn from_token(state: &AppState, token: &str) -> Result<Self, ApiError> {
        // One round trip: a missing account or device shows up as NULL through the LEFT JOINs.
        let row: Option<(String, String, i64, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT s.user_id, s.device_id, s.expires_at, a.deactivated, d.last_seen \
             FROM home_sessions s \
             LEFT JOIN accounts a ON a.user_id = s.user_id \
             LEFT JOIN devices d ON d.device_id = s.device_id \
             WHERE s.token_hash = ?",
        )
        .bind(hash_token(token))
        .fetch_optional(&state.pool)
        .await?;

        let (user_id, device_id, expires_at, deactivated, last_seen) =
            row.ok_or_else(|| ApiError::Unauthorized("unknown session".into()))?;
        if expires_at <= now_ms() {
            return Err(ApiError::Unauthorized("session expired".into()));
        }

        match deactivated {
            Some(0) => {}
            Some(_) => return Err(ApiError::Unauthorized("account deactivated".into())),
            None => return Err(ApiError::Unauthorized("account no longer exists".into())),
        }

        // Minute precision avoids a SQLite write on every read.
        let now = now_ms();
        if last_seen.is_none_or(|ts| ts < now - 60_000) {
            sqlx::query(
                "UPDATE devices SET last_seen = ? WHERE device_id = ? \
                 AND (last_seen IS NULL OR last_seen < ?)",
            )
            .bind(now)
            .bind(&device_id)
            .bind(now - 60_000)
            .execute(&state.pool)
            .await?;
        }

        Ok(HomeAuth { user_id, device_id })
    }
}

impl FromRequestParts<AppState> for HomeAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let token = bearer(parts)?;
        HomeAuth::from_token(state, &token).await
    }
}

#[derive(Debug, Clone)]
pub struct BotAuth {
    pub application_id: String,
    pub user_id: String,
}

const CODE_UNKNOWN_TOKEN: &str = crate::errcodes::UNKNOWN_BOT_TOKEN;
const CODE_REVOKED: &str = crate::errcodes::BOT_CREDENTIAL_REVOKED;

impl FromRequestParts<AppState> for BotAuth {
    // `Coded` so bots can tell the two 401s apart without matching prose.
    type Rejection = Coded;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        if !state.cfg.roles.identity {
            return Err(ApiError::Forbidden("this server does not host identities".into()).into());
        }
        let token = bot_bearer(parts)?;
        let token_hash = hash_token(&token);
        let row: Option<(String, String, i64, i64)> = sqlx::query_as(
            "SELECT c.application_id, a.bot_user_id, COALESCE(c.revoked_at, 0), b.disabled \
             FROM bot_credentials c \
             JOIN bot_applications a ON a.id = c.application_id \
             JOIN bot_identities b ON b.application_id = c.application_id \
             WHERE c.token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(&state.pool)
        .await?;
        let (application_id, user_id, revoked_at, disabled) = row.ok_or_else(|| {
            Coded::new(
                ApiError::Unauthorized("unknown bot token".into()),
                CODE_UNKNOWN_TOKEN,
            )
        })?;
        if revoked_at != 0 || disabled != 0 {
            return Err(Coded::new(
                ApiError::Unauthorized("bot credential revoked".into()),
                CODE_REVOKED,
            ));
        }

        // Second bucket keyed by application ID: rotation can't reset it, forged headers can't mint buckets.
        // Reads and writes stay separate so the SDK's install-index polling can't starve writes.
        if state.cfg.rate_limit.enabled {
            let cfg = &state.cfg.rate_limit;
            let write = !matches!(&parts.method, &Method::GET | &Method::HEAD | &Method::OPTIONS);
            let (kind, burst, per_sec) = if write {
                ("bot-app-write", cfg.write_burst as f64, cfg.write_per_sec)
            } else {
                ("bot-app-read", cfg.read_burst as f64, cfg.read_per_sec)
            };
            if let Err(retry) =
                state.limiter.take(format!("bot-app:{application_id}"), kind, burst, per_sec)
            {
                return Err(ApiError::RateLimited(format!(
                    "slow down: try again in {retry:.0}s"
                ))
                .into());
            }
        }

        // Minute precision avoids a SQLite write on every read.
        let now = now_ms();
        sqlx::query(
            "UPDATE bot_credentials SET last_used_at = ?              WHERE token_hash = ? AND (last_used_at IS NULL OR last_used_at < ?)",
        )
        .bind(now)
        .bind(token_hash)
        .bind(now - 60_000)
        .execute(&state.pool)
        .await?;
        Ok(BotAuth { application_id, user_id })
    }
}

#[derive(Debug, Clone)]
pub struct GuildAuth {
    pub user_id: String,
    pub device_id: String,
    pub home_domain: String,
    pub display_name: String,
    pub avatar_ref: Option<String>,
    pub is_bot: bool,
    pub application_id: Option<String>,
    pub bot_allowed_intents: u64,
    pub bot_session_expires_at: Option<i64>,
}

impl GuildAuth {
    pub async fn from_token(state: &AppState, token: &str) -> Result<Self, ApiError> {
        let token_hash = hash_token(token);
        let row: Option<(String, String, String, String, Option<String>, i64)> = sqlx::query_as(
            "SELECT user_id, device_id, home_domain, display_name, avatar_ref, expires_at \
             FROM guild_sessions WHERE token_hash = ?",
        )
        .bind(&token_hash)
        .fetch_optional(&state.pool)
        .await?;

        if let Some((user_id, device_id, home_domain, display_name, avatar_ref, expires_at)) = row {
            if expires_at <= now_ms() {
                return Err(ApiError::Unauthorized("guild session expired".into()));
            }
            return Ok(GuildAuth {
                user_id,
                device_id,
                home_domain,
                display_name,
                avatar_ref,
                is_bot: false,
                application_id: None,
                bot_allowed_intents: 0,
                bot_session_expires_at: None,
            });
        }

        let bot: Option<(String, String, String, String, Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT user_id, application_id, home_domain, display_name, avatar_ref, \
                    allowed_intents, expires_at \
             FROM bot_guild_sessions WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&state.pool)
        .await?;
        let (
            user_id,
            application_id,
            home_domain,
            display_name,
            avatar_ref,
            allowed_intents,
            expires_at,
        ) = bot.ok_or_else(|| ApiError::Unauthorized("unknown guild session".into()))?;
        if expires_at <= now_ms() {
            return Err(ApiError::Unauthorized("guild session expired".into()));
        }
        Ok(GuildAuth {
            user_id,
            device_id: format!("bot:{application_id}"),
            home_domain,
            display_name,
            avatar_ref,
            is_bot: true,
            application_id: Some(application_id),
            bot_allowed_intents: allowed_intents as u64,
            bot_session_expires_at: Some(expires_at),
        })
    }
}

impl FromRequestParts<AppState> for GuildAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        let token = bearer(parts)?;
        GuildAuth::from_token(state, &token).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::util::ulid;

    const USER: &str = "@alice:home.test";
    const DEVICE: &str = "phone";
    const TOKEN: &str = "home-session-token";

    /// Own migrated database per test so the cases cannot see each other's rows.
    struct Fixture {
        state: AppState,
        dir: std::path::PathBuf,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("telium-home-auth-{}", ulid()));
            let mut cfg = Config {
                server_name: "home.test".into(),
                database_url: format!("sqlite://{}/test.db?mode=rwc", dir.display()),
                media_dir: dir.join("media"),
                ..Default::default()
            };
            cfg.backup.enabled = false;
            cfg.archive.dir = dir.join("cold");
            let state = crate::build_state_as(cfg, crate::Role::Tool).await.unwrap();
            Self { state, dir }
        }

        async fn last_seen(&self) -> Option<i64> {
            sqlx::query_scalar("SELECT last_seen FROM devices WHERE device_id = ?")
                .bind(DEVICE)
                .fetch_optional(&self.state.pool)
                .await
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// `None` for the account or device means no row at all, so the LEFT JOINs yield NULL.
    async fn seed(
        state: &AppState,
        deactivated: Option<i64>,
        last_seen: Option<i64>,
        expires_at: i64,
    ) {
        if let Some(deactivated) = deactivated {
            sqlx::query(
                "INSERT INTO accounts \
                 (user_id, localpart, domain, password_hash, created_at, deactivated) \
                 VALUES (?, 'alice', 'home.test', 'hash', 0, ?)",
            )
            .bind(USER)
            .bind(deactivated)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        if let Some(last_seen) = last_seen {
            sqlx::query(
                "INSERT INTO devices \
                 (device_id, user_id, name, pubkey_b64, created_at, last_seen, active) \
                 VALUES (?, ?, 'phone', 'pubkey', 0, ?, 1)",
            )
            .bind(DEVICE)
            .bind(USER)
            .bind(last_seen)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO home_sessions (token_hash, user_id, device_id, created_at, expires_at) \
             VALUES (?, ?, ?, 0, ?)",
        )
        .bind(hash_token(TOKEN))
        .bind(USER)
        .bind(DEVICE)
        .bind(expires_at)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    fn assert_unauthorized(err: ApiError, want: &str) {
        match err {
            ApiError::Unauthorized(msg) => assert_eq!(msg, want),
            other => panic!("expected Unauthorized({want:?}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn last_seen_is_written_once_per_minute() {
        let f = Fixture::new().await;
        seed(&f.state, Some(0), Some(0), now_ms() + 60_000).await;

        // First auth, with a stale last_seen (0), writes it.
        let before = now_ms();
        let auth = HomeAuth::from_token(&f.state, TOKEN).await.unwrap();
        assert_eq!(
            (auth.user_id.as_str(), auth.device_id.as_str()),
            (USER, DEVICE)
        );
        let first = f
            .last_seen()
            .await
            .expect("first auth must write last_seen");
        assert!(
            first >= before,
            "last_seen {first} predates the auth at {before}"
        );

        // A recent timestamp must not be written again inside the 60s window.
        let recent = now_ms() - 5_000;
        sqlx::query("UPDATE devices SET last_seen = ? WHERE device_id = ?")
            .bind(recent)
            .bind(DEVICE)
            .execute(&f.state.pool)
            .await
            .unwrap();
        HomeAuth::from_token(&f.state, TOKEN).await.unwrap();
        assert_eq!(
            f.last_seen().await,
            Some(recent),
            "auth inside the window wrote last_seen"
        );

        // Once stale, the next auth refreshes it.
        let stale = now_ms() - 61_000;
        sqlx::query("UPDATE devices SET last_seen = ? WHERE device_id = ?")
            .bind(stale)
            .bind(DEVICE)
            .execute(&f.state.pool)
            .await
            .unwrap();
        HomeAuth::from_token(&f.state, TOKEN).await.unwrap();
        let refreshed = f
            .last_seen()
            .await
            .expect("stale last_seen must be refreshed");
        assert!(
            refreshed > stale,
            "last_seen {refreshed} did not move past {stale}"
        );
    }

    #[tokio::test]
    async fn deactivated_account_is_rejected_without_touching_last_seen() {
        let f = Fixture::new().await;
        seed(&f.state, Some(1), Some(1), now_ms() + 60_000).await;
        assert_unauthorized(
            HomeAuth::from_token(&f.state, TOKEN).await.unwrap_err(),
            "account deactivated",
        );
        assert_eq!(f.last_seen().await, Some(1));
    }

    #[tokio::test]
    async fn missing_account_is_rejected() {
        let f = Fixture::new().await;
        seed(&f.state, None, Some(1), now_ms() + 60_000).await;
        assert_unauthorized(
            HomeAuth::from_token(&f.state, TOKEN).await.unwrap_err(),
            "account no longer exists",
        );
        assert_eq!(f.last_seen().await, Some(1));
    }

    #[tokio::test]
    async fn expired_session_is_rejected() {
        let f = Fixture::new().await;
        seed(&f.state, Some(0), Some(1), now_ms() - 1).await;
        assert_unauthorized(
            HomeAuth::from_token(&f.state, TOKEN).await.unwrap_err(),
            "session expired",
        );
        assert_eq!(f.last_seen().await, Some(1));
    }

    #[tokio::test]
    async fn missing_device_row_does_not_hide_the_session() {
        let f = Fixture::new().await;
        seed(&f.state, Some(0), None, now_ms() + 60_000).await;
        let auth = HomeAuth::from_token(&f.state, TOKEN).await.unwrap();
        assert_eq!(
            (auth.user_id.as_str(), auth.device_id.as_str()),
            (USER, DEVICE)
        );
        assert_eq!(
            f.last_seen().await,
            None,
            "the write must not create a device row"
        );
    }

    #[tokio::test]
    async fn unknown_session_is_rejected() {
        let f = Fixture::new().await;
        assert_unauthorized(
            HomeAuth::from_token(&f.state, TOKEN).await.unwrap_err(),
            "unknown session",
        );
    }
}
