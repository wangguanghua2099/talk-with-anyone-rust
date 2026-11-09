//! 统一错误信封：`{"error_code","message","error"}`。
//!
//! `error` 是现役 Python 为向后兼容保留的副本（`errors.py` 的 docstring 写明了），
//! 三个字段必须同时存在——有客户端按 `error` 取文案。
//! 只有 `INTERNAL_ERROR` 分支里 `message` 是固定文案、`error` 是真实异常文本，
//! 其余分支两者相同。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub error_code: String,
    pub message: String,
    pub detail: String,
}

impl ApiError {
    /// 业务错误（Python 的 `AppError`）：message 与 error 相同。
    pub fn new(status: StatusCode, error_code: impl Into<String>, message: impl Into<String>) -> Self {
        let message = message.into();
        Self { status, error_code: error_code.into(), detail: message.clone(), message }
    }

    /// `StarletteHTTPException` 分支：error_code 形如 `HTTP_404`，文案用 Starlette 的 detail。
    pub fn http(status: StatusCode) -> Self {
        let detail = match status.as_u16() {
            404 => "Not Found".to_string(),
            405 => "Method Not Allowed".to_string(),
            other => status
                .canonical_reason()
                .map(|r| r.to_string())
                .unwrap_or_else(|| format!("{other} Error")),
        };
        Self { status, error_code: format!("HTTP_{}", status.as_u16()), message: detail.clone(), detail }
    }

    /// `RequestValidationError` 分支。Python 那边 `error` 是 `str(exc.errors())[:500]`
    /// （pydantic 错误列表的 repr）——逐字复现不划算，登记在 `docs/DEVIATIONS.md` 第 8 项。
    pub fn validation(detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            error_code: "VALIDATION_ERROR".into(),
            message: "请求参数错误".into(),
            detail,
        }
    }

    /// 兜底异常分支：`message` 是固定文案，`error` 才是异常文本。
    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_code: "INTERNAL_ERROR".into(),
            message: "服务器内部错误".into(),
            detail: err.to_string(),
        }
    }

    pub fn bad_json() -> Self {
        Self::http_detail(StatusCode::BAD_REQUEST, "There was an error parsing the body")
    }

    /// 带自定义 detail 的 `StarletteHTTPException` 分支。
    /// multipart 那条「`Missing boundary in multipart.`」就走这里（文案是 Starlette 的原话）。
    pub fn http_detail(status: StatusCode, detail: &str) -> Self {
        Self {
            status,
            error_code: format!("HTTP_{}", status.as_u16()),
            message: detail.to_string(),
            detail: detail.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "error_code": self.error_code,
                "message": self.message,
                "error": self.detail,
            })),
        )
            .into_response()
    }
}
