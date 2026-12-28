//! One owner process per edit, usable before a Gateway exists. It never binds
//! client sockets and never sends profile paths to a running service.
use super::{FileConfig, Transport, owner_uid, trusted, valid_name, validate};
use crate::gateway::client_config;
use anyhow::{Result, ensure};
use phone_mcp_core::{
    desktop::{MAX_REPLY, RouteDraft, SetupOutcome as Outcome, SetupReply, SetupRequest},
    pqc::{create_private_dir_all, write_secret_file},
};
use std::{
    fs,
    io::{self, BufRead, Read},
    os::unix::fs::MetadataExt,
    path::Path,
};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value, value};

type Edit<T> = std::result::Result<T, Outcome>;
const LIMIT: u64 = 64 * 1024;

fn parse(raw: &str) -> Edit<FileConfig> {
    toml::from_str(raw).map_err(|_| Outcome::InvalidConfig)
}

fn list(file: &FileConfig) -> Edit<Vec<RouteDraft>> {
    file.route
        .iter()
        .map(|entry| {
            Ok(RouteDraft {
                name: entry.name.clone(),
                profile: entry
                    .profile
                    .to_str()
                    .ok_or(Outcome::InvalidConfig)?
                    .to_owned(),
                client_uid: entry.client_uid,
                adb: matches!(entry.transport, Transport::Adb),
                lan_discovery: entry.lan_discovery,
                lan_fallback: entry.lan_fallback.clone(),
                act: entry.access.is_some_and(|role| role.allows_act()),
                auto_renew: entry.auto_renew,
            })
        })
        .collect()
}

fn read(path: &Path) -> Edit<Option<String>> {
    if !path.try_exists().map_err(|_| Outcome::StorageFailure)? {
        if path.is_symlink() {
            return Err(Outcome::InvalidConfig);
        }
        return Ok(None);
    }
    trusted(path, true).map_err(|_| Outcome::InvalidConfig)?;
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_REPLY as u64 + 1).read_to_string(&mut text))
        .map_err(|_| Outcome::StorageFailure)?;
    if text.len() > MAX_REPLY {
        return Err(Outcome::InvalidConfig);
    }
    Ok(Some(text))
}

fn set_field(row: &mut Table, key: &str, next: impl Into<Value>) {
    let mut next = next.into();
    if let Some(previous) = row.get(key).and_then(Item::as_value) {
        // toml_edit stores trailing comments and spacing on the value.
        next.decor_mut().clone_from(previous.decor());
    }
    row[key] = Item::Value(next);
}

fn modify(raw: &str, drafts: &[RouteDraft], req: SetupRequest) -> Edit<String> {
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|_| Outcome::InvalidConfig)?;
    if drafts.is_empty() {
        doc["route"] = Item::ArrayOfTables(ArrayOfTables::new());
    }
    // Preserve comments, optional ADB device selection, and unrelated entries.
    let tables = doc["route"]
        .as_array_of_tables_mut()
        .ok_or(Outcome::InvalidConfig)?;
    let find = |name: &str| {
        drafts
            .iter()
            .position(|v| v.name == name)
            .ok_or(Outcome::UnknownRoute)
    };
    match req {
        SetupRequest::RemoveRoute { route } => {
            tables.remove(find(&route)?);
        }
        SetupRequest::SaveRoute {
            original,
            mut route,
        } => {
            if !valid_name(&route.name)
                || route.client_uid == 0
                || route.profile.trim().is_empty()
                || route.profile.chars().any(char::is_control)
            {
                return Err(Outcome::InvalidRoute);
            }
            let index = original.as_deref().map(find).transpose()?;
            if drafts
                .iter()
                .enumerate()
                .any(|(i, other)| Some(i) != index && route.name == other.name)
            {
                return Err(Outcome::Duplicate);
            }
            let index = index.unwrap_or_else(|| {
                tables.push(Table::new());
                tables.len() - 1
            });
            let row = tables.get_mut(index).ok_or(Outcome::InvalidConfig)?;
            route.clear_inherited_fallback(drafts.get(index));
            if let Some(target) = route.lan_fallback {
                set_field(row, "lan_fallback", target.to_string());
            } else {
                row.remove("lan_fallback");
            }
            if !route.adb
                || drafts
                    .get(index)
                    .is_some_and(|d| d.profile != route.profile)
            {
                row.remove("serial");
                row.remove("usb_serial");
            }
            // A replacement identity must opt in to displaying its screen again.
            if !route.act
                || drafts.get(index).is_some_and(|d| {
                    !d.act || d.profile != route.profile || d.client_uid != route.client_uid
                })
            {
                row.remove("auto_preview");
            }
            set_field(row, "name", route.name);
            set_field(row, "profile", route.profile);
            set_field(row, "client_uid", i64::from(route.client_uid));
            set_field(row, "access", if route.act { "act" } else { "readonly" });
            set_field(row, "transport", if route.adb { "adb" } else { "direct" });
            if route.lan_discovery || row.contains_key("lan_discovery") {
                set_field(row, "lan_discovery", route.lan_discovery);
            }
            set_field(row, "auto_renew", route.auto_renew);
        }
        _ => return Err(Outcome::InvalidRoute),
    }
    if tables.is_empty() {
        doc["route"] = value(toml_edit::Array::new());
    }
    Ok(doc.to_string())
}

