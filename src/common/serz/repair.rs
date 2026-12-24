//! Conservative recovery of SERZ closing tokens. Never infer property values.
use super::{SerzNode, SerzReader, encode_binary_tree, tracks_bin_to_xml};

pub(crate) struct Plan {
    pub bytes: Vec<u8>,
    pub changes: Vec<String>,
    pub xml: String,
    pub class: String,
}

struct Frame {
    name: String,
    id: u32,
    count: u32,
    children: Vec<SerzNode>,
}

impl Frame {
    fn open(reader: &mut SerzReader<'_>, name: String) -> Result<Self, String> {
        Ok(Self {
            name,
            id: reader.read_u32()?,
            count: reader.read_u32()?,
            children: Vec::new(),
        })
    }
    fn complete(&self) -> bool {
        self.children.len() == self.count as usize
    }
    fn finish(self) -> SerzNode {
        SerzNode::Element {
            name: self.name,
            id: self.id,
            version: self.count,
            children: self.children,
        }
    }
}

// The second element word is the declared direct-child count. Only repair
// when that independent description agrees at every level, including EOF.
fn inspect(r: &mut SerzReader<'_>, changes: &mut Vec<String>) -> Result<SerzNode, String> {
    let root = r.read_root()?;
    let mut stack = vec![Frame::open(r, root.name)?];
    loop {
        let offset = r.cursor.position() as usize;
        let token = if offset == r.data_len {
            None
        } else {
            Some(r.next_token()?)
        };
        if let Some(t) = token.as_ref()
            && t.opcode != 0x70
        {
            // A sibling can follow a missing close. Only cross completed
            // frames, and never let a second root through.
            while stack.last().is_some_and(Frame::complete) {
                let frame = stack.pop().unwrap();
                let parent = stack
                    .last_mut()
                    .ok_or_else(|| format!("0x{offset:X}: unexpected data after root"))?;
                changes.push(format!("0x{offset:X}   + </{}>", frame.name));
                parent.children.push(frame.finish());
            }
            if t.opcode == 0x50 {
                if stack.len() >= 128 {
                    return Err("SERZ nesting limit exceeded".into());
                }
                stack.push(Frame::open(r, t.name.clone())?);
            } else {
                if matches!(t.opcode, 0x41 | 0x56)
                    && !matches!(
                        t.type_name.as_str(),
                        "cDeltaString"
                            | "bool"
                            | "sUInt8"
                            | "sInt8"
                            | "sUInt16"
                            | "sInt16"
                            | "sUInt32"
                            | "sInt32"
                            | "sUInt64"
                            | "sInt64"
                            | "sFloat32"
                            | "sFloat64"
                    )
                {
                    return Err(format!("0x{offset:X}: unsupported type {:?}", t.type_name));
                }
                let leaf = r.read_leaf(t.clone())?;
                stack.last_mut().unwrap().children.push(leaf);
            }
            continue;
        }
        let close = token.as_ref().map(|t| t.name.as_str());
        // If a real ancestor closes, all intervening frames must already
        // be complete. An unrelated closing name can only replace the top.
        let depth = match close {
            None => 0,
            Some(name) => stack
                .iter()
                .rposition(|f| f.name == name)
                .unwrap_or(stack.len() - 1),
        };
        while stack.len() > depth {
            let frame = stack.pop().unwrap();
            if !frame.complete() {
                return Err(format!(
                    "0x{offset:X}: <{}> expected {} children, found {}",
                    frame.name,
                    frame.count,
                    frame.children.len()
                ));
            }
            if stack.len() > depth || close.is_none() {
                changes.push(format!("0x{offset:X}   + </{}>", frame.name));
            } else if let Some(found) = close
                && found != frame.name
            {
                // Only this known duplicated front close has independent
                // evidence in a preceding sibling and the vehicle component.
                if !(found == "FrontCouplingReceivingPoint"
                    && frame.name == "RearCouplingReceivingPoint"
                    && stack.last().is_some_and(|parent| {
                        matches!(
                            parent.name.as_str(),
                            "cWagonComponentBlueprint"
                                | "cEngineComponentBlueprint"
                                | "cTenderComponentBlueprint"
                        ) && parent
                            .children
                            .iter()
                            .any(|n| matches!(n,SerzNode::Element{name,..} if name==found))
                            && !parent.children.iter().any(
                                |n| matches!(n,SerzNode::Element{name,..} if name==&frame.name),
                            )
                    }))
                {
                    return Err(crate::gettext!(
                        "Conflicting tags <{}> and </{}>. Neither tag can be chosen safely.",
                        frame.name,
                        found
                    ));
                }
                changes.push(format!("0x{offset:X}   </{found}> → </{}>", frame.name));
            }
            let node = frame.finish();
            if let Some(parent) = stack.last_mut() {
                parent.children.push(node);
            } else {
                if r.cursor.position() as usize != r.data_len {
                    return Err("Trailing SERZ data".into());
                }
                return Ok(node);
            }
        }
    }
}

