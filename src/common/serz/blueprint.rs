//! Observed top-level SERZ classes. Each line in blueprints.txt contains a
//! class, direct fields and container/component pairs. Optional fields and
//! third-party extensions are allowed. Never infer a replacement class.
use super::FieldEvent;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::LazyLock,
};

type Names = HashSet<&'static str>;
static CATALOG: LazyLock<HashMap<&str, Names>> = LazyLock::new(|| {
    include_str!("blueprints.txt")
        .lines()
        .map(|line| {
            let mut words = line.split_ascii_whitespace();
            (words.next().unwrap(), words.collect())
        })
        .collect()
});

#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Profile {
    pub class: String,
    pub conflict: Option<String>,
    pub issues: Vec<super::structure::Issue>,
}

#[derive(Default)]
pub(crate) struct Inspector {
    depth: usize,
    loader: bool,
    wrapper: bool,
    seen_wrapper: bool,
    base: usize,
    field: String,
    pub(super) keys: BTreeSet<String>,
    result: Profile,
    validator: super::structure::Validator,
}

impl Inspector {
    pub fn observe(&mut self, event: &FieldEvent) {
        self.validator.observe(event);
        self.observe_class(event);
    }
    pub fn observe_class(&mut self, event: &FieldEvent) {
        use FieldEvent::*;
        let name = match event {
            CountMismatch(..) => return,
            Start(n) | Field(n, _) | Value(n, _, _) => n,
            End => {
                self.depth -= 1;
                return;
            }
        };
        let depth = self.depth;
        self.depth += usize::from(matches!(event, Start(_)));
        if depth == 0 {
            self.loader = name == "cBlueprintLoader";
            if !self.loader && (name.ends_with("Blueprint") || CATALOG.contains_key(name.as_str()))
            {
                self.result.class.clone_from(name);
                self.base = 1;
            }
        } else if self.loader && depth == 1 {
            if name == "Blueprint" && self.seen_wrapper {
                self.result.conflict = Some("Blueprint structure: duplicate Blueprint".into());
            }
            self.wrapper = name == "Blueprint";
            self.seen_wrapper |= self.wrapper;
        } else if self.loader && self.wrapper && depth == 2 {
            if !self.result.class.is_empty() {
                self.result.conflict = Some(format!(
                    "Blueprint conflict: {} / {name}",
                    self.result.class
                ));
            }
            self.result.class.clone_from(name);
            self.base = 3;
        } else if self.loader && !self.wrapper {
            return;
        } else if self.base != 0 && depth == self.base {
            self.field.clone_from(name);
            self.keys.insert(name.clone());
        } else if self.base != 0 && depth == self.base + 1 && name.ends_with("Blueprint") {
            self.keys.insert(format!("{}/{name}", self.field));
        }
    }

    fn conflict(&self) -> Option<String> {
        let class = self.result.class.as_str();
        if self.loader && class.is_empty() {
            return Some("Blueprint structure: cBlueprintLoader/Blueprint".into());
        }
        let template = CATALOG.get(class)?;
        // A known component in a known slot carries stronger evidence
        // than a property name. Never assume a new vendor class is illegal.
        for key in &self.keys {
            if let Some((slot, _)) = key.split_once('/')
                && !template.contains(key.as_str())
                && (slot == "RailVehicleComponent"
                    || template
                        .iter()
                        .any(|k| k.split_once('/').is_some_and(|(field, _)| field == slot)))
                && CATALOG.values().any(|fields| fields.contains(key.as_str()))
            {
                return Some(format!("Blueprint conflict: {class} / {key}"));
            }
        }
        // Some unpowered variants retain a simulation container. It alone
        // cannot override a matching wagon component.
        let hybrid = matches!(class, "cWagonBlueprint" | "cTenderBlueprint")
            && self.keys.contains("EngineSimulationContainer");
        if hybrid
            && !self
                .keys
                .iter()
                .any(|k| k.starts_with("RailVehicleComponent/") && template.contains(k.as_str()))
        {
            return Some(format!(
                "Blueprint conflict: {class} / EngineSimulationContainer"
            ));
        }
        // Require independent evidence from two different fields. Ignore
        // unknown extensions and ambiguous matches between related classes.
        let foreign: Vec<_> = self
            .keys
            .iter()
            .map(String::as_str)
            .filter(|key| {
                !template.contains(key) && CATALOG.values().any(|fields| fields.contains(key))
            })
            .collect();
        if foreign.len() < 2 {
            return None;
        }
        if foreign
            .iter()
            .all(|k| k.split('/').next() == foreign[0].split('/').next())
        {
            return None;
        }
        let mut candidates = CATALOG
            .iter()
            .filter(|(_, fields)| foreign.iter().all(|k| fields.contains(k)));
        let (other, _) = candidates.next()?;
        if candidates.next().is_some() {
            return None;
        }
        Some(format!(
            "Blueprint conflict: {class} / {other} ({})",
            foreign.join(", ")
        ))
    }

