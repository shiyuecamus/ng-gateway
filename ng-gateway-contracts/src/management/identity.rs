//! Identity request and response roots for HTTP and WebSocket admission.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Credentials and stable retry identity for a sign-in attempt.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AuthLoginRequest {
    /// Stable login intent across lost responses.
    #[serde(rename = "requestId")]
    #[cfg_attr(test, schemars(schema_with = "super::schema::uuid_text_schema"))]
    pub request_id: Uuid,
    /// Username submitted for the original authority to validate.
    pub username: Option<String>,
    /// Credential submitted for the original authority to validate.
    pub password: Option<String>,
}

/// The session and claims returned by a successful sign-in.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AuthLoginView {
    /// Whether the session is restricted to changing the initial credential.
    #[serde(rename = "mustChangePassword")]
    pub must_change_password: bool,
    /// Original token identifier.
    pub jti: String,
    /// Credential subject.
    pub sub: String,
    /// Credential issuer.
    pub iss: String,
    /// Optional audience of the issued token.
    pub aud: Option<Vec<String>>,
    /// Expiration instant as epoch seconds.
    pub exp: i64,
    /// Earliest admission instant as epoch seconds.
    pub nbf: i64,
    /// Issuance instant as epoch seconds.
    pub iat: i64,
    /// Account identifier as decimal text.
    pub user_id: String,
    /// Account name.
    pub username: String,
    /// Access token returned only by the private sign-in response.
    pub token: String,
    /// Issued session lifetime in seconds.
    pub access_token_expire: i64,
}

/// Change the current account's password with its prior credential.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthPasswordRequest {
    /// Current password.
    pub old_password: String,
    /// Replacement chosen by the account owner.
    pub new_password: String,
}

/// Acknowledgment after the credential change commits.
#[derive(Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "AuthPasswordView")
)]
#[serde(transparent)]
pub struct AuthPasswordView(pub bool);

/// Stream for which the requested ticket is valid.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum AuthTicketEndpoint {
    /// Device data monitoring.
    Monitor,
    /// Runtime metrics.
    Metrics,
}

/// Obtain one one-time ticket for the selected stream.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AuthTicketRequest {
    /// Scope to which the ticket binds.
    pub endpoint: AuthTicketEndpoint,
}

/// One-time WebSocket subprotocol credentials.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(rename_all = "camelCase")]
pub struct AuthTicketView {
    /// Product subprotocol offered during upgrade.
    pub protocol: String,
    /// Per-upgrade proof offered alongside the product subprotocol.
    pub ticket_protocol: String,
    /// Ticket lifetime in milliseconds.
    pub expires_in_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::schema;
    use schemars::JsonSchema;
    use serde_json::{json, Value};
    use std::{env, error::Error, path::Path};

    type TestResult = Result<(), Box<dyn Error>>;

    fn write_roots<Input: JsonSchema, Output: JsonSchema>(
        variable: &str,
        positions: &[&str],
        response: &Value,
    ) -> TestResult {
        let (mut input, output) = schema::roots::<Input, Output>()?;
        schema::allow_positional(&mut input, positions, positions.len())?;
        if let Some(directory) = env::var_os(variable) {
            schema::write(Path::new(&directory), &input, &output, response)?;
        }
        Ok(())
    }

    #[test]
    fn login_schema_and_wire_match() -> TestResult {
        let id = "a9cc24da-96dc-4bfa-94b4-66cc27e59c1b";
        for input in [
            json!({"requestId": id, "username": "example", "password": null}),
            json!([id, "example", null]),
        ] {
            let received: AuthLoginRequest = serde_json::from_value(input)?;
            assert_eq!(received.request_id.to_string(), id);
            assert_eq!(received.username.as_deref(), Some("example"));
            assert!(received.password.is_none());
        }
        assert!(serde_json::from_value::<AuthLoginRequest>(json!({"request_id": id})).is_err());
        let response = serde_json::to_value(AuthLoginView {
            must_change_password: true,
            jti: "fixture-jti".into(),
            sub: "fixture-user".into(),
            iss: "gateway".into(),
            aud: None,
            exp: 1_900_000_600,
            nbf: 1_900_000_000,
            iat: 1_900_000_000,
            user_id: "21".into(),
            username: "example".into(),
            token: "fixture-token".into(),
            access_token_expire: 600,
        })?;
        assert_eq!(response["mustChangePassword"], true);
        assert_eq!(response.get("aud"), Some(&Value::Null));
        assert_eq!(response["access_token_expire"], 600);
        write_roots::<AuthLoginRequest, AuthLoginView>(
            "NG_GATEWAY_IDENTITY_LOGIN_SCHEMA_OUTPUT",
            &["requestId", "username", "password"],
            &response,
        )
    }

    #[test]
    fn password_schema_and_wire_match() -> TestResult {
        for input in [
            json!({"oldPassword":"old", "newPassword":"new"}),
            json!(["old", "new"]),
        ] {
            let received: AuthPasswordRequest = serde_json::from_value(input)?;
            assert_eq!(
                (
                    received.old_password.as_str(),
                    received.new_password.as_str()
                ),
                ("old", "new")
            );
        }
        assert!(serde_json::from_value::<AuthPasswordRequest>(
            json!({"oldPassword":"old", "new_password":"new"})
        )
        .is_err());
        let response = serde_json::to_value(AuthPasswordView(true))?;
        write_roots::<AuthPasswordRequest, AuthPasswordView>(
            "NG_GATEWAY_IDENTITY_PASSWORD_SCHEMA_OUTPUT",
            &["oldPassword", "newPassword"],
            &response,
        )
    }

    #[test]
    fn ticket_schema_and_wire_match() -> TestResult {
        for input in [json!({"endpoint":"metrics"}), json!(["metrics"])] {
            let received: AuthTicketRequest = serde_json::from_value(input)?;
            assert_eq!(received.endpoint, AuthTicketEndpoint::Metrics);
        }
        assert!(serde_json::from_value::<AuthTicketRequest>(json!({"endpoint":"logs"})).is_err());
        let response = serde_json::to_value(AuthTicketView {
            protocol: "ng-gateway-boot".into(),
            ticket_protocol: "ng-ticket.fixture".into(),
            expires_in_ms: 3000,
        })?;
        assert_eq!(
            response,
            json!({"protocol":"ng-gateway-boot", "ticketProtocol":"ng-ticket.fixture", "expiresInMs":3000})
        );
        write_roots::<AuthTicketRequest, AuthTicketView>(
            "NG_GATEWAY_IDENTITY_TICKET_SCHEMA_OUTPUT",
            &["endpoint"],
            &response,
        )
    }
}
