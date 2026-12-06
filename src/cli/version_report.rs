use anyhow::Result;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(in crate::cli::commands) struct VersionReport {
    pub(in crate::cli::commands) boundary_reload_v1: bool,
    pub(in crate::cli::commands) blocking_card_handoff_v1: bool,
    pub(in crate::cli::commands) version: String,
    pub(in crate::cli::commands) semver: String,
    pub(in crate::cli::commands) base_semver: String,
    pub(in crate::cli::commands) update_semver: String,
    pub(in crate::cli::commands) git_hash: String,
    pub(in crate::cli::commands) git_tag: String,
    pub(in crate::cli::commands) build_time: String,
    pub(in crate::cli::commands) git_date: String,
    pub(in crate::cli::commands) release_build: bool,
}

pub(in crate::cli::commands) fn run_version_command(emit_json: bool) -> Result<()> {
    let report = VersionReport {
        boundary_reload_v1: true,
        blocking_card_handoff_v1: true,
        version: jcode_build_meta::version().to_string(),
        semver: jcode_build_meta::semver().to_string(),
        base_semver: jcode_build_meta::base_semver().to_string(),
        update_semver: jcode_build_meta::update_semver().to_string(),
        git_hash: jcode_build_meta::git_hash().to_string(),
        git_tag: jcode_build_meta::git_tag().to_string(),
        build_time: crate::build::current_binary_build_time_string()
            .unwrap_or_else(|| "unknown".to_string()),
        git_date: jcode_build_meta::git_date().to_string(),
        release_build: jcode_build_meta::is_release_build(),
    };

    if emit_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("version\t{}", report.version);
        println!("semver\t{}", report.semver);
        println!("base_semver\t{}", report.base_semver);
        println!("update_semver\t{}", report.update_semver);
        println!("git_hash\t{}", report.git_hash);
        println!("git_tag\t{}", report.git_tag);
        println!("build_time\t{}", report.build_time);
        println!("git_date\t{}", report.git_date);
        println!("release_build\t{}", report.release_build);
    }

    Ok(())
}