    pub fn finish(mut self, repair: bool) -> Profile {
        if self.result.conflict.is_none() {
            self.result.conflict = self.conflict();
        }
        let class = self.result.class.as_str();
        if repair && !class.is_empty() && self.result.conflict.is_none() {
            let verified = CATALOG.get(class).is_some_and(|fields| {
                if self.keys.iter().any(|k| !fields.contains(k.as_str())) {
                    return false;
                }
                if fields.contains("RailVehicleComponent") {
                    fields
                        .iter()
                        .any(|k| k.starts_with("RailVehicleComponent/") && self.keys.contains(*k))
                } else {
                    self.keys.len() >= 2 || (fields.len() == 1 && self.keys.len() == 1)
                }
            });
            if !verified {
                self.result.conflict = Some(format!("Unverified blueprint: {class}"));
            }
        }
        self.result.issues = self.validator.issues;
        self.result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::serz::{SerzReader, compile_tracks_xml_to_bin};

    fn inspect(body: &str, repair: bool) -> Profile {
        let xml = format!("<cBlueprintLoader><Blueprint>{body}</Blueprint></cBlueprintLoader>");
        let bytes = compile_tracks_xml_to_bin(&xml).unwrap();
        let mut inspector = Inspector::default();
        SerzReader::new(&bytes)
            .visit_fields(|evt| inspector.observe(&evt))
            .unwrap();
        inspector.finish(repair)
    }
    #[test]
    fn distinguishes_components_from_nested_references() {
        let hybrid = "<cWagonBlueprint><RailVehicleComponent><cWagonComponentBlueprint/></RailVehicleComponent><EngineSimulationContainer><cEngineSimContainerBlueprint/></EngineSimulationContainer></cWagonBlueprint>";
        assert!(inspect(hybrid, false).conflict.is_none());
        assert!(inspect(hybrid, true).conflict.is_some());
        let nested = "<cEngineBlueprint><RailVehicleComponent><cEngineComponentBlueprint><Child><cWagonComponentBlueprint/></Child></cEngineComponentBlueprint></RailVehicleComponent></cEngineBlueprint>";
        assert!(inspect(nested, true).conflict.is_none());
        for body in [
            "<cWagonBlueprint/><cEngineBlueprint/>",
            "<cEngineBlueprint><RailVehicleComponent><cWagonComponentBlueprint/></RailVehicleComponent></cEngineBlueprint>",
            "<cTenderBlueprint><RailVehicleComponent><cEngineComponentBlueprint/></RailVehicleComponent></cTenderBlueprint>",
            "<cSceneryBlueprint><RenderComponent><cAnimSceneryRenderBlueprint/></RenderComponent></cSceneryBlueprint>",
        ] {
            assert!(inspect(body, false).conflict.is_some(), "{body}");
        }
    }
}
