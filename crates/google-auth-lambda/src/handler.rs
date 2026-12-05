use aws_sdk_dynamodb::types::AttributeValue;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use lambda_http::http::StatusCode;
use lambda_http::{Body, Request, Response};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use shared::auth::{encode_access_token, encode_refresh_token, verify_refresh_token};
use shared::db::{create_user, get_client, get_user_by_email, get_user_by_id};
use shared::error::{add_cors, app_error_response, AppError};
use shared::id;
use shared::models::user::{GoogleLoginRequest, RefreshRequest};
use std::collections::HashMap;

use crate::google::validate_google_token;

#[derive(Debug, Deserialize)]
struct McpTokenRequest {
    grant_type: Option<String>,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct McpAuthorizeRequest {
    client_id: String,
    redirect_uri: String,
    resource: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
    state: String,
}

#[derive(Debug, Deserialize)]
struct McpRegisterRequest {
    redirect_uris: Vec<String>,
    client_name: Option<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    scope: Option<String>,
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
        ("POST", p) if p.ends_with("/auth/mcp/register") => {
            Ok(match handle_mcp_register(req).await {
                Ok(response) => response,
                Err(error) => app_error_response(error),
            })
        }
        ("POST", p) if p.ends_with("/auth/mcp/authorize") => {
            Ok(match handle_mcp_authorize(req).await {
                Ok(response) => response,
                Err(error) => app_error_response(error),
            })
        }
        ("POST", p) if p.ends_with("/auth/mcp-token") => Ok(match handle_mcp_token(req).await {
            Ok(response) => response,
            Err(error) => oauth_error_response(error),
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
    let body = request_body(req.body())?;
    let input: McpTokenRequest =
        serde_urlencoded::from_str(&body).map_err(|_| AppError::InvalidRequest)?;
    let grant_type = input
        .grant_type
        .as_deref()
        .ok_or(AppError::InvalidRequest)?;
    let client_id = input.client_id.as_deref().ok_or(AppError::InvalidRequest)?;
    let secret = get_jwt_secret()?;
    let issuer = oauth_issuer()?;
    let audience = mcp_resource(&req)?;

    if grant_type == "refresh_token" {
        let refresh_token = input
            .refresh_token
            .as_deref()
            .ok_or(AppError::InvalidRequest)?;
        let claims =
            shared::auth::verify_mcp_refresh_token(refresh_token, &issuer, &audience, &secret)
                .map_err(|_| AppError::InvalidCredentials)?;
        if claims.client_id.as_deref() != Some(client_id) {
            return Err(AppError::InvalidCredentials);
        }
        let access_token = shared::auth::encode_mcp_access_token_for_client(
            &claims.sub,
            &claims.email,
            &issuer,
            &audience,
            &claims.scope,
            client_id,
            &secret,
        )
        .map_err(|error| AppError::Internal(error.to_string()))?;
        return oauth_json_response(
            200,
            json!({
                "access_token": access_token,
                "refresh_token": refresh_token,
                "token_type": "Bearer",
                "expires_in": 15 * 60,
                "scope": claims.scope,
            }),
        );
    }
    if grant_type != "authorization_code" {
        return Err(AppError::InvalidRequest);
    }
    let code = input.code.as_deref().ok_or(AppError::InvalidRequest)?;
    let verifier = input
        .code_verifier
        .as_deref()
        .ok_or(AppError::InvalidRequest)?;
    let redirect_uri = input
        .redirect_uri
        .as_deref()
        .ok_or(AppError::InvalidRequest)?;
    if !(43..=128).contains(&verifier.len()) || !verifier.bytes().all(is_pkce_char) {
        return Err(AppError::InvalidRequest);
    }
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let code_id = code
        .strip_prefix("epc_")
        .ok_or(AppError::InvalidCredentials)?;
    let table = get_table_name()?;
    let client = get_client().await;
    let now = chrono::Utc::now().timestamp();
    let deleted = client.delete_item()
        .table_name(&table)
        .key("PK", AttributeValue::S(format!("MCP_CODE#{code_id}")))
        .key("SK", AttributeValue::S("AUTHORIZATION".to_owned()))
        .condition_expression("expiresAt > :now AND clientId = :client AND redirectUri = :redirect AND codeChallenge = :challenge")
        .expression_attribute_values(":now", AttributeValue::N(now.to_string()))
        .expression_attribute_values(":client", AttributeValue::S(client_id.to_owned()))
        .expression_attribute_values(":redirect", AttributeValue::S(redirect_uri.to_owned()))
        .expression_attribute_values(":challenge", AttributeValue::S(challenge))
        .return_values(aws_sdk_dynamodb::types::ReturnValue::AllOld)
        .send().await.map_err(|_| AppError::InvalidCredentials)?;
    let item = deleted.attributes().ok_or(AppError::InvalidCredentials)?;
    let user_id = get_attr(item, "userId").ok_or(AppError::InvalidCredentials)?;
    let email = get_attr(item, "email").ok_or(AppError::InvalidCredentials)?;
    let scope = get_attr(item, "scope").ok_or(AppError::InvalidCredentials)?;

    let token = shared::auth::encode_mcp_access_token_for_client(
        user_id, email, &issuer, &audience, scope, client_id, &secret,
    )
    .map_err(|error| AppError::Internal(error.to_string()))?;
    let refresh_token = shared::auth::encode_mcp_refresh_token(
        user_id, email, &issuer, &audience, scope, client_id, &secret,
    )
    .map_err(|error| AppError::Internal(error.to_string()))?;
    oauth_json_response(
        200,
        json!({
            "access_token": token,
            "refresh_token": refresh_token,
            "token_type": "Bearer",
            "expires_in": 15 * 60,
            "scope": scope,
        }),
    )
}

async fn handle_mcp_register(req: Request) -> Result<Response<Body>, AppError> {
    let body = request_body(req.body())?;
    let input: McpRegisterRequest =
        serde_json::from_str(&body).map_err(|_| AppError::InvalidRequest)?;
    if input.redirect_uris.is_empty()
        || input.redirect_uris.len() > 20
        || input
            .redirect_uris
            .iter()
            .any(|uri| !valid_redirect_uri(uri))
        || input
            .token_endpoint_auth_method
            .as_deref()
            .is_some_and(|value| value != "none")
        || input.grant_types.as_ref().is_some_and(|values| {
            !values.iter().any(|v| v == "authorization_code")
                || values
                    .iter()
                    .any(|value| !matches!(value.as_str(), "authorization_code" | "refresh_token"))
        })
        || input
            .response_types
            .as_ref()
            .is_some_and(|values| !values.iter().any(|v| v == "code"))
    {
        return Err(AppError::InvalidRequest);
    }
    let client_id = format!("epc_{}", ulid::Ulid::new());
    let client_name = input.client_name.unwrap_or_else(|| "MCP client".to_owned());
    let scope = input
        .scope
        .unwrap_or_else(|| "episodic:read episodic:write".to_owned());
    let redirect_uris = input.redirect_uris;
    let mut item = HashMap::new();
    item.insert(
        "PK".to_owned(),
        AttributeValue::S(format!("MCP_CLIENT#{client_id}")),
    );
    item.insert(
        "SK".to_owned(),
        AttributeValue::S("REGISTRATION".to_owned()),
    );
    item.insert(
        "clientName".to_owned(),
        AttributeValue::S(client_name.clone()),
    );
    item.insert(
        "redirectUris".to_owned(),
        AttributeValue::L(
            redirect_uris
                .iter()
                .cloned()
                .map(AttributeValue::S)
                .collect(),
        ),
    );
    item.insert("scope".to_owned(), AttributeValue::S(scope.clone()));
    let table = get_table_name()?;
    get_client()
        .await
        .put_item()
        .table_name(&table)
        .set_item(Some(item))
        .send()
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?;
    oauth_json_response(
        201,
        json!({
            "client_id": client_id,
            "client_name": client_name,
            "redirect_uris": redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "scope": scope,
        }),
    )
}

async fn handle_mcp_authorize(req: Request) -> Result<Response<Body>, AppError> {
    let bearer = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(AppError::AuthenticationRequired)?;
    let secret = get_jwt_secret()?;
    let claims = shared::auth::verify_access_token(bearer, &secret)
        .map_err(|_| AppError::InvalidCredentials)?;

    let body = request_body(req.body())?;
    let input: McpAuthorizeRequest =
        serde_json::from_str(&body).map_err(|_| AppError::InvalidRequest)?;
    if input.code_challenge_method != "S256"
        || input.state.len() < 16
        || input.state.len() > 512
        || input.code_challenge.len() != 43
        || input.resource != mcp_resource(&req)?
    {
        return Err(AppError::InvalidRequest);
    }
    let scopes_requested = input
        .scope
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut scopes = scopes_requested;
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
    let registration = client
        .get_item()
        .table_name(&table)
        .key(
            "PK",
            AttributeValue::S(format!("MCP_CLIENT#{}", input.client_id)),
        )
        .key("SK", AttributeValue::S("REGISTRATION".to_owned()))
        .send()
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
        .item()
        .cloned()
        .ok_or(AppError::InvalidRequest)?;
    let registered_redirects = registration
        .get("redirectUris")
        .and_then(|v| v.as_l().ok())
        .ok_or(AppError::InvalidRequest)?;
    if !registered_redirects
        .iter()
        .any(|v| v.as_s().ok() == Some(&input.redirect_uri))
        || !valid_redirect_uri(&input.redirect_uri)
    {
        return Err(AppError::InvalidRequest);
    }
    let registered_scopes =
        get_attr(&registration, "scope").unwrap_or("episodic:read episodic:write");
    if scopes.iter().any(|scope| {
        !registered_scopes
            .split_ascii_whitespace()
            .any(|allowed| allowed == scope)
    }) {
        return Err(AppError::InvalidRequest);
    }
    let user = get_user_by_id(&client, &table, &claims.sub)
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
        .ok_or(AppError::InvalidCredentials)?;
    let scope = scopes.join(" ");
    let code_id = ulid::Ulid::new().to_string();
    let expires_at = chrono::Utc::now().timestamp() + 300;
    let mut item = HashMap::new();
    item.insert(
        "PK".to_owned(),
        AttributeValue::S(format!("MCP_CODE#{code_id}")),
    );
    item.insert(
        "SK".to_owned(),
        AttributeValue::S("AUTHORIZATION".to_owned()),
    );
    item.insert("userId".to_owned(), AttributeValue::S(user.id));
    item.insert("email".to_owned(), AttributeValue::S(user.email));
    item.insert("clientId".to_owned(), AttributeValue::S(input.client_id));
    item.insert(
        "redirectUri".to_owned(),
        AttributeValue::S(input.redirect_uri),
    );
    item.insert(
        "codeChallenge".to_owned(),
        AttributeValue::S(input.code_challenge),
    );
    item.insert("scope".to_owned(), AttributeValue::S(scope));
    item.insert(
        "expiresAt".to_owned(),
        AttributeValue::N(expires_at.to_string()),
    );
    client
        .put_item()
        .table_name(&table)
        .set_item(Some(item))
        .send()
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?;
    oauth_json_response(
        200,
        json!({"code": format!("epc_{code_id}"), "state": input.state, "expires_in": 300}),
    )
}

fn request_body(body: &Body) -> Result<String, AppError> {
    match body {
        Body::Text(text) => Ok(text.clone()),
        Body::Binary(bytes) => {
            String::from_utf8(bytes.clone()).map_err(|_| AppError::InvalidRequest)
        }
        _ => Err(AppError::InvalidRequest),
    }
}

fn get_attr<'a>(item: &'a HashMap<String, AttributeValue>, key: &str) -> Option<&'a str> {
    item.get(key)
        .and_then(|value| value.as_s().ok())
        .map(String::as_str)
}

fn is_pkce_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
}

