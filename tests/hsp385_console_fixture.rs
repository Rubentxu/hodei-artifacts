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
//! - `MODES` against `RepositoryMode::all()`, and the cells the fixture
//!   holds against the cells of the matrix of the release;
//! - the keys of `UNSUPPORTED_NOTES` against the cells the release does
//!   not serve, and their notes against the note of the release;
//! - the accreditation of every served cell against the accreditation of
//!   the release: `protocol_only` for the cells the release accredits by
//!   protocol alone, `native_client` for the rest, and nothing else;
//! - the dialect of every served cell against the dialect of the
//!   release, cell by cell, and the dialect of every refused cell
//!   against the dialect of the release;
//! - the deployment features every served cell requires against the ones
//!   the API answers, cell by cell;
//! - the reason the fixture shows for the missing signing keys against
//!   the reason the backend answers;
//! - every suite the fixture names against the suites of the workspace:
//!   a suite that does not exist is a suite nobody can run.
//!
//! Every truth of the fixture is tied **per cell**, and not per format:
//! the release names one dialect and one list of requirements per cell,
//! and a format whose cells differ is not a truth a format can carry.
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
//! A literal the fixture escapes is read, and read as the value it
//! spells: a refusal note that says `it isn't` is compared as `it isn't`,
//! not as `it isn\'t`. An escape the guard does not know is named as
//! such, so that a fixture nobody can read is never reported as a
//! fixture the guard cannot read. The literal is read with the quotes it
//! has, single or double, because prettier rewrites a string that holds
//! an apostrophe with double quotes, and the guard has to read what
//! prettier leaves behind.
//!
//! The list of requirements of a cell is compared as a **set**: the order
//! of the names is not a truth, and a reordering in the backend is not a
//! drift. The list of the fixture is read spread over several lines when
//! prettier wraps it, because a reformat of the fixture is not a drift
//! either.
//!
//! The drift already happened twice. Without this check it happens again.

use std::collections::{BTreeMap, BTreeSet};

use hodei_artifacts_api::handlers::capabilities::{
    SIGNED_URLS_UNAVAILABLE_REASON, required_deployment_features,
};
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

/// The marker of the map of the refusal notes of the fixture.
const UNSUPPORTED_NOTES: &str = "const UNSUPPORTED_NOTES: Record<string, string> = {";

/// The marker of the map of the dialects of the served cells.
const CELL_DIALECTS: &str = "const CELL_DIALECTS: Record<string, string> = {";

/// The marker of the map of the dialects of the refused cells.
const REFUSED_DIALECTS: &str = "const REFUSED_DIALECTS: Record<string, string> = {";

/// The marker of the map of the requirements of the served cells.
const CELL_REQUIRES: &str = "const CELL_REQUIRES: Record<string, string[]> = {";

/// The marker that closes a map of the fixture.
const THE_END_OF_A_MAP: &str = "};";

/// The panic that says the shape of the fixture is not the one the guard
/// reads: the guard has to be updated, not loosened.
fn the_shape_changed(line: usize) -> ! {
    panic!("the shape of the fixture changed: the guard has to be updated (line {line})")
}

