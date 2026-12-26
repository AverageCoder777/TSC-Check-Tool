//! High-level SERZ AST transforms: blueprint replacement and entity/ribbon removal.

use super::SerzNode;

/// Сравнивает имя SERZ-узла с эталоном через `-`, считая `::` эквивалентным `-` (без аллокаций).
fn name_matches_dash(name: &str, expected_dash: &str) -> bool {
    let mut name_parts = name.split("::").flat_map(|p| p.split('-'));
    let mut exp_parts = expected_dash.split('-');
    loop {
        match (name_parts.next(), exp_parts.next()) {
            (Some(a), Some(b)) if a == b => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Нормализует расширение блюпринта к `.xml`.
fn blueprint_ext_to_xml(path: &str) -> String {
    if let Some(stripped) = path.strip_suffix(".bin") {
        format!("{stripped}.xml")
    } else if !path.ends_with(".xml") {
        format!("{path}.xml")
    } else {
        path.to_owned()
    }
}

fn child_elements<'a>(node: &'a SerzNode, expected: &'a str) -> impl Iterator<Item = &'a SerzNode> {
    let children = match node {
        SerzNode::Element { children, .. } => children.as_slice(),
        _ => &[],
    };
    children.iter().filter(
        move |child| matches!(child,SerzNode::Element{name,..} if name_matches_dash(name,expected)),
    )
}

fn property<'a>(node: &'a SerzNode, key: &str) -> Option<&'a str> {
    let SerzNode::Element { children, .. } = node else {
        return None;
    };
    let mut values = children.iter().filter_map(|child| match child {
        SerzNode::Property { name, value, .. } if name == key => Some(value.as_str()),
        _ => None,
    });
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn same_component(value: &str, expected: &str) -> bool {
    let value = value.trim();
    value.eq_ignore_ascii_case(expected) || value.to_lowercase() == expected.to_lowercase()
}

fn same_blueprint(a: &str, b: &str) -> bool {
    let normalize = |s: &str| blueprint_ext_to_xml(&s.replace('/', "\\").to_lowercase());
    normalize(a.trim()) == normalize(b.trim())
}

fn single_child<'a>(node: &'a SerzNode, name: &'static str) -> Option<&'a SerzNode> {
    let mut matching = child_elements(node, name);
    let first = matching.next()?;
    matching.next().is_none().then_some(first)
}

fn absolute_matches(abs: &SerzNode, provider: &str, product: &str, blueprint: &str) -> bool {
    let Some(set) = single_child(abs, "BlueprintSetID")
        .and_then(|id| single_child(id, "iBlueprintLibrary-cBlueprintSetID"))
    else {
        return false;
    };
    property(set, "Provider").is_some_and(|v| same_component(v, provider))
        && property(set, "Product").is_some_and(|v| same_component(v, product))
        && property(abs, "BlueprintID").is_some_and(|v| same_blueprint(v, blueprint))
}

fn entity_matches_blueprint(
    node: &SerzNode,
    provider: &str,
    product: &str,
    blueprint: &str,
) -> bool {
    single_child(node, "BlueprintID")
        .and_then(|id| single_child(id, "iBlueprintLibrary-cAbsoluteBlueprintID"))
        .is_some_and(|abs| absolute_matches(abs, provider, product, blueprint))
}

// A ribbon can contain sections with different assets. Never discard unrelated sections.
fn loft_matches_blueprint(node: &SerzNode, provider: &str, product: &str, blueprint: &str) -> bool {
    fn visit(
        node: &SerzNode,
        provider: &str,
        product: &str,
        blueprint: &str,
        found: &mut bool,
    ) -> bool {
        let SerzNode::Element { name, children, .. } = node else {
            return true;
        };
        if name_matches_dash(name, "Network-cSectionGenericProperties") {
            *found = true;
            return entity_matches_blueprint(node, provider, product, blueprint);
        }
        children
            .iter()
            .all(|child| visit(child, provider, product, blueprint, found))
    }
    let mut found = false;
    visit(node, provider, product, blueprint, &mut found) && found
}

impl SerzNode {
    pub fn replace_blueprint_references(
        &mut self,
        old_provider: &str,
        old_product: &str,
        old_blueprint: &str,
        new_provider: &str,
        new_product: &str,
        new_blueprint: &str,
    ) -> usize {
        if matches!(self,SerzNode::Element{name,..} if name=="iRailVehicleBlueprint") {
            return 0;
        }
        let matched = matches!(self,SerzNode::Element{name,..} if name_matches_dash(name,"iBlueprintLibrary-cAbsoluteBlueprintID"))
            && !old_blueprint.is_empty()
            && !new_blueprint.is_empty()
            && absolute_matches(self, old_provider, old_product, old_blueprint);
        let SerzNode::Element { children, .. } = self else {
            return 0;
        };
        let mut count = usize::from(matched);
        // Same consecutive properties as the route scanner's unwrapped references.
        if !matched && !old_blueprint.is_empty() && !new_blueprint.is_empty() {
            for i in 0..children.len().saturating_sub(2) {
                if let [
                    SerzNode::Property {
                        name: p,
                        value: provider,
                        ..
                    },
                    SerzNode::Property {
                        name: x,
                        value: product,
                        ..
                    },
                    SerzNode::Property {
                        name: b,
                        value: blueprint,
                        ..
                    },
                ] = &mut children[i..i + 3]
                    && p == "Provider"
                    && x == "Product"
                    && b == "BlueprintID"
                    && same_component(provider, old_provider)
                    && same_component(product, old_product)
                    && same_blueprint(blueprint, old_blueprint)
                {
                    *provider = new_provider.to_owned();
                    *product = new_product.to_owned();
                    *blueprint = new_blueprint.replace('/', "\\");
                    count += 1;
                }
            }
        }
        if matched {
            for child in children.iter_mut() {
                match child {
                    SerzNode::Property { name, value, .. } if name == "BlueprintID" => {
                        *value = new_blueprint.replace('/', "\\")
                    }
                    SerzNode::Element { name, children, .. } if name == "BlueprintSetID" => {
                        for sub in children {
                            if let SerzNode::Element { name, children, .. } = sub
                                && name_matches_dash(name, "iBlueprintLibrary-cBlueprintSetID")
                            {
                                for prop in children {
                                    if let SerzNode::Property { name, value, .. } = prop {
                                        match name.as_str() {
                                            "Provider" => *value = new_provider.to_owned(),
                                            "Product" => *value = new_product.to_owned(),
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        for child in children.iter_mut() {
            count += child.replace_blueprint_references(
                old_provider,
                old_product,
                old_blueprint,
                new_provider,
                new_product,
                new_blueprint,
            );
        }
        count
    }

    pub fn remove_c_dynamic_entities(
        &mut self,
        provider: &str,
        product: &str,
        blueprint: &str,
    ) -> usize {
        let mut removed = 0;
        if let SerzNode::Element {
            children, version, ..
        } = self
        {
            let previous = children.len();
            children.retain_mut(|child| {
                if let SerzNode::Element {
                    name: child_name, ..
                } = &*child
                    && child_name == "cDynamicEntity"
                    && entity_matches_blueprint(child, provider, product, blueprint)
                {
                    removed += 1;
                    return false;
                }
                if matches!(&*child, SerzNode::Element { .. }) {
                    removed += child.remove_c_dynamic_entities(provider, product, blueprint);
                }
                true
            });
            // This field counts direct children in route record collections.
            if previous != children.len() && *version as usize == previous {
                *version = children.len() as u32;
            }
        }
        removed
    }

    pub fn remove_loft_ribbons(&mut self, provider: &str, product: &str, blueprint: &str) -> usize {
        let mut removed = 0;
        if let SerzNode::Element {
            children, version, ..
        } = self
        {
            let previous = children.len();
            children.retain_mut(|child| {
                let is_ribbon = matches!(
                    &*child,
                    SerzNode::Element { name, .. }
                        if name_matches_dash(name,"Network-cLoftRibbon") || name_matches_dash(name,"Network-cRoadRibbon")
                );
                if is_ribbon && loft_matches_blueprint(child, provider, product, blueprint) {
                    removed += 1;
                    return false;
                }
                if matches!(&*child, SerzNode::Element { .. }) {
                    removed += child.remove_loft_ribbons(provider, product, blueprint);
                }
                true
            });
            // This field counts direct children in route record collections.
            if previous != children.len() && *version as usize == previous {
                *version = children.len() as u32;
            }
        }
        removed
    }
}