fn valid_redirect_uri(value: &str) -> bool {
    url::Url::parse(value).ok().is_some_and(|url| {
        if url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        let scheme = url.scheme();
        if scheme == "https" {
            return url.host_str().is_some();
        }
        if scheme == "http" {
            return matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        }
        scheme != "javascript"
            && scheme != "data"
            && scheme != "file"
            && scheme
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase())
            && scheme
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
            && (scheme.contains('.') || matches!(scheme, "cursor" | "claude" | "vscode"))
    })
}

fn oauth_json_response(status: u16, value: serde_json::Value) -> Result<Response<Body>, AppError> {
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .header("pragma", "no-cache")
        .body(Body::Text(value.to_string()))
        .map_err(|_| AppError::Internal("response error".to_owned()))?;
    add_cors(&mut response);
    Ok(response)
}

fn oauth_error_response(error: AppError) -> Response<Body> {
    let (status, code, description) = match error {
        AppError::AuthenticationRequired | AppError::InvalidCredentials => (
            StatusCode::UNAUTHORIZED,
            "invalid_grant",
            "The authorization grant is invalid, expired, or already used.",
        ),
        AppError::InvalidRequest => (
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "The token request is invalid.",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "The token request could not be completed.",
        ),
    };
    let mut response = Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .header("pragma", "no-cache")
        .body(Body::Text(
            json!({"error": code, "error_description": description}).to_string(),
        ))
        .expect("valid OAuth error response");
    add_cors(&mut response);
    response
}

fn public_api_base(req: &Request) -> Result<String, AppError> {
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

fn mcp_resource(req: &Request) -> Result<String, AppError> {
    if let Ok(resource) = std::env::var("MCP_RESOURCE") {
        let parsed = url::Url::parse(&resource)
            .map_err(|_| AppError::Internal("Invalid MCP_RESOURCE".to_owned()))?;
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(AppError::Internal("Invalid MCP_RESOURCE".to_owned()));
        }
        return Ok(resource.trim_end_matches('/').to_owned());
    }
    Ok(format!("{}/mcp", public_api_base(req)?))
}

fn oauth_issuer() -> Result<String, AppError> {
    let issuer = std::env::var("MCP_OAUTH_ISSUER")
        .unwrap_or_else(|_| "https://episodic-app-web.vercel.app".to_owned());
    let parsed = url::Url::parse(&issuer)
        .map_err(|_| AppError::Internal("Invalid MCP_OAUTH_ISSUER".to_owned()))?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AppError::Internal("Invalid MCP_OAUTH_ISSUER".to_owned()));
    }
    Ok(issuer.trim_end_matches('/').to_owned())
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
        .map_err(|_| AppError::InvalidCredentials)?;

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
