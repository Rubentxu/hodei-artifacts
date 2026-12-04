//! The guard of AC#4 (HSP-385): the fixture of the console cannot claim a
//! truth the API contradicts.
//!
//! The fixture `frontend/src/features/console/__tests__/components/
//! CapabilityExplorer.test.tsx` is the **second truth** of the matrix of
//! capabilities: the production component derives the matrix from the
//! payload of the API and keeps no list of its own, so the manual copy
//! of the test is the only place where the truth is duplicated. Being a
//! copy made by hand, it drifts — and it has drifted twice already:
//! `apm:proxy` stayed declared as not supported after HSP-379 served it,
//! and `galaxy:group` stayed declared as not supported after HSP-376
//! served it. The accreditation was duplicated too: the fixture claimed a
//! native client for cells the API accredits by protocol alone.
//!
//! This check ties the lists of the fixture to the truth of the backend,
//! which is derived from the code:
//!
//! - `DECLARED_FORMATS` against `RepositoryFormat::declared()`;
//! - `MODES` against `RepositoryMode::all()`, and the number of cells of
//!   the fixture to formats times modalities;
//! - the keys of `UNSUPPORTED_NOTES` against the cells the release does
//!   not serve, and their notes against the note of the release;
//! - the accreditation of every served cell against the accreditation of
//!   the release: `protocol_only` for the cells the release accredits by
//!   protocol alone, `native_client` for the rest, and nothing else;
//! - the dialects of `DIALECTS` and `REFUSED_DIALECTS` against the
//!   dialect of the release.
//!
//! The guard is deliberately **narrow**: it reads the fixture with a
//! parser that recognises the shape the fixture has today, and it is
//! strict about that shape. A line it cannot read stops the check with a
//! message that says the shape changed and that the guard has to be
//! updated. That is the right outcome: the guard has to follow the
//! fixture, not be loosened to let anything through. A reformat of the
//! fixture is a legitimate change of the file, and the message names it
//! as the likeliest cause of a discrepancy.
//!
//! The drift already happened twice. Without this check it happens again
//! without any test noticing.

use std::collections::{BTreeMap, BTreeSet};

use hodei_catalog::conformance::{Accreditation, cell};
use hodei_catalog::{RepositoryFormat, RepositoryMode};

/// The fixture of the console that mirrors the matrix of capabilities.
const FIXTURE: &str =
    "frontend/src/features/console/__tests__/components/CapabilityExplorer.test.tsx";

/// The dialect the fixture shows for a refused cell that declares none.
///
/// The fixture resolves the dialect of a refused cell with its own
/// `REFUSED_DIALECTS` entry or, when the cell has none, with this word.
const THE_FALLBACK_DIALECT: &str = "unsupported";

/// The panic that says the shape of the fixture is not the one the guard
/// reads: the guard has to be updated, not loosened.
fn the_shape_changed(line: usize) -> ! {
    panic!("the shape of the fixture changed: the guard has to be updated (line {line})")
}

/// The fixture says nothing: there is nothing to tie to the backend.
fn the_fixture() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("the fixture of the console is not there ({path:?}): {error}")
    })
}

/// The lines of the block the fixture opens with `start` and closes with
/// `end`, with the number each line has in the file.
///
/// The first line of the block is the remainder of the line that opens
/// it: the marker of a declaration is never the whole line.
fn the_block(fixture: &str, start: &str, end: &str) -> Vec<(usize, String)> {
    let from = fixture.find(start).unwrap_or_else(|| {
        panic!("the fixture no longer declares {start:?}: the guard has to be updated")
    }) + start.len();
    let to = fixture[from..].find(end).unwrap_or_else(|| {
        panic!("the fixture no longer closes the block of {start:?}: the guard has to be updated")
    }) + from;
    let first_line = fixture[..from].lines().count();
    fixture[from..to]
        .split('\n')
        .enumerate()
        .map(|(offset, line)| (first_line + offset, line.to_string()))
        .collect()
}

/// The text of the single-quoted literal a line starts with, and the rest
/// of the line.
///
/// A literal with an escape is not read: the guard reads the plain
/// literals the fixture declares today, and anything else is a shape it
/// has to be taught before it can be checked.
fn the_quoted_at(line: &str) -> Option<(String, &str)> {
    let rest = line.trim_start().strip_prefix('\'')?;
    let end = rest.find('\'')?;
    let value = &rest[..end];
    if value.contains('\\') {
        return None;
    }
    Some((value.to_string(), &rest[end + 1..]))
}

/// The quoted literals of a line, or `None` when the line says anything
/// else.
fn the_quoted_values(line: &str) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        let (value, tail) = the_quoted_at(rest)?;
        values.push(value);
        rest = tail.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
    Some(values)
}

