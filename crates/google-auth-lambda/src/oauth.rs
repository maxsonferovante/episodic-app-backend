use lambda_http::{Body, Request, Response};
use serde::Deserialize;
use std::collections::HashMap;
use url::form_urlencoded;

use crate::{google::validate_google_token, handler::get_or_create_google_user};

#[derive(Debug, Deserialize)]
struct GoogleCodeResponse {
    id_token: Option<String>,
}

pub async fn callback(
    req: Request,
) -> Result<Response<Body>, Box<dyn std::error::Error + Send + Sync>> {
    let params = query_params(&req);
    let state = params.get("state").map(String::as_str).unwrap_or("");
    if state.is_empty() {
        return Ok(message_page(
            400,
            "Sign-in failed",
            "The login state is missing or expired.",
        ));
    }
    if params.contains_key("error") {
        return Ok(message_page(
            400,
            "Sign-in cancelled",
            "Google sign-in was cancelled. Return to your MCP client and start again.",
        ));
    }
    let code = params.get("code").map(String::as_str).unwrap_or("");
    if code.is_empty() {
        return Ok(message_page(
            400,
            "Sign-in failed",
            "Google did not return an authorization code.",
        ));
    }

    let (issuer, resource) = issuer_and_resource(&req)?;
    let secret = std::env::var("JWT_SECRET")?;
    let state = match shared::auth::verify_mcp_login_state(
        state,
        &issuer,
        &resource,
        secret.as_bytes(),
    ) {
        Ok(state) => state,
        Err(_) => return Ok(message_page(400, "Sign-in expired", "This login link is invalid or expired. Start a new Google sign-in from your MCP client.")),
    };

    let google_client_id = std::env::var("GOOGLE_CLIENT_ID")?;
    let google_client_secret = std::env::var("GOOGLE_CLIENT_SECRET")?;
    let callback_url = format!("{issuer}/api/v1/auth/mcp/callback");
    let response: GoogleCodeResponse = reqwest::Client::new()
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("code", code),
            ("client_id", google_client_id.as_str()),
            ("client_secret", google_client_secret.as_str()),
            ("redirect_uri", callback_url.as_str()),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let Some(id_token) = response.id_token else {
        return Ok(message_page(
            400,
            "Sign-in failed",
            "Google did not return an identity token.",
        ));
    };
    let google_user = match validate_google_token(&id_token).await {
        Ok(user) if user.nonce.as_deref() == Some(state.nonce.as_str()) => user,
        _ => {
            return Ok(message_page(
                401,
                "Sign-in failed",
                "The Google identity could not be verified for this login.",
            ))
        }
    };
    let user = get_or_create_google_user(google_user).await?;
    let access_token = shared::auth::encode_mcp_access_token(
        &user.id,
        &user.email,
        &issuer,
        &resource,
        &state.scope,
        secret.as_bytes(),
    )?;

    Ok(token_page(
        &user.name,
        &user.email,
        &state.scope,
        &access_token,
    ))
}

fn query_params(req: &Request) -> HashMap<String, String> {
    form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
        .into_owned()
        .collect()
}

fn issuer_and_resource(req: &Request) -> Result<(String, String), std::io::Error> {
    let host = req
        .headers()
        .get("host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "sa-east-1".to_owned());
    let suffix = format!(".execute-api.{region}.amazonaws.com");
    let Some(api_id) = host.strip_suffix(&suffix) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unexpected API Gateway host",
        ));
    };
    if !(8..=32).contains(&api_id.len())
        || !api_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Unexpected API Gateway host",
        ));
    }
    let stage = std::env::var("API_STAGE").unwrap_or_else(|_| "prod".to_owned());
    let issuer = format!("https://{host}/{stage}");
    let resource = format!("{issuer}/mcp");
    Ok((issuer, resource))
}

fn token_page(name: &str, email: &str, scopes: &str, token: &str) -> Response<Body> {
    let name = escape_html(name);
    let email = escape_html(email);
    let scopes = escape_html(scopes);
    let token = escape_html(token);
    let html = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Episodic MCP connected</title><main><h1>Episodic connected</h1><p>Signed in as <strong>{name}</strong> ({email}).</p><p>Granted scopes: <code>{scopes}</code></p><p>Copy this token into your MCP client's bearer token setting. The token is valid for 30 days.</p><textarea readonly rows=\"8\" cols=\"72\">{token}</textarea><p>Keep this token private. It is shown only on this page and is not sent back to the MCP model.</p></main></html>"
    );
    html_response(200, html)
}

fn message_page(status: u16, title: &str, message: &str) -> Response<Body> {
    let title = escape_html(title);
    let message = escape_html(message);
    html_response(
        status,
        format!("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title><main><h1>{title}</h1><p>{message}</p></main></html>"),
    )
}

fn html_response(status: u16, html: String) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .header("pragma", "no-cache")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .header(
            "content-security-policy",
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'; frame-ancestors 'none'",
        )
        .body(Body::Text(html))
        .expect("valid MCP login response")
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
