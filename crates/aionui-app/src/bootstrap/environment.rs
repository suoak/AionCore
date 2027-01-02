//! Bootstrap layers shared by non-MCP subcommands.

use std::time::Instant;

use tracing::{info, warn};

use aionui_app::{AppConfig, ENCRYPTION_STDIN_ENV, EncryptionRoot, IdentityMode};
use aionui_db::Database;
use aionui_runtime::ShellProbeStatus;

use crate::cli::Cli;

use super::builtin_skills::materialize_builtin_skills;
use super::tracing_init::{LogGuards, init_tracing};
use super::work_dir::resolve_work_dir;
use super::{BootstrapError, BootstrapErrorCode};

/// Resolved environment needed by all non-MCP subcommands.
pub struct ServerEnvironment {
    /// Must be held alive for the process lifetime to flush log buffers.
    pub _log_guard: LogGuards,
    pub config: AppConfig,
    /// Cold-start phase timing, summarized once the server is ready.
    pub startup_timeline: crate::bootstrap::StartupTimeline,
}

/// Layer 1: Logging + config resolution.
///
/// Cheap, synchronous, no IO beyond creating the log directory.
/// All subcommands that need logging and config should call this first.
pub fn init_environment(
    cli: &Cli,
    merged_path: &str,
    startup_timeline: crate::bootstrap::StartupTimeline,
) -> Result<ServerEnvironment, BootstrapError> {
    // A custom --log-dir that cannot be created must not permanently brick
    // bootstrap (AIONUI-231): init_tracing falls back to the default dir.
    let default_log_dir = cli.data_dir.join("logs");
    let log_guard = init_tracing(cli.log_dir.as_deref(), &default_log_dir, cli.log_level.as_deref())?;

    info!(
        path_segments = merged_path.split(if cfg!(windows) { ';' } else { ':' }).count(),
        path_len = merged_path.len(),
        "startup: PATH ready"
    );

    // The login-shell PATH probe runs in `main`, before `init_tracing`, so its
    // own logging goes nowhere. Replay the outcome here: a probe that timed out
    // used to leave no trace on either log sink, which made a hung startup
    // indistinguishable from a crash (AIONUI-150). Status and duration only —
    // never the PATH itself.
    match aionui_runtime::login_shell_probe_report() {
        // A timed-out probe is the AIONUI-150 signature and must be visible at
        // production's default `info` threshold.
        Some(probe) if probe.status == ShellProbeStatus::TimedOut => warn!(
            probe_status = probe.status.as_str(),
            probe_elapsed_ms = probe.elapsed_ms,
            "startup: login-shell PATH probe timed out; continuing with the inherited PATH"
        ),
        Some(probe) => info!(
            probe_status = probe.status.as_str(),
            probe_elapsed_ms = probe.elapsed_ms,
            "startup: login-shell PATH probe finished"
        ),
        None => {}
    }

    let work_dir = resolve_work_dir(cli.work_dir.clone(), &cli.data_dir);

    // SAFETY: called before any service initialization; no concurrent reads.
    unsafe {
        std::env::set_var("AIONUI_WORK_DIR", &work_dir);
    }

    let mut identity_mode: IdentityMode = cli.identity_mode.into();
    if cli.local {
        identity_mode = IdentityMode::Local;
    }
    let bootstrap_secret = std::env::var("AIONCORE_BOOTSTRAP_SECRET")
        .ok()
        .filter(|secret| !secret.is_empty());
    validate_identity_environment(identity_mode, bootstrap_secret.as_deref())?;

    let local_api_secret = if identity_mode.is_local() && cli.command.is_none() {
        resolve_local_api_secret(std::env::var(aionui_auth::LOCAL_AUTH_STDIN_ENV).ok().as_deref(), || {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).map(|_| line)
        })?
    } else {
        None
    };

    // The keychain root rides on the line after the local API secret, so it is
    // only read when that handshake is active.
    let encryption_root = if local_api_secret.is_some() {
        resolve_encryption_root(std::env::var(ENCRYPTION_STDIN_ENV).ok().as_deref(), || {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).map(|_| line)
        })
    } else {
        None
    };

    let config = AppConfig {
        host: cli.host.clone(),
        port: cli.port,
        allowed_hosts: cli
            .allowed_hosts
            .iter()
            .cloned()
            .chain(std::env::var(aionui_auth::ALLOWED_HOSTS_ENV).ok())
            .collect(),
        data_dir: cli.data_dir.clone(),
        work_dir,
        app_version: cli.app_version.clone(),
        local: cli.local || identity_mode.is_local(),
        identity_mode,
        bootstrap_secret,
        local_api_secret,
        encryption_root,
        dump_prompts: cli.dump_prompts,
        recover_corrupted_database: cli.recover_corrupted_database,
    };
    info!(
        identity_mode = config.identity_mode.auth_label(),
        auth = if config.identity_mode.is_local() {
            "disabled"
        } else {
            "enabled"
        },
        bootstrap_secret_configured = config.bootstrap_secret.is_some(),
        local_api_secret_configured = config.local_api_secret.is_some(),
        keychain_encryption_root_provided = config.encryption_root.is_some(),
        "startup: identity mode resolved"
    );
    if cli.command.is_none() && aionui_auth::HostAllowlist::new(&config.host, &config.allowed_hosts).allows_any() {
        warn!(
            host = %config.host,
            "Host header allowlist is off (wildcard bind without --allowed-hosts, or '*'); \
             list the names this server is reached under to enable DNS-rebinding protection"
        );
    }
    if config.identity_mode.is_local() && config.local_api_secret.is_none() && cli.command.is_none() {
        warn!(
            "local API authentication is disabled: launcher did not provide a per-launch secret \
             (set {}=1 and write it to stdin); every loopback caller is treated as the desktop user",
            aionui_auth::LOCAL_AUTH_STDIN_ENV
        );
    }

    Ok(ServerEnvironment {
        _log_guard: log_guard,
        config,
        startup_timeline,
    })
}

