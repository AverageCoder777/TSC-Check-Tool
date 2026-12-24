//! Structural validation and the Red Hat XML schema share one vocabulary.
//! Unknown extensions and order inferred from samples are advisory only.
use super::FieldEvent;
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};
#[path = "structure_xsd.rs"]
mod xsd;

pub(crate) fn associate(xml: &mut String) {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("TSC_Check_Tool/schema-v1");
    if let Err(e) = xsd::associate(xml, &dir) {
        eprintln!("Cannot install TSC XML schema: {e}");
    }
}

struct Child {
    name: &'static str,
    ty: &'static str,
    count: u8,
    nested: Option<&'static str>,
}
struct Rule {
    mode: &'static str,
    children: Vec<Child>,
    index: HashMap<&'static str, usize>,
}
type Rules = HashMap<&'static str, Rule>;
static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut rules = Rules::new();
    for line in include_str!("structure.txt").lines() {
        let mut words = line.split_ascii_whitespace();
        let name = words.next().unwrap();
        let mode = words.next().unwrap();
        let children: Vec<_> = words
            .map(|s| {
                let (name, t) = s.split_once('=').unwrap();
                Child {
                    name,
                    ty: &t[..t.len() - 1],
                    count: t.as_bytes()[t.len() - 1],
                    nested: None,
                }
            })
            .collect();
        let index = children
            .iter()
            .enumerate()
            .map(|(i, c)| (c.name, i))
            .collect();
        rules.insert(
            name,
            Rule {
                mode,
                children,
                index,
            },
        );
    }
    let names: HashMap<_, _> = rules.keys().map(|&s| (s, s)).collect();
    for (&parent, rule) in &mut rules {
        for child in &mut rule.children {
            if child.ty == "node" {
                child.nested = names
                    .get(format!("{parent}/{}", child.name).as_str())
                    .or_else(|| names.get(child.name))
                    .copied();
            }
        }
    }
    rules
});

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Issue {
    pub code: String,
    pub path: String,
    pub expected: String,
    pub warning: bool,
    pub line: usize,
}
impl Issue {
    pub fn title(&self) -> String {
        use crate::gettext;
        match self.code.as_str() {
            "count" => gettext!("Incorrect d:serz_ver"),
            "parent" => gettext!("Misplaced element"),
            "duplicate" => gettext!("Duplicate element"),
            "missing" => gettext!("Missing required element"),
            "order" => gettext!("Unexpected element order"),
            "type" => gettext!("Unexpected d:type"),
            "value" => gettext!("Invalid property value"),
            _ => gettext!("Unrecognized element"),
        }
    }
    pub fn guidance(&self) -> String {
        use crate::gettext;
        let advice = match self.code.as_str() {
            "count" => gettext!(
                "Check the direct children for missing or duplicate tags. Recompiling the edited XML recalculates the count."
            ),
            "missing"
                if self
                    .path
                    .ends_with("/iBlueprintLibrary-cAbsoluteBlueprintID/BlueprintID") =>
            {
                gettext!(
                    "Inside iBlueprintLibrary-cAbsoluteBlueprintID, put the path in a separate <BlueprintID d:type=\"cDeltaString\">…</BlueprintID> immediately after </BlueprintSetID>. Only Provider and Product belong inside iBlueprintLibrary-cBlueprintSetID. Check both for stray line breaks (&#13;). Verify the path against the original asset."
                )
            }
            "missing" => gettext!(
                "Find the parent of the missing element in the path above. Compare it with an intact object of the same class. Restore the missing element and its value from the original. Do not invent IDs or paths."
            ),
            "duplicate" => gettext!(
                "Compare both occurrences, including IDs and nested data. Keep the one confirmed by the original. If the contents differ, do not delete either blindly."
            ),
            "parent" => gettext!(
                "Check where the parent section closes. Compare the full path with the expected location. If the element is misplaced, move the entire block including its closing tag and verify both parents."
            ),
            "order" => gettext!(
                "Compare the order of sibling elements with an intact file of this version. Some versions use a different order. Leave working variants alone."
            ),
            "type" => gettext!(
                "Check d:type and the value together. A node is a container with child tags, without a scalar d:type. Compare with the same field in a working object before editing."
            ),
            "value" => gettext!(
                "Keep the declared type. Check the numeric range, decimal point and extra characters. For bool use 0, 1, true or false."
            ),
            _ => gettext!(
                "Check the spelling and parent tag against the same add-on. An unfamiliar element may be a valid extension. Do not remove it solely because it is absent from the template."
            ),
        };
        format!("{}\n{}", self.message(), advice)
    }
    pub fn message(&self) -> String {
        let mut text = format!("{} — {}", self.title(), self.path);
        if self.line > 0 {
            text.push_str(&format!(" ({})", crate::gettext!("line {}", self.line)));
        }
        if !self.expected.is_empty() {
            text.push_str(&format!(
                ". {}",
                crate::gettext!("Expected {}", self.expected)
            ));
        }
        text
    }
}
struct Frame {
    name: &'static str,
    rule: Option<&'static Rule>,
    seen: u128,
    has_child: bool,
    string_children: bool,
    last: Option<usize>,
    line: usize,
}

