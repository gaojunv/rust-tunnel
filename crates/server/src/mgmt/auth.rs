use axum::{
    async_trait,
    extract::{FromRequestParts, Request},
    http::{request::Parts, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// JWT 有效期：24 小时。
const JWT_EXPIRY: Duration = Duration::from_hours(24);

/// JWT claims
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    /// 主题（固定 `admin`）。
    pub sub: String,
    /// 过期时间（UNIX 秒）。
    pub exp: usize,
    /// 签发时间（UNIX 秒）。
    pub iat: usize,
    /// 令牌唯一 id（`Uuid::new_v4`）。
    pub jti: String,
}

impl Default for Claims {
    fn default() -> Self {
        Self::new()
    }
}

impl Claims {
    /// 创建新的 `Claims`（有效期 24 小时）。
    #[must_use]
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0));
        let exp = now + JWT_EXPIRY; // 24 hours
        Self {
            sub: "admin".to_string(),
            exp: usize::try_from(exp.as_secs()).unwrap_or(usize::MAX),
            iat: usize::try_from(now.as_secs()).unwrap_or(usize::MAX),
            jti: Uuid::new_v4().to_string(),
        }
    }
}

/// Authentication configuration
#[derive(Clone)]
pub struct AuthConfig {
    /// 管理员密码（`None` 表示未启用鉴权）。
    pub admin_password: Option<String>,
    /// JWT 签名密钥。
    pub jwt_secret: String,
}

impl AuthConfig {
    /// 创建 `AuthConfig`（`jwt_secret` 缺省时随机生成）。
    #[must_use]
    pub fn new(admin_password: Option<String>, jwt_secret: Option<String>) -> Self {
        let jwt_secret = jwt_secret.unwrap_or_else(|| Uuid::new_v4().to_string());
        Self {
            admin_password,
            jwt_secret,
        }
    }

    /// 是否启用鉴权（已设置管理员密码时为 true）。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.admin_password.is_some()
    }

    /// 校验密码是否与配置的管理员密码一致（未启用鉴权时始终返回 true）。
    #[must_use]
    pub fn verify_password(&self, password: &str) -> bool {
        match &self.admin_password {
            Some(expected) => password == expected,
            None => true, // No password set, allow anything
        }
    }
}

/// 创建 JWT 令牌。
///
/// # Errors
/// 当 JWT 编码失败时返回错误（如密钥无效或序列化失败）。
pub fn create_token(jwt_secret: &str) -> Result<String, jsonwebtoken::errors::Error> {
    let claims = Claims::new();
    // jsonwebtoken 12 起 `from_secret` 返回 Result（空密钥报 InvalidKeyFormat）。
    let key = EncodingKey::from_secret(jwt_secret.as_bytes())?;
    encode(&Header::default(), &claims, &key)
}

/// 校验 JWT 令牌。
///
/// # Errors
/// 当令牌格式非法、签名不匹配或已过期时返回错误。
pub fn validate_token(
    token: &str,
    jwt_secret: &str,
) -> Result<Claims, jsonwebtoken::errors::Error> {
    // jsonwebtoken 12 起 `from_secret` 返回 Result（空密钥报 InvalidKeyFormat）。
    let key = DecodingKey::from_secret(jwt_secret.as_bytes())?;
    decode::<Claims>(token, &key, &Validation::default()).map(|data| data.claims)
}

/// Auth extractor for protected routes
pub struct Auth(pub Claims);

#[async_trait]
impl<S> FromRequestParts<S> for Auth
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Try to get from extensions first (set by middleware)
        if let Some(claims) = parts.extensions.get::<Claims>() {
            return Ok(Auth(claims.clone()));
        }
        Err(StatusCode::UNAUTHORIZED.into_response())
    }
}

/// Auth middleware that checks for valid JWT token
pub async fn auth_middleware(
    axum::extract::State(state): axum::extract::State<Arc<AuthConfig>>,
    mut req: Request,
    next: Next,
) -> Response {
    // If auth is disabled, just pass through
    if !state.is_enabled() {
        return next.run(req).await;
    }

    // Extract token from Authorization header
    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    let token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => {
            // Try cookie as fallback
            req.headers()
                .get(axum::http::header::COOKIE)
                .and_then(|c| c.to_str().ok())
                .and_then(|cookies| {
                    cookies.split(';').find_map(|cookie| {
                        let cookie = cookie.trim();
                        cookie.strip_prefix("token=")
                    })
                })
                .unwrap_or("")
        }
    };

    if token.is_empty() {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    match validate_token(token, &state.jwt_secret) {
        Ok(claims) => {
            req.extensions_mut().insert(claims);
            next.run(req).await
        }
        Err(_) => StatusCode::UNAUTHORIZED.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_claims_new() {
        let claims = Claims::new();
        assert_eq!(claims.sub, "admin");
        assert!(claims.exp > claims.iat);
        assert!(!claims.jti.is_empty());
    }

    #[test]
    fn test_auth_config_new() {
        // With password and secret
        let config = AuthConfig::new(Some("password".into()), Some("secret".into()));
        assert_eq!(config.admin_password, Some("password".into()));
        assert_eq!(config.jwt_secret, "secret");

        // Without password and secret
        let config = AuthConfig::new(None, None);
        assert!(config.admin_password.is_none());
        assert!(!config.jwt_secret.is_empty());

        // With password only
        let config = AuthConfig::new(Some("password".into()), None);
        assert_eq!(config.admin_password, Some("password".into()));
        assert!(!config.jwt_secret.is_empty());

        // With secret only
        let config = AuthConfig::new(None, Some("secret".into()));
        assert!(config.admin_password.is_none());
        assert_eq!(config.jwt_secret, "secret");
    }

    #[test]
    fn test_auth_config_is_enabled() {
        let config = AuthConfig::new(Some("password".into()), None);
        assert!(config.is_enabled());

        let config = AuthConfig::new(None, None);
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_auth_config_verify_password() {
        let config = AuthConfig::new(Some("correct_password".into()), None);
        assert!(config.verify_password("correct_password"));
        assert!(!config.verify_password("wrong_password"));

        // Auth disabled - any password works
        let config = AuthConfig::new(None, None);
        assert!(config.verify_password("any_password"));
        assert!(config.verify_password(""));
    }

    #[test]
    fn test_create_and_validate_token() {
        let secret = "test-secret-key";

        // Create token
        let token_result = create_token(secret);
        assert!(token_result.is_ok());
        let token = token_result.unwrap();
        assert!(!token.is_empty());

        // Validate token
        let validate_result = validate_token(&token, secret);
        assert!(validate_result.is_ok());
        let claims = validate_result.unwrap();
        assert_eq!(claims.sub, "admin");
    }

    #[test]
    fn test_validate_token_invalid_secret() {
        let token = create_token("correct-secret").unwrap();
        let result = validate_token(&token, "wrong-secret");
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_token_invalid_token() {
        let result = validate_token("invalid-token", "secret");
        assert!(result.is_err());
    }

    #[test]
    fn test_auth_config_clone() {
        let config = AuthConfig::new(Some("password".into()), Some("secret".into()));
        let cloned = config.clone();
        assert_eq!(config.admin_password, cloned.admin_password);
        assert_eq!(config.jwt_secret, cloned.jwt_secret);
    }
}