/// Resolve the per-launch local API secret.
///
/// The launcher opts in with `AIONUI_LOCAL_AUTH_STDIN=1` and writes the secret
/// as the first stdin line, so it never appears on argv or in the environment
/// inherited by agent subprocesses. Opting in without a valid secret fails
/// startup closed rather than silently running unauthenticated.
fn resolve_local_api_secret(
    stdin_flag: Option<&str>,
    read_line: impl FnOnce() -> std::io::Result<String>,
) -> Result<Option<aionui_auth::LocalApiSecret>, BootstrapError> {
    if stdin_flag.map(str::trim) != Some("1") {
        return Ok(None);
    }
    let line = read_line().map_err(|error| {
        BootstrapError::new(
            BootstrapErrorCode::ConfigInvalid,
            "config.local_api_secret",
            "failed to read the local API secret from stdin",
        )
        .with_source(error)
    })?;
    aionui_auth::LocalApiSecret::parse(&line).map(Some).map_err(|error| {
        BootstrapError::new(
            BootstrapErrorCode::ConfigInvalid,
            "config.local_api_secret",
            "invalid local API secret on stdin",
        )
        .with_source(error)
    })
}

/// Read the desktop keychain copy of the storage-encryption root (E12-6).
///
/// Opt-in via `AIONUI_ENCRYPTION_STDIN=1`; the value is the stdin line after
/// the local API secret. Unlike the local API secret this fails *open*: a
/// missing or unreadable value only means Core keeps using the persisted
/// `users.encryption_secret`, which is always the source of truth, so no
/// stored ciphertext can become undecryptable.
fn resolve_encryption_root(
    stdin_flag: Option<&str>,
    read_line: impl FnOnce() -> std::io::Result<String>,
) -> Option<EncryptionRoot> {
    if stdin_flag.map(str::trim) != Some("1") {
        return None;
    }
    match read_line() {
        Ok(line) => {
            let root = EncryptionRoot::parse(&line);
            if root.is_none() {
                warn!(
                    "launcher opted into the keychain encryption root but sent an empty value; using the database secret"
                );
            }
            root
        }
        Err(error) => {
            warn!(%error, "failed to read the keychain encryption root from stdin; using the database secret");
            None
        }
    }
}