#[derive(Default)]
pub(crate) struct Validator {
    stack: Vec<Frame>,
    pub issues: Vec<Issue>,
}

fn normalized(name: &str) -> Cow<'_, str> {
    if name.is_empty() {
        Cow::Borrowed("e")
    } else if name.contains("::") {
        Cow::Owned(name.replace("::", "-"))
    } else {
        Cow::Borrowed(name)
    }
}

fn placement(name: &str) -> Option<&'static str> {
    Some(match name {
        "Children" => "ContainerComponent/cEntityContainerBlueprint/Children",
        "Child" | "cEntityContainerBlueprint-sChild" => {
            "ContainerComponent/cEntityContainerBlueprint/Children/cEntityContainerBlueprint-sChild"
        }
        "ChildName" => "Children/cEntityContainerBlueprint-sChild/ChildName",
        "cEntityContainerBlueprint" => "ContainerComponent/cEntityContainerBlueprint",
        "Provider" => "BlueprintSetID/iBlueprintLibrary-cBlueprintSetID/Provider",
        "Product" => "BlueprintSetID/iBlueprintLibrary-cBlueprintSetID/Product",
        "iBlueprintLibrary-cBlueprintSetID" => "BlueprintSetID/iBlueprintLibrary-cBlueprintSetID",
        "cEngineComponentBlueprint" => {
            "cEngineBlueprint/RailVehicleComponent/cEngineComponentBlueprint"
        }
        "cWagonComponentBlueprint" => {
            "cWagonBlueprint/RailVehicleComponent/cWagonComponentBlueprint"
        }
        "cTenderComponentBlueprint" => {
            "cTenderBlueprint/RailVehicleComponent/cTenderComponentBlueprint"
        }
        _ => return None,
    })
}

