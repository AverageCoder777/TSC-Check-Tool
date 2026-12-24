use super::SerzReader;
use std::collections::BTreeMap;
use std::io::Read;
#[test]
#[ignore = "Read-only survey. Set BLUEPRINT_PRODUCTS to product folders."]
fn survey_blueprints() {
    let mut classes = BTreeMap::<String, BTreeMap<String, usize>>::new();
    let mut grammar = Grammar::default();
    let validate_only = std::env::var_os("BLUEPRINT_VALIDATE_ONLY").is_some();
    let mut diagnostics = BTreeMap::<String, usize>::new();
    let mut failures = 0;
    let mut conflicts = 0;
    let mut inspect = |b: &[u8], path: &std::path::Path, member: &str| {
        let mut inspector = super::blueprint::Inspector::default();
        if SerzReader::new(b)
            .visit_fields(|evt| inspector.observe(&evt))
            .is_err()
        {
            failures += 1;
            return;
        }
        let mut fields = inspector.keys.clone();
        let profile = inspector.finish(false);
        if let Some(reason) = profile.conflict {
            conflicts += 1;
            eprintln!("{reason} {path:?} {member}");
            return;
        }
        if let Some(issue) = profile.issues.first() {
            *diagnostics
                .entry(format!("{} {}", issue.code, issue.path))
                .or_default() += 1;
        }
        let class = profile.class;
        if !class.is_empty() {
            if !validate_only && let Ok(tree) = SerzReader::new(b).parse() {
                collect(&tree, &mut grammar);
            }
            fields.insert("#".into());
            let stats = classes.entry(class).or_default();
            for key in fields {
                *stats.entry(key).or_default() += 1
            }
        }
    };
    for dir in std::env::split_paths(&std::env::var_os("BLUEPRINT_PRODUCTS").unwrap()) {
        for file in walkdir::WalkDir::new(dir)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            let path = file.path();
            let ext = path.extension().unwrap_or_default();
            if ext.eq_ignore_ascii_case("bin") {
                if let Ok(bytes) = std::fs::read(path) {
                    inspect(&bytes, path, "")
                }
            }
            if ext.eq_ignore_ascii_case("ap") {
                let Some(mut z) = std::fs::File::open(path)
                    .map(std::io::BufReader::new)
                    .ok()
                    .and_then(|f| zip::ZipArchive::new(f).ok())
                else {
                    eprintln!("Skipped {path:?}");
                    continue;
                };
                for i in 0..z.len() {
                    let Ok(mut f) = z.by_index(i) else {
                        continue;
                    };
                    if !f.enclosed_name().is_some_and(|p| {
                        p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bin"))
                    }) {
                        continue;
                    }
                    let mut b = vec![];
                    if f.read_to_end(&mut b).is_ok() {
                        inspect(&b, path, &f.name().unwrap_or_default())
                    }
                }
            }
        }
    }
    eprintln!(
        "{} classes, {failures} rejected, {conflicts} conflicts",
        classes.len()
    );
    eprintln!(
        "{} samples",
        classes.values().map(|f| f["#"]).sum::<usize>()
    );
    if validate_only {
        eprintln!(
            "{} files with diagnostics",
            diagnostics.values().sum::<usize>()
        );
        for (msg, n) in diagnostics {
            eprintln!("{n} {msg}");
        }
        return;
    }
    let mut lines = String::new();
    for (name, fields) in classes {
        lines.push_str(&name);
        for field in fields.keys().filter(|k| k.as_str() != "#") {
            lines.push(' ');
            lines.push_str(field);
        }
        lines.push('\n');
    }
    std::fs::write("target/blueprints.txt", lines).unwrap();
    std::fs::write("target/grammar.json", serde_json::to_vec(&grammar).unwrap()).unwrap();
}

use super::SerzNode;
type Grammar = BTreeMap<String, BTreeMap<String, usize>>;

fn collect(node: &SerzNode, g: &mut Grammar) {
    use SerzNode::*;
    if let Element { name, children, .. } = node {
        let mut seq = vec![];
        for child in children {
            let (n, t) = match child {
                Element { name, .. } => {
                    collect(child, g);
                    (name, "node")
                }
                Property {
                    name, type_name, ..
                } => (name, type_name.as_str()),
                Array { name, .. } => (name, "array"),
                Reference { name, .. } => (name, "ref"),
                _ => continue,
            };
            let value = format!("{}={}", n.replace("::", "-"), t);
            if seq.last() == Some(&value) {
                seq.push(format!("{}=*", n.replace("::", "-")));
            } else if !seq.last().is_some_and(|x| {
                x.ends_with("=*") && x.split('=').next() == value.split('=').next()
            }) {
                seq.push(value);
            }
        }
        *g.entry(name.replace("::", "-"))
            .or_default()
            .entry(seq.join(" "))
            .or_default() += 1;
    }
}