/// The key of an entry of a map and the rest of its line.
fn the_key_of(line: &str, quoted_key: bool) -> Option<(String, &str)> {
    if quoted_key {
        let (key, tail) = the_quoted_at(line)?;
        return Some((key, tail.trim_start().strip_prefix(':')?));
    }
    let trimmed = line.trim_start();
    let colon = trimmed.find(':')?;
    let key = trimmed[..colon].trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return None;
    }
    Some((key.to_string(), &trimmed[colon + 1..]))
}

/// The values of a list the fixture declares.
///
/// Every line that is not empty has to hold quoted literals and nothing
/// else. A line the guard cannot read stops the check: it is never
/// skipped in silence, because a shape it does not read is a shape it
/// cannot check.
fn the_values(fixture: &str, start: &str, end: &str) -> Vec<String> {
    let mut values = Vec::new();
    for (number, line) in the_block(fixture, start, end) {
        if line.trim().is_empty() {
            continue;
        }
        values.extend(the_quoted_values(&line).unwrap_or_else(|| the_shape_changed(number)));
    }
    values
}

/// One entry of a map the fixture declares.
struct Entry {
    /// The key of the entry.
    key: String,
    /// The value of the entry.
    value: String,
}

/// The entries of a map the fixture declares.
///
/// The fixture declares its maps in the shape prettier leaves: the key
/// in one line and the value in the next one when the pair does not fit
/// in the print width, and both in the same line when it does.
fn the_entries(fixture: &str, start: &str, end: &str, quoted_key: bool) -> Vec<Entry> {
    let lines: Vec<(usize, String)> = the_block(fixture, start, end)
        .into_iter()
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let (number, line) = &lines[index];
        let (key, rest) =
            the_key_of(line, quoted_key).unwrap_or_else(|| the_shape_changed(*number));
        let (value, next) = if rest.trim().is_empty() {
            let (value_number, value_line) = lines
                .get(index + 1)
                .unwrap_or_else(|| the_shape_changed(*number));
            let value =
                the_quoted_values(value_line).unwrap_or_else(|| the_shape_changed(*value_number));
            if value.len() != 1 {
                the_shape_changed(*value_number);
            }
            (value, index + 2)
        } else {
            let value = the_quoted_values(rest).unwrap_or_else(|| the_shape_changed(*number));
            if value.len() != 1 {
                the_shape_changed(*number);
            }
            (value, index + 1)
        };
        entries.push(Entry {
            key,
            value: value.into_iter().next().unwrap_or_default(),
        });
        index = next;
    }
    entries
}

/// The formats the fixture declares, in the order it declares them.
fn the_declared_formats(fixture: &str) -> Vec<String> {
    the_values(fixture, "const DECLARED_FORMATS = [", "]")
}

/// The modalities the fixture declares, in the order it declares them.
fn the_declared_modes(fixture: &str) -> Vec<String> {
    the_values(fixture, "const MODES = [", "]")
}

/// The cells the fixture refuses, with the note it gives for each one.
fn the_unsupported_notes(fixture: &str) -> BTreeMap<String, String> {
    the_entries(
        fixture,
        "const UNSUPPORTED_NOTES: Record<string, string> = {",
        "};",
        true,
    )
    .into_iter()
    .map(|entry| (entry.key, entry.value))
    .collect()
}

/// The cells the fixture declares as accredited by protocol only.
fn the_protocol_only_cells(fixture: &str) -> BTreeSet<String> {
    the_values(fixture, "const PROTOCOL_ONLY = new Set([", "])")
        .into_iter()
        .collect()
}

/// The dialect the fixture declares for every format it declares.
fn the_dialects(fixture: &str) -> BTreeMap<String, String> {
    the_entries(
        fixture,
        "const DIALECTS: Record<string, string> = {",
        "};",
        false,
    )
    .into_iter()
    .map(|entry| (entry.key, entry.value))
    .collect()
}

/// The dialect the fixture declares for every cell it refuses.
fn the_refused_dialects(fixture: &str) -> BTreeMap<String, String> {
    the_entries(
        fixture,
        "const REFUSED_DIALECTS: Record<string, string> = {",
        "};",
        true,
    )
    .into_iter()
    .map(|entry| (entry.key, entry.value))
    .collect()
}

/// Every cell of the matrix: the declared formats in the declared
/// modalities.
fn the_cells_of_the_matrix() -> BTreeSet<String> {
    let mut cells = BTreeSet::new();
    for format in RepositoryFormat::declared() {
        for mode in RepositoryMode::all() {
            cells.insert(format!("{}:{}", format.as_str(), mode.as_str()));
        }
    }
    cells
}