fn validate_identity_environment(
    identity_mode: IdentityMode,
    bootstrap_secret: Option<&str>,
) -> Result<(), BootstrapError> {
    if identity_mode == IdentityMode::AionPro && bootstrap_secret.is_none() {
        return Err(BootstrapError::new(
            BootstrapErrorCode::ConfigInvalid,
            "config.identity_mode",
            "AionPro identity mode requires AIONCORE_BOOTSTRAP_SECRET",
        ));
    }

    Ok(())
}

/// Layer 2: Materialize builtin skills + initialize the database.
///
/// Requires only `data_dir`. Subcommands that need persistent state
/// (database, skill files) should call this after `init_environment`.
pub async fn init_data_layer(config: &AppConfig) -> Result<Database, BootstrapError> {
    let boot = Instant::now();

    materialize_builtin_skills(&config.data_dir).await.map_err(|e| {
        BootstrapError::new(
            BootstrapErrorCode::DataInitFailed,
            "data.builtin_skills",
            "failed to initialize application data",
        )
        .with_source(e)
        .with_field("dataDir", config.data_dir.display().to_string())
    })?;
    info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: builtin skills materialized"
    );

    let db_path = config.database_path();
    aionui_db::maybe_copy_legacy_database(&db_path).map_err(|e| {
        BootstrapError::new(
            BootstrapErrorCode::DataInitFailed,
            "data.legacy_db",
            "failed to initialize application data",
        )
        .with_source(e)
        .with_field("databasePath", db_path.display().to_string())
    })?;
    info!("Initializing database at {}", db_path.display());
    let database = aionui_db::init_database_staged_with_options(
        &db_path,
        aionui_db::DatabaseInitOptions {
            recover_corrupted_database: config.recover_corrupted_database,
        },
    )
    .await
    .map_err(|e| database_init_bootstrap_error(e, &db_path))?;
    info!(elapsed_ms = boot.elapsed().as_millis(), "startup: database initialized");

    Ok(database)
}