/// The panic that says the fixture holds an escape the guard does not
/// read: the guard has to learn it, not the fixture to be blamed.
fn the_escape_is_not_read(line: usize, escape: &str) -> ! {
    panic!(
        "the fixture holds an escape the guard does not read ({escape:?}, line {line}): \
         the guard has to learn the escape, or the fixture has to spell the value \
         another way"
    )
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

/// Why a literal of the fixture could not be read.
enum LiteralError {
    /// The text is not a quoted literal.
    NotALiteral,
    /// The literal holds an escape the guard does not read.
    UnknownEscape(String),
}

/// The panic that says the fixture holds a literal the guard cannot read.
fn the_literal_is_not_read(line: usize, error: LiteralError) -> ! {
    match error {
        LiteralError::NotALiteral => the_shape_changed(line),
        LiteralError::UnknownEscape(escape) => the_escape_is_not_read(line, &escape),
    }
}

/// The character an escape sequence spells, and how many bytes it takes
/// from the escape character on.
///
/// The escapes are the ones a TypeScript literal spells, so the value
/// the guard compares is the value the fixture holds and not the text
/// the fixture writes.
fn the_escaped(rest: &str, index: usize) -> Option<(char, usize)> {
    let bytes = rest.as_bytes();
    let escaped = *bytes.get(index)?;
    let simple = match escaped {
        b'\'' => Some(('\'', 1)),
        b'\\' => Some(('\\', 1)),
        b'"' => Some(('"', 1)),
        b'n' => Some(('\n', 1)),
        b'r' => Some(('\r', 1)),
        b't' => Some(('\t', 1)),
        b'b' => Some(('\u{8}', 1)),
        b'f' => Some(('\u{c}', 1)),
        b'v' => Some(('\u{b}', 1)),
        b'0' => Some(('\0', 1)),
        _ => None,
    };
    if let Some(character) = simple {
        return Some(character);
    }
    match escaped {
        b'x' => {
            let hex = rest.get(index + 1..index + 3)?;
            let code = u32::from_str_radix(hex, 16).ok()?;
            Some((char::from_u32(code)?, 3))
        }
        b'u' => {
            if rest.get(index + 1..index + 2) == Some("{") {
                let close = rest[index + 2..].find('}')? + index + 2;
                let hex = rest.get(index + 2..close)?;
                let code = u32::from_str_radix(hex, 16).ok()?;
                Some((char::from_u32(code)?, close - index + 1))
            } else {
                let hex = rest.get(index + 1..index + 5)?;
                let code = u32::from_str_radix(hex, 16).ok()?;
                Some((char::from_u32(code)?, 5))
            }
        }
        _ => None,
    }
}

/// The text of the quoted literal a line starts with, and the rest of
/// the line.
///
/// The literal is read with its escapes: the value the guard compares is
/// the value the fixture spells, so a note with an apostrophe is a note
/// the guard reads and not a shape it cannot read.
///
/// The quotes are the ones the literal has, single or double: prettier
/// rewrites a string that holds an apostrophe with double quotes, and
/// the guard has to read what prettier leaves behind.
fn the_quoted_at(line: &str) -> Result<(String, &str), LiteralError> {
    let trimmed = line.trim_start();
    let quote = match trimmed.chars().next() {
        Some(quote @ ('\'' | '"')) => quote,
        _ => return Err(LiteralError::NotALiteral),
    };
    let rest = &trimmed[quote.len_utf8()..];
    let bytes = rest.as_bytes();
    let mut value = String::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            byte if byte == quote as u8 => return Ok((value, &rest[index + 1..])),
            b'\\' => {
                let escape = rest
                    .get(index + 1..index + 2)
                    .ok_or_else(|| LiteralError::UnknownEscape("\\".to_string()))?;
                let (character, consumed) = the_escaped(rest, index + 1)
                    .ok_or_else(|| LiteralError::UnknownEscape(escape.to_string()))?;
                value.push(character);
                index += 1 + consumed;
            }
            _ => {
                let character = rest[index..]
                    .chars()
                    .next()
                    .ok_or(LiteralError::NotALiteral)?;
                value.push(character);
                index += character.len_utf8();
            }
        }
    }
    Err(LiteralError::NotALiteral)
}

/// The quoted literals of a line, or the reason the line cannot be read.
fn the_quoted_values(line: &str) -> Result<Vec<String>, LiteralError> {
    let mut values = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        let (value, tail) = the_quoted_at(rest)?;
        values.push(value);
        rest = tail.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix(',')
            .ok_or(LiteralError::NotALiteral)?
            .trim_start();
    }
    Ok(values)
}

/// The quoted literals of a list the fixture declares.
///
/// The list is written between brackets, and the comma that closes the
/// entry is not part of it. The list is read spread over the lines
/// prettier leaves it in, so that a list that does not fit in the print
/// width is still a list the guard reads.
fn the_list_values(text: &str) -> Result<Vec<String>, LiteralError> {
    let trimmed = text.trim().trim_end_matches(',').trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or(LiteralError::NotALiteral)?;
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    the_quoted_values(&inner.replace('\n', " "))
}

