use crate::{KvistError, Result};

/// Normalize and validate a project, branch, or snapshot slug.
/// Only allows `[a-z0-9][a-z0-9_-]{0,62}` to eliminate path traversal and quoting issues.
pub fn normalize_slug(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(KvistError::InvalidInput("slug cannot be empty".into()));
    }
    if normalized.len() > 63 {
        return Err(KvistError::InvalidInput(
            "slug must be at most 63 characters".into(),
        ));
    }
    let bytes = normalized.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(KvistError::InvalidInput(
            "slug must start with a letter or number".into(),
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(KvistError::InvalidInput(
            "slug may only contain lowercase letters, numbers, hyphens, and underscores".into(),
        ));
    }
    Ok(normalized)
}

/// A name that people see, of a branch or a snapshot for example. Any text on one line will do.
pub fn display_name(raw: &str, what: &str, max_chars: usize) -> Result<String> {
    let name = raw.trim();
    let problem = if name.is_empty() {
        "is required"
    } else if name.chars().count() > max_chars {
        "is too long"
    } else if name.contains(char::is_control) {
        "must not contain control characters"
    } else {
        return Ok(name.to_string());
    };
    Err(KvistError::InvalidInput(format!("{what} name {problem}")))
}

/// The slug that a Kvist server gives a branch called `name`: `Feature/Login` becomes `feature-login`.
pub fn branch_slug(name: &str) -> Result<String> {
    let name = display_name(name, "branch", 63)?;
    normalize_slug(&name.replace(
        |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
        "-",
    ))
}

/// Validate a PostgreSQL identifier (schema, table, column, database name) is non-empty and safe.
pub fn validate_identifier(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(KvistError::InvalidInput(
            "identifier must be 1..=128 characters".into(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(KvistError::InvalidInput(
            "identifier cannot contain NUL bytes".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Quote a PostgreSQL identifier safely (`"foo""bar"`).
pub fn quote_pg_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Build a standard PostgreSQL URI pointing at Kvist's single-port proxy.
/// Uses the `user@branch` convention (compatible with psql, Prisma, Drizzle, TablePlus, sqlx, etc.)
/// OR Neon-style `options=endpoint=<branch>`.
pub fn build_proxy_connection_url(
    host: &str,
    port: u16,
    database: &str,
    user: &str,
    password: &str,
    route_key: &str,
) -> String {
    format!("postgresql://{user}%40{route_key}:{password}@{host}:{port}/{database}?sslmode=disable")
}

/// Parse a branch route token like `project.branch`, `project/branch`, or `branch`.
/// Returns `(Option<project_slug>, branch_slug)`.
pub fn parse_branch_route(token: &str) -> Result<(Option<String>, String)> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(KvistError::InvalidInput("empty branch route".into()));
    }
    if let Some((proj, branch)) = trimmed.split_once('/').or_else(|| trimmed.split_once('.')) {
        return Ok((Some(normalize_slug(proj)?), normalize_slug(branch)?));
    }
    Ok((None, normalize_slug(trimmed)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_slugs() {
        assert_eq!(
            normalize_slug("  Feature-Auth_1 ").unwrap(),
            "feature-auth_1"
        );
        assert!(normalize_slug("").is_err());
        assert!(normalize_slug("../etc").is_err());
        assert!(normalize_slug("-leading").is_err());
        assert!(normalize_slug("a b").is_err());
    }

    #[test]
    fn parses_branch_routes() {
        assert_eq!(
            parse_branch_route("main").unwrap(),
            (None, "main".to_string())
        );
        assert_eq!(
            parse_branch_route("acme/pr-42").unwrap(),
            (Some("acme".to_string()), "pr-42".to_string())
        );
        assert_eq!(
            parse_branch_route("acme.pr-42").unwrap(),
            (Some("acme".to_string()), "pr-42".to_string())
        );
    }
}
