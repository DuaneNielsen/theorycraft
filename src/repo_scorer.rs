//! What a scorer plugin in its owner's repo says about itself, read from the text of its file. The ledger never clones the
//! repo and never runs the file: a plugin that is not installed in the scorers folder is registered on what it declares, and
//! scores nothing until an operator installs it there.
use std::path::Path;

use crate::models::{CodeRef, LedgerResult};
use crate::scorers::PLUGIN_EXTENSIONS;
use crate::service::LedgerService;

/// The bounds a plugin declares (see `scorers::PluginMetadata`).
#[derive(Clone, Debug, PartialEq)]
pub struct Bounds {
    pub floor_kind: String,
    pub floor: Option<f64>,
    pub ceiling: Option<f64>,
}

impl LedgerService {
    /// The bounds declared by the plugin `scorer_id` at `code`: the file its path names, or the plugin of that name in the
    /// folder it names (the root, or its scorers folder, without a path). None when there is no such plugin there.
    pub(crate) async fn repo_scorer(&self, code: &CodeRef, host_hint: Option<&str>, scorer_id: &str) -> LedgerResult<Option<Bounds>> {
        let named = |dir: &str| PLUGIN_EXTENSIONS.iter().map(|x| format!("{dir}{scorer_id}.{x}")).collect::<Vec<_>>();
        let files = match code.path.as_deref() {
            Some(p) if Path::new(p).extension().is_some() => vec![p.to_string()],
            Some(p) => named(&format!("{p}/")),
            None => [named(""), named("scorers/")].concat(),
        };
        for file in files {
            if let Some(source) = self.read_code_file(&code.repo, &code.commit, &file, host_hint).await?
                && let Some(bounds) = declared(&source, scorer_id)
            {
                return Ok(Some(bounds));
            }
        }
        Ok(None)
    }
}

/// The bounds in a plugin's source: the literals beside its `id`. None when the file does not name `scorer_id` as its id.
fn declared(source: &str, scorer_id: &str) -> Option<Bounds> {
    let at = ["id", "scorer_id"].iter().find_map(|k| values(source, k).find(|(_, v)| text(v) == Some(scorer_id)).map(|(at, _)| at))?;
    // the declaration usually starts with the id
    let find = |key: &'static str| values(&source[at..], key).chain(values(source, key)).map(|(_, v)| v).next();
    let number = |key: &'static str| {
        let v = find(key)?;
        let end = v.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E'))).unwrap_or(v.len());
        v[..end].parse().ok()
    };
    let floor_kind = find("floor_kind").and_then(text).unwrap_or("none").to_string();
    // a data_dependent plugin declares no bounds: the ones in its source are what it returns with each score
    let per_run = floor_kind == "data_dependent";
    Some(Bounds {
        floor: number("floor").filter(|_| !per_run),
        ceiling: number("ceiling").filter(|_| !per_run),
        floor_kind,
    })
}

/// Every `key: value` or `key = value` in the source, the key quoted or not: where the key is, and the text from its value on.
fn values<'a>(source: &'a str, key: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
    source.match_indices(key).filter_map(move |(at, _)| {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let rest = &source[at + key.len()..];
        if source[..at].ends_with(word) || rest.starts_with(word) {
            return None;
        }
        let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest).trim_start();
        Some((at, rest.strip_prefix([':', '='])?.trim_start()))
    })
}

/// The quoted text `v` starts with.
fn text(v: &str) -> Option<&str> {
    let quote = v.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    v[1..].split_once(quote).map(|(t, _)| t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(kind: &str, floor: Option<f64>, ceiling: Option<f64>) -> Option<Bounds> {
        Some(Bounds { floor_kind: kind.into(), floor, ceiling })
    }

    #[test]
    fn the_bounds_of_every_shipped_plugin_are_read_as_it_describes_itself() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("scorers");
        for file in std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()) {
            let id = file.file_stem().unwrap().to_str().unwrap();
            let out = std::process::Command::new(&file).arg("--describe").output().unwrap();
            let told: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let kind = told["floor_kind"].as_str().unwrap_or("none");
            assert_eq!(declared(&std::fs::read_to_string(&file).unwrap(), id), bounds(kind, told["floor"].as_f64(), told["ceiling"].as_f64()), "{id}");
        }
    }

    #[test]
    fn a_python_plugin_and_a_missing_ceiling() {
        let py = "META = {\"id\": \"mine\", \"floor_kind\": \"fixed\", \"floor\": -1.5, \"ceiling\": None}";
        assert_eq!(declared(py, "mine"), bounds("fixed", Some(-1.5), None));
        assert_eq!(declared(py, "other"), None);
        assert_eq!(declared("valid: 'mine'", "mine"), None);
    }
}