impl Validator {
    fn report(&mut self, code: &str, name: &str, expected: &str, warning: bool, line: usize) {
        if self.issues.len() >= 16 && (warning || self.issues.iter().any(|i| !i.warning)) {
            return;
        }
        let path = self
            .stack
            .iter()
            .map(|f| f.name)
            .chain(std::iter::once(name))
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        if self.issues.iter().any(|i| i.path == path && i.code == code) {
            return;
        }
        if self.issues.len() >= 16 {
            self.issues.pop();
        }
        self.issues.push(Issue {
            path,
            expected: expected.to_owned(),
            code: code.into(),
            warning,
            line,
        });
    }
    fn enter(&mut self, raw: &str, ty: &str, line: usize) {
        let n = normalized(raw);
        let name = n.as_ref();
        let mut tag = "";
        let mut nested = None;
        let mut string_children = false;
        if let Some(parent) = self.stack.last_mut() {
            let had_child = parent.has_child;
            parent.has_child = true;
            if let Some(rule) = parent.rule {
                if had_child
                    && matches!(rule.mode, "one" | "optional")
                    && !rule.index.contains_key(name)
                {
                    self.report("duplicate", name, "", false, line);
                } else if let Some(&i) = rule.index.get(name) {
                    let parent_name = parent.name;
                    let child = &rule.children[i];
                    tag = child.name;
                    nested = child.nested;
                    let previous = parent.last;
                    let bit = 1u128 << i;
                    let duplicate = child.count != b'*' && parent.seen & bit != 0;
                    let extra = matches!(rule.mode, "one" | "optional") && had_child;
                    parent.seen |= bit;
                    parent.last = Some(i);
                    if duplicate || extra {
                        self.report(
                            "duplicate",
                            name,
                            "",
                            !extra && child.count != b'!' && !name.ends_with("Component"),
                            line,
                        );
                    } else if rule.mode == "seq" && previous.is_some_and(|p| p > i) {
                        self.report(
                            "order",
                            name,
                            &format!("{name} → {}", rule.children[previous.unwrap()].name),
                            true,
                            line,
                        );
                    }
                    // Some exports serialize an empty list as a property
                    // containing just XML indentation. Keep the original value.
                    string_children = parent_name == "cEntityContainerBlueprint"
                        && name == "Children"
                        && child.ty == "node"
                        && ty == "cDeltaString";
                    if !string_children && child.ty != "any" && ty != child.ty {
                        self.report("type", name, child.ty, false, line);
                        nested = None;
                    }
                } else if let Some(path) = placement(name) {
                    self.report("parent", name, path, false, line);
                } else {
                    let expected = RULES
                        .iter()
                        .filter(|(k, r)| !k.contains('/') && r.index.contains_key(name))
                        .map(|(k, _)| *k)
                        .collect::<Vec<_>>();
                    if expected.len() == 1 {
                        self.report(
                            "parent",
                            name,
                            &format!("{}/{name}", expected[0]),
                            true,
                            line,
                        );
                    } else {
                        self.report("unknown", name, "", true, line);
                    }
                }
            }
        } else if name == "cBlueprintLoader"
            || name.ends_with("Blueprint")
            || name.ends_with("BluePrint")
        {
            if let Some((&key, _)) = RULES.get_key_value(name) {
                tag = key;
                nested = Some(key);
            }
        }
        self.stack.push(Frame {
            name: tag,
            rule: nested.and_then(|k| RULES.get(k)),
            seen: 0,
            has_child: false,
            string_children,
            last: None,
            line,
        });
    }
    fn text(&mut self, text: &str) {
        if let Some(frame) = self.stack.last()
            && frame.name == "Children"
            && frame.rule.is_some()
            && !text
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.report("type", "", "<Children/>", false, frame.line);
        }
    }
    fn end(&mut self) {
        if let Some(frame) = self.stack.last()
            && frame.string_children
            && frame.has_child
        {
            self.report("type", "", "<Children>", false, frame.line);
        }
        if let Some(frame) = self.stack.last()
            && let Some(rule) = frame.rule
        {
            let line = frame.line;
            if rule.mode == "one" && !frame.has_child {
                self.report(
                    "missing",
                    "",
                    &rule
                        .children
                        .iter()
                        .take(4)
                        .map(|c| c.name)
                        .collect::<Vec<_>>()
                        .join(" | "),
                    false,
                    line,
                );
            }
            for (i, c) in rule.children.iter().enumerate() {
                if c.count == b'!' && self.stack.last().unwrap().seen & (1u128 << i) == 0 {
                    self.report("missing", c.name, c.name, false, line);
                }
            }
        }
        self.stack.pop();
    }
    pub fn observe(&mut self, event: &FieldEvent) {
        match event {
            FieldEvent::CountMismatch(old, new) => {
                self.report("count", "", &format!("d:serz_ver {old} → {new}"), true, 0)
            }
            FieldEvent::Start(name) => self.enter(name, "node", 0),
            FieldEvent::End => self.end(),
            FieldEvent::Field(name, t) | FieldEvent::Value(name, _, t) => {
                self.enter(name, t, 0);
                if let FieldEvent::Value(_, text, _) = event {
                    self.text(text);
                }
                self.end();
            }
        }
    }
}