/// The brackets a text opens and closes, and the ones a literal holds are
/// not counted.
///
/// A list that prettier wrapped opens a bracket it closes in another
/// line, and this is what tells the reader that the entry continues.
fn the_brackets(text: &str) -> (usize, usize) {
    let mut opens = 0;
    let mut closes = 0;
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '\'' | '"' => {
                let quote = character;
                while let Some(inner) = characters.next() {
                    if inner == '\\' {
                        characters.next();
                        continue;
                    }
                    if inner == quote {
                        break;
                    }
                }
            }
            '[' => opens += 1,
            ']' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

/// Whether a text opens a list it does not close yet.
fn the_list_is_open(text: &str) -> bool {
    let (opens, closes) = the_brackets(text);
    opens > closes
}

/// The key of an entry of a map and the rest of its line.
fn the_key_of(line: &str, quoted_key: bool) -> Option<(String, &str)> {
    if quoted_key {
        let (key, tail) = the_quoted_at(line).ok()?;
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
        values.extend(
            the_quoted_values(&line).unwrap_or_else(|error| the_literal_is_not_read(number, error)),
        );
    }
    values
}

/// One entry of a map the fixture declares.
struct Entry {
    /// The key of the entry.
    key: String,
    /// The text that holds the value of the entry.
    value: String,
    /// The line the value of the entry is written in.
    line: usize,
}

/// The entries of a map the fixture declares.
///
/// The fixture declares its maps in the shape prettier leaves: the key
/// in one line and the value in the next one when the pair does not fit
/// in the print width, and both in the same line when it does. A list
/// that does not fit in the print width is spread over several lines,
/// and the entry continues until the list closes.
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
        let (value, value_line, mut next) = if rest.trim().is_empty() {
            let (value_number, value_line) = lines
                .get(index + 1)
                .unwrap_or_else(|| the_shape_changed(*number));
            (value_line.clone(), *value_number, index + 2)
        } else {
            (rest.to_string(), *number, index + 1)
        };
        let mut value = value;
        while the_list_is_open(&value) {
            let (_, next_line) = lines
                .get(next)
                .unwrap_or_else(|| the_shape_changed(value_line));
            value.push('\n');
            value.push_str(next_line);
            next += 1;
        }
        entries.push(Entry {
            key,
            value,
            line: value_line,
        });
        index = next;
    }
    entries
}

/// The single value of an entry of a map the fixture declares.
fn the_single_value(entry: &Entry) -> String {
    let values = the_quoted_values(entry.value.trim().trim_end_matches(','))
        .unwrap_or_else(|error| the_literal_is_not_read(entry.line, error));
    if values.len() != 1 {
        the_shape_changed(entry.line);
    }
    values.into_iter().next().unwrap_or_default()
}

/// The panic that says the fixture declares a key twice.
///
/// A duplicated key is a truth the guard cannot read: in JavaScript the
/// last one wins, so a wrong entry can hide behind a right one, and the
/// map the fixture holds is not the map the guard reads.
fn the_key_is_declared_twice(key: &str, name: &str) -> ! {
    panic!(
        "the fixture declares the key {key:?} twice in {name}: the last one wins in \
         JavaScript, so the guard cannot tell which one the fixture means"
    )
}

/// The map the fixture declares, with a check for a duplicated key.
fn the_map(
    fixture: &str,
    start: &str,
    end: &str,
    quoted_key: bool,
    name: &str,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in the_entries(fixture, start, end, quoted_key) {
        if map.contains_key(&entry.key) {
            the_key_is_declared_twice(&entry.key, name);
        }
        map.insert(entry.key.clone(), the_single_value(&entry));
    }
    map
}

/// The map of lists the fixture declares, with a check for a duplicated
/// key.
fn the_lists_map(
    fixture: &str,
    start: &str,
    end: &str,
    quoted_key: bool,
    name: &str,
) -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    for entry in the_entries(fixture, start, end, quoted_key) {
        if map.contains_key(&entry.key) {
            the_key_is_declared_twice(&entry.key, name);
        }
        let values = the_list_values(&entry.value)
            .unwrap_or_else(|error| the_literal_is_not_read(entry.line, error));
        map.insert(entry.key, values);
    }
    map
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
    the_map(
        fixture,
        UNSUPPORTED_NOTES,
        THE_END_OF_A_MAP,
        true,
        "the map of the refusal notes",
    )
}

/// The cells the fixture declares as accredited by protocol only.
fn the_protocol_only_cells(fixture: &str) -> BTreeSet<String> {
    the_values(fixture, "const PROTOCOL_ONLY = new Set([", "])")
        .into_iter()
        .collect()
}

