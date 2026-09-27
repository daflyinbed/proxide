use axum::{Json, response::IntoResponse};
use reqwest::StatusCode;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(thiserror::Error, Debug)]
pub enum WebError {
    #[error("[INTERNAL_SERVER_ERROR] {0}")]
    CustomApiError(anyhow::Error),

    #[error("[NOT_FOUND] {0}")]
    NotFound(String),

    #[error("[BAD_REQUEST] {0}")]
    BadRequest(String),

    #[error("[UNAUTHORIZED] {0}")]
    Unauthorized(String),

    #[error("[FORBIDDEN] {0}")]
    Forbidden(String),

    #[error("[CONFLICT] {0}")]
    Conflict(String),

    #[error("[SERVICE_UNAVAILABLE] {0}")]
    ServiceUnavailable(anyhow::Error),

    #[error("[NOT_IMPLEMENTED] {0}")]
    NotImplemented(String),

    #[error("[METHOD_NOT_ALLOWED] {0}")]
    MethodNotAllowed(String),
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ApiErrorDetail {
    error: String,
}

impl From<WebError> for ApiErrorDetail {
    fn from(value: WebError) -> Self {
        if let WebError::CustomApiError(error) = value {
            return match error.downcast::<WebError>() {
                Ok(error) => Self::from(error),
                Err(error) => Self {
                    error: WebError::CustomApiError(error).to_string(),
                },
            };
        }
        Self {
            error: value.to_string(),
        }
    }
}

impl WebError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::CustomApiError(error) => error
                .downcast_ref::<WebError>()
                .map(Self::status_code)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Self::NotFound(..) => StatusCode::NOT_FOUND,
            Self::BadRequest(..) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(..) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(..) => StatusCode::FORBIDDEN,
            Self::Conflict(..) => StatusCode::CONFLICT,
            Self::ServiceUnavailable(..) => StatusCode::SERVICE_UNAVAILABLE,
            Self::NotImplemented(..) => StatusCode::NOT_IMPLEMENTED,
            Self::MethodNotAllowed(..) => StatusCode::METHOD_NOT_ALLOWED,
        }
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> axum::response::Response {
        tracing::error!(error.msg = %self,error.details = ?self,"controller_error");
        (self.status_code(), Json(ApiErrorDetail::from(self))).into_response()
    }
}

pub type WebResult<T> = std::result::Result<T, WebError>;
