//! Request parsing, error responses and API-key scope checks shared by all `/api/v1` handlers.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, OptionalFromRequest, Path, Query, Request};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use kvist_core::KvistError;
use northstack::{ErrorCode, RpcError};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::AppState;
use crate::db::{ApiKeyRole, Branch, Project};
use crate::errors::map_kvist_err;
use crate::security::{Principal, authenticate_rest};

/// Every failed request answers with a status code and `{"error": "..."}`.
#[derive(Debug)]
pub struct RestError {
    status: StatusCode,
    message: String,
}

pub type RestResult<T = Response> = Result<T, RestError>;

impl RestError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
}

impl IntoResponse for RestError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

impl From<RpcError> for RestError {
    fn from(err: RpcError) -> Self {
        let status = match err.code {
            ErrorCode::BadRequest => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Conflict => StatusCode::CONFLICT,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, err.message)
    }
}

impl From<KvistError> for RestError {
    fn from(err: KvistError) -> Self {
        map_kvist_err(err).into()
    }
}

impl From<sqlx::Error> for RestError {
    fn from(err: sqlx::Error) -> Self {
        RpcError::from(err).into()
    }
}

/// The API key (or open-mode client) behind the request. Rejects requests without a valid key.
pub struct Caller(pub Principal);

impl FromRequestParts<AppState> for Caller {
    type Rejection = RestError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> RestResult<Self> {
        Ok(Self(authenticate_rest(state, &parts.headers).await?))
    }
}

/// `Query`, with errors in the shape of this API.
pub struct ApiQuery<T>(pub T);

impl<T: DeserializeOwned> FromRequestParts<AppState> for ApiQuery<T> {
    type Rejection = RestError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> RestResult<Self> {
        let Query(value) = Query::from_request_parts(parts, state)
            .await
            .map_err(|e| RestError::new(e.status(), e.body_text()))?;
        Ok(Self(value))
    }
}

/// The project named in the URL, with errors in the shape of this API.
pub struct ProjectSlug(pub String);

impl FromRequestParts<AppState> for ProjectSlug {
    type Rejection = RestError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> RestResult<Self> {
        let Path(slug) = Path::from_request_parts(parts, state)
            .await
            .map_err(|e| RestError::new(e.status(), e.body_text()))?;
        Ok(Self(slug))
    }
}

/// `Json`, with errors in the shape of this API.
pub struct ApiJson<T>(pub T);

fn json_error(e: JsonRejection) -> RestError {
    RestError::new(e.status(), e.body_text())
}

impl<T: DeserializeOwned> FromRequest<AppState> for ApiJson<T> {
    type Rejection = RestError;

    async fn from_request(req: Request, state: &AppState) -> RestResult<Self> {
        let Json(value) = <Json<T> as FromRequest<_>>::from_request(req, state)
            .await
            .map_err(json_error)?;
        Ok(Self(value))
    }
}

impl<T: DeserializeOwned> OptionalFromRequest<AppState> for ApiJson<T> {
    type Rejection = RestError;

    async fn from_request(req: Request, state: &AppState) -> RestResult<Option<Self>> {
        if !req.headers().contains_key(CONTENT_TYPE) {
            // Ignoring a body would do something else than what was asked for.
            let body = Bytes::from_request(req, state)
                .await
                .map_err(|e| RestError::new(e.status(), e.body_text()))?;
            if body.is_empty() {
                return Ok(None);
            }
            return Err(RestError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Expected request with `Content-Type: application/json`",
            ));
        }
        let body = <Json<T> as OptionalFromRequest<_>>::from_request(req, state)
            .await
            .map_err(json_error)?;
        Ok(body.map(|Json(value)| Self(value)))
    }
}

#[derive(Debug, Deserialize)]
struct ProjectQuery {
    project: Option<String>,
}

/// The branch a request names, from either form of the URL:
/// `/branches/{slug}?project=...` or `/projects/{slug}/branches/{branch}`.
pub struct BranchPath {
    pub project: Option<String>,
    pub branch: String,
}

