//! Read Codex provider definitions and edit only the selected provider value.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item};
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    pub id: String,
    pub base_url: Option<String>,
    pub wire_api: Option<String>,
    pub env_key: Option<String>,
    pub requires_openai_auth: Option<bool>,
}
impl Definition {
    pub fn is_official(&self) -> bool {
        self.id.eq_ignore_ascii_case("openai")
    }
}
fn definition(doc: &DocumentMut, id: &str) -> Definition {
    let table = doc
        .get("model_providers")
        .and_then(Item::as_table_like)
        .and_then(|t| {
            t.iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(id))
                .map(|(_, v)| v)
        });
    let value = |key: &str| {
        table
            .and_then(|t| t.get(key))
            .and_then(Item::as_str)
            .map(|s| s.trim().to_owned())
    };
    Definition {
        id: id.into(),
        base_url: value("base_url").map(|s| s.trim_matches('/').into()),
        wire_api: value("wire_api"),
        env_key: value("env_key"),
        requires_openai_auth: table
            .and_then(|t| t.get("requires_openai_auth"))
            .and_then(Item::as_bool),
    }
}
fn selected(doc: &DocumentMut) -> String {
    doc.get("profile")
        .and_then(Item::as_str)
        .and_then(|profile| {
            doc.get("profiles")
                .and_then(|p| p.get(profile))
                .and_then(|p| p.get("model_provider"))
                .and_then(Item::as_str)
        })
        .or_else(|| doc.get("model_provider").and_then(Item::as_str))
        .unwrap_or("openai")
        .trim()
        .into()
}
/// The top-level `chatgpt_base_url`: where Codex, the proxy and the account
/// usage and workspace requests send ChatGPT requests.
pub fn chatgpt_base_url(path: &Path) -> Option<String> {
    let doc = fs::read_to_string(path).ok()?.parse::<DocumentMut>().ok()?;
    doc.get("chatgpt_base_url")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
pub fn resolve(raw: &str) -> Definition {
    let doc = raw.parse::<DocumentMut>().unwrap_or_default();
    definition(&doc, &selected(&doc))
}
pub fn resolve_path(path: &Path) -> Definition {
    resolve(&fs::read_to_string(path).unwrap_or_default())
}
pub fn paths(path: &Path) -> Vec<PathBuf> {
    let mut result = vec![path.into()];
    if path.file_name().is_some_and(|name| name == "config.toml") {
        if let Some(parent) = path.parent() {
            let mut siblings = fs::read_dir(parent)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|s| {
                        !s.starts_with('.')
                            && s.ends_with(".config.toml")
                            && s.len() > ".config.toml".len()
                    })
                })
                .collect::<Vec<_>>();
            siblings.sort();
            result.extend(siblings);
        }
    }
    result
}
pub fn definitions(path: &Path) -> Vec<Definition> {
    let mut result: Vec<Definition> = Vec::new();
    for path in paths(path) {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(doc) = raw.parse::<DocumentMut>() else {
            continue;
        };
        let mut ids = doc
            .get("model_providers")
            .and_then(Item::as_table_like)
            .map(|t| t.iter().map(|(key, _)| key.to_owned()).collect::<Vec<_>>())
            .unwrap_or_default();
        ids.sort_by_key(|v| v.to_lowercase());
        if let Some(id) = doc.get("model_provider").and_then(Item::as_str) {
            ids.push(id.into());
        }
        if let Some(profiles) = doc.get("profiles").and_then(Item::as_table_like) {
            for (_, profile) in profiles.iter() {
                if let Some(id) = profile.get("model_provider").and_then(Item::as_str) {
                    ids.push(id.into());
                }
            }
        }
        for id in ids {
            let d = definition(&doc, &id);
            if let Some(primary) = result.iter_mut().find(|p| p.id.eq_ignore_ascii_case(&id)) {
                if primary.base_url.is_none() {
                    primary.base_url = d.base_url;
                }
                if primary.wire_api.is_none() {
                    primary.wire_api = d.wire_api;
                }
                if primary.env_key.is_none() {
                    primary.env_key = d.env_key;
                }
                if primary.requires_openai_auth.is_none() {
                    primary.requires_openai_auth = d.requires_openai_auth;
                }
            } else {
                result.push(d);
            }
        }
    }
    result
}
fn unquoted(line: &str, wanted: char) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == wanted {
            return Some(i);
        }
    }
    None
}
fn header_path(header: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut quote = None;
    for c in header.chars() {
        if c == '\'' || c == '"' {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            } else {
                part.push(c);
            }
        } else if c == '.' && quote.is_none() {
            parts.push(part.trim().into());
            part.clear();
        } else {
            part.push(c);
        }
    }
    parts.push(part.trim().into());
    parts
}
/// The profile the root `profile` key selects, when that profile assigns
/// `model_provider` in a form the editor below can rewrite. It comes from the
/// same line scan as the rewrite: a profile written as an inline table or a
/// dotted key is invisible to it, and is rewritten by the TOML editor instead.
fn profile_target(lines: &[String]) -> Option<String> {
    let mut active = None;
    let mut assigned: Vec<String> = Vec::new();
    let mut section = Vec::<String>::new();
    for line in lines {
        let end = unquoted(line, '#').unwrap_or(line.len());
        let content = line[..end].trim();
        if content.starts_with('[') && content.ends_with(']') {
            section = header_path(content.trim_start_matches('[').trim_end_matches(']'));
            continue;
        }
        let Some(eq) = unquoted(content, '=') else {
            continue;
        };
        let key = content[..eq].trim().trim_matches(['\'', '"']);
        let value = content[eq + 1..].trim().trim_matches(['\'', '"']);
        if value.is_empty() {
            continue;
        }
        if section.is_empty() {
            if key == "profile" {
                active = Some(value.to_owned());
            }
        } else if key == "model_provider" && section.len() == 2 && section[0] == "profiles" {
            assigned.push(section[1].clone());
        }
    }
    active.filter(|profile| assigned.iter().any(|name| name == profile))
}
/// The configuration with `provider` in effect: the active profile's
/// `model_provider` when it assigns one, else the root one. The result is
/// checked against what Codex would select.
pub fn updating(raw: &str, provider: &str) -> Result<String, String> {
    let provider = provider.trim();
    if provider.is_empty() {
        return Err("Provider ID is required".into());
    }
    let updated = rewriting(raw, provider)?;
    let doc = updated.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    if selected(&doc) != provider {
        return Err(
            "The Codex configuration selects its provider in a form Copool cannot switch".into(),
        );
    }
    Ok(updated)
}
/// The active profile's `model_provider` value, wherever the profile is written.
fn profile_provider<'a>(
    doc: &'a mut DocumentMut,
    profile: &str,
) -> Option<&'a mut toml_edit::Value> {
    doc.get_mut("profiles")?
        .get_mut(profile)?
        .as_table_like_mut()?
        .get_mut("model_provider")?
        .as_value_mut()
}
fn rewriting(raw: &str, provider: &str) -> Result<String, String> {
    // Refuse to rewrite a config the parser cannot read.
    let mut doc = raw.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    let mut lines: Vec<String> = if raw.is_empty() {
        vec![]
    } else {
        raw.split('\n').map(str::to_owned).collect()
    };
    let target: Vec<String> = profile_target(&lines)
        .map(|profile| vec!["profiles".into(), profile])
        .unwrap_or_default();
    // An inline table or dotted key the line editor cannot see is edited in
    // place, its spacing kept; the root assignment would not take effect.
    let active = doc.get("profile").and_then(Item::as_str).map(str::to_owned);
    if let (true, Some(profile)) = (target.is_empty(), active) {
        if let Some(value) = profile_provider(&mut doc, &profile) {
            let decor = value.decor().clone();
            *value = toml_edit::Value::from(provider);
            *value.decor_mut() = decor;
            return Ok(doc.to_string());
        }
    }
    let mut section = Vec::<String>::new();
    let mut insertion = lines
        .iter()
        .position(|line| line.trim_start().starts_with('['))
        .unwrap_or(if lines.last().is_some_and(String::is_empty) {
            lines.len() - 1
        } else {
            lines.len()
        });
    let quoted = serde_json::to_string(provider).map_err(|e| e.to_string())?;
    for line in &mut lines {
        let end = unquoted(line, '#').unwrap_or(line.len());
        let content = line[..end].trim();
        if content.starts_with('[') && content.ends_with(']') {
            section = header_path(content.trim_start_matches('[').trim_end_matches(']'));
            continue;
        }
        if section != target {
            continue;
        }
        let Some(eq) = unquoted(content, '=') else {
            continue;
        };
        if content[..eq].trim().trim_matches(['\'', '"']) != "model_provider" {
            continue;
        }
        let eq = unquoted(line, '=').unwrap();
        let old = &line[eq + 1..end];
        let leading = old.len() - old.trim_start().len();
        let trailing = old.len() - old.trim_end().len();
        *line = format!(
            "{}{}{}{}{}",
            &line[..eq + 1],
            &old[..leading],
            quoted,
            &old[old.len() - trailing..],
            &line[end..]
        );
        return Ok(lines.join("\n"));
    }
    if !target.is_empty() {
        return Err("Active profile provider assignment missing".into());
    }
    insertion = insertion.min(lines.len());
    lines.insert(insertion, format!("model_provider = {quoted}"));
    Ok(lines.join("\n"))
}
/// The file a path names, through any symbolic links: a config kept in
/// dotfiles stays linked, its target replaced.
fn followed(path: &Path) -> std::path::PathBuf {
    let mut path = path.to_path_buf();
    // As many links as the system follows.
    for _ in 0..40 {
        let Ok(next) = fs::read_link(&path) else {
            break;
        };
        path = match path.parent() {
            Some(parent) if next.is_relative() => parent.join(next),
            _ => next,
        };
    }
    path
}
/// The model provider table a definition gives, as Copool writes it for a
/// provider given by its address: Codex sends the Responses API to its
/// gateway, with the key its variable holds.
pub fn with_table(raw: &str, definition: &Definition) -> Result<String, String> {
    let mut doc = raw.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    let providers = doc
        .entry("model_providers")
        .or_insert_with(|| {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or("The Codex configuration's model_providers is not a table")?;
    let mut table = toml_edit::Table::new();
    table.insert("name", toml_edit::value(definition.id.as_str()));
    for (key, value) in [
        ("base_url", &definition.base_url),
        ("wire_api", &definition.wire_api),
        ("env_key", &definition.env_key),
    ] {
        if let Some(value) = value {
            table.insert(key, toml_edit::value(value.as_str()));
        }
    }
    providers.insert(&definition.id, Item::Table(table));
    Ok(doc.to_string())
}
/// The configuration without the model provider table Copool wrote
/// (`written`), unless it was edited since: its gateway or key variable is
/// not the one written.
/// Whether a `config.toml` provider is the one Copool wrote (`written`),
/// as Copool wrote it: of its name, gateway and key variable.
pub fn is_written(current: &Definition, written: &Definition) -> bool {
    current.id.eq_ignore_ascii_case(&written.id)
        && current.base_url
            == written
                .base_url
                .as_deref()
                .map(|s| s.trim_matches('/').to_owned())
        && current.env_key == written.env_key
}
pub fn without_table(raw: &str, written: &Definition) -> Result<String, String> {
    let mut doc = raw.parse::<DocumentMut>().map_err(|e| e.to_string())?;
    let unchanged = is_written(&definition(&doc, &written.id), written);
    let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    else {
        return Ok(raw.into());
    };
    let Some(key) = providers
        .iter()
        .map(|(key, _)| key.to_owned())
        .find(|key| key.eq_ignore_ascii_case(&written.id))
    else {
        return Ok(raw.into());
    };
    if !unchanged {
        return Ok(raw.into());
    }
    providers.remove(&key);
    Ok(doc.to_string())
}
/// The configuration's text, through any symbolic links; none is empty.
pub fn read(path: &Path) -> Result<String, String> {
    match fs::read_to_string(followed(path)) {
        Ok(v) => Ok(v),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.to_string()),
    }
}
pub fn switch(path: &Path, provider: &str) -> Result<(), String> {
    write(path, &updating(&read(path)?, provider)?)
}
/// Replaces the configuration, through any symbolic links, keeping its
/// permissions.
pub fn write(path: &Path, updated: &str) -> Result<(), String> {
    let path = &followed(path);
    let parent = path.parent().ok_or("Invalid Codex config path")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let permissions = fs::metadata(path).ok().map(|m| m.permissions());
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    file.write_all(updated.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(permissions) = permissions {
        file.as_file()
            .set_permissions(permissions)
            .map_err(|e| e.to_string())?;
    }
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updating_replaces_the_model_provider_of_the_active_profile() {
        let raw = "profile = \"work\"\n[profiles.work]\nmodel_provider = \"old\"\n";
        assert_eq!(
            updating(raw, "new").unwrap(),
            "profile = \"work\"\n[profiles.work]\nmodel_provider = \"new\"\n"
        );
    }

    #[test]
    fn updating_rewrites_a_profile_written_as_an_inline_table_or_dotted_key() {
        // The root assignment would not take effect: the profile's is edited.
        for raw in [
            "profile = \"work\"\n[profiles]\nwork = { model_provider = \"old\" }\n",
            "profile = \"work\"\n[profiles]\nwork.model_provider = \"old\"\n",
            "profile = \"work\"\nprofiles.work.model_provider = \"old\" # kept\n",
        ] {
            let updated = updating(raw, "new").unwrap();
            assert_eq!(updated, raw.replace("\"old\"", "\"new\""));
            assert_eq!(resolve(&updated).id, "new");
        }
        // A profile without its own provider uses the root assignment.
        let raw = "profile = \"work\"\n[profiles.work]\nmodel = \"m\"\n";
        assert_eq!(resolve(&updating(raw, "new").unwrap()).id, "new");
    }

    #[test]
    fn a_written_table_is_removed_unless_edited_since() {
        let written = Definition {
            id: "Relay".into(),
            base_url: Some("https://relay.example.com/v1".into()),
            wire_api: Some("responses".into()),
            env_key: Some("RELAY_KEY".into()),
            requires_openai_auth: None,
        };
        let raw = "model = \"m\"\n\n[model_providers.own]\nbase_url = \"https://own.example\"\n";
        let with = with_table(raw, &written).unwrap();
        let defined = definitions_of(&with);
        assert_eq!(defined.iter().find(|d| d.id == "Relay"), Some(&written));
        assert_eq!(without_table(&with, &written).unwrap(), raw);
        // Into a configuration without providers, and out of it again.
        let with = with_table("", &written).unwrap();
        assert!(with.contains("[model_providers.Relay]"), "{with}");
        assert_eq!(without_table(&with, &written).unwrap().trim(), "");
        // One the user changed stays.
        let edited = with.replace("RELAY_KEY", "MINE");
        assert_eq!(without_table(&edited, &written).unwrap(), edited);
    }
    fn definitions_of(raw: &str) -> Vec<Definition> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, raw).unwrap();
        definitions(&path)
    }

    #[test]
    fn updating_rejects_a_config_it_cannot_parse() {
        assert!(updating("model_provider = \n", "new").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn switching_keeps_a_linked_config_linked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("dotfiles")).unwrap();
        let target = dir.path().join("dotfiles/config.toml");
        let link = dir.path().join("config.toml");
        std::fs::write(&target, "model_provider = \"relay\"\n").unwrap();
        std::os::unix::fs::symlink("dotfiles/config.toml", &link).unwrap();
        switch(&link, "openai").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "model_provider = \"openai\"\n"
        );
    }
}
