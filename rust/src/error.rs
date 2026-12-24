//! The one error shape every operation returns: a stable code, a message and a hint.

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct OpError {
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    pub details: Option<Value>,
}

pub type OpResult = Result<Value, OpError>;

impl OpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), hint: None, details: None }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_args", message)
    }

    pub fn not_logged_in() -> Self {
        Self::new("not_logged_in", "no Matrix account is logged in").hint("run `vena login`")
    }

    pub fn closing() -> Self {
        Self::new("busy", "the account is being closed")
    }

    /// Whether the same call may simply be made again.
    pub fn retryable(&self) -> bool {
        matches!(self.code, "network" | "rate_limited" | "timeout" | "busy")
    }

    pub fn to_json(&self) -> Value {
        let mut error =
            json!({ "code": self.code, "message": self.message, "retryable": self.retryable() });
        if let Some(hint) = &self.hint {
            error["hint"] = json!(hint);
        }
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        error
    }
}

pub fn envelope(result: OpResult) -> Value {
    match result {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(error) => json!({ "ok": false, "error": error.to_json() }),
    }
}

/// The code for what a homeserver answered.
fn code_for(status: u16, errcode: &str) -> &'static str {
    match (errcode, status) {
        ("M_UNKNOWN_TOKEN" | "M_MISSING_TOKEN", _) => "not_logged_in",
        ("M_LIMIT_EXCEEDED", _) | (_, 429) => "rate_limited",
        ("M_FORBIDDEN", _) | (_, 401 | 403) => "forbidden",
        ("M_NOT_FOUND", _) | (_, 404) => "not_found",
        (_, 400..=499) => "invalid_args",
        _ => "server",
    }
}

impl From<matrix_sdk::Error> for OpError {
    fn from(error: matrix_sdk::Error) -> Self {
        if let Some(api) = error.as_client_api_error() {
            let status = api.status_code.as_u16();
            let errcode = error.client_api_error_kind().map(|k| k.errcode().to_string());
            let errcode = errcode.unwrap_or_default();
            let code = code_for(status, &errcode);
            let message = format!("homeserver answered {status} {errcode}: {api}");
            let result = Self::new(code, message);
            return if code == "not_logged_in" {
                result.hint(
                    "the session is no longer valid: `vena logout --local`, then `vena login`",
                )
            } else {
                result
            };
        }
        match &error {
            matrix_sdk::Error::Http(_) => Self::new("network", chain(&error)),
            _ => Self::new("internal", chain(&error)),
        }
    }
}

impl From<matrix_sdk::HttpError> for OpError {
    fn from(error: matrix_sdk::HttpError) -> Self {
        matrix_sdk::Error::from(error).into()
    }
}

impl From<std::io::Error> for OpError {
    fn from(error: std::io::Error) -> Self {
        Self::new("io", error.to_string())
    }
}

/// An error with its causes, which is where reqwest keeps the useful part.
pub fn chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        source = cause.source();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::code_for;

    #[test]
    fn homeserver_answers_map_to_codes() {
        assert_eq!(code_for(401, "M_UNKNOWN_TOKEN"), "not_logged_in");
        assert_eq!(code_for(429, ""), "rate_limited");
        assert_eq!(code_for(403, "M_FORBIDDEN"), "forbidden");
        assert_eq!(code_for(404, "M_NOT_FOUND"), "not_found");
        assert_eq!(code_for(400, "M_BAD_JSON"), "invalid_args");
        assert_eq!(code_for(502, ""), "server");
    }
}