impl FromRequestParts<AppState> for BranchPath {
    type Rejection = RestError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> RestResult<Self> {
        let Path(mut path) = Path::<HashMap<String, String>>::from_request_parts(parts, state)
            .await
            .map_err(|e| RestError::new(e.status(), e.body_text()))?;
        let slug = path.remove("slug").unwrap_or_default();
        if let Some(branch) = path.remove("branch") {
            return Ok(Self {
                project: Some(slug),
                branch,
            });
        }
        let ApiQuery(query) = ApiQuery::<ProjectQuery>::from_request_parts(parts, state).await?;
        Ok(Self {
            project: query.project,
            branch: slug,
        })
    }
}

impl BranchPath {
    /// Load the branch if `caller` may use it with the role `need`.
    pub async fn load(
        &self,
        state: &AppState,
        caller: &Principal,
        need: ApiKeyRole,
    ) -> RestResult<(Project, Branch)> {
        caller.require_role(need)?;
        let project = load_project(state, caller, self.project.as_deref()).await?;
        // Checked before the lookup, so a limited key cannot find out which branches exist.
        caller.require_branch(project.id, &self.branch, need)?;
        let branch = find_branch(state, &project, &self.branch).await?;
        Ok((project, branch))
    }
}

/// Load a project the caller may see. Without a name this is the key's own project, or the first
/// project for a key that is not limited to one.
pub async fn load_project(
    state: &AppState,
    caller: &Principal,
    slug: Option<&str>,
) -> RestResult<Project> {
    let project = if let Some(slug) = slug {
        sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE slug = $1"#, slug)
            .fetch_optional(&state.db)
            .await?
    } else if let Some(id) = caller.project_scope() {
        sqlx::query_as!(Project, r#"SELECT * FROM projects WHERE id = $1"#, id)
            .fetch_optional(&state.db)
            .await?
    } else {
        sqlx::query_as!(
            Project,
            r#"SELECT * FROM projects ORDER BY created_at ASC LIMIT 1"#
        )
        .fetch_optional(&state.db)
        .await?
    };
    let visible = match &project {
        Some(p) => caller.can_see_project(p.id),
        None => caller.project_scope().is_none(),
    };
    if !visible {
        return Err(RestError::new(
            StatusCode::FORBIDDEN,
            "This project is outside the scope of this API key",
        ));
    }
    project.ok_or_else(|| {
        RestError::new(
            StatusCode::NOT_FOUND,
            match slug {
                Some(slug) => format!("project '{slug}' not found"),
                None => "project not found".into(),
            },
        )
    })
}

async fn find_branch(state: &AppState, project: &Project, slug: &str) -> RestResult<Branch> {
    sqlx::query_as!(
        Branch,
        r#"SELECT * FROM branches WHERE project_id = $1 AND slug = $2"#,
        project.id,
        slug
    )
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        RestError::new(
            StatusCode::NOT_FOUND,
            format!("branch '{slug}' not found in project '{}'", project.slug),
        )
    })
}

/// Load a branch that data is read from, to create or compare another branch.
pub async fn load_source(
    state: &AppState,
    caller: &Principal,
    project: &Project,
    slug: &str,
) -> RestResult<Branch> {
    let found = find_branch(state, project, slug).await;
    match &found {
        Ok(branch) => caller.require_source(branch)?,
        // Same answer as for a branch that does exist outside the scope.
        Err(_) => caller.require_branch(project.id, slug, ApiKeyRole::Read)?,
    }
    found
}

/// The branch `branch` was created from, or `None` for a root branch.
pub async fn load_parent(
    state: &AppState,
    caller: &Principal,
    branch: &Branch,
) -> RestResult<Option<Branch>> {
    let Some(parent_id) = branch.parent_branch_id else {
        return Ok(None);
    };
    let parent = sqlx::query_as!(Branch, r#"SELECT * FROM branches WHERE id = $1"#, parent_id)
        .fetch_optional(&state.db)
        .await?;
    if let Some(parent) = &parent {
        caller.require_source(parent)?;
    }
    Ok(parent)
}

/// A database name from a request, or the project's default database.
pub fn database_name(project: &Project, given: Option<&str>) -> RestResult<String> {
    match given.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => kvist_core::validate_identifier(name)
            .map_err(|e| RestError::bad_request(format!("invalid database name: {e}"))),
        None => Ok(project.default_database.clone()),
    }
}
