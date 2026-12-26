//! The current git branch, and the name of its database branch.

use std::io::ErrorKind;
use std::process::{Command, Stdio};

use kvist_core::naming::normalize_slug;
use sha2::{Digest, Sha256};

const MAX_SLUG: usize = 63;

/// Where `HEAD` of the current directory points.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Head {
    Branch(String),
    /// A commit without a branch, for example during a rebase or in CI.
    Detached,
    NoRepository,
    /// There may be a repository, but no `git` to ask.
    NoGit,
}

pub(super) fn head() -> Result<Head, String> {
    // Not `git branch` or `rev-parse`: those fail before the first commit.
    let out = Command::new("git")
        .args(["symbolic-ref", "--quiet", "HEAD"])
        // The messages are compared below.
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output();
    let out = match out {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Head::NoGit),
        Err(e) => return Err(format!("cannot run git: {e}")),
    };
    match out.status.code() {
        Some(0) => {
            let name = String::from_utf8_lossy(&out.stdout);
            let name = name.trim_end();
            Ok(Head::Branch(
                name.strip_prefix("refs/heads/").unwrap_or(name).into(),
            ))
        }
        Some(1) => Ok(Head::Detached),
        _ => {
            let why = String::from_utf8_lossy(&out.stderr);
            if why.contains("not a git repository") {
                return Ok(Head::NoRepository);
            }
            // Such as a repository that belongs to another user.
            Err(format!("git failed: {}", why.trim()))
        }
    }
}

/// The database branch for a git branch: `Feature/ABC-1: x` becomes `feature-abc-1-x`.
pub fn git_branch_slug(name: &str) -> Result<String, String> {
    let mut slug = String::new();
    for c in name.chars().map(|c| c.to_ascii_lowercase()) {
        match c {
            'a'..='z' | '0'..='9' | '_' => slug.push(c),
            _ if slug.ends_with('-') => {}
            _ => slug.push('-'),
        }
    }
    let mut slug = slug.trim_matches(['-', '_']).to_string();
    if slug.is_empty() {
        return Err(format!(
            "cannot make a branch name from {name:?}: it needs a letter from a to z or a digit"
        ));
    }
    if slug.len() > MAX_SLUG {
        // Long names often differ only at the end.
        let hash = Sha256::digest(name.as_bytes());
        let hash: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
        slug.truncate(MAX_SLUG - hash.len() - 1);
        slug = format!("{}-{hash}", slug.trim_end_matches(['-', '_']));
    }
    Ok(slug)
}

/// A branch that a person named: as it is if Kvist takes it, else as the name of a git branch.
pub(super) fn named_branch(name: &str) -> Result<String, String> {
    match normalize_slug(name) {
        Ok(_) => Ok(name.trim().into()),
        Err(_) => git_branch_slug(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_names_become_branch_names() {
        for (name, slug) in [
            ("main", "main"),
            ("Feature/Login", "feature-login"),
            ("feat/ABC-12__fix", "feat-abc-12__fix"),
            ("--a//b..c--", "a-b-c"),
            ("_private_", "private"),
            (
                "dependabot/npm_and_yarn/x-1.2.3",
                "dependabot-npm_and_yarn-x-1-2-3",
            ),
            ("två-ord", "tv-ord"),
            ("a - / - b", "a-b"),
        ] {
            assert_eq!(git_branch_slug(name).unwrap(), slug);
            assert_eq!(normalize_slug(slug).unwrap(), slug);
        }
        for bad in ["", "///", "日本", "-_-"] {
            assert!(git_branch_slug(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn long_names_stay_apart() {
        let long = "feature/".to_string() + &"x".repeat(80);
        let one = git_branch_slug(&format!("{long}-1")).unwrap();
        let two = git_branch_slug(&format!("{long}-2")).unwrap();
        assert_eq!(one.len(), 63);
        assert_ne!(one, two);
        assert_eq!(git_branch_slug(&format!("{long}-1")).unwrap(), one);
        assert_eq!(normalize_slug(&one).unwrap(), one);
        // The longest name that fits is not changed.
        assert_eq!(git_branch_slug(&"y".repeat(63)).unwrap(), "y".repeat(63));
        // Cutting in the middle of separators leaves none before the hash.
        let cut = git_branch_slug(&format!("{}_-_-{}", "z".repeat(52), "w".repeat(20))).unwrap();
        assert!(cut.starts_with(&format!("{}-", "z".repeat(52))), "{cut}");
        assert!(!cut.contains("--") && !cut.contains("_-"), "{cut}");
    }
}