fn lock_directory(path: &Path) -> Edit<fs::File> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir_all(parent).map_err(|_| Outcome::StorageFailure)?;
    let dir = fs::File::open(parent).map_err(|_| Outcome::StorageFailure)?;
    let meta = dir.metadata().map_err(|_| Outcome::StorageFailure)?;
    if meta.uid() != owner_uid() || meta.mode() & 0o022 != 0 {
        return Err(Outcome::StorageFailure);
    }
    dir.try_lock().map_err(|_| Outcome::StorageFailure)?;
    Ok(dir)
}

// Run exclusively as the desktop owner. No device identifiers go through
// the control socket, the client export or the command line.
pub(crate) async fn prefer_usb(path: &Path, name: &str) -> Result<()> {
    ensure!(
        owner_uid() != 0,
        "run Gateway as the signed-in desktop user"
    );
    trusted(path, true)?;
    let path = &path.canonicalize()?;
    let read_config = || {
        read(path)
            .ok()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("cannot read private Gateway configuration"))
    };
    let original = read_config()?;
    let parse_config =
        || parse(&original).map_err(|_| anyhow::anyhow!("invalid Gateway configuration"));
    let routes = validate(path, parse_config()?)?;
    let profile = routes
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown Gateway route"))?;
    ensure!(
        profile.forward.is_some(),
        "USB preference requires an ADB route"
    );
    ensure!(
        !profile.path.with_file_name("desktop-paused").try_exists()?,
        "resume the route before checking its phone"
    );
    let hardware = crate::adb::usb::verify_attached(&profile.config).await?;
    let _lock =
        lock_directory(path).map_err(|_| anyhow::anyhow!("Gateway configuration is busy"))?;
    ensure!(
        read_config()? == original,
        "Gateway configuration changed during verification"
    );
    let mut file = parse_config()?;
    let index = file
        .route
        .iter()
        .position(|r| r.name == name)
        .ok_or_else(|| anyhow::anyhow!("Gateway route changed"))?;
    file.route[index].usb_serial = Some(hardware.clone());
    let current = validate(path, file)?;
    let route = &current[index];
    ensure!(
        route.uid == profile.uid
            && route.path == profile.path
            && route.config == profile.config
            && route.access == profile.access
            && route.forward.is_some()
            && !route.path.with_file_name("desktop-paused").try_exists()?,
        "route changed during verification"
    );
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid Gateway configuration"))?;
    let table = doc
        .get_mut("route")
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|rows| rows.get_mut(index))
        .ok_or_else(|| anyhow::anyhow!("missing route table"))?;
    set_field(table, "usb_serial", hardware);
    let next = doc.to_string();
    ensure!(
        next.len() <= MAX_REPLY && read_config()? == original,
        "cannot update Gateway configuration"
    );
    if original != next {
        write_secret_file(path, next.as_bytes())?;
    }
    Ok(())
}

