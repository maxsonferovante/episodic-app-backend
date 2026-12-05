use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

const ACCESS_TOKEN_TTL_SECS: usize = 60 * 60;
const REFRESH_TOKEN_TTL_SECS: usize = 30 * 24 * 60 * 60;
const MCP_ACCESS_TOKEN_TTL_SECS: usize = 30 * 24 * 60 * 60;
const MCP_LOGIN_STATE_TTL_SECS: usize = 10 * 60;

/// A verified identity attached by an in-process adapter. HTTP callers cannot
/// set request extensions, so this cannot be forged over the public API.
#[derive(Clone, Debug)]
pub struct AuthenticatedUser(pub String);

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub email: String,
    pub exp: usize,
    pub iat: usize,
    pub token_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RefreshClaims {
    pub sub: String,
    pub email: String,
    pub exp: usize,
    pub iat: usize,
    pub token_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct McpClaims {
    pub sub: String,
    pub email: String,
    pub exp: usize,
    pub iat: usize,
    pub iss: String,
    pub aud: String,
    pub scope: String,
    pub token_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct McpLoginStateClaims {
    pub exp: usize,
    pub iat: usize,
    pub iss: String,
    pub aud: String,
    pub scope: String,
    pub nonce: String,
    pub token_type: String,
}

pub fn encode_mcp_login_state(
    issuer: &str,
    audience: &str,
    scopes: &str,
    nonce: &str,
    secret: &[u8],
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = McpLoginStateClaims {
        exp: now + MCP_LOGIN_STATE_TTL_SECS,
        iat: now,
        iss: issuer.to_owned(),
        aud: audience.to_owned(),
        scope: scopes.to_owned(),
        nonce: nonce.to_owned(),
        token_type: "mcp_login_state".to_owned(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret),
    )
}

pub fn verify_mcp_login_state(
    token: &str,
    issuer: &str,
    audience: &str,
    secret: &[u8],
) -> Result<McpLoginStateClaims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    let data =
        decode::<McpLoginStateClaims>(token, &DecodingKey::from_secret(secret), &validation)?;
    if data.claims.token_type != "mcp_login_state" {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::InvalidToken,
        ));
    }
    Ok(data.claims)
}

pub fn encode_mcp_access_token(
    user_id: &str,
    email: &str,
    issuer: &str,
    audience: &str,
    scopes: &str,
    secret: &[u8],
) -> Result<String, jsonwebtoken::errors::Error> {
    encode_mcp_token(
        user_id,
        email,
        issuer,
        audience,
        scopes,
        "mcp_access",
        MCP_ACCESS_TOKEN_TTL_SECS,
        secret,
    )
}

fn encode_mcp_token(
    user_id: &str,
    email: &str,
    issuer: &str,
    audience: &str,
    scopes: &str,
    token_type: &str,
    ttl_secs: usize,
    secret: &[u8],
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = McpClaims {
        sub: user_id.to_owned(),
        email: email.to_owned(),
        exp: now + ttl_secs,
        iat: now,
        iss: issuer.to_owned(),
        aud: audience.to_owned(),
        scope: scopes.to_owned(),
        token_type: token_type.to_owned(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret),
    )
}

pub fn verify_mcp_access_token(
    token: &str,
    issuer: &str,
    audience: &str,
    secret: &[u8],
) -> Result<McpClaims, jsonwebtoken::errors::Error> {
    verify_mcp_token(token, issuer, audience, "mcp_access", secret)
}

fn verify_mcp_token(
    token: &str,
    issuer: &str,
    audience: &str,
    token_type: &str,
    secret: &[u8],
) -> Result<McpClaims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    let data = decode::<McpClaims>(token, &DecodingKey::from_secret(secret), &validation)?;
    if data.claims.token_type != token_type {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::InvalidToken,
        ));
    }
    Ok(data.claims)
}

pub fn encode_access_token(
    user_id: &str,
    email: &str,
    secret: &[u8],
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = Claims {
        sub: user_id.to_string(),
        email: email.to_string(),
        exp: now + ACCESS_TOKEN_TTL_SECS,
        iat: now,
        token_type: "access".to_string(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret),
    )
}

pub fn encode_refresh_token(
    user_id: &str,
    email: &str,
    secret: &[u8],
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp() as usize;
    let claims = RefreshClaims {
        sub: user_id.to_string(),
        email: email.to_string(),
        exp: now + REFRESH_TOKEN_TTL_SECS,
        iat: now,
        token_type: "refresh".to_string(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret),
    )
}

pub fn verify_access_token(
    token: &str,
    secret: &[u8],
) -> Result<Claims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_required_spec_claims(&["exp"]);

    let data = decode::<Claims>(token, &DecodingKey::from_secret(secret), &validation)?;

    if data.claims.token_type != "access" {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::InvalidToken,
        ));
    }

    Ok(data.claims)
}

pub fn verify_refresh_token(
    token: &str,
    secret: &[u8],
) -> Result<RefreshClaims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.set_required_spec_claims(&["exp"]);

    let data = decode::<RefreshClaims>(token, &DecodingKey::from_secret(secret), &validation)?;

    if data.claims.token_type != "refresh" {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::InvalidToken,
        ));
    }

    Ok(data.claims)
}

pub fn extract_user_id(req: &lambda_http::Request) -> Result<String, crate::error::AppError> {
    if let Some(user) = req.extensions().get::<AuthenticatedUser>() {
        return Ok(user.0.clone());
    }

    let header = req
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or(crate::error::AppError::AuthenticationRequired)?;

    let token = header
        .strip_prefix("Bearer ")
        .ok_or(crate::error::AppError::AuthenticationRequired)?;

    let secret = std::env::var("JWT_SECRET")
        .map(|s| s.into_bytes())
        .map_err(|_| crate::error::AppError::Internal("JWT_SECRET not set".into()))?;

    let claims = verify_access_token(token, &secret)
        .map_err(|_| crate::error::AppError::AuthenticationRequired)?;

    Ok(claims.sub)
}
