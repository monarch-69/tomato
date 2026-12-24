#![allow(unused)]

use actix_web::{HttpResponse, ResponseError, http::StatusCode};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    Validation(String), // code 400, for improper requests,
    #[error("missing or expired token")]
    Unauthorized, // code 401, for unauthorized access
    #[error("not allowed")]
    Forbidden, // code 403, for content which shouldn't hvae been acceess
    #[error("{0}")]
    NotFound(String), // code 404, for content not found
    #[error("{message}")]
    Conflict{ code: &'static str, message: String }, // code 409, for conflics: illegal state transition
    #[error("{0}")]
    Internal(String) // code 500, for internal server errors
}

impl AppError
{
    fn code(&self) -> &'static str
    {
        match self {
            Self::Validation(_) => "VALIDATION_ERROR",
            Self::Unauthorized => "UNAUTHORIZED_ACCESS",
            Self::Forbidden => "FORBIDDEN_CONTENT",
            Self::NotFound(_) => "NOT_FOUND",
            Self::Conflict{ .. } => "ILLEGAL_TRANSITION",
            Self::Internal(_) => "INTERNAL_SERVER_ERROR"
        }
    }
}

impl ResponseError for AppError
{
    fn status_code(&self) -> StatusCode
    {
        match self {
            Self::Validation(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict{ .. } => StatusCode::CONFLICT,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR
        }
    }

    fn error_response(&self) -> HttpResponse
    {
        let message = match self {
            Self::Internal(detail) => {
                tracing::error!(error = %detail, "internal error");
                "Internal Server Error".to_string()
            },
            other => other.to_string()
        };

        HttpResponse::build(self.status_code())
            .json(json!({ "error": {"code": self.code(), "message": message} }))
    }

}

impl From<sqlx::Error> for AppError
{
    fn from(value: sqlx::Error) -> Self
    {
        match value {
            sqlx::Error::RowNotFound => Self::NotFound("resource not found".to_string()),
            other => Self::Internal(other.to_string())
        }   
    }
}

impl From<redis::RedisError> for AppError
{
    fn from(value: redis::RedisError) -> Self
    {
        Self::Internal(value.to_string())
    } 
}

// Default 404 Not Found handler for non existant urls
pub async fn url_not_found() -> Result<HttpResponse, AppError>
{
    Err(AppError::NotFound("not found".to_string()))
}
