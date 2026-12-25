use std::path::{Path, PathBuf};

use kvist_core::{KvistError, Result};

/// Discovered local PostgreSQL server binaries (`postgres`, `initdb`, `pg_ctl`, `pg_dump`).
#[derive(Debug, Clone)]
pub struct PostgresBinaries {
    pub bin_dir: PathBuf,
    pub postgres: PathBuf,
    pub initdb: PathBuf,
    pub pg_ctl: PathBuf,
    pub pg_dump: Option<PathBuf>,
    pub has_pg_stat_statements: bool,
    pub version_string: String,
}

impl PostgresBinaries {
    /// Locate PostgreSQL binaries via `KVIST_PG_BIN`, `PATH`, Homebrew, or standard Linux paths.
    pub fn discover() -> Result<Self> {
        let mut candidates: Vec<PathBuf> = Vec::new();

        if let Ok(env_dir) = std::env::var("KVIST_PG_BIN")
            && !env_dir.trim().is_empty()
        {
            candidates.push(PathBuf::from(env_dir));
        }

        if let Ok(path_var) = std::env::var("PATH") {
            for entry in std::env::split_paths(&path_var) {
                candidates.push(entry);
            }
        }

        // Common macOS Homebrew locations (newest first)
        for dir in [
            "/opt/homebrew/opt/postgresql@18/bin",
            "/opt/homebrew/opt/postgresql@17/bin",
            "/opt/homebrew/opt/postgresql@16/bin",
            "/opt/homebrew/opt/postgresql/bin",
            "/usr/local/opt/postgresql@18/bin",
            "/usr/local/opt/postgresql@17/bin",
            "/usr/local/opt/postgresql@16/bin",
            "/usr/local/bin",
        ] {
            candidates.push(PathBuf::from(dir));
        }

        // Common Ubuntu/Debian PostgreSQL locations (newest first)
        for ver in [18, 17, 16, 15] {
            candidates.push(PathBuf::from(format!("/usr/lib/postgresql/{ver}/bin")));
        }

        for dir in candidates {
            if let Some(found) = Self::from_bin_dir(&dir) {
                return Ok(found);
            }
        }

        Err(KvistError::Runtime(
            "could not find PostgreSQL binaries (`postgres`, `initdb`, `pg_ctl`). \
             Install PostgreSQL or set KVIST_PG_BIN."
                .into(),
        ))
    }

    fn from_bin_dir(dir: &Path) -> Option<Self> {
        let postgres = dir.join("postgres");
        let initdb = dir.join("initdb");
        let pg_ctl = dir.join("pg_ctl");

        if !postgres.is_file() || !initdb.is_file() || !pg_ctl.is_file() {
            return None;
        }

        let output = std::process::Command::new(&postgres)
            .arg("--version")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let version_string = String::from_utf8_lossy(&output.stdout).trim().to_string();

        let pg_dump = dir.join("pg_dump");
        let pg_dump = pg_dump.is_file().then_some(pg_dump);

        // Detect `pg_stat_statements` shared library across Homebrew (`../lib/postgresql/`)
        // and Debian/Ubuntu (`/usr/lib/postgresql/<N>/lib/`).
        let candidate_libs = [
            dir.parent().map(|p| p.join("lib").join("postgresql")),
            dir.parent().map(|p| p.join("lib")),
        ];
        let has_pg_stat_statements = candidate_libs.into_iter().flatten().any(|d| {
            d.join("pg_stat_statements.dylib").is_file()
                || d.join("pg_stat_statements.so").is_file()
        });

        Some(Self {
            bin_dir: dir.to_path_buf(),
            postgres,
            initdb,
            pg_ctl,
            pg_dump,
            has_pg_stat_statements,
            version_string,
        })
    }

    pub fn major_version(&self) -> String {
        // "postgres (PostgreSQL) 18.6 (Homebrew)" -> "18"
        for token in self.version_string.split_whitespace() {
            if let Some(first) = token.split('.').next()
                && !first.is_empty()
                && first.chars().all(|c| c.is_ascii_digit())
            {
                return first.to_string();
            }
        }
        "18".to_string()
    }
}
