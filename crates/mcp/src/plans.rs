//! `list_plans`: the base floor plans in `--plans-dir`, with the specs from `--plans-index` (a JSON
//! file the operator keeps; see `docs/plans-index.json.example`), so simple questions (which plans
//! have 4 beds?) are answered without opening a drawing. Both are read at every call, so editing
//! them needs no restart. The folder is read-only to the tools (`file_access::Root::with_library`).

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// Folders and files looked at in one listing, at most.
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 8;
/// The largest index read.
const MAX_INDEX: u64 = 4 * 1024 * 1024;

/// The plans folder (absolute, links followed) and the index file.
#[derive(Debug, Clone)]
pub struct Plans {
    pub dir: PathBuf,
    pub index: Option<PathBuf>,
}

/// Set once by the CLI at startup.
// ponytail: process-wide like file_access's root; a Server field if one process ever serves two configs.
static PLANS: OnceLock<Plans> = OnceLock::new();

/// Offer `list_plans` with this configuration, for good. `false` when one was set already.
pub fn configure(p: Plans) -> bool {
    PLANS.set(p).is_ok()
}

/// Whether `list_plans` is offered.
pub fn configured() -> bool {
    PLANS.get().is_some()
}

pub(crate) fn schema() -> Value {
    let n = |d: &str| json!({"type": "number", "description": d});
    json!({"type": "object", "properties": {
        "name": {"type": "string", "description": "Part of the plan's id, name or file name (any case)"},
        "min_sqft": n("At least this many square feet"), "max_sqft": n("At most this many square feet"),
        "min_beds": n("At least this many bedrooms"), "max_beds": n("At most this many bedrooms"),
        "min_baths": n("At least this many bathrooms"), "max_baths": n("At most this many bathrooms"),
        "stories": n("Exactly this many stories"), "min_garage": n("At least this many garage bays")
    }})
}

/// `list_plans {name?, min_sqft?, …}` with the configured folder.
pub fn list(a: &Value) -> Result<Value, String> {
    list_in(PLANS.get().ok_or("no plans folder is configured (--plans-dir)")?, a)
}

/// Spec filters: argument, entry field, and whether the argument is a lower bound (`None`: equal).
const RANGES: &[(&str, &str, Option<bool>)] = &[
    ("min_sqft", "sqft", Some(true)),
    ("max_sqft", "sqft", Some(false)),
    ("min_beds", "beds", Some(true)),
    ("max_beds", "beds", Some(false)),
    ("min_baths", "baths", Some(true)),
    ("max_baths", "baths", Some(false)),
    ("stories", "stories", None),
    ("min_garage", "garage", Some(true)),
];

fn list_in(p: &Plans, a: &Value) -> Result<Value, String> {
    let mut warnings = Vec::new();
    let files = drawings(&p.dir, &mut warnings);
    let entries = match &p.index {
        Some(index) => read_index(index)?,
        None => Vec::new(),
    };
    let name = a.get("name").and_then(Value::as_str).map(str::to_lowercase).filter(|s| !s.is_empty());
    let name_ok = |texts: &[&str]| name.as_deref().is_none_or(|n| texts.iter().any(|t| t.to_lowercase().contains(n)));
    let spec_filtered = RANGES.iter().any(|(arg, ..)| a.get(*arg).is_some_and(Value::is_number));

    let mut registered = Vec::new();
    let mut plans = Vec::new();
    for (i, entry) in entries.into_iter().enumerate() {
        let Value::Object(mut o) = entry else {
            warnings.push(format!("index entry {i} is not an object"));
            continue;
        };
        let file = o.get("file").and_then(Value::as_str).unwrap_or_default().to_string();
        match plain_relative(&file) {
            Some(rel) if files.contains(&file) => {
                o.insert("path".into(), json!(p.dir.join(rel)));
                registered.push(file.clone());
            }
            Some(_) => {
                warnings.push(format!("index entry {i} ({file}): the file isn't in the plans folder"));
                o.insert("missing".into(), json!(true));
            }
            None => {
                warnings.push(format!("index entry {i}: `file` must be a path inside the plans folder, got {file:?}"));
                o.insert("missing".into(), json!(true));
            }
        }
        let texts = [o.get("id").and_then(Value::as_str).unwrap_or_default(), o.get("name").and_then(Value::as_str).unwrap_or_default(), &file];
        if name_ok(&texts) && fits_specs(&o, a) {
            plans.push(Value::Object(o));
        }
    }
    // Files the index doesn't describe have no specs: listed unless a spec filter is given.
    let unregistered: Vec<Value> = files
        .iter()
        .filter(|f| !registered.contains(f) && !spec_filtered && name_ok(&[f.as_str()]))
        .map(|f| json!({"file": f, "path": p.dir.join(f)}))
        .collect();
    Ok(json!({"count": plans.len(), "plans": plans, "unregistered": unregistered, "warnings": warnings}))
}

/// Whether the entry meets every spec filter given; an entry without the field doesn't.
fn fits_specs(o: &Map<String, Value>, a: &Value) -> bool {
    RANGES.iter().all(|(arg, field, lower)| {
        let Some(want) = a.get(*arg).and_then(Value::as_f64) else { return true };
        let Some(have) = o.get(*field).and_then(Value::as_f64) else { return false };
        match lower {
            Some(true) => have >= want,
            Some(false) => have <= want,
            None => have == want,
        }
    })
}