/// The dialect the fixture declares for every served cell.
fn the_cell_dialects(fixture: &str) -> BTreeMap<String, String> {
    the_map(
        fixture,
        CELL_DIALECTS,
        THE_END_OF_A_MAP,
        true,
        "the map of the dialects",
    )
}

/// The dialect the fixture declares for every cell it refuses.
fn the_refused_dialects(fixture: &str) -> BTreeMap<String, String> {
    the_map(
        fixture,
        REFUSED_DIALECTS,
        THE_END_OF_A_MAP,
        true,
        "the map of the refused dialects",
    )
}

/// The deployment features the fixture declares for every served cell.
fn the_cell_requires(fixture: &str) -> BTreeMap<String, Vec<String>> {
    the_lists_map(
        fixture,
        CELL_REQUIRES,
        THE_END_OF_A_MAP,
        true,
        "the map of the requirements",
    )
}

/// The text the fixture declares for a constant.
///
/// The value is the literal that follows the declaration, whether it is
/// in the same line or in the next one.
fn the_constant(fixture: &str, declaration: &str) -> String {
    let from = fixture.find(declaration).unwrap_or_else(|| {
        panic!("the fixture no longer declares {declaration:?}: the guard has to be updated")
    }) + declaration.len();
    let line = fixture[..from].lines().count();
    let rest = fixture[from..].trim_start();
    let (value, _) =
        the_quoted_at(rest).unwrap_or_else(|error| the_literal_is_not_read(line, error));
    value
}