/// The cells the release serves: the format is declared, and the modality
/// is one it serves.
fn the_cells_the_release_serves() -> BTreeSet<String> {
    let mut served = BTreeSet::new();
    for format in RepositoryFormat::declared() {
        for mode in RepositoryMode::all() {
            if cell(*format, *mode).served {
                served.insert(format!("{}:{}", format.as_str(), mode.as_str()));
            }
        }
    }
    served
}

/// The cells the release does not serve.
fn the_cells_the_release_does_not_serve() -> BTreeSet<String> {
    the_cells_of_the_matrix()
        .difference(&the_cells_the_release_serves())
        .cloned()
        .collect()
}

/// The format and the modality of a cell key.
fn the_cell_of(key: &str) -> (RepositoryFormat, RepositoryMode) {
    let (format, mode) = key
        .split_once(':')
        .unwrap_or_else(|| panic!("the cell key {key:?} is not a format and a modality"));
    let format = RepositoryFormat::declared()
        .iter()
        .find(|declared| declared.as_str() == format)
        .unwrap_or_else(|| {
            panic!("the cell key {key:?} names a format the release does not declare")
        });
    let mode = RepositoryMode::all()
        .iter()
        .find(|declared| declared.as_str() == mode)
        .unwrap_or_else(|| {
            panic!("the cell key {key:?} names a modality the release does not know")
        });
    (*format, *mode)
}

/// The fixture declares the formats the release declares.
#[test]
fn the_fixture_declares_exactly_the_formats_the_release_declares() {
    let fixture = the_fixture();
    let declared = the_declared_formats(&fixture);
    let canonical: Vec<String> = RepositoryFormat::declared()
        .iter()
        .map(|format| format.as_str().to_string())
        .collect();

    assert_eq!(
        declared, canonical,
        "the fixture does not declare the formats the release declares: the guard \
         has to be updated, or the fixture has to declare them all. A reformat of \
         the fixture can also be the cause: the guard reads the shape the fixture \
         has today"
    );
}

/// The fixture declares the modalities the release declares, in order.
#[test]
fn the_fixture_declares_exactly_the_modalities_the_release_declares() {
    let fixture = the_fixture();
    let declared = the_declared_modes(&fixture);
    let canonical: Vec<String> = RepositoryMode::all()
        .iter()
        .map(|mode| mode.as_str().to_string())
        .collect();

    assert_eq!(
        declared, canonical,
        "the fixture does not declare the modalities the release declares, or it \
         declares them in another order: the guard has to be updated, or the \
         fixture has to declare them all. A reformat of the fixture can also be \
         the cause"
    );
}

/// The fixture holds one cell per format and per modality.
#[test]
fn the_fixture_holds_one_cell_per_format_and_modality() {
    let fixture = the_fixture();
    let cells = the_declared_formats(&fixture).len() * the_declared_modes(&fixture).len();
    let canonical = RepositoryFormat::declared().len() * RepositoryMode::all().len();

    assert_eq!(
        cells, canonical,
        "the fixture does not hold one cell per format and per modality of the \
         release: the guard has to be updated, or the fixture has to hold them \
         all. A reformat of the fixture can also be the cause"
    );
}

/// The fixture refuses exactly the cells the release does not serve.
///
/// This is the check that failed twice: `apm:proxy` after HSP-379 and
/// `galaxy:group` after HSP-376 were still declared as not supported by
/// the fixture while the release served them.
#[test]
fn the_fixture_refuses_exactly_the_cells_the_release_does_not_serve() {
    let fixture = the_fixture();
    let notes = the_unsupported_notes(&fixture);
    let said: BTreeSet<String> = notes.keys().cloned().collect();
    let release = the_cells_the_release_does_not_serve();

    assert_eq!(
        said, release,
        "the fixture and the release do not say the same thing about the cells that \
         are not supported: the fixture says {said:?} and the release says {release:?}. \
         A reformat of the fixture can also be the cause"
    );

    // Every refusal says why: a cell the release refuses has a reason in
    // the fixture, not only a name.
    for key in &release {
        let note = notes
            .get(key)
            .unwrap_or_else(|| panic!("the fixture does not say why it refuses {key}"));
        assert!(
            !note.trim().is_empty(),
            "the fixture refuses {key} without saying why"
        );
    }
}