// Live control accepts only a boolean. Resolve the route against the current
// owner file under the same lock as the offline editor, never a client path.
pub(crate) fn set_auto_preview(profile: &super::Profile, enabled: bool) -> Edit<()> {
    let path = &profile.gateway_path;
    let _lock = lock_directory(path)?;
    let raw = read(path)?.ok_or(Outcome::InvalidConfig)?;
    let file = parse(&raw)?;
    let index = file
        .route
        .iter()
        .position(|r| r.name == profile.name)
        .ok_or(Outcome::UnknownRoute)?;
    let routes = validate(path, file).map_err(|_| Outcome::ProfileRejected)?;
    let current = &routes[index];
    if !current.access.allows_act() || current.uid != profile.uid || current.path != profile.path {
        return Err(Outcome::InvalidRoute);
    }
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|_| Outcome::InvalidConfig)?;
    let table = doc
        .get_mut("route")
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|tables| tables.get_mut(index))
        .ok_or(Outcome::InvalidConfig)?;
    set_field(table, "auto_preview", enabled);
    let next = doc.to_string();
    if next.len() > MAX_REPLY || read(path)?.as_ref() != Some(&raw) {
        return Err(Outcome::StorageFailure);
    }
    write_secret_file(path, next.as_bytes()).map_err(|_| Outcome::StorageFailure)
}

fn execute(path: &Path, request: SetupRequest) -> Edit<SetupReply> {
    if owner_uid() == 0 || path.file_name().is_none() {
        return Err(Outcome::InvalidConfig);
    }
    let editing = matches!(
        request,
        SetupRequest::RemoveRoute { .. } | SetupRequest::SaveRoute { .. }
    );
    let _lock = editing.then(|| lock_directory(path)).transpose()?;
    let initial = read(path)?;
    let raw = initial.as_deref().unwrap_or("route = []\n");
    let mut file = parse(raw)?;
    let mut reply = SetupReply {
        routes: list(&file)?,
        outcome: Outcome::Ok,
        export: None,
    };
    match request {
        SetupRequest::List => {}
        SetupRequest::Export { route } => {
            file.route.retain(|entry| entry.name == route);
            if file.route.len() != 1 {
                return Err(Outcome::UnknownRoute);
            }
            let profiles = validate(path, file).map_err(|_| Outcome::ProfileRejected)?;
            let json =
                client_config(&profiles, profiles[0].uid).map_err(|_| Outcome::Unavailable)?;
            reply.export =
                Some(serde_json::to_string_pretty(&json).map_err(|_| Outcome::Unavailable)?);
        }
        edit => {
            let next = modify(raw, &reply.routes, edit)?;
            let file = parse(&next)?;
            reply.routes = list(&file)?;
            // Use exactly the same role, PKI, UID binding, and transport checks as startup.
            validate(path, file).map_err(|_| Outcome::ProfileRejected)?;
            if next.len() > MAX_REPLY || read(path)? != initial {
                return Err(Outcome::StorageFailure);
            }
            write_secret_file(path, next.as_bytes()).map_err(|_| Outcome::StorageFailure)?;
        }
    }
    Ok(reply)
}