/// Map a database init failure to the bootstrap boundary error.
///
/// For the downgrade stage (`database.newer_than_app`) the stderr line carries
/// both migration versions so the host and production logs can tell the user
/// which release the database requires, without exposing the raw source error.
fn database_init_bootstrap_error(error: aionui_db::DatabaseInitError, db_path: &std::path::Path) -> BootstrapError {
    let stage = error.stage();
    let source = error.into_source();
    let mut bootstrap_error = BootstrapError::new(
        BootstrapErrorCode::DataInitFailed,
        stage,
        "failed to initialize application data",
    )
    .with_field("databasePath", db_path.display().to_string());
    if let Some(db_version) = source.missing_migration_version() {
        bootstrap_error = bootstrap_error.with_field("dbMigrationVersion", db_version.to_string());
        if let Some(app_version) = aionui_db::latest_known_migration_version() {
            bootstrap_error = bootstrap_error.with_field("appMigrationVersion", app_version.to_string());
        }
    }
    bootstrap_error.with_source(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_stage_comes_from_db_boundary_error() {
        let err = aionui_db::DatabaseInitError::new(
            "database.migration",
            aionui_db::DbError::Migration(sqlx::migrate::MigrateError::VersionMismatch(42)),
        );

        assert_eq!(err.stage(), "database.migration");
    }

    #[test]
    fn database_schema_repair_stage_comes_from_db_boundary_error() {
        let err = aionui_db::DatabaseInitError::new(
            "database.schema_repair",
            aionui_db::DbError::Init("repair failed".into()),
        );

        assert_eq!(err.stage(), "database.schema_repair");
    }

    #[test]
    fn database_recoverable_corruption_stage_comes_from_db_boundary_error() {
        let err = aionui_db::DatabaseInitError::new(
            "database.recoverable_corruption",
            aionui_db::DbError::Migration(sqlx::migrate::MigrateError::ExecuteMigration(
                sqlx::Error::Protocol("database disk image is malformed".into()),
                13,
            )),
        );

        assert_eq!(err.stage(), "database.recoverable_corruption");
    }

    #[test]
    fn newer_than_app_stage_carries_migration_versions_on_stderr() {
        let err = aionui_db::DatabaseInitError::new(
            aionui_db::DATABASE_NEWER_THAN_APP_STAGE,
            aionui_db::DbError::Migration(sqlx::migrate::MigrateError::VersionMissing(39)),
        );

        let bootstrap = database_init_bootstrap_error(err, std::path::Path::new("/db/path/aionui-backend.db"));
        let line = bootstrap.stderr_line();
        assert!(
            line.starts_with("BOOTSTRAP_DATA_INIT_FAILED stage=database.newer_than_app"),
            "{line}"
        );
        assert!(line.contains("dbMigrationVersion=39"), "{line}");
        let app_version = aionui_db::latest_known_migration_version().unwrap();
        assert!(line.contains(&format!("appMigrationVersion={app_version}")), "{line}");
        // The raw sqlx message stays out of stderr (boundary contract).
        assert!(!line.contains("previously applied"), "{line}");
    }

    #[test]
    fn generic_database_failures_do_not_carry_migration_versions() {
        let err = aionui_db::DatabaseInitError::new(
            "database.migration",
            aionui_db::DbError::Migration(sqlx::migrate::MigrateError::VersionMismatch(7)),
        );

        let bootstrap = database_init_bootstrap_error(err, std::path::Path::new("/db/path/aionui-backend.db"));
        let line = bootstrap.stderr_line();
        assert!(
            line.starts_with("BOOTSTRAP_DATA_INIT_FAILED stage=database.migration"),
            "{line}"
        );
        assert!(!line.contains("MigrationVersion"), "{line}");
    }

    #[test]
    fn aionpro_identity_requires_bootstrap_secret() {
        let err = validate_identity_environment(IdentityMode::AionPro, None)
            .expect_err("AionPro startup must require bootstrap secret");

        assert_eq!(err.code(), BootstrapErrorCode::ConfigInvalid);
        assert_eq!(err.stage(), "config.identity_mode");
    }

    #[test]
    fn aionpro_identity_accepts_bootstrap_secret() {
        validate_identity_environment(IdentityMode::AionPro, Some("secret"))
            .expect("AionPro startup should accept configured bootstrap secret");
    }

    #[test]
    fn non_aionpro_identity_does_not_require_bootstrap_secret() {
        validate_identity_environment(IdentityMode::WebUi, None)
            .expect("WebUI startup should not require bootstrap secret");
        validate_identity_environment(IdentityMode::Local, None)
            .expect("local startup should not require bootstrap secret");
    }

    #[test]
    fn local_api_secret_is_opt_in_via_stdin_flag() {
        let unread = || -> std::io::Result<String> { panic!("stdin must not be read without the flag") };
        assert!(resolve_local_api_secret(None, unread).unwrap().is_none());
        assert!(resolve_local_api_secret(Some("0"), unread).unwrap().is_none());

        let secret = resolve_local_api_secret(Some("1"), || {
            Ok("abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG\n".to_owned())
        })
        .unwrap()
        .expect("secret");
        assert!(secret.matches("abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG"));
    }

    #[test]
    fn encryption_root_is_opt_in_and_fails_open() {
        let unread = || -> std::io::Result<String> { panic!("stdin must not be read without the flag") };
        assert!(resolve_encryption_root(None, unread).is_none());
        assert!(resolve_encryption_root(Some("0"), unread).is_none());

        let root = resolve_encryption_root(Some("1"), || Ok("  root-secret\n".to_owned())).expect("root");
        assert_eq!(root.expose(), "root-secret");
        assert_eq!(format!("{root:?}"), "EncryptionRoot(<redacted>)");

        assert!(resolve_encryption_root(Some("1"), || Ok("\n".to_owned())).is_none());
        assert!(resolve_encryption_root(Some("1"), || Err(std::io::Error::other("closed"))).is_none());
    }

    #[test]
    fn local_api_secret_flag_without_valid_secret_fails_closed() {
        assert!(resolve_local_api_secret(Some("1"), || Ok(String::new())).is_err());
        assert!(resolve_local_api_secret(Some("1"), || Ok("short\n".to_owned())).is_err());
        assert!(resolve_local_api_secret(Some("1"), || Err(std::io::Error::other("closed"))).is_err());
    }
}