/// `file` as a relative path of plain names (no `..`, root or prefix), else `None`.
fn plain_relative(file: &str) -> Option<&Path> {
    let p = Path::new(file);
    (!file.is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)))).then_some(p)
}

/// The index's `plans` array.
fn read_index(index: &Path) -> Result<Vec<Value>, String> {
    let shown = index.display();
    let len = std::fs::metadata(index).map_err(|e| format!("plans index {shown}: {e}"))?.len();
    if len > MAX_INDEX {
        return Err(format!("plans index {shown} is over 4 MiB"));
    }
    let text = std::fs::read_to_string(index).map_err(|e| format!("plans index {shown}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("plans index {shown} isn't valid JSON: {e}"))?;
    match v.get("plans") {
        Some(Value::Array(a)) => Ok(a.clone()),
        _ => Err(format!("plans index {shown} needs a `plans` array")),
    }
}

/// The .dwg and .dxf files under `dir`, as `/`-separated relative paths, sorted. Hidden entries
/// are skipped and links aren't followed.
fn drawings(dir: &Path, warnings: &mut Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            warnings.push(format!("{} couldn't be read", d.display()));
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                warnings.push(format!("the plans folder has over {MAX_ENTRIES} entries: the rest aren't listed"));
                out.sort();
                return out;
            }
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(ft) = e.file_type() else { continue };
            if name.starts_with('.') {
                continue;
            }
            let path = e.path();
            if ft.is_dir() && depth < MAX_DEPTH {
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("dwg") || x.eq_ignore_ascii_case("dxf"))
                && let Ok(rel) = path.strip_prefix(dir)
            {
                out.push(rel.components().filter_map(|c| c.as_os_str().to_str()).collect::<Vec<_>>().join("/"));
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (PathBuf, Plans) {
        let base = std::env::temp_dir().join(format!("cc-plans-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("plans/oak")).unwrap();
        for f in ["plans/aspen.dwg", "plans/oak/oak.DXF", "plans/stray.dxf", "plans/notes.pdf", "plans/.hidden.dxf"] {
            std::fs::write(base.join(f), "x").unwrap();
        }
        let index = json!({"plans": [
            {"id": "aspen", "name": "The Aspen", "file": "aspen.dwg", "sqft": 1850, "beds": 3, "baths": 2, "stories": 1, "garage": 2},
            {"id": "oak", "name": "The Oak", "file": "oak/oak.DXF", "sqft": 2600, "beds": 4, "baths": 2.5, "stories": 2, "garage": 3},
            {"id": "gone", "name": "Gone", "file": "gone.dwg", "beds": 5},
            {"id": "evil", "file": "../outside.dwg", "beds": 4},
            7
        ]});
        std::fs::write(base.join("index.json"), index.to_string()).unwrap();
        let dir = std::fs::canonicalize(base.join("plans")).unwrap();
        (base.clone(), Plans { dir, index: Some(base.join("index.json")) })
    }

    fn ids(v: &Value) -> Vec<&str> {
        v["plans"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap_or("")).collect()
    }

    #[test]
    fn lists_filters_and_warns() {
        let (base, p) = folder();
        let all = list_in(&p, &json!({})).unwrap();
        assert_eq!(ids(&all), ["aspen", "oak", "gone", "evil"]);
        assert_eq!(all["plans"][0]["path"], json!(p.dir.join("aspen.dwg")));
        assert_eq!(all["plans"][2]["missing"], json!(true));
        assert_eq!(all["plans"][3]["missing"], json!(true), "`..` never leaves the folder");
        assert_eq!(all["unregistered"], json!([{"file": "stray.dxf", "path": p.dir.join("stray.dxf")}]), "no pdf, no hidden file");
        assert_eq!(all["warnings"].as_array().unwrap().len(), 3, "{}", all["warnings"]);

        assert_eq!(ids(&list_in(&p, &json!({"min_beds": 4})).unwrap()), ["oak", "gone", "evil"]);
        let r = list_in(&p, &json!({"min_beds": 3, "max_sqft": 2000})).unwrap();
        assert_eq!(ids(&r), ["aspen"], "an entry without sqft doesn't fit a sqft filter");
        assert_eq!(r["unregistered"], json!([]), "spec filters leave out files without specs");
        assert_eq!(ids(&list_in(&p, &json!({"stories": 2, "min_baths": 2.5})).unwrap()), ["oak"]);
        let by_name = list_in(&p, &json!({"name": "STRAY"})).unwrap();
        assert_eq!((by_name["count"].clone(), by_name["unregistered"][0]["file"].clone()), (json!(0), json!("stray.dxf")));

        // No index: every drawing is unregistered. A broken index is an error, not a crash.
        let bare = list_in(&Plans { dir: p.dir.clone(), index: None }, &json!({})).unwrap();
        assert_eq!(bare["unregistered"].as_array().unwrap().len(), 3);
        std::fs::write(base.join("bad.json"), "{\"plans\": 3}").unwrap();
        assert!(list_in(&Plans { dir: p.dir.clone(), index: Some(base.join("bad.json")) }, &json!({})).unwrap_err().contains("`plans` array"));
        let _ = std::fs::remove_dir_all(base);
    }
}
