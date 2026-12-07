use anyhow::{Context, Result};
use jcode_sdk::{ConnectOptions, JcodeClient, UsageStatsQuery};
use std::path::PathBuf;

pub(super) fn run(
    json: bool,
    days: Option<u32>,
    session_ids: Vec<String>,
    by_session: bool,
    socket_path: Option<PathBuf>,
) -> Result<()> {
    let client = JcodeClient::connect(ConnectOptions {
        socket_path,
        client_name: "jcode-stats".into(),
        ensure_runtime: false,
        ..ConnectOptions::default()
    })
    .context("Could not connect to the running jcode harness")?;
    let stats = client.usage_stats(UsageStatsQuery {
        since_ms: days
            .map(|days| chrono::Utc::now().timestamp_millis() - i64::from(days) * 86_400_000),
        session_ids,
        group_by_session: by_session,
        ..UsageStatsQuery::default()
    })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
    } else if stats.total.requests == 0 {
        println!("No provider usage recorded for this selection.");
    } else {
        println!("Total: {}", stats.total);
        for row in stats.by_model {
            println!("  {}/{}: {}", row.provider, row.model, row.totals);
        }
        if by_session {
            println!("By session:");
            for row in stats.by_session {
                println!("  {}: {}", row.session_id, row.totals);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::cli::args::{Args, Command};
    use clap::{CommandFactory, FromArgMatches};

    #[test]
    fn stats_api_socket_does_not_override_the_native_socket_option() {
        let matches = Args::command()
            .try_get_matches_from([
                "jcode",
                "--socket",
                "native.sock",
                "stats",
                "--json",
                "--api-socket",
                "api.sock",
            ])
            .unwrap();
        assert_eq!(
            matches.get_one::<String>("socket").map(String::as_str),
            Some("native.sock")
        );
        let args = Args::from_arg_matches(&matches).unwrap();
        match args.command {
            Some(Command::Stats {
                json, api_socket, ..
            }) => {
                assert!(json);
                assert_eq!(
                    api_socket.as_deref(),
                    Some(std::path::Path::new("api.sock"))
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
