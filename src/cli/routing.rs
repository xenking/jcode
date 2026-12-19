//! `jcode routing`: the routing policy as configured, and the intents a human
//! sets from outside any session.

use anyhow::{Context, Result, bail};
use jcode_routing_policy::config::RoutingMode;
use jcode_routing_policy::state::{PaidEntry, RoutingState, parse_duration_secs};
use jcode_routing_policy::{AccountId, DeadlineKind, Policy, Priority, account_capacity};

use super::args::RoutingCommand;

const DEFAULT_HOLD_SECS: u64 = 4 * 3_600;
const DEFAULT_ACK_SECS: u64 = 30 * 60;

pub(crate) fn run(action: RoutingCommand) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    match action {
        RoutingCommand::Status { json } => status(json, now),
        RoutingCommand::Paid { mode } => {
            let entry = match mode.trim() {
                "auto" => PaidEntry::Auto,
                "off" => PaidEntry::Off,
                raw => PaidEntry::Allow {
                    until: now + secs(raw)?,
                },
            };
            crate::routing_state::update(now, |state| state.set_paid(Some(entry)))?;
            println!("paid: {}", describe_paid(Some(entry), now));
            Ok(())
        }
        RoutingCommand::Hold { account, duration } => {
            if account == "off" {
                crate::routing_state::update(now, |state| state.set_hold(None))?;
                println!("hold cleared");
                return Ok(());
            }
            let account = known_account(&account)?;
            let until = now
                + duration
                    .as_deref()
                    .map_or(Ok(DEFAULT_HOLD_SECS as i64), secs)?;
            crate::routing_state::update(now, |state| state.set_hold(Some((&account, until))))?;
            println!("holding {} for {}", named(&account), until_text(until, now));
            Ok(())
        }
        RoutingCommand::Ack { account, duration } => {
            let account = known_account(&account)?;
            let until = now
                + duration
                    .as_deref()
                    .map_or(Ok(DEFAULT_ACK_SECS as i64), secs)?;
            crate::routing_state::update(now, |state| state.ack(&account, until))?;
            println!(
                "spending past ask limits on {} for {}",
                named(&account),
                until_text(until, now)
            );
            Ok(())
        }
        RoutingCommand::Unstick => {
            crate::routing_state::update(now, |state| state.unstick(None, now))?;
            println!("hold cleared");
            Ok(())
        }
        RoutingCommand::Multiplier {
            account,
            multiplier,
        } => {
            let account = known_account(&account)?;
            let value = match multiplier.trim() {
                "auto" => None,
                raw => {
                    let number = raw
                        .strip_suffix('x')
                        .or_else(|| raw.strip_suffix('X'))
                        .unwrap_or(raw);
                    let value = number.parse::<f64>().with_context(|| {
                        format!("`{raw}` is not a multiplier like 20x, 5 or auto")
                    })?;
                    if !(value.is_finite() && value > 0.0) {
                        bail!("multiplier must be a positive number");
                    }
                    Some(value)
                }
            };
            crate::routing_accounts::set_multiplier(account.as_str(), value)?;
            match value {
                Some(value) => {
                    println!("{}: multiplier {}x", named(&account), number_text(value))
                }
                None => println!("{}: multiplier auto", named(&account)),
            }
            Ok(())
        }
    }
}

/// An account as people read it: its icon first, then the id.
fn named(account: impl std::fmt::Display) -> String {
    let id = account.to_string();
    match crate::routing_accounts::resolved_account_icon(&id) {
        Some(icon) => format!("{icon} {id}"),
        None => id,
    }
}

fn secs(raw: &str) -> Result<i64> {
    parse_duration_secs(raw)
        .map(|secs| secs as i64)
        .with_context(|| format!("`{raw}` is not a duration like 30m, 2h, 1h30m or 1d"))
}

/// Intents may only name accounts the policy knows, so a typo cannot hold nothing.
fn known_account(raw: &str) -> Result<AccountId> {
    let id = AccountId::parse(raw).with_context(|| format!("`{raw}` is not an account id"))?;
    if crate::routing_accounts::routing()
        .account(id.as_str(), |_| Some(()))
        .is_none()
    {
        bail!("`{id}` is not a routed account (saved logins the pool excludes are not)");
    }
    Ok(id)
}

