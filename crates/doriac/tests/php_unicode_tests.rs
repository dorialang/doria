//! PHP output's Unicode `String` operations read tables generated from the
//! Unicode data the native runtime reads (`doria_unicode::tables`). These
//! checks fail when the two come from different Unicode data, or when PHP's
//! segmentation, widths or case mappings differ from the native runtime's.

#[path = "common/execution_directory.rs"]
mod execution_directory;

use std::collections::BTreeMap;
use std::process::Command;

use doria_unicode::tables::{tables, Tables};
use execution_directory::ExecutionDirectory;

fn php_available() -> bool {
    Command::new("php")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

#[test]
fn php_tables_carry_the_native_unicode_version_and_data() {
    let runtime = doriac::codegen_php::unicode_runtime();
    let version = format!(
        "public const VERSION = \"{}\";",
        doria_unicode::UNICODE_VERSION
    );
    assert!(
        runtime.contains(&version),
        "PHP output's Unicode tables are not the native runtime's Unicode {}; rebuild doriac with \
         `cargo build -p doriac`, which generates them from doria_unicode",
        doria_unicode::UNICODE_VERSION
    );
    let data = tables();
    assert_eq!(data.unicode_version, doria_unicode::UNICODE_VERSION);
    let first = data.grapheme_break.first().expect("grapheme breaks");
    assert!(
        runtime.contains(&format!("public const BREAK_STARTS = [{},", first.0)),
        "PHP output's grapheme table does not start where the native one does"
    );
}

#[test]
fn the_case_tables_hold_every_code_point_whose_case_changes() {
    // The native runtime maps each code point; the tables must hold every
    // one that changes, with the same text.
    let data = tables();
    let table = |mapping: &[(u32, String)]| mapping.iter().cloned().collect::<BTreeMap<_, _>>();
    let (lower, upper, fold) = (table(&data.lower), table(&data.upper), table(&data.fold));
    for code_point in 0..=0x10FFFF_u32 {
        let Some(character) = char::from_u32(code_point) else {
            continue;
        };
        let text = character.to_string();
        for (mapping, table) in [
            (doria_unicode::CaseMapping::Lower, &lower),
            (doria_unicode::CaseMapping::Upper, &upper),
            (doria_unicode::CaseMapping::Fold, &fold),
        ] {
            let mut output = vec![0; doria_unicode::case_output_length(&text, mapping).unwrap()];
            let written = doria_unicode::write_case(&text, mapping, &mut output).unwrap();
            let mapped = std::str::from_utf8(&output[..written]).unwrap();
            let expected = (mapped != text).then(|| mapped.to_string());
            assert_eq!(
                table.get(&code_point).cloned(),
                expected,
                "U+{code_point:04X} {mapping:?}"
            );
        }
    }
}

/// One code point of each combination of the properties segmentation and
/// width read, as the native tables give them.
fn representatives(data: &Tables) -> Vec<char> {
    let lookup = |ranges: &[(u32, u32, u8)], code_point: u32| {
        ranges
            .iter()
            .find(|range| range.0 <= code_point && code_point <= range.1)
            .map_or(0, |range| range.2)
    };
    let contains = |ranges: &[(u32, u32)], code_point: u32| {
        ranges
            .iter()
            .any(|range| range.0 <= code_point && code_point <= range.1)
    };
    let mut starts = data
        .grapheme_break
        .iter()
        .map(|range| range.0)
        .chain(data.conjunct_break.iter().map(|range| range.0))
        .chain(data.extended_pictographic.iter().map(|range| range.0))
        .chain(data.wide.iter().map(|range| range.0))
        .chain(data.emoji_presentation.iter().map(|range| range.0))
        .chain(data.emoji.iter().map(|range| range.0))
        .chain(data.not_drawn.iter().map(|range| range.0))
        .chain(['a' as u32, '\u{4E2D}' as u32, '\u{FE0F}' as u32])
        .collect::<Vec<_>>();
    starts.sort_unstable();
    let mut classes = BTreeMap::new();
    for code_point in starts {
        let Some(character) = char::from_u32(code_point) else {
            continue;
        };
        let class = (
            lookup(&data.grapheme_break, code_point),
            lookup(&data.conjunct_break, code_point),
            contains(&data.extended_pictographic, code_point),
            contains(&data.wide, code_point),
            contains(&data.emoji_presentation, code_point),
            contains(&data.emoji, code_point),
            contains(&data.not_drawn, code_point),
        );
        classes.entry(class).or_insert(character);
    }
    classes.into_values().collect()
}

#[test]
fn php_segments_measures_and_maps_case_as_the_native_runtime_does() {
    if !php_available() {
        eprintln!("PHP unavailable; Unicode conformance skipped");
        return;
    }
    let data = tables();
    let characters = representatives(&data);
    let mut texts = Vec::new();
    for &first in &characters {
        texts.push(first.to_string());
        for &second in &characters {
            texts.push(format!("{first}{second}"));
            for &third in &characters {
                texts.push(format!("{first}{second}{third}"));
            }
        }
    }
    texts.extend(
        [
            "\u{1F1FA}\u{1F1F8}\u{1F1EC}\u{1F1E7}\u{1F1EB}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{0915}\u{094D}\u{0937}\u{093F}",
            "\u{0915}\u{094D}\u{200D}\u{0937}",
            "\u{1100}\u{1161}\u{11A8}\u{AC00}\u{11A8}",
            "a\r\nb\u{0301}\u{200B}",
            "ΑΣ ΣΑΣ. Σ ΣΑΣ'Σ",
            "Straße ﬁx İstanbul ǅ",
        ]
        .map(String::from),
    );
    // Case mapping: every code point whose case changes, one per text.
    for (code_point, _) in data.lower.iter().chain(&data.upper).chain(&data.fold) {
        if let Some(character) = char::from_u32(*code_point) {
            texts.push(character.to_string());
        }
    }
    texts.sort();
    texts.dedup();

    let expected = texts
        .iter()
        .map(|text| {
            let boundaries = doria_unicode::grapheme_boundaries(text)
                .map(|boundary| boundary.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let case = |mapping| {
                let mut output = vec![0; doria_unicode::case_output_length(text, mapping).unwrap()];
                let written = doria_unicode::write_case(text, mapping, &mut output).unwrap();
                output.truncate(written);
                hex(&output)
            };
            format!(
                "{boundaries};{};{};{};{}",
                doria_unicode::display_width(text),
                case(doria_unicode::CaseMapping::Lower),
                case(doria_unicode::CaseMapping::Upper),
                case(doria_unicode::CaseMapping::Fold),
            )
        })
        .collect::<Vec<_>>();

    let directory = ExecutionDirectory::new();
    let corpus = directory.path().join("corpus.txt");
    std::fs::write(
        &corpus,
        texts
            .iter()
            .map(|text| hex(text.as_bytes()))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let script = directory.path().join("unicode.php");
    std::fs::write(
        &script,
        format!(
            "<?php\n{}\nforeach (file($argv[1], FILE_IGNORE_NEW_LINES) as $line) {{\n    $text = hex2bin($line);\n    echo implode(',', __DoriaUnicode::boundaries($text)), ';', __DoriaUnicode::displayWidth($text), ';',\n        bin2hex(__DoriaUnicode::mapCase($text, 0)), ';', bin2hex(__DoriaUnicode::mapCase($text, 1)), ';',\n        bin2hex(__DoriaUnicode::mapCase($text, 2)), \"\\n\";\n}}\n",
            doriac::codegen_php::unicode_runtime()
        ),
    )
    .unwrap();
    let output = Command::new("php")
        .arg(&script)
        .arg(&corpus)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let actual = String::from_utf8(output.stdout).unwrap();
    let actual = actual.lines().collect::<Vec<_>>();
    assert_eq!(actual.len(), expected.len());
    let differences = texts
        .iter()
        .zip(expected.iter().zip(&actual))
        .filter(|(_, (expected, actual))| expected != *actual)
        .take(10)
        .map(|(text, (expected, actual))| format!("{text:?}: native {expected}, PHP {actual}"))
        .collect::<Vec<_>>();
    assert!(
        differences.is_empty(),
        "{} of {} texts differ:\n{}",
        texts
            .iter()
            .zip(expected.iter().zip(&actual))
            .filter(|(_, (expected, actual))| expected != *actual)
            .count(),
        texts.len(),
        differences.join("\n")
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
