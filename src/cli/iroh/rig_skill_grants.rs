//! `$JCODE_HOME/iroh/rig-skill-grants.json`: which owner-device key may
//! install OpenRig skills or merge managed guidance for a seat.
//!
//! ```json
//! [{"peer": "<endpoint id>", "seat": "<seat id>", "generation": "<generation>",
//!   "root": "/canonical/absolute/root", "allow_agents_merge": true}]
//! ```
//!
//! Without the file, owner devices get the plain bridge and no
//! `rig_skill_install_v1`. With it, the file is read again for every install,
//! and a file that does not parse refuses every install.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use iroh::EndpointId;
use jcode_harness_api_server::{RigSkillAccess, RigSkillGrant};
use serde::{Deserialize, Deserializer};

const FILE: &str = "rig-skill-grants.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    peer: String,
    #[serde(default, alias = "rig")]
    rig_id: Option<String>,
    seat: String,
    #[serde(default, deserialize_with = "present_generation")]
    generation: Option<String>,
    #[serde(default)]
    seat_scoped: bool,
    root: PathBuf,
    #[serde(default)]
    allow_agents_merge: bool,
}

fn present_generation<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// Skill installs for an authenticated owner-device `peer`, or `None` when
/// this daemon grants no installs at all.
pub(super) fn access(dir: &Path, peer: EndpointId) -> Option<RigSkillAccess> {
    let path = dir.join(FILE);
    if !cfg!(unix) || std::fs::symlink_metadata(&path).is_err() {
        return None;
    }
    Some(RigSkillAccess::new(
        peer.to_string(),
        Box::new(move || load(&path)),
    ))
}

fn load(path: &Path) -> Result<Vec<RigSkillGrant>> {
    let text = read_private(path).with_context(|| format!("read {}", path.display()))?;
    parse(&text).with_context(|| format!("parse {}", path.display()))
}

/// The grant file is a trust boundary: only a regular file of this user that
/// nobody else can read or write counts, opened without following a link.
#[cfg(unix)]
fn read_private(path: &Path) -> Result<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const MAX_BYTES: u64 = 256 * 1024;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "not a regular file");
    ensure!(
        meta.uid() == jcode_sys::geteuid(),
        "not owned by the daemon user"
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "group or others can access it, chmod 600"
    );
    ensure!(meta.len() <= MAX_BYTES, "larger than {MAX_BYTES} bytes");
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_BYTES,
        "larger than {MAX_BYTES} bytes"
    );
    Ok(text)
}

#[cfg(not(unix))]
fn read_private(_: &Path) -> Result<String> {
    anyhow::bail!("rig skill grants are supported only on Unix")
}

fn parse(text: &str) -> Result<Vec<RigSkillGrant>> {
    let entries: Vec<Entry> = serde_json::from_str(text)?;
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            let peer = entry
                .peer
                .parse::<EndpointId>()
                .with_context(|| format!("grant {index}: invalid peer endpoint ID"))?;
            ensure!(
                entry.root.is_absolute(),
                "grant {index}: root must be an absolute path"
            );
            if let Some(rig_id) = &entry.rig_id {
                ensure!(
                    !rig_id.is_empty()
                        && rig_id.len() <= 256
                        && !rig_id.chars().any(char::is_control),
                    "grant {index}: invalid rig_id"
                );
            }
            let peer = peer.to_string();
            let grant = if entry.seat_scoped {
                ensure!(
                    entry.generation.is_none(),
                    "grant {index}: seat_scoped forbids generation"
                );
                let rig_id = entry
                    .rig_id
                    .with_context(|| format!("grant {index}: seat_scoped requires rig_id"))?;
                RigSkillGrant::new_seat_scoped(peer, rig_id, entry.seat, entry.root)
            } else {
                let generation = entry
                    .generation
                    .with_context(|| format!("grant {index}: missing generation"))?;
                let grant = RigSkillGrant::new(peer, entry.seat, generation, entry.root);
                match entry.rig_id {
                    Some(rig_id) => grant.with_rig(rig_id),
                    None => grant,
                }
            };
            Ok(if entry.allow_agents_merge {
                grant.with_agents_merge()
            } else {
                grant
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_name_the_peer_in_its_transport_form_and_refuse_bad_entries() {
        let id = iroh::SecretKey::generate().public();
        let text = format!(r#"[{{"peer":"{id}","seat":"s","generation":"g1","root":"/srv/b"}}]"#);
        assert_eq!(
            parse(&text).unwrap(),
            vec![RigSkillGrant::new(
                id.to_string(),
                "s".into(),
                "g1".into(),
                "/srv/b".into()
            )]
        );
        for bad in [
            r#"[{"peer":"nope","seat":"s","generation":"g","root":"/r"}]"#.to_string(),
            format!(r#"[{{"peer":"{id}","seat":"s","generation":"g","root":"rel"}}]"#),
            format!(
                r#"[{{"peer":"{id}","seat":"s","generation":"g","root":"/r","role":"owner"}}]"#
            ),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn seat_scoped_grants_require_explicit_opt_in_and_no_generation_field() {
        use serde_json::json;

        let id = iroh::SecretKey::generate().public().to_string();
        let base = json!({"peer": id, "rig_id": "rig", "seat": "s", "root": "/srv/b"});
        let parse_entry = |entry| parse(&json!([entry]).to_string());
        let mut pinned = base.clone();
        pinned["generation"] = json!("g1");
        assert_eq!(
            parse_entry(pinned).unwrap(),
            vec![
                RigSkillGrant::new(id.clone(), "s".into(), "g1".into(), "/srv/b".into())
                    .with_rig("rig".into())
            ]
        );

        let mut durable = base.clone();
        durable["seat_scoped"] = json!(true);
        let expected =
            RigSkillGrant::new_seat_scoped(id, "rig".into(), "s".into(), "/srv/b".into());
        assert_eq!(
            parse_entry(durable.clone()).unwrap(),
            vec![expected.clone()]
        );
        durable["allow_agents_merge"] = json!(true);
        assert_eq!(
            parse_entry(durable.clone()).unwrap(),
            vec![expected.with_agents_merge()]
        );

        assert!(parse_entry(base.clone()).is_err());
        for (key, value) in [
            ("rig_id", json!(null)),
            ("rig_id", json!("")),
            ("generation", json!("g1")),
            ("generation", json!(null)),
            ("seat_scoped", json!(false)),
            ("seat_scoped", json!("true")),
        ] {
            let mut invalid = durable.clone();
            invalid[key] = value;
            assert!(parse_entry(invalid.clone()).is_err(), "{invalid}");
        }
        let mut missing_rig = durable;
        missing_rig.as_object_mut().unwrap().remove("rig_id");
        assert!(parse_entry(missing_rig).is_err());
        let mut null_generation = base;
        null_generation["generation"] = json!(null);
        assert!(parse_entry(null_generation).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_a_private_regular_grant_file_is_read() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("grants");
        std::fs::write(&file, "[]").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load(&file).unwrap(), Vec::new());
        let link = temp.path().join(FILE);
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(
            load(&link).is_err(),
            "a link to a grant file must not count"
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(
            load(&file).is_err(),
            "a group-readable grant file must not count"
        );
    }
}