fn status(json: bool, now: i64) -> Result<()> {
    let config = crate::config::config();
    let routing = crate::routing_accounts::routing();
    let policy = Policy::from_config(&routing, &config.egress);
    let snapshot = policy
        .as_ref()
        .map_or_else(jcode_routing_policy::Snapshot::default, |policy| {
            crate::routing_meters::snapshot(policy, now)
        });
    let mut state = crate::routing_state::load();
    state.prune(now);
    let manual = !crate::auth::account_pool::AccountPool::load().auto_switch();
    // Retired keys are ignored; this output and the daemon log are where they are named.
    let notes: Vec<String> = config
        .routing
        .retired_keys()
        .into_iter()
        .chain(config.cache.retired_keys())
        .collect();
    if json {
        let mut status = status_json(config.routing.mode, &policy, &snapshot, &state, now);
        status["manual"] = manual.into();
        status["notes"] = notes.into();
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    let mode = match config.routing.mode {
        RoutingMode::Off => "off",
        RoutingMode::Shadow => "shadow (decisions logged, not applied)",
        RoutingMode::Auto => "auto",
    };
    println!("mode: {mode}");
    if manual {
        println!("auto-switch: off (Accounts page): no session moves without you");
    }
    for note in &notes {
        println!("config note: {note}");
    }
    let policy = match policy {
        Ok(policy) => policy,
        Err(errors) => {
            println!("config problems:");
            for error in errors {
                println!("  - {error}");
            }
            return Ok(());
        }
    };
    let default_paid = match policy.paid {
        jcode_routing_policy::config::PaidMode::Auto => "auto",
        jcode_routing_policy::config::PaidMode::Off => "off",
    };
    match state.paid {
        Some(entry) => println!(
            "paid: {} (config {default_paid})",
            describe_paid(Some(entry), now)
        ),
        None => println!("paid: {default_paid}"),
    }
    if let Some(hold) = &state.hold {
        println!(
            "hold: {} for {}",
            named(&hold.account),
            until_text(hold.until, now)
        );
    }
    for ack in &state.acks {
        println!(
            "ack: {} for {}",
            named(&ack.account),
            until_text(ack.until, now)
        );
    }
    let saved = crate::routing_view::current_saved_accounts();
    let title_of = |id: &str| {
        saved
            .iter()
            .find(|account| account.id == id)
            .map(|account| account.display_name.clone())
    };
    if policy.accounts.is_empty() {
        println!("no saved accounts: log in to add one");
    }
    for account in &policy.accounts {
        let capacity = account_capacity(&snapshot, account, None, None, now);
        let title = title_of(account.id.as_str())
            .map(|title| format!(" ({title})"))
            .unwrap_or_default();
        let mut line = format!(
            "  {}{}  {:?}  priority {}  on limit {:?}",
            named(&account.id),
            title,
            account.kind,
            priority_text(&account.priority),
            account.on_limit
        );
        // Lowercase the words, never the account name the user typed.
        let line_head = format!("  {}{}", named(&account.id), title);
        line = format!("{line_head}{}", line[line_head.len()..].to_lowercase());
        if !account.models.is_empty() {
            line.push_str(&format!("  models {}", account.models.len()));
        }
        if let Some(egress) = &account.egress {
            line.push_str(&format!("  via {egress}"));
        }
        line.push_str(&format!(
            "  multiplier {}",
            number_text(capacity.multiplier)
        ));
        line.push_str(&format!(
            "  scale {} usd/% {}",
            number_text(capacity.effective_scale),
            capacity.scale_source.describe()
        ));
        match capacity.room_units {
            Some(room) => line.push_str(&format!("  room {} units", number_text(room))),
            None => line.push_str("  room unknown"),
        }
        match (capacity.deadline, capacity.deadline_kind) {
            (Some(at), kind) => {
                let kind = match kind {
                    Some(DeadlineKind::Grant) => "grant",
                    Some(DeadlineKind::Reset) => "reset",
                    None => "deadline",
                };
                line.push_str(&format!("  deadline {kind} in {}", until_text(at, now)));
            }
            (None, _) => line.push_str("  deadline unknown"),
        }
        line.push_str(if capacity.use_or_lose {
            "  use-or-lose yes"
        } else {
            "  use-or-lose no"
        });
        println!("{line}");
    }
    for budget in &policy.budgets {
        let limit = match budget.unit {
            jcode_routing_policy::config::Unit::Usd => format!("${}", budget.limit),
            jcode_routing_policy::config::Unit::Percent => format!("{}%", budget.limit),
            jcode_routing_policy::config::Unit::Credits => format!("{} credits", budget.limit),
            jcode_routing_policy::config::Unit::Tokens => format!("{} tokens", budget.limit),
        };
        println!(
            "  budget {}: {limit} per {}, then {}",
            budget.name,
            budget.window,
            format!("{:?}", budget.action).to_lowercase()
        );
    }
    Ok(())
}

fn status_json(
    mode: RoutingMode,
    policy: &Result<Policy, Vec<jcode_routing_policy::PolicyError>>,
    snapshot: &jcode_routing_policy::Snapshot,
    state: &RoutingState,
    now: i64,
) -> serde_json::Value {
    let problems: Vec<String> = match policy {
        Ok(_) => Vec::new(),
        Err(errors) => errors.iter().map(ToString::to_string).collect(),
    };
    let saved = crate::routing_view::current_saved_accounts();
    let accounts: Vec<serde_json::Value> = policy
        .as_ref()
        .map(|policy| {
            policy
                .accounts
                .iter()
                .map(|account| {
                    let capacity = account_capacity(snapshot, account, None, None, now);
                    serde_json::json!({
                        "id": account.id.as_str(),
                        "icon": crate::routing_accounts::resolved_account_icon(account.id.as_str()),
                        "display_name": saved
                            .iter()
                            .find(|saved| saved.id == account.id.as_str())
                            .map(|saved| saved.display_name.as_str()),
                        "kind": format!("{:?}", account.kind).to_lowercase(),
                        "priority": priority_text(&account.priority),
                        "egress": account.egress,
                        "on_limit": format!("{:?}", account.on_limit).to_lowercase(),
                        "multiplier": capacity.multiplier,
                        "scale": capacity.effective_scale,
                        "measured_scale": capacity.measured_scale,
                        "scale_source": capacity.scale_source.describe(),
                        "room_units": capacity.room_units,
                        "deadline_at": capacity.deadline,
                        "deadline_kind": capacity.deadline_kind.map(|kind| match kind {
                            DeadlineKind::Reset => "reset",
                            DeadlineKind::Grant => "grant",
                        }),
                        "absorb_units": capacity.absorb_units,
                        "use_or_lose": capacity.use_or_lose,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::json!({
        "mode": mode,
        "problems": problems,
        "accounts": accounts,
        "intents": state,
        "now": now,
    })
}

fn priority_text(priority: &Priority) -> String {
    match priority {
        Priority::Flat(priority) => priority.to_string(),
        Priority::ByClass { classes, default } => {
            let mut parts: Vec<String> = classes
                .iter()
                .map(|(class, p)| format!("{class}={p}"))
                .collect();
            if let Some(default) = default {
                parts.push(format!("default={default}"));
            }
            parts.join(",")
        }
    }
}

fn number_text(value: f64) -> String {
    if !value.is_finite() {
        return "?".into();
    }
    if (value - value.round()).abs() < 0.005 {
        format!("{value:.0}")
    } else if value.abs() < 10.0 {
        format!("{value:.2}")
    } else {
        format!("{value:.1}")
    }
}

fn describe_paid(entry: Option<PaidEntry>, now: i64) -> String {
    match entry {
        None | Some(PaidEntry::Auto) => "auto".into(),
        Some(PaidEntry::Off) => "off".into(),
        Some(PaidEntry::Allow { until }) => format!("allowed for {}", until_text(until, now)),
    }
}

fn until_text(until: i64, now: i64) -> String {
    let minutes = ((until - now).max(0) + 59) / 60;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lone_account_is_named_without_an_icon() {
        assert_eq!(super::named("claude:claude-fox"), "claude:claude-fox");
    }
}
