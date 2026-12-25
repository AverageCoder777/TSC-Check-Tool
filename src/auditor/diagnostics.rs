//! Keep the original parser message intact for support and translate only at display time.
use crate::gettext;
use std::path::Path;

pub(super) struct Diagnostic {
    pub title: String,
    pub explanation: String,
}

fn section(name: &str) -> String {
    match name {
        "RearCouplingReceivingPoint" => gettext!("rear coupling point"),
        "FrontCouplingReceivingPoint" => gettext!("front coupling point"),
        "cConsistEntry" => gettext!("vehicle in a consist"),
        "cConsistFragmentBlueprint" => gettext!("consist fragment"),
        "PrimaryNamedTextureSet" => gettext!("primary texture set"),
        "iBlueprintLibrary::cAbsoluteBlueprintID" => gettext!("object reference"),
        "iBlueprintLibrary::cBlueprintSetID" => gettext!("provider and product"),
        "cAnimSceneryBlueprint" => gettext!("animated scenery"),
        "cAnimProceduralSceneryBlueprint" => gettext!("animated procedural scenery"),
        "" => gettext!("list item"),
        _ => format!("<{name}>"),
    }
}

pub(super) fn explain(path: &Path, raw: &str) -> Diagnostic {
    if let Some((title, details)) = raw.strip_prefix("TSC|").and_then(|v| v.split_once('\n')) {
        return Diagnostic {
            title: title.into(),
            explanation: details.lines().next().unwrap_or_default().into(),
        };
    }
    let pair = raw
        .strip_prefix("0x")
        .and_then(|v| v.split_once("  </"))
        .and_then(|(_, tags)| tags.strip_suffix('>'))
        .and_then(|tags| tags.split_once("> → </"));
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let (title, explanation) = if let Some(detail) = raw.strip_prefix("Blueprint conflict: ") {
        (
            gettext!("Conflicting blueprint types"),
            gettext!(
                "The class and file structure disagree ({}). Automatic repair is disabled. Compare this file with the original.",
                detail
            ),
        )
    } else if raw.starts_with("Blueprint structure:") {
        (
            gettext!("Invalid blueprint container"),
            gettext!("Expected one object in cBlueprintLoader/Blueprint. Check the original file."),
        )
    } else if let Some((found, expected)) = pair {
        (
            gettext!("Wrong closing tag"),
            gettext!(
                "Expected the end of “{}”, but the file closes “{}”.",
                section(expected),
                section(found)
            ),
        )
    } else if raw.starts_with("Missing SERZ end:") {
        (
            gettext!("Missing closing tag"),
            gettext!("The file ends before the section is closed."),
        )
    } else if raw.starts_with("Reading error on ")
        || raw.starts_with("Truncated ")
        || raw.contains("failed to fill whole buffer")
    {
        (
            gettext!("File ends unexpectedly"),
            gettext!(
                "There are too few bytes to read the next value. Check the original file or restore a backup."
            ),
        )
    } else if raw == "Empty input" {
        (
            gettext!("Empty file"),
            gettext!("The file contains no data. Restore it from the original package."),
        )
    } else if raw.contains("no root element found") || raw == "Empty XML" {
        (
            gettext!("No root element in XML"),
            gettext!("The XML contains no top-level element describing the object."),
        )
    } else if raw.starts_with("Unsupported opcode") || raw.starts_with("Unexpected opcode") {
        (
            gettext!("Unknown SERZ instruction"),
            gettext!("The reader does not recognize this record. The format may be unsupported."),
        )
    } else if raw.starts_with("Token ") || raw.starts_with("Индекс строки") {
        (
            gettext!("Invalid internal reference"),
            gettext!("The file refers to a string or record that has not been defined."),
        )
    } else if raw.starts_with("Unsupported SERZ version") {
        (
            gettext!("Unsupported SERZ version"),
            gettext!("This version of the binary format cannot be read."),
        )
    } else if raw.starts_with("Duplicate SERZ preamble") || raw.starts_with("Incorrect signature") {
        (
            gettext!("Invalid file header"),
            gettext!("The beginning of the file does not match the SERZ format."),
        )
    } else if raw.contains("UTF-8") || raw.contains("utf-8") {
        (
            gettext!("Invalid text encoding"),
            gettext!("A text value cannot be decoded as UTF-8."),
        )
    } else if raw.starts_with("Trailing SERZ") {
        (
            gettext!("Extra data after the object"),
            gettext!("The object is complete, but there are unread bytes at the end of the file."),
        )
    } else if raw == "XML depth" || raw.contains("nesting limit") {
        (
            gettext!("Too many nested sections"),
            gettext!("The object exceeds the depth limit of the reader."),
        )
    } else if raw.starts_with("Unknown GeoPcDx:") {
        (
            gettext!("Unrecognized GeoPcDx data"),
            gettext!("No SERZ header or XML opening tag. Open the editor to restore geometry from a working copy."),
        )
    } else if raw.starts_with("XML: ")
        || raw
            .split_once(':')
            .is_some_and(|(n, _)| n.parse::<usize>().is_ok())
    {
        (
            gettext!("Invalid XML structure"),
            gettext!(
                "The XML reader could not parse the document. Check the line and column in the details."
            ),
        )
    } else if raw.contains("os error 5)") || raw.contains("os error 32)") {
        (
            gettext!("File access denied"),
            gettext!("Check permissions and whether another program has locked the file."),
        )
    } else if ext == "ap" {
        (
            gettext!("Cannot read archive"),
            gettext!("Check that the archive is accessible and complete."),
        )
    } else if matches!(ext.as_str(), "lua" | "out" | "outz") && raw == "Read or decode failed" {
        (
            gettext!("Script could not be analyzed"),
            gettext!(
                "No readable resource names were found. This does not prove that the script is damaged."
            ),
        )
    } else {
        (
            gettext!("Read or decode failed"),
            gettext!(
                "Check the file location and see the technical details for the original error."
            ),
        )
    };
    Diagnostic { title, explanation }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_reader_failures() {
        let path = Path::new("wagon.bin");
        let d = explain(
            path,
            "0x743  </FrontCouplingReceivingPoint> → </RearCouplingReceivingPoint>",
        );
        assert_eq!(d.title, gettext!("Wrong closing tag"));
        assert!(
            d.explanation
                .contains(&section("RearCouplingReceivingPoint"))
        );
        assert!(!d.explanation.contains("0x743"));
        for (error, title) in [
            (
                "Reading error on 0x53A offset (byte 1338): failed to fill whole buffer",
                "File ends unexpectedly",
            ),
            (
                "1:1 Unexpected end of stream: no root element found",
                "No root element in XML",
            ),
            ("Unsupported opcode: 0x77", "Unknown SERZ instruction"),
            (
                "Token in slot 0x03 not initialized on 0x23",
                "Invalid internal reference",
            ),
        ] {
            assert_eq!(explain(path, error).title, gettext!(title));
        }
    }
}
