use lambda_http::{Body, Request, Response};
use serde::Deserialize;
use serde_json::json;
use shared::auth::{encode_access_token, encode_refresh_token, verify_refresh_token};
use shared::db::{create_user, get_client, get_user_by_email, get_user_by_id};
use shared::error::{add_cors, app_error_response, error_response, AppError};
use shared::id;
use shared::models::user::{GoogleLoginRequest, RefreshRequest};

use crate::google::validate_google_token;

#[derive(Debug, Deserialize)]
struct McpTokenRequest {
    scopes: Vec<String>,
}

fn get_jwt_secret() -> Result<Vec<u8>, AppError> {
    std::env::var("JWT_SECRET")
        .map(|s| s.into_bytes())
        .map_err(|_| AppError::Internal("JWT_SECRET not set".into()))
}

fn get_table_name() -> Result<String, AppError> {
    std::env::var("DYNAMODB_TABLE_NAME")
        .map_err(|_| AppError::Internal("DYNAMODB_TABLE_NAME not set".into()))
}

pub async fn handle_request(
    req: Request,
) -> Result<Response<Body>, Box<dyn std::error::Error + Send + Sync>> {
    let method = req.method().as_str();
    let path = req.uri().path();

    match (method, path) {
        ("POST", p) if p.ends_with("/auth/mcp-token") => Ok(match handle_mcp_token(req).await {
            Ok(response) => response,
            Err(error) => app_error_response(error),
        }),
        ("POST", p) if p.ends_with("/auth/google") => Ok(match handle_google_login(req).await {
            Ok(response) => response,
            Err(error) => app_error_response(error),
        }),
        ("POST", p) if p.ends_with("/auth/refresh") => Ok(match handle_refresh(req).await {
            Ok(response) => response,
            Err(error) => app_error_response(error),
        }),
        _ => Ok(app_error_response(AppError::Internal("Not found".into()))),
    }
}

async fn handle_mcp_token(req: Request) -> Result<Response<Body>, AppError> {
    let bearer = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(AppError::AuthenticationRequired)?;
    let secret = get_jwt_secret()?;
    let claims = shared::auth::verify_access_token(bearer, &secret)
        .map_err(|_| AppError::InvalidCredentials)?;

    let body = match req.body() {
        Body::Text(text) => text.clone(),
        Body::Binary(bytes) => String::from_utf8_lossy(bytes).to_string(),
        _ => return Err(AppError::InvalidRequest),
    };
    let input: McpTokenRequest =
        serde_json::from_str(&body).map_err(|_| AppError::InvalidRequest)?;
    let mut scopes = input.scopes;
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty()
        || !scopes
            .iter()
            .all(|scope| matches!(scope.as_str(), "episodic:read" | "episodic:write"))
        || !scopes.iter().any(|scope| scope == "episodic:read")
    {
        return Err(AppError::InvalidRequest);
    }

    let table = get_table_name()?;
    let client = get_client().await;
    let user = get_user_by_id(&client, &table, &claims.sub)
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
        .ok_or(AppError::InvalidCredentials)?;
    let issuer = public_issuer(&req)?;
    let audience = format!("{issuer}/mcp");
    let scope = scopes.join(" ");
    let token = shared::auth::encode_mcp_access_token(
        &user.id,
        &user.email,
        &issuer,
        &audience,
        &scope,
        &secret,
    )
    .map_err(|error| AppError::Internal(error.to_string()))?;

    let body = json!({
        "accessToken": token,
        "tokenType": "Bearer",
        "expiresIn": 30 * 24 * 60 * 60,
        "scope": scope,
    });
    let mut response = Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(Body::Text(body.to_string()))
        .expect("valid MCP token response");
    add_cors(&mut response);
    Ok(response)
}

fn public_issuer(req: &Request) -> Result<String, AppError> {
    let host = req
        .headers()
        .get("host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "sa-east-1".to_owned());
    let suffix = format!(".execute-api.{region}.amazonaws.com");
    let valid_api_host = host.strip_suffix(&suffix).is_some_and(|api_id| {
        (8..=32).contains(&api_id.len())
            && api_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    if !valid_api_host {
        return Err(AppError::InvalidRequest);
    }
    let stage = std::env::var("API_STAGE").unwrap_or_else(|_| "prod".to_owned());
    Ok(format!("https://{host}/{stage}"))
}

async fn handle_google_login(req: Request) -> Result<Response<Body>, AppError> {
    let body = req.body();
    let body_str = match body {
        Body::Text(s) => s.clone(),
        Body::Binary(b) => String::from_utf8_lossy(b).to_string(),
        _ => return Err(AppError::Internal("Request body is required".into())),
    };

    let login_req: GoogleLoginRequest = serde_json::from_str(&body_str)
        .map_err(|_| AppError::Internal("Invalid request body".into()))?;

    let google_user = validate_google_token(&login_req.id_token)
        .await
        .map_err(|e| AppError::InvalidCredentials)?;

    let user = get_or_create_google_user(google_user).await?;

    let secret = get_jwt_secret()?;
    let access_token = encode_access_token(&user.id, &user.email, &secret)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let refresh_token = encode_refresh_token(&user.id, &user.email, &secret)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let body = json!({
        "user": {
            "id": user.id,
            "name": user.name,
            "email": user.email,
            "avatarUrl": user.avatar_url,
        },
        "accessToken": access_token,
        "refreshToken": refresh_token,
    });

    let mut resp = Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    add_cors(&mut resp);
    Ok(resp)
}

pub(crate) async fn get_or_create_google_user(
    google_user: crate::google::GoogleTokenPayload,
) -> Result<shared::models::user::User, AppError> {
    let table = get_table_name()?;
    let client = get_client().await;
    match get_user_by_email(&client, &table, &google_user.email)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        Some(existing) => Ok(existing),
        None => {
            let now = chrono::Utc::now().to_rfc3339();
            let new_user = shared::models::user::User {
                id: id::generate("usr"),
                email: google_user.email,
                name: google_user.name,
                avatar_url: google_user.picture,
                provider: "google".to_string(),
                created_at: now.clone(),
                updated_at: now,
            };
            create_user(&client, &table, &new_user)
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;
            Ok(new_user)
        }
    }
}

async fn handle_refresh(req: Request) -> Result<Response<Body>, AppError> {
    let body = req.body();
    let body_str = match body {
        Body::Text(s) => s.clone(),
        Body::Binary(b) => String::from_utf8_lossy(b).to_string(),
        _ => return Err(AppError::Internal("Request body is required".into())),
    };

    let refresh_req: RefreshRequest = serde_json::from_str(&body_str)
        .map_err(|_| AppError::Internal("Invalid request body".into()))?;

    let secret = get_jwt_secret()?;
    let claims = verify_refresh_token(&refresh_req.refresh_token, &secret)
        .map_err(|_| AppError::InvalidCredentials)?;

    let table = get_table_name()?;
    let client = get_client().await;

    let user = match get_user_by_id(&client, &table, &claims.sub)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
    {
        Some(u) => u,
        None => return Err(AppError::InvalidCredentials),
    };

    let access_token = encode_access_token(&user.id, &user.email, &secret)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let body = json!({ "accessToken": access_token });

    let mut resp = Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    add_cors(&mut resp);
    Ok(resp)
}