pub(crate) fn configure(path: &Path) -> Result<()> {
    let mut line = Vec::new();
    io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.len() as u64 <= LIMIT,
        "configuration request too large"
    );
    let req = serde_json::from_slice(&line)
        .map_err(|_| anyhow::anyhow!("invalid configuration request"))?;
    let path = std::path::absolute(path)?;
    let reply = execute(&path, req).unwrap_or_else(|outcome| SetupReply {
        routes: Vec::new(),
        outcome,
        export: None,
    });
    let json = serde_json::to_string(&reply)?;
    ensure!(json.len() <= MAX_REPLY, "configuration response too large");
    println!("{json}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_cannot_follow_a_different_profile_or_uid() {
        let raw = r#"[[route]]
name = "office"
profile = "phone/proxy.toml"
client_uid = 42
transport = "adb"
lan_fallback = "192.168.16.42"
"#;
        let drafts = list(&parse(raw).unwrap()).unwrap();
        let updated = |route| {
            let next = modify(
                raw,
                &drafts,
                SetupRequest::SaveRoute {
                    original: Some("office".into()),
                    route,
                },
            )
            .unwrap();
            parse(&next).unwrap().route[0].lan_fallback.clone()
        };
        let mut draft = drafts[0].clone();
        draft.name = "renamed".into();
        assert_eq!(updated(draft.clone()), draft.lan_fallback);
        draft.client_uid += 1;
        assert_eq!(updated(draft), None);
        let mut draft = drafts[0].clone();
        draft.profile = "other/proxy.toml".into();
        assert_eq!(updated(draft), None);
    }

    #[test]
    fn preview_opt_in_only_survives_edits_to_the_same_act_identity() {
        let raw = r#"[[route]]
name = "one"
profile = "a/proxy.toml"
client_uid = 42
access = "act"
transport = "adb"
auto_preview = true
"#;
        let drafts = list(&parse(raw).unwrap()).unwrap();
        let updated = |route| {
            let next = modify(
                raw,
                &drafts,
                SetupRequest::SaveRoute {
                    original: Some("one".into()),
                    route,
                },
            )
            .unwrap();
            parse(&next).unwrap().route[0].auto_preview
        };
        let mut route = drafts[0].clone();
        route.name = "renamed".into();
        assert!(updated(route.clone()));
        route.client_uid = 24;
        assert!(!updated(route));
        let mut route = drafts[0].clone();
        route.act = false;
        assert!(!updated(route));
        let mut route = drafts[0].clone();
        route.profile = "b/proxy.toml".into();
        assert!(!updated(route));
    }

    #[test]
    fn updates_keep_inline_comments_on_changed_and_unchanged_fields() {
        let raw = r#"[[route]]
name = "one"  # display name
profile = "a/proxy.toml" # local credentials
client_uid = 42 # delegated account
access = "readonly" # approved scope
transport = "adb" # USB
auto_renew = false # owner opt-in
"#;
        let drafts = list(&parse(raw).unwrap()).unwrap();
        let mut route = drafts[0].clone();
        route.name = "edited".into();
        route.client_uid = 43;
        route.act = true;
        route.auto_renew = true;
        let request = SetupRequest::SaveRoute {
            original: Some("one".into()),
            route,
        };
        let next = modify(raw, &drafts, request).unwrap();
        let expected = raw
            .replace("\"one\"", "\"edited\"")
            .replace("42", "43")
            .replace("readonly", "act")
            .replace("false", "true");
        assert_eq!(next, expected);
    }

    #[test]
    fn updates_preserve_unrelated_routes_and_device_selection() {
        let raw = "# local\n[[route]]\nname='one'\nprofile='a/proxy.toml'\ntransport='adb'\nserial='test-target'\n\n# two\n[[route]]\nname='two'\nprofile='b/proxy.toml'\ntransport='direct'\n";
        let drafts = list(&parse(raw).unwrap()).unwrap();
        let mut route = drafts[0].clone();
        route.act = true;
        let save = |route| {
            modify(
                raw,
                &drafts,
                SetupRequest::SaveRoute {
                    original: Some("one".to_owned()),
                    route,
                },
            )
        };
        let next = save(route.clone()).unwrap();
        assert!(next.contains("# local") && next.contains("# two"));
        let file = parse(&next).unwrap();
        assert_eq!(file.route[0].serial.as_deref(), Some("test-target"));
        assert_eq!(list(&file).unwrap(), [route.clone(), drafts[1].clone()]);
        route.name = "two".into();
        assert_eq!(save(route).unwrap_err(), Outcome::Duplicate);
    }

    #[test]
    fn removing_the_last_route_keeps_the_registry_editable() {
        let raw = "[[route]]\nname='one'\nprofile='a'\ntransport='adb'\n";
        let drafts = list(&parse(raw).unwrap()).unwrap();
        let empty = modify(
            raw,
            &drafts,
            SetupRequest::RemoveRoute {
                route: "one".into(),
            },
        )
        .unwrap();
        assert!(parse(&empty).unwrap().route.is_empty());
        let next = modify(
            &empty,
            &[],
            SetupRequest::SaveRoute {
                original: None,
                route: drafts[0].clone(),
            },
        )
        .unwrap();
        assert_eq!(list(&parse(&next).unwrap()).unwrap(), drafts);
    }
}