/// The suites the fixture names in its conformance mock.
fn the_named_suites(fixture: &str) -> Vec<String> {
    let mut suites = Vec::new();
    for (number, line) in the_block(
        fixture,
        "const CONFORMANCE: Record<string, ModeCapability['conformance']> = {",
        THE_END_OF_A_MAP,
    ) {
        let mut from = 0;
        while let Some(at) = line[from..].find("suite:") {
            let start = from + at + "suite:".len();
            let rest = line[start..].trim_start();
            let (value, _) =
                the_quoted_at(rest).unwrap_or_else(|error| the_literal_is_not_read(number, error));
            suites.push(value);
            from = start;
        }
    }
    suites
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

/// The fixture holds every cell of the matrix of the release.
///
/// The cells the fixture holds are the declared formats in the declared
/// modalities: they have to be **the same cells** the release holds, and
/// not the same number of them. The partition is complete too: what the
/// fixture serves and what it refuses is every cell of the matrix, and
/// the cells it serves are the cells the release serves.
#[test]
fn the_fixture_holds_every_cell_of_the_matrix_of_the_release() {
    let fixture = the_fixture();
    let formats = the_declared_formats(&fixture);
    let modes = the_declared_modes(&fixture);
    let mut held = BTreeSet::new();
    for format in &formats {
        for mode in &modes {
            held.insert(format!("{format}:{mode}"));
        }
    }
    let matrix = the_cells_of_the_matrix();

    assert_eq!(
        held, matrix,
        "the fixture does not hold the same cells the release holds: the fixture \
         holds {held:?} and the release holds {matrix:?}. A reformat of the \
         fixture can also be the cause"
    );

    let refused = the_unsupported_notes(&fixture).len();
    let served_by_fixture = held.len() - refused;
    let served_by_release = the_cells_the_release_serves().len();

    assert_eq!(
        served_by_fixture, served_by_release,
        "the fixture serves {served_by_fixture} cells and the release serves \
         {served_by_release}: the cells the fixture does not refuse are the cells \
         the fixture serves, and they have to be the cells the release serves"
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
/// The dialect belongs to the cell and not to the format: the release
/// names one dialect per cell, and terraform names two —the module
/// registry in its hosted cell and the provider network mirror in its
/// proxy one. The fixture therefore declares one entry per served cell,
/// and every entry has to say exactly what the release says for that
/// cell: a cell whose dialect is wrong, a cell whose dialect is missing
/// and a dialect that belongs to another cell are all drift.
#[test]
fn the_fixture_names_the_dialect_the_release_names_for_every_served_cell() {
    let fixture = the_fixture();
    let dialects = the_cell_dialects(&fixture);
    let served = the_cells_the_release_serves();

    for key in &served {
        let (format, mode) = the_cell_of(key);
        let said = dialects.get(key).unwrap_or_else(|| {
            panic!("the fixture does not name the dialect of the served cell {key}")
        });
        let release = cell(format, mode).dialect;

        assert_eq!(
            said, release,
            "the fixture and the release do not name the same dialect for {key}: the \
             fixture says {said:?} and the release says {release:?}. A reformat of \
             the fixture can also be the cause"
        );
    }

    for key in dialects.keys() {
        assert!(
            served.contains(key),
            "the fixture names a dialect for {key}, and the release does not serve \
             that cell"
        );
    }
}

/// The fixture requires what the release requires for every served cell.
///
/// The API answers the deployment features a cell needs in its `requires`
/// field, and the fixture used to answer them out of a rule of its own:
/// a rule that drifts without anybody noticing, which is the very thing
/// this guard exists to stop. Every served cell has to name exactly the
/// features the API names for it, and no cell the release does not serve
/// may name any.
///
/// The two lists are compared as **sets**: the order of the names is not
/// a truth, and a reordering in the backend is not a drift. A name that
/// is missing, a name that is too many and a name that is repeated are
/// all drift, because the sets are not the same.
#[test]
fn the_fixture_requires_what_the_release_requires_for_every_served_cell() {
    let fixture = the_fixture();
    let requires = the_cell_requires(&fixture);
    let served = the_cells_the_release_serves();

    for key in &served {
        let (format, mode) = the_cell_of(key);
        let mut said = requires.get(key).cloned().unwrap_or_default();
        said.sort();
        let mut release = required_deployment_features(format, mode);
        release.sort();

        assert_eq!(
            said, release,
            "the fixture and the release do not require the same deployment features \
             for {key}: the fixture says {said:?} and the release says {release:?}. \
             A reformat of the fixture can also be the cause"
        );
    }

    for key in requires.keys() {
        assert!(
            served.contains(key),
            "the fixture declares the requirements of {key}, and the release does \
             not serve that cell"
        );
    }
}

/// The fixture declares no key twice.
///
/// A duplicated key is accepted in silence by JavaScript: the last one
/// wins, so a wrong entry can hide behind a right one, and the guard
/// would read a map that is not the map the fixture holds.
#[test]
fn the_fixture_declares_no_duplicated_key() {
    let fixture = the_fixture();
    // Reading the maps is what detects the duplication: each one of them
    // refuses a key it has already read.
    the_unsupported_notes(&fixture);
    the_refused_dialects(&fixture);
    the_cell_dialects(&fixture);
    the_cell_requires(&fixture);
}

/// The fixture says the reason the backend says for the missing signing
/// keys.
///
/// The reason of the degraded cell of terraform is a text the backend
/// owns, and the fixture used to hold a copy of it: a copy that drifts
/// without anybody noticing, and a test that compares the copy with
/// itself stays green while it drifts.
#[test]
fn the_fixture_says_the_reason_the_backend_says_for_the_missing_signing_keys() {
    let fixture = the_fixture();
    let said = the_constant(&fixture, "const SIGNED_URLS_REASON =");

    assert_eq!(
        said, SIGNED_URLS_UNAVAILABLE_REASON,
        "the fixture and the backend do not say the same thing about the missing \
         signing keys: the fixture says {said:?} and the backend says \
         {SIGNED_URLS_UNAVAILABLE_REASON:?}. A reformat of the fixture can also be \
         the cause"
    );
}

/// Every suite the fixture names is a suite of the workspace.
///
/// The fixture names the suites its conformance mock reports, and a suite
/// that does not exist is a suite nobody can run: the mock would claim
/// evidence that does not exist. The suite of a workspace is the file
/// `tests/<suite>.rs`.
#[test]
fn every_suite_the_fixture_names_is_a_suite_of_the_workspace() {
    let fixture = the_fixture();
    let suites = the_named_suites(&fixture);

    assert!(
        !suites.is_empty(),
        "the fixture names no suite at all: the guard has to be updated, or the \
         mock has to name the suites it reports"
    );

    for suite in &suites {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(format!("{suite}.rs"));
        assert!(
            path.exists(),
            "the fixture names the suite {suite}, and there is no suite file at \
             {path:?}: a suite that does not exist is evidence nobody can run"
        );
    }
}