/// The fixture accredits every served cell the way the release accredits
/// it.
///
/// The partition is complete: every served cell is `protocol_only` when
/// the release accredits it by protocol alone, and `native_client` in
/// every other case. A served cell that stops being accredited would
/// leave the release with nothing to say about it, and the fixture would
/// be claiming a native client the release no longer proves.
#[test]
fn the_fixture_accredits_every_served_cell_the_way_the_release_accredits_it() {
    let fixture = the_fixture();
    let said = the_protocol_only_cells(&fixture);
    let served = the_cells_the_release_serves();

    for key in &served {
        let (format, mode) = the_cell_of(key);
        let release = match cell(format, mode).status {
            Accreditation::ProtocolOnly => "protocol_only",
            Accreditation::NativeClient => "native_client",
            Accreditation::NotSupported => "not_supported",
        };
        let fixture_says = if said.contains(key) {
            "protocol_only"
        } else {
            "native_client"
        };

        assert_eq!(
            fixture_says, release,
            "the fixture and the release do not say the same thing about the \
             accreditation of {key}: the fixture says {fixture_says:?} and the \
             release says {release:?}. A reformat of the fixture can also be the cause"
        );
    }

    // The fixture claims nothing for a cell the release does not serve.
    for key in &said {
        assert!(
            served.contains(key),
            "the fixture accredits {key} by protocol only, and the release does not \
             serve it"
        );
    }
}

/// The fixture says the same reason the release says for every refused
/// cell.
#[test]
fn the_fixture_states_the_reason_the_release_states_for_every_refused_cell() {
    let fixture = the_fixture();
    let notes = the_unsupported_notes(&fixture);

    for key in the_cells_the_release_does_not_serve() {
        let (format, mode) = the_cell_of(&key);
        let said = notes
            .get(&key)
            .unwrap_or_else(|| panic!("the fixture does not say why it refuses {key}"));
        let release = cell(format, mode).note;

        assert_eq!(
            said, release,
            "the fixture and the release do not say the same thing about the reason \
             of {key}: the fixture says {said:?} and the release says {release:?}. A \
             reformat of the fixture can also be the cause"
        );
    }
}

/// The fixture names the dialect the release names for every refused
/// cell.
#[test]
fn the_fixture_names_the_dialect_the_release_names_for_every_refused_cell() {
    let fixture = the_fixture();
    let dialects = the_refused_dialects(&fixture);

    for (key, said) in &dialects {
        let (format, mode) = the_cell_of(key);
        assert!(
            !cell(format, mode).served,
            "the fixture names a dialect for {key}, and the release serves that cell"
        );
        assert_eq!(
            said,
            cell(format, mode).dialect,
            "the fixture and the release do not name the same dialect for {key}: the \
             fixture says {said:?} and the release says {:?}. A reformat of the \
             fixture can also be the cause",
            cell(format, mode).dialect
        );
    }

    for key in the_cells_the_release_does_not_serve() {
        let (format, mode) = the_cell_of(&key);
        let said = dialects
            .get(&key)
            .map(String::as_str)
            .unwrap_or(THE_FALLBACK_DIALECT);
        assert_eq!(
            said,
            cell(format, mode).dialect,
            "the fixture and the release do not name the same dialect for {key}: the \
             fixture says {said:?} and the release says {:?}. A reformat of the \
             fixture can also be the cause",
            cell(format, mode).dialect
        );
    }
}

/// The fixture names the dialect the release names for every served cell.
///
/// The release names one dialect per cell, and a format whose served
/// cells all speak the same dialect is one entry of the map of the
/// fixture. A format whose served cells speak different dialects —the
/// provider mirror and the module registry of terraform— is not, and the
/// fixture resolves it per modality: the dialect the release names has
/// to be in the fixture either way.
#[test]
fn the_fixture_names_the_dialect_the_release_names_for_every_served_cell() {
    let fixture = the_fixture();
    let dialects = the_dialects(&fixture);

    for key in dialects.keys() {
        assert!(
            RepositoryFormat::declared()
                .iter()
                .any(|format| format.as_str() == key),
            "the fixture names a dialect for {key}, and the release does not declare \
             that format"
        );
    }

    for format in RepositoryFormat::declared() {
        let served: BTreeSet<&str> = RepositoryMode::all()
            .iter()
            .filter(|mode| cell(*format, **mode).served)
            .map(|mode| cell(*format, *mode).dialect)
            .collect();

        if served.len() == 1 {
            let release = *served.iter().next().unwrap_or(&"");
            let said = dialects.get(format.as_str()).unwrap_or_else(|| {
                panic!(
                    "the fixture does not name the dialect of the served cells of {}",
                    format.as_str()
                )
            });
            assert_eq!(
                said,
                release,
                "the fixture and the release do not name the same dialect for the \
                 served cells of {}: the fixture says {said:?} and the release says \
                 {release:?}. A reformat of the fixture can also be the cause",
                format.as_str()
            );
        } else {
            assert!(
                !dialects.contains_key(format.as_str()),
                "the fixture names one dialect for {}, and its served cells speak \
                 different ones. A reformat of the fixture can also be the cause",
                format.as_str()
            );
            for dialect in served {
                assert!(
                    fixture.contains(&format!("'{dialect}'")),
                    "the fixture does not name the dialect {dialect:?} of the served \
                     cells of {}",
                    format.as_str()
                );
            }
        }
    }
}