fn valid_value(ty: &str, text: &str) -> bool {
    let value = text.trim();
    match ty {
        "sUInt8" => value.parse::<u8>().is_ok(),
        "sInt8" => value.parse::<i8>().is_ok(),
        "sUInt16" => value.parse::<u16>().is_ok(),
        "sInt16" => value.parse::<i16>().is_ok(),
        "sUInt32" => value.parse::<u32>().is_ok(),
        "sInt32" => value.parse::<i32>().is_ok(),
        "sUInt64" => value.parse::<u64>().is_ok(),
        "sInt64" => value.parse::<i64>().is_ok(),
        "ref" => value.parse::<u32>().is_ok() || value.parse::<i32>().is_ok(),
        "sFloat32" => value.parse::<f32>().is_ok(),
        "sFloat64" => value.parse::<f64>().is_ok(),
        "bool" => matches!(value, "0" | "1" | "true" | "false"),
        _ => true,
    }
}

pub(crate) fn check_xml(text: &str) -> Result<Vec<Issue>, String> {
    use xml::{common::Position, reader::XmlEvent::*};
    let mut parser = xml::reader::EventReader::from_str(text);
    let mut check = Validator::default();
    struct XmlField {
        ty: String,
        value: String,
        count: Option<String>,
        children: usize,
        line: usize,
    }
    let mut values: Vec<XmlField> = Vec::new();
    loop {
        let event = parser.next().map_err(|e| e.to_string())?;
        let line = parser.position().row as usize + 1;
        match event {
            StartElement {
                name, attributes, ..
            } => {
                if values.len() >= 128 {
                    return Err("SERZ nesting limit exceeded".into());
                }
                let ty = attributes
                    .iter()
                    .find(|a| a.name.local_name == "type")
                    .map(|a| a.value.as_str())
                    .unwrap_or_else(|| {
                        if attributes
                            .iter()
                            .any(|a| a.name.local_name == "elementType")
                        {
                            "array"
                        } else {
                            "node"
                        }
                    });
                check.enter(&name.local_name, ty, line);
                if let Some(parent) = values.last_mut() {
                    parent.children += 1;
                }
                let count = attributes
                    .iter()
                    .find(|a| a.name.local_name == "serz_ver")
                    .map(|a| a.value.clone());
                values.push(XmlField {
                    ty: ty.into(),
                    value: String::new(),
                    count,
                    children: 0,
                    line,
                });
            }
            Characters(t) | CData(t) => {
                check.text(&t);
                if let Some(field) = values.last_mut()
                    && field.ty != "node"
                    && field.ty != "cDeltaString"
                {
                    field.value.push_str(&t)
                }
            }
            EndElement { .. } => {
                if let Some(XmlField {
                    ty,
                    value,
                    count,
                    children,
                    line,
                }) = values.pop()
                {
                    if let Some(old) = count
                        && old.parse::<usize>().ok() != Some(children)
                    {
                        check.report(
                            "count",
                            "",
                            &format!("d:serz_ver {old} → {children}"),
                            true,
                            line,
                        );
                    }
                    if check.stack.last().is_some_and(|f| !f.name.is_empty())
                        && !valid_value(&ty, &value)
                    {
                        check.report("value", "", &ty, false, line);
                    }
                }
                check.end();
            }
            EndDocument => return Ok(check.issues),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::serz::{SerzReader, compile_tracks_xml_to_bin};
    fn doc(body: &str) -> String {
        format!(
            r#"<cBlueprintLoader xmlns:d="http://www.kuju.com/TnT/2003/Delta"><Blueprint><cSceneryBlueprint>
{body}
</cSceneryBlueprint></Blueprint></cBlueprintLoader>"#
        )
    }
    fn both(body: &str) -> Vec<Issue> {
        let xml = doc(body);
        let issues = check_xml(&xml).unwrap();
        let data = compile_tracks_xml_to_bin(&xml).unwrap();
        let mut v = Validator::default();
        SerzReader::new(&data)
            .visit_fields(|event| v.observe(&event))
            .unwrap();
        assert_eq!(
            v.issues.len(),
            issues.len(),
            "{:?} vs {:?}",
            v.issues,
            issues
        );
        for (a, b) in v.issues.iter().zip(&issues) {
            assert_eq!((&a.code, &a.path, a.warning), (&b.code, &b.path, b.warning));
        }
        issues
    }
    #[test]
    fn structure_parity() {
        let one = both("<Children/>");
        assert_eq!(one[0].line, 2);
        assert!(
            one[0]
                .expected
                .ends_with("cEntityContainerBlueprint/Children")
        );
        assert!(!one[0].warning);
        for n in ["Child", "cEntityContainerBlueprint-sChild"] {
            assert_eq!(both(&format!("<{n}/>"))[0].code, "parent");
        }
        let container = "<ContainerComponent><cEntityContainerBlueprint><Children/></cEntityContainerBlueprint></ContainerComponent>";
        assert!(both(container).is_empty());
        assert_eq!(both(&container.repeat(2))[0].code, "duplicate");
        let order = both(&format!(
            "{container}<RenderComponent><cSceneryRenderBlueprint/></RenderComponent>"
        ));
        assert_eq!(order[0].code, "order");
        assert!(order[0].warning);
        assert!(both("<VendorTag/>")[0].warning);
        assert_eq!(both(r#"<Name d:type="bool">1</Name>"#)[0].code, "type");
    }
    #[test]
    fn repeated_children_and_incomplete_links() {
        let child = r#"<cEntityContainerBlueprint-sChild><ChildName d:type="cDeltaString">A</ChildName><BlueprintID><iBlueprintLibrary-cAbsoluteBlueprintID><BlueprintSetID><iBlueprintLibrary-cBlueprintSetID><Provider d:type="cDeltaString">P</Provider><Product d:type="cDeltaString">Pack</Product></iBlueprintLibrary-cBlueprintSetID></BlueprintSetID><BlueprintID d:type="cDeltaString">A.xml</BlueprintID></iBlueprintLibrary-cAbsoluteBlueprintID></BlueprintID><Matrix/></cEntityContainerBlueprint-sChild>"#;
        let xml = format!(
            "<ContainerComponent><cEntityContainerBlueprint><Children>{child}{child}</Children></cEntityContainerBlueprint></ContainerComponent>"
        );
        assert!(both(&xml).is_empty());
        let issues = both(&xml.replace(r#"<Product d:type="cDeltaString">Pack</Product>"#, ""));
        assert_eq!(issues[0].code, "missing");
        assert!(issues[0].path.ends_with("/Product"));
    }
    #[test]
    fn empty_children_as_string_preserves_type_and_data() {
        for content in ["", "&#13;\n\t ", "  "] {
            let body = format!(
                r#"<ContainerComponent><cEntityContainerBlueprint><Children d:type="cDeltaString">{content}</Children></cEntityContainerBlueprint></ContainerComponent>"#
            );
            assert!(both(&body).is_empty());
            let bytes = compile_tracks_xml_to_bin(&doc(&body)).unwrap();
            let xml = crate::common::serz::tracks_bin_to_xml(&bytes).unwrap();
            assert!(xml.contains(r#"<Children d:type="cDeltaString">"#));
            assert_eq!(compile_tracks_xml_to_bin(&xml).unwrap(), bytes);
        }
        for item in [
            r#"<Children d:type="cDeltaString">object</Children>"#,
            r#"<Children d:type="bool">0</Children>"#,
        ] {
            let body = format!(
                "<ContainerComponent><cEntityContainerBlueprint>{item}</cEntityContainerBlueprint></ContainerComponent>"
            );
            assert!(both(&body).iter().any(|i| i.code == "type" && !i.warning));
        }
        assert_eq!(
            both(r#"<Children d:type="cDeltaString"/>"#)[0].code,
            "parent"
        );
    }

    #[test]
    fn typed_values() {
        let xml = doc(
            r#"<ContainerComponent><cEntityContainerBlueprint><TrackTerrainInEditor d:type="bool">abc</TrackTerrainInEditor><Children/></cEntityContainerBlueprint></ContainerComponent>"#,
        );
        assert_eq!(check_xml(&xml).unwrap()[0].code, "value");
    }
}