pub(crate) fn plan(raw: &[u8]) -> Result<Plan, String> {
    let mut reader = SerzReader::new(raw);
    let mut changes = vec![];
    let root = inspect(&mut reader, &mut changes)
        .map_err(|e| format!("0x{:X} — {e}", reader.cursor.position()))?;
    if changes.is_empty() {
        return Err("No closing tag corrections".into());
    }
    let bytes = encode_binary_tree(&root, reader.preamble.as_ref())?;
    // Check names, IDs, numeric encodings, arrays, blobs and preamble against
    // the decoded source before presenting the proposal.
    let mut check = SerzReader::new(&bytes);
    if check.parse()? != root || check.preamble != reader.preamble {
        return Err("SERZ round-trip mismatch".into());
    }
    drop(root);
    let mut inspector = super::blueprint::Inspector::default();
    SerzReader::new(&bytes).visit_fields(|event| inspector.observe(&event))?;
    let profile = inspector.finish(true);
    if let Some(reason) = profile.conflict {
        return Err(crate::gettext!(
            "Cannot verify the object type ({}).",
            reason
        ));
    }
    if let Some(issue) = profile.issues.first() {
        return Err(issue.message());
    }
    let xml = tracks_bin_to_xml(&bytes)?;
    for event in xml::reader::EventReader::from_str(&xml) {
        event.map_err(|e| e.to_string())?;
    }
    Ok(Plan {
        class: profile.class,
        bytes,
        changes,
        xml,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Vec<u8> {
        let leaf = |name: &str| SerzNode::Element {
            name: name.into(),
            id: 3,
            version: 0,
            children: vec![],
        };
        encode_binary_tree(
            &SerzNode::Element {
                name: "Root".into(),
                id: 0,
                version: 2,
                children: vec![leaf("Front"), leaf("Rear")],
            },
            None,
        )
        .unwrap()
    }
    #[test]
    fn ambiguous_classes_cannot_be_repaired() {
        for (outer, inner) in [
            ("cWagonBlueprint", "cEngineBlueprint"),
            ("cEngineBlueprint", "cWagonBlueprint"),
            ("cSceneryBlueprint", "cSignalBlueprint"),
        ] {
            let xml = format!(
                "<cBlueprintLoader><Blueprint><{outer}><Name/><{inner}/></{outer}></Blueprint></cBlueprintLoader>"
            );
            let mut raw = super::super::compile_tracks_xml_to_bin(&xml).unwrap();
            let at = raw.len() - 12;
            assert_eq!(&raw[at..at + 4], &[255, 112, 2, 0]);
            raw[at + 2] = 4;
            assert!(
                SerzReader::new(&raw)
                    .visit_fields(|_| {})
                    .unwrap_err()
                    .starts_with("Blueprint conflict")
            );
            assert!(plan(&raw).is_err());
        }
        for class in ["cWagonBlueprint", "cUnknownBlueprint"] {
            let xml = format!(
                "<cBlueprintLoader><Blueprint><{class}><RailVehicleComponent><cEngineComponentBlueprint/></RailVehicleComponent></{class}></Blueprint></cBlueprintLoader>"
            );
            let mut raw = super::super::compile_tracks_xml_to_bin(&xml).unwrap();
            raw.truncate(raw.len() - 4);
            assert!(plan(&raw).is_err());
        }
    }
    #[test]
    fn wrong_closing_and_missing_tail() {
        let original = sample();
        assert!(plan(&original).is_err());
        let mut b = original.clone();
        let rear = b.len() - 8;
        assert_eq!(&b[rear..rear + 4], &[255, 112, 2, 0]);
        b[rear + 2] = 1;
        assert!(plan(&b).is_err());
        b[rear + 2] = 2;
        b.truncate(b.len() - 4);
        let fixed = plan(&b).unwrap();
        assert_eq!(fixed.changes.len(), 1);
        assert_eq!(fixed.bytes, original);
        assert!(fixed.xml.contains("Rear"));
        let mut sibling = original.clone();
        let first = sibling.windows(2).position(|w| w == [255, 112]).unwrap();
        sibling.drain(first..first + 4);
        assert_eq!(plan(&sibling).unwrap().bytes, original);
        let mut absent = original.clone();
        absent.drain(rear..rear + 4);
        assert_eq!(plan(&absent).unwrap().bytes, original);
    }
    #[test]
    fn reject_partial_tokens_bad_counts_and_trailing_content() {
        let mut b = sample();
        assert!(plan(&b[..b.len() - 1]).is_err());
        let rear = b.len() - 8;
        b[rear + 2] = 1;
        b.push(0);
        assert!(plan(&b).is_err());
        b.pop();
        b[rear - 4] = 1;
        assert!(plan(&b).is_err());
    }
    #[test]
    #[ignore = "read-only check of installed SERZ samples"]
    fn check_repair_samples() {
        let mut count = 0;
        for entry in std::fs::read_dir(std::env::var_os("SERZ_REPAIR_SAMPLES").unwrap()).unwrap() {
            let path = entry.unwrap().path();
            if !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("bin"))
            {
                continue;
            }
            let raw = std::fs::read(&path).unwrap();
            if SerzReader::new(&raw).parse().is_ok() {
                continue;
            }
            let fixed = plan(&raw).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let temp = tempfile::tempdir().unwrap();
            let copy = temp.path().join(path.file_name().unwrap());
            std::fs::write(&copy, &fixed.bytes).unwrap();
            assert!(
                SerzReader::new(&std::fs::read(&copy).unwrap())
                    .parse()
                    .is_ok()
            );
            println!("{} {:?}", path.display(), fixed.changes);
            count += 1;
        }
        assert!(count > 0);
    }
}
