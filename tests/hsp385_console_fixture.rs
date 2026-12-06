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
//!   a suite that does not exist is a suite nobody can run;
//! - the conformance mock of the fixture against the registry of the
//!   release: every cell it names is a cell the release serves, every
//!   case it names is a case the release declares for that very cell —
//!   with the client and the modality the release declares — and every
//!   one of them is a real test of the suite it lives in, read from the
//!   disk with the very check the release itself uses;
//! - the cases of every cell the conformance mock shows: a cell is shown
//!   with at least one case, because the API answers no block with an
//!   empty list and the release declares a case for every cell it serves;
//! - the accreditation of the conformance mock against the release: a
//!   cell is verified only when the release accredits it with a native
//!   client, the status of the mock follows the verification, and a
//!   cell that is not verified says why;
//! - the keys of the conformance mock against themselves, at every level
//!   of the mock —the cell, the case, the field—: a key declared twice is
//!   a truth the guard cannot read, because JavaScript keeps the last one
//!   and the guard would be reading the first;
//! - the declarations of the fixture against themselves: a binding the
//!   fixture declares twice is a truth the guard cannot read either,
//!   because JavaScript keeps one of the two —the last one in a scope,
//!   the innermost one when a scope precedes the module-level one— and
//!   the guard would be reading the other. The guard reads the binding,
//!   not the marker, so a shadow that spells the marker exactly and
//!   leaves the declaration the fixture runs in another form cannot
//!   pass for it.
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
//! A comment is not a shape either. The fixture is allowed to explain
//! itself —a line of prose inside a map or a list, a remark at the end of
//! a line— and the guard reads a comment as the space it takes: the
//! comments come out before any value is read, so a comment never closes
//! a block, hides a value or passes for a shape the guard cannot read.
//!
//! And a declaration that a comment holds is not a declaration of the
//! fixture. The markers are looked for in the text **without** the
//! comments: a commented-out copy of a declaration in front of the real
//! one would otherwise shadow it, and the guard would tie the fixture to
//! a truth the fixture does not say. The blocks of a comment nest, as
//! they nest in TypeScript and as they nest in the reader of the
//! release.
//!
//! And a declaration that a **literal** holds is not a declaration of
//! the fixture either. A string that names the declaration —in a remark,
//! in a note, in a constant— is a value, and a guard that read it would
//! read a truth the fixture does not say. The marker has to be found
//! outside every literal, and the ranges the literals occupy are what
//! tells the two apart.
//!
//! And a declaration the fixture holds **twice** is not a declaration
//! the guard can read either. The shadow of a declaration does not have
//! to be a comment nor a string: it can be a second declaration, in an
//! inner scope, in front of the real one. JavaScript keeps one of the
//! two, and the guard, reading the first, would tie the fixture to a
//! truth the fixture does not use —and to the truth of a copy that
//! nobody runs.
//!
//! The guard reads the **binding** the marker names, and not the marker
//! itself, because the shadow can write the marker exactly as the
//! guard expects and leave the declaration the fixture runs in another
//! form —a different type, an alias—: a guard that counted markers
//! would read the shadow in silence. So the guard looks for the
//! declarations of the name, wherever they are: more than one and it
//! refuses to choose, none and the binding is gone, and one in another
//! form and the shape changed. A **mention** of the name is not a
//! declaration —a regex, a text of the markup— and does not make the
//! guard refuse what it reads: the declaration has to open a statement
//! to be one.
//!
//! And the guard ties what the fixture **declares**, not what it runs:
//! a statement that mutates one of the bindings —`Object.assign(MODES,
//! …)`— changes what the console renders without changing what the
//! fixture declares, and that is a shape the guard does not read.
//!
//! The header of a `for` declares too: `for (const MODES of …)` binds
//! `MODES` in the body of the loop, and the body would read that
//! binding and not the one of the module. The guard counts it, because
//! a shadow that lives there is a shadow the fixture can execute.
//!
//! And a binding the guard does not model is a binding the guard
//! cannot see: a destructuring —`const { MODES } = …`, `const { …MODES }
//! = …`— or a parameter —`(MODES: Type = …)`— binds the name in a scope
//! of its own, and the fixture can execute that shadow. The guard
//! refuses to go on when it finds one, because a guard that ties the
//! fixture to a truth the fixture does not use is worse than no guard.
//!
//! A binding is a name in a **binding position**, and there are only
//! two: the pattern of a declaration —what stands between its keyword
//! and the end of what it binds: the `:` of its type, the `=` of its
//! value, or the `of` of the header of a `for`— and the parameters of
//! a function —the arrow, the `function`, or the method, whose body
//! opens a brace behind the signature. Every other occurrence of the
//! name is a **read**: the fixture reads its maps as `MODES[key]`, as
//! `MODES.map(…)`, after `in` or after `of`, and a read of the binding
//! the guard reads binds nothing. The **default value** of a parameter
//! is a read too: it is evaluated in the scope outside.
//!
//! A literal the fixture escapes is read, and read as the value it
//! spells: a refusal note that says `it isn't` is compared as `it isn't`,
//! not as `it isn\'t`. An escape the guard does not know is named as
//! such, so that a fixture nobody can read is never reported as a
//! fixture the guard cannot read: the error of a literal is the error of
//! the literal, and not a change of shape, in a key of a map as well as
//! in a value. The literal is read with the quotes it has, single or
//! double, because prettier rewrites a string that holds an apostrophe
//! with double quotes, and the guard has to read what prettier leaves
//! behind. A literal written as a template —between backticks— is a
//! shape the reader does not read: the guard says that the shape changed
//! and names the line, which is the right outcome for a form the guard
//! cannot tie to the truth of the release.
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
use hodei_catalog::conformance::{
    Accreditation, cell, client_version_is_compatible, route_is_of_format, verify_case,
};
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

/// Where a marker is declared, outside every literal.
///
/// A marker that a literal holds is not a declaration of the fixture: a
/// string that names the declaration —in a remark, in a note, in a
/// constant— is a value, and a guard that read it would tie the fixture
/// to a truth the fixture does not say.
///
/// The guard reads the **binding** the marker names, and not the marker
/// itself. The difference matters: a shadow can write the marker
/// exactly as the guard expects and leave the declaration the fixture
/// runs in another form —a different type, an alias— and a guard that
/// counted markers would read the shadow and tie the fixture to a truth
/// the fixture does not use. So the guard looks for the **declarations
/// of the name**, wherever they are, and:
///
/// - more than one declaration is a fixture the guard cannot read:
///   JavaScript keeps one of them and the guard has to be told which;
/// - no declaration is a fixture that no longer declares the binding;
/// - a declaration in another form is a fixture whose shape changed:
///   the guard has to be updated, not loosened.
///
/// The ranges the literals occupy are measured in the text without the
/// comments, which is the text every reader of the fixture reads.
fn the_declaration_of(text: &str, marker: &str) -> Option<usize> {
    let name = the_binding_of(marker);
    let mut declarations = the_declarations_of(text, name).into_iter();
    let first = declarations.next();
    if declarations.next().is_some() {
        the_declaration_is_repeated(name);
    }
    let at = first?;
    if !text[at..].starts_with(marker) {
        the_declaration_is_in_another_form(name, marker, &the_declaration_at(text, at));
    }
    the_unknown_use_is_not_read(text, name);
    Some(at)
}

/// The name of the binding a marker declares.
///
/// The marker of a declaration names its binding first: `const MODES = [`
/// declares `MODES`.
fn the_binding_of(marker: &str) -> &str {
    let rest = marker.strip_prefix("const ").unwrap_or(marker);
    let name_end = rest
        .find(|character: char| !character.is_alphanumeric() && character != '_')
        .unwrap_or(rest.len());
    &rest[..name_end]
}

/// Every place a binding is declared, outside every literal.
///
/// A declaration is the name preceded by `const`, `let` or `var`, and
/// the name has to be the whole word: a mention of the name is not a
/// declaration, and neither is a name that a literal holds.
fn the_declarations_of(text: &str, name: &str) -> Vec<usize> {
    let mut declarations = Vec::new();
    for at in the_occurrences_of(text, name) {
        if let Some(keyword) = the_keyword_of(text, at)
            && the_is_at_the_start_of_a_statement(text, keyword)
        {
            declarations.push(keyword);
        }
    }
    declarations
}

/// Every place a name appears, as a whole word and outside every
/// literal.
fn the_occurrences_of(text: &str, name: &str) -> Vec<usize> {
    let literals = the_literal_ranges(text);
    let mut occurrences = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(name) {
        let at = from + offset;
        from = at + 1;
        if text[..at]
            .chars()
            .next_back()
            .is_some_and(the_is_a_name_character)
        {
            continue;
        }
        if text[at + name.len()..]
            .chars()
            .next()
            .is_some_and(the_is_a_name_character)
        {
            continue;
        }
        if literals
            .iter()
            .any(|(start, end)| at >= *start && at < *end)
        {
            continue;
        }
        occurrences.push(at);
    }
    occurrences
}

/// Where the keyword that declares a name starts, when the keyword is
/// the word right before it.
///
/// The keyword is `const`, `let` or `var`: `export const MODES` declares
/// `MODES` too.
fn the_keyword_of(text: &str, at: usize) -> Option<usize> {
    let before = text[..at].trim_end();
    let keyword = before
        .rsplit(|character: char| !character.is_alphanumeric() && character != '_')
        .next()
        .unwrap_or_default();
    if !matches!(keyword, "const" | "let" | "var") {
        return None;
    }
    Some(before.len() - keyword.len())
}

/// Whether a position opens a statement.
///
/// A statement opens at the beginning of a line, and the only word that
/// can come before it is `export`.
///
/// The header of a `for` declares too: `for (const MODES of …)` binds
/// `MODES` in the body of the loop, and the body would read that
/// binding and not the one of the module. Prettier keeps that shape,
/// so the guard has to count it. The header of the `for` opens a
/// statement too: a `for (const …)` that a regex holds is a value, and
/// not a declaration of the fixture.
fn the_is_at_the_start_of_a_statement(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let before = text[line_start..at].trim();
    for header in ["for await (", "for ("] {
        if let Some(rest) = before.strip_suffix(header) {
            let rest = rest.trim();
            return rest.is_empty() || rest == "export";
        }
    }
    before.is_empty() || before == "export"
}

/// Whether an occurrence of a name is a read of the binding.
///
/// A read is the name in an expression: it comes after a bracket, after
/// a dot —the spread of an array is a read too— or it is indexed. The
/// fixture reads its bindings in brackets —`[CELL_DIALECTS][key]`— and
/// wraps them in an array where the type says `as const`, because a
/// readonly array has no `map`.
///
/// An occurrence that is not a read and not a declaration is a shape
/// the guard does not know: a destructuring, a parameter, a function. A
/// binding the guard cannot see is a binding that can shadow the one
/// the guard reads, so the guard refuses to go on.
/// Whether an occurrence of the name binds it.
///
/// A binding is a name in a **binding position**, and there are two:
/// the pattern of a declaration —`const { NAME } = …`, `const { ...NAME }
/// = …`— and the parameters of a function —`(NAME: Type = …)`. Every
/// other occurrence of the name is a **read**, and a read of the
/// binding the guard reads is not a binding at all.
///
/// The pattern of a declaration ends at the `:` of its type, at the `=`
/// of its value, or at the `of` of the header of a `for` —the header of
/// a `for` binds the name it walks over. And the parameters of a
/// function are the parameters of an arrow, of a `function` and of a
/// method alike: the body of a method opens a brace behind its
/// signature, and that is what tells it from a call.
///
/// The distinction is the one that matters: a binding the guard cannot
/// see is a binding that can shadow the one the guard reads, and the
/// shadow can be the one the fixture executes. The guard would tie the
/// fixture to a truth the fixture does not use, so it refuses to go on.
fn the_binds_the_name(text: &str, at: usize) -> bool {
    the_is_in_a_declaration_pattern(text, at) || the_is_in_a_parameter_list(text, at)
}

/// Whether a name is inside the pattern of a declaration.
///
/// The pattern of a declaration is what stands between its keyword and
/// the `=` that ends it: `const { NAME } = …` binds `NAME`, and the
/// value that follows binds nothing.
fn the_is_in_a_declaration_pattern(text: &str, at: usize) -> bool {
    let Some(keyword) = the_last_keyword_before(text, at) else {
        return false;
    };
    let Some(end) = the_end_of_the_pattern(text, keyword) else {
        return false;
    };
    at > keyword && at < end
}

/// Where the pattern of a declaration ends.
///
/// The pattern is what stands between the keyword of the declaration
/// and the end of what it binds: the `:` of its type, the `=` of its
/// value, or the `of` of the header of a `for`. A name inside it binds;
/// a name after it is a read.
fn the_end_of_the_pattern(text: &str, keyword: usize) -> Option<usize> {
    if let Some(end) = the_end_of_a_for_header(text, keyword) {
        return Some(end);
    }
    if !the_is_at_the_start_of_a_line(text, keyword) {
        return None;
    }
    let literals = the_literal_ranges(text);
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = keyword;
    while index < bytes.len() {
        let byte = bytes[index];
        if literals
            .iter()
            .any(|(start, end)| index >= *start && index < *end)
        {
            index += 1;
            continue;
        }
        match byte {
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth = depth.saturating_sub(1),
            b'=' | b':' if depth == 0 => return Some(index),
            b';' if depth == 0 => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

/// Where the header of a `for` ends, when the keyword is in it.
///
/// The header of a `for` binds the name it walks over —`for (const { NAME
/// } of …)` binds `NAME`— and ends at the `of` or the `in` that says
/// what it walks over.
fn the_end_of_a_for_header(text: &str, keyword: usize) -> Option<usize> {
    let line_start = text[..keyword]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let before = text[line_start..keyword].trim_end();
    if before.strip_suffix("for (").is_none() && before.strip_suffix("for await (").is_none() {
        return None;
    }
    let after = &text[keyword..];
    let offset = after.find(" of ").or_else(|| after.find(" in "))?;
    Some(keyword + offset)
}

/// Whether a position is at the start of a line, or right after
/// `export`.
///
/// The keyword of a declaration opens a statement of its own. The
/// keyword of a `for` header does not: it binds the name the loop
/// walks over, and the name that follows it is a read.
fn the_is_at_the_start_of_a_line(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let before = text[line_start..at].trim();
    before.is_empty() || before == "export"
}

/// Whether a name is inside the parameters of a function.
///
/// The parameters of a function are the names between the parentheses
/// that open its signature —`(NAME: Type = …)`— and not the names of
/// a call: the parentheses of a call close and the call ends.
///
/// A signature is the one of an arrow, the one of a `function`, or the
/// one of a method: the name before the parentheses is not a keyword of
/// control flow, and what follows the signature is the body of the
/// method.
///
/// The **default value** of a parameter is not a parameter: it is
/// evaluated in the scope outside, so the name it reads is a read.
fn the_is_in_a_parameter_list(text: &str, at: usize) -> bool {
    let Some(open) = the_enclosing_parenthesis(text, at) else {
        return false;
    };
    let Some(close) = the_matching_parenthesis(text, open) else {
        return false;
    };
    if at <= open || at >= close {
        return false;
    }
    if text[open + 1..at].trim_end().ends_with('=') {
        return false;
    }
    let after = text[close + 1..].trim_start();
    if after.starts_with("=>") {
        return true;
    }
    if after.starts_with(':') && the_arrow_follows(after) {
        return true;
    }
    let before = text[..open].trim_end();
    let name = before.split_whitespace().next_back().unwrap_or_default();
    if !the_is_a_name(name) || the_is_a_keyword_of_control(name) {
        return false;
    }
    the_is_a_body(after)
}

/// Whether a word is the name of something.
fn the_is_a_name(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(the_is_a_name_character)
        && !word
            .chars()
            .next()
            .is_some_and(|character| character.is_numeric())
}

/// Whether a word is a keyword of control flow.
///
/// Those open parentheses that are not a signature: `if (x)`, `while
/// (x)`, `for (… of …)`, `catch (e)`.
fn the_is_a_keyword_of_control(word: &str) -> bool {
    matches!(
        word,
        "if" | "else" | "while" | "do" | "for" | "switch" | "case" | "catch" | "with" | "return"
    )
}

/// Whether what follows a signature is the body of a method: a brace.
///
/// The return type comes first, and it can hold braces of its own —
///`Record<string, string>`— so the braces are counted.
fn the_is_a_body(text: &str) -> bool {
    let rest = text
        .strip_prefix(':')
        .map(|rest| rest.trim_start())
        .unwrap_or(text);
    let mut angles = 0i32;
    for character in rest.chars() {
        match character {
            '<' => angles += 1,
            '>' => angles -= 1,
            '{' if angles <= 0 => return true,
            ';' => return false,
            _ => {}
        }
    }
    false
}

/// Whether an arrow follows a return type: `): Type => …`.
fn the_arrow_follows(text: &str) -> bool {
    let Some(offset) = text.find("=>") else {
        return false;
    };
    let between = &text[..offset];
    !between.contains(';') && !between.contains('{')
}

/// Where the parenthesis that encloses a position opens.
fn the_enclosing_parenthesis(text: &str, at: usize) -> Option<usize> {
    let literals = the_literal_ranges(text);
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = at;
    while index > 0 {
        index -= 1;
        let byte = bytes[index];
        if literals
            .iter()
            .any(|(start, end)| index >= *start && index < *end)
        {
            continue;
        }
        match byte {
            b')' => depth += 1,
            b'(' => {
                if depth == 0 {
                    return Some(index);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// Where the parenthesis that opens at a position closes.
fn the_matching_parenthesis(text: &str, open: usize) -> Option<usize> {
    let literals = the_literal_ranges(text);
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        let byte = bytes[index];
        if literals
            .iter()
            .any(|(start, end)| index >= *start && index < *end)
        {
            index += 1;
            continue;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Where the last keyword before a position starts.
///
/// The keyword is `const`, `let` or `var`, it has to be a whole word,
/// and it has to be outside every literal: a `const` that a string
/// holds is not a keyword of the fixture.
fn the_last_keyword_before(text: &str, at: usize) -> Option<usize> {
    let literals = the_literal_ranges(text);
    let before = &text[..at];
    let mut found: Option<usize> = None;
    for keyword in ["const", "let", "var"] {
        let mut from = 0;
        while let Some(offset) = before[from..].find(keyword) {
            let position = from + offset;
            from = position + 1;
            if literals
                .iter()
                .any(|(start, end)| position >= *start && position < *end)
            {
                continue;
            }
            let after = position + keyword.len();
            let whole_word = before[..position]
                .chars()
                .next_back()
                .is_none_or(|character| !the_is_a_name_character(character))
                && before[after..]
                    .chars()
                    .next()
                    .is_none_or(|character| !the_is_a_name_character(character));
            if whole_word {
                found = Some(found.map_or(position, |last| last.max(position)));
            }
        }
    }
    found
}

/// The panic that says the fixture uses a binding in a shape the guard
/// does not read.
///
/// The binding can be shadowed in a shape the guard does not model —a
/// destructuring, a parameter— and the shadow can be the one the
/// fixture executes. The guard refuses to go on: the guard has to be
/// updated, not loosened.
fn the_unknown_use_is_not_read(text: &str, name: &str) {
    for at in the_occurrences_of(text, name) {
        if the_keyword_of(text, at).is_some() {
            continue;
        }
        if !the_binds_the_name(text, at) {
            continue;
        }
        let line = text[..at].matches('\n').count() + 1;
        panic!(
            "the fixture binds the binding {name:?} in a shape the guard does not read \
             (line {line}): {}. The guard has to be updated",
            the_declaration_at(text, at)
        );
    }
}

/// Whether a character can be part of a name.
fn the_is_a_name_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// The declaration that starts at a position, as the fixture spells it.
fn the_declaration_at(text: &str, at: usize) -> String {
    text[at..]
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

/// The panic that says the fixture declares a binding twice.
///
/// A binding the fixture declares twice is a truth the guard cannot
/// read: JavaScript keeps one of the two —the last one in a scope, the
/// innermost one when a scope precedes the module-level declaration—
/// and the guard, reading the first, would tie the fixture to a truth
/// the fixture does not use.
///
/// The guard does not claim that the fixture declares it twice: it says
/// that it **reads** more than one declaration, because a value that
/// spells a declaration exactly reads like one.
fn the_declaration_is_repeated(name: &str) -> ! {
    panic!(
        "the guard reads more than one declaration of the binding {name:?} —a real \
         one, or a value that spells one exactly—: JavaScript keeps one of them and \
         the guard cannot tell which one the fixture means"
    )
}

/// The panic that says the fixture declares a binding in another form.
///
/// The shape the fixture declares changed, so the guard does not know
/// how to read it: the guard has to be updated, not loosened.
fn the_declaration_is_in_another_form(name: &str, marker: &str, declaration: &str) -> ! {
    panic!(
        "the fixture declares the binding {name:?} in another form: the guard reads \
         {marker:?} and the fixture declares {declaration:?}. The guard has to be \
         updated"
    )
}

/// The ranges the literals of a text occupy, in bytes.
///
/// A literal opens with a quote —single, double or grave— and closes
/// with the same quote, and an escaped quote does not close it. The
/// ranges are what tells a declaration apart from a value that names
/// it.
fn the_literal_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'\'' | b'"' | b'`') => {
                let start = index;
                index += 1;
                while index < bytes.len() {
                    match bytes[index] {
                        b'\\' => index += 2,
                        byte if byte == quote => {
                            index += 1;
                            break;
                        }
                        _ => index += 1,
                    }
                }
                ranges.push((start, index.min(bytes.len())));
            }
            _ => index += 1,
        }
    }
    ranges
}

/// The lines of the block the fixture opens with `start` and closes with
/// `end`, with the number each line has in the file.
///
/// The first line of the block is the remainder of the line that opens
/// it: the marker of a declaration is never the whole line.
///
/// The comments are out before the block is looked for and before it is
/// read: the lines are the lines of the fixture without them, so a line
/// that holds a comment and nothing else is empty, and the block ends
/// where the fixture closes it and not where a comment says it does.
///
/// The marker is looked for in that same text, and not in the raw text
/// of the fixture: a declaration that a comment holds is not a
/// declaration of the fixture.
///
/// The **closing** marker is looked for outside every literal too: a
/// literal that holds the closing marker —a note that says `};`— is a
/// value, and a block that closed there would be a block the guard
/// read truncated.
fn the_block(fixture: &str, start: &str, end: &str) -> Vec<(usize, String)> {
    let whole = the_without_comments(fixture);
    let from = the_declaration_of(&whole, start).unwrap_or_else(|| {
        panic!("the fixture no longer declares {start:?}: the guard has to be updated")
    }) + start.len();
    let first_line = whole[..from].lines().count();
    let code = whole[from..].to_string();
    let to = the_closing_of(&code, end).unwrap_or_else(|| {
        panic!("the fixture no longer closes the block of {start:?}: the guard has to be updated")
    });
    code[..to]
        .split('\n')
        .enumerate()
        .map(|(offset, line)| (first_line + offset, line.to_string()))
        .collect()
}

/// Where a block closes, outside every literal.
///
/// A literal that holds the closing marker is a value that names the
/// end of a block, and not the end of it.
fn the_closing_of(text: &str, end: &str) -> Option<usize> {
    let literals = the_literal_ranges(text);
    let mut from = 0;
    while let Some(offset) = text[from..].find(end) {
        let at = from + offset;
        if !literals
            .iter()
            .any(|(start, range)| at >= *start && at < *range)
        {
            return Some(at);
        }
        from = at + 1;
    }
    None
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

/// The text of the fixture with its comments out, and nothing else moved.
///
/// A comment is not a drift: the fixture is allowed to explain itself in
/// prose, and the guard reads a comment as the space it takes. The
/// literals stay as they are, so a `//` inside one —a URL, a path— is
/// part of the value and never starts a comment, and an apostrophe inside
/// a comment never opens a literal. Every newline a comment holds is
/// kept, so the line a value is written in is the line the fixture gives
/// it.
///
/// The templates are literals too, and they are followed as such: a
/// `//` inside a template is part of the value, exactly as it is inside
/// a quoted literal.
///
/// This is the one place the comments come out. Every reader of the
/// fixture is handed this text, and none of them knows a comment exists:
/// a comment cannot close a block, hide a value, unbalance a list or pass
/// for a shape the guard cannot read.
fn the_without_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut code = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            quote @ (b'\'' | b'"' | b'`') => {
                let start = index;
                index += 1;
                while index < bytes.len() {
                    match bytes[index] {
                        b'\\' => index += 2,
                        byte if byte == quote => {
                            index += 1;
                            break;
                        }
                        _ => index += 1,
                    }
                }
                index = index.min(bytes.len());
                code.push_str(&text[start..index]);
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while bytes.get(index).is_some_and(|byte| *byte != b'\n') {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                // The blocks nest, as they nest in TypeScript and as they
                // nest in the reader of the release: a block comment
                // inside a block comment ends with the block that closes
                // it, and not with the first `*/` that comes.
                let mut depth = 1usize;
                while index < bytes.len() && depth > 0 {
                    match bytes[index] {
                        b'/' if bytes.get(index + 1) == Some(&b'*') => {
                            depth += 1;
                            index += 2;
                        }
                        b'*' if bytes.get(index + 1) == Some(&b'/') => {
                            depth -= 1;
                            index += 2;
                        }
                        b'\n' => {
                            code.push('\n');
                            index += 1;
                        }
                        _ => index += 1,
                    }
                }
            }
            _ => {
                let character = text[index..].chars().next().unwrap_or('\0');
                code.push(character);
                index += character.len_utf8();
            }
        }
    }
    code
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
///
/// The error of a literal is the error of the literal, and not a shape
/// the guard cannot read: a key that holds an escape the guard does not
/// know is named as such, exactly as a value that holds one is.
fn the_key_of(line: &str, quoted_key: bool) -> Result<(String, &str), LiteralError> {
    if quoted_key {
        let (key, tail) = the_quoted_at(line)?;
        let tail = tail
            .trim_start()
            .strip_prefix(':')
            .ok_or(LiteralError::NotALiteral)?;
        return Ok((key, tail));
    }
    let trimmed = line.trim_start();
    let colon = trimmed.find(':').ok_or(LiteralError::NotALiteral)?;
    let key = trimmed[..colon].trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(LiteralError::NotALiteral);
    }
    Ok((key.to_string(), &trimmed[colon + 1..]))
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
        let (key, rest) = the_key_of(line, quoted_key)
            .unwrap_or_else(|error| the_literal_is_not_read(*number, error));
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
/// in the same line or in the next one, and a comment in between is not
/// something the constant says.
///
/// The declaration is looked for in the text without the comments, and
/// not in the raw text of the fixture: a declaration that a comment
/// holds is not a declaration of the fixture.
fn the_constant(fixture: &str, declaration: &str) -> String {
    let whole = the_without_comments(fixture);
    let from = the_declaration_of(&whole, declaration).unwrap_or_else(|| {
        panic!("the fixture no longer declares {declaration:?}: the guard has to be updated")
    }) + declaration.len();
    let rest = &whole[from..];
    // The line the literal is written in, and not the line the
    // declaration opens: the value can be in the line that follows, and
    // an error in it has to name the line the value is in.
    let literal_at = rest.find(['\'', '"']).unwrap_or(0);
    let line = whole[..from].matches('\n').count() + 1 + rest[..literal_at].matches('\n').count();
    let (value, _) =
        the_quoted_at(rest).unwrap_or_else(|error| the_literal_is_not_read(line, error));
    value
}

/// The marker of the conformance mock of the fixture.
const CONFORMANCE: &str = "const CONFORMANCE:";

/// A value of the fixture, as the reader of the conformance mock reads it.
enum FixtureValue {
    /// A quoted literal.
    Text(String),
    /// A boolean.
    Flag(bool),
    /// A list of values.
    List(Vec<FixtureValue>),
    /// A map of values, in the order the fixture declares them.
    Map(Vec<(String, FixtureValue)>),
}

impl FixtureValue {
    /// The text of the value, when it is a literal.
    fn as_text(&self) -> Option<&str> {
        match self {
            FixtureValue::Text(text) => Some(text),
            _ => None,
        }
    }

    /// The boolean of the value, when it is a flag.
    fn as_flag(&self) -> Option<bool> {
        match self {
            FixtureValue::Flag(flag) => Some(*flag),
            _ => None,
        }
    }

    /// The entries of the value, when it is a map.
    fn as_map(&self) -> Option<&[(String, FixtureValue)]> {
        match self {
            FixtureValue::Map(entries) => Some(entries),
            _ => None,
        }
    }

    /// The values of the value, when it is a list.
    fn as_list(&self) -> Option<&[FixtureValue]> {
        match self {
            FixtureValue::List(values) => Some(values),
            _ => None,
        }
    }
}

/// The reader of the shape of the fixture: a cursor over the text of the
/// conformance mock, with the whitespace out of the way.
///
/// The reader is strict about what it does not read: a shape it cannot
/// read is a shape it cannot check, and the reader says so instead of
/// guessing. It is handed the fixture without its comments, so it never
/// meets one.
struct FixtureReader<'a> {
    /// The text of the block.
    text: &'a str,
    /// Where the cursor is.
    position: usize,
    /// The number of the line the block starts in.
    first_line: usize,
}

impl<'a> FixtureReader<'a> {
    /// A reader over the text of a block.
    fn new(text: &'a str, first_line: usize) -> Self {
        Self {
            text,
            position: 0,
            first_line,
        }
    }

    /// The number of the line the cursor is in.
    fn line(&self) -> usize {
        self.first_line + self.text[..self.position].matches('\n').count()
    }

    /// The character the cursor is at.
    fn peek(&self) -> Option<char> {
        self.text[self.position..].chars().next()
    }

    /// The whitespace —spaces and newlines— is out of the way.
    fn skip_trivia(&mut self) {
        let rest = &self.text[self.position..];
        let trimmed = rest.trim_start();
        self.position += rest.len() - trimmed.len();
    }

    /// The literal the cursor is at, with the escapes it spells.
    fn literal(&mut self) -> Result<String, ReadError> {
        let line = self.line();
        let rest = &self.text[self.position..];
        let (value, tail) = the_quoted_at(rest).map_err(|error| match error {
            LiteralError::NotALiteral => ReadError::Shape(line),
            LiteralError::UnknownEscape(escape) => ReadError::Escape(line, escape),
        })?;
        self.position = self.text.len() - tail.len();
        Ok(value)
    }

    /// The key the cursor is at, quoted or bare.
    fn key(&mut self) -> Result<String, ReadError> {
        self.skip_trivia();
        let line = self.line();
        match self.peek() {
            Some('\'') | Some('"') => self.literal(),
            Some(_) => {
                let rest = &self.text[self.position..];
                let end = rest.find(':').ok_or(ReadError::Shape(line))?;
                let key = rest[..end].trim();
                if key.is_empty()
                    || !key
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || character == '_')
                {
                    return Err(ReadError::Shape(line));
                }
                self.position += end;
                Ok(key.to_string())
            }
            None => Err(ReadError::Shape(line)),
        }
    }

    /// The value the cursor is at.
    fn value(&mut self) -> Result<FixtureValue, ReadError> {
        self.skip_trivia();
        let line = self.line();
        match self.peek() {
            Some('\'') | Some('"') => Ok(FixtureValue::Text(self.literal()?)),
            Some('[') => self.list(),
            Some('{') => self.map(),
            Some('t') if self.text[self.position..].starts_with("true") => {
                self.position += 4;
                Ok(FixtureValue::Flag(true))
            }
            Some('f') if self.text[self.position..].starts_with("false") => {
                self.position += 5;
                Ok(FixtureValue::Flag(false))
            }
            Some(_) | None => Err(ReadError::Shape(line)),
        }
    }

    /// The list the cursor is at.
    fn list(&mut self) -> Result<FixtureValue, ReadError> {
        self.position += 1;
        let mut values = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some(']') {
                self.position += 1;
                return Ok(FixtureValue::List(values));
            }
            values.push(self.value()?);
            self.skip_trivia();
            match self.peek() {
                Some(',') => self.position += 1,
                Some(']') => {
                    self.position += 1;
                    return Ok(FixtureValue::List(values));
                }
                _ => return Err(ReadError::Shape(self.line())),
            }
        }
    }

    /// The map the cursor is at.
    ///
    /// A key the map already holds stops the reading: the map is not the
    /// map the fixture holds. The check is made here, and at every map
    /// the reader meets —the mock, a cell, a case—, because the last one
    /// winning in JavaScript is a danger at every level, and a reader
    /// that kept the first would read a case the fixture does not hold.
    fn map(&mut self) -> Result<FixtureValue, ReadError> {
        self.position += 1;
        let mut entries: Vec<(String, FixtureValue)> = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some('}') {
                self.position += 1;
                return Ok(FixtureValue::Map(entries));
            }
            let line = self.line();
            let key = self.key()?;
            if entries.iter().any(|(known, _)| *known == key) {
                the_key_is_declared_twice(&key, "the map of the conformance mock");
            }
            self.skip_trivia();
            if self.peek() != Some(':') {
                return Err(ReadError::Shape(line));
            }
            self.position += 1;
            let value = self.value()?;
            entries.push((key, value));
            self.skip_trivia();
            match self.peek() {
                Some(',') => self.position += 1,
                Some('}') => {
                    self.position += 1;
                    return Ok(FixtureValue::Map(entries));
                }
                _ => return Err(ReadError::Shape(self.line())),
            }
        }
    }
}

/// Why the reader of the conformance mock stopped reading.
///
/// A shape the reader does not read and an escape it does not know are
/// two different troubles, and the guard says which one it is: a fixture
/// with an escape nobody knows is not a fixture the guard cannot read.
enum ReadError {
    /// The shape is not one the reader reads: the line it stopped in.
    Shape(usize),
    /// The literal holds an escape the guard does not read.
    Escape(usize, String),
}

/// One case the conformance mock of the fixture declares: the four
/// things the release declares for a case, and —since HSP-389 made the
/// identity of a verified native case a rule of the release— what the
/// mock says the run observed. The declared four are tied to the
/// registry; the observed three are tied to the rule a verified pass
/// has to satisfy: a client version that names the declared client and
/// a route the run exercised.
#[derive(PartialEq, Eq)]
struct ConformanceCase {
    /// The suite the case lives in.
    suite: String,
    /// The name of the test function of the case.
    case: String,
    /// The client the case drives.
    client: String,
    /// The modality the case exercises.
    modality: String,
    /// What the mock says the case's verdict is, when it says one.
    status: Option<String>,
    /// The client version the mock says the run carried, when it does.
    client_version: Option<String>,
    /// The route the mock says the run exercised, when it does.
    route: Option<String>,
}

/// One cell the conformance mock of the fixture declares.
struct Conformance {
    /// The key of the cell, `format:modality`.
    key: String,
    /// Whether the mock says the cell is verified.
    verified: Option<bool>,
    /// The status the mock says for the cell.
    status: Option<String>,
    /// The reason the mock says for the cell, when it is not verified.
    reason: Option<String>,
    /// The cases the mock declares for the cell.
    cases: Vec<ConformanceCase>,
}

/// The conformance mock of the fixture after the `=` that opens it, with
/// the number of that line and without its comments.
///
/// The mock is found by its name and by the `=` that opens its value:
/// the type of the map is the business of the fixture, and the guard
/// does not read it. What the reader gets is everything that follows the
/// `=`, and the reader stops at the `}` that closes the map — nothing
/// after it is read, so a `};` anywhere else cannot end the mock early.
///
/// The mock is looked for in the text without the comments, and not in
/// the raw text of the fixture: a mock that a comment holds is not the
/// mock of the fixture, and a commented-out copy of it in front of the
/// real one would otherwise shadow it.
fn the_conformance_block(fixture: &str) -> (String, usize) {
    let whole = the_without_comments(fixture);
    let from = the_declaration_of(&whole, CONFORMANCE).unwrap_or_else(|| {
        panic!("the fixture no longer declares {CONFORMANCE:?}: the guard has to be updated")
    }) + CONFORMANCE.len();
    let at = whole[from..].find('=').unwrap_or_else(|| {
        panic!("the fixture no longer declares the conformance mock: the guard has to be updated")
    }) + from;
    let first_line = whole[..at].lines().count();
    (whole[at + 1..].to_string(), first_line)
}

/// The panic that says the conformance mock of the fixture holds a shape
/// the guard does not read.
///
/// `what` says where: the line the reader stopped in, or the entry of
/// the mock whose shape is not the one the guard reads.
fn the_conformance_is_not_read(what: &str) -> ! {
    panic!(
        "the shape of the conformance mock of the fixture changed ({what}): \
         the guard has to be updated, not loosened"
    )
}

/// The cells the conformance mock of the fixture declares.
///
/// The mock is the evidence the console shows, and it is the second
/// truth of the release: every cell it names is a cell of the matrix,
/// and every case it names is a case that really runs. A key declared
/// twice is a truth the guard cannot read, exactly as in the other maps
/// of the fixture, and here it is refused at every level of the mock.
///
/// Of a case the reader keeps what the release declares —suite, function,
/// client, modality— and the observed verdict the mock shows: its status,
/// the version of the client and the route. Since HSP-389, what a
/// **verified** native case has to carry is a rule of the release, not a
/// free observation: a client version that names the declared client and
/// a route the run exercised. The rule the guard ties is the catalog's
/// own, read from it and never restated here.
fn the_conformance_entries(fixture: &str) -> Vec<Conformance> {
    let (text, first_line) = the_conformance_block(fixture);
    let mut reader = FixtureReader::new(&text, first_line);
    let value = reader.value().unwrap_or_else(|error| match error {
        ReadError::Shape(line) => the_conformance_is_not_read(&format!("line {line}")),
        ReadError::Escape(line, escape) => the_escape_is_not_read(line, &escape),
    });
    let entries = value
        .as_map()
        .unwrap_or_else(|| the_conformance_is_not_read("the mock is not a map"));

    let mut conformances = Vec::new();
    for (key, value) in entries {
        // A nested function, and not a closure: a closure that only
        // diverges does not keep the never type, and the guard would not
        // compile where a value of another type is expected.
        fn not_read(key: &str, what: &str) -> ! {
            the_conformance_is_not_read(&format!("the cell {key} of the mock holds {what}"))
        }
        let fields = value
            .as_map()
            .unwrap_or_else(|| not_read(key, "something that is not a map"));
        let field = |name: &str| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value)
        };

        let mut cases = Vec::new();
        let listed = field("cases")
            .unwrap_or_else(|| not_read(key, "no `cases`"))
            .as_list()
            .unwrap_or_else(|| not_read(key, "a `cases` that is not a list"));
        for listed in listed {
            let case_fields = listed
                .as_map()
                .unwrap_or_else(|| not_read(key, "a case that is not a map"));
            let text_of = |name: &str| {
                case_fields
                    .iter()
                    .find(|(field, _)| field == name)
                    .and_then(|(_, value)| value.as_text())
            };
            let required = |name: &str| {
                text_of(name).map(str::to_string).unwrap_or_else(|| {
                    not_read(key, &format!("a case whose `{name}` is not a literal"))
                })
            };
            cases.push(ConformanceCase {
                suite: required("suite"),
                case: required("case"),
                client: required("client"),
                modality: required("modality"),
                status: text_of("status").map(str::to_string),
                client_version: text_of("client_version").map(str::to_string),
                route: text_of("route").map(str::to_string),
            });
        }
        // A case listed twice in the same cell is a case the console
        // would show twice, and a truth the guard would count twice: the
        // array is not a map, so JavaScript keeps both, and the guard
        // that kept the first would read a case the fixture does not
        // hold twice.
        for (position, case) in cases.iter().enumerate() {
            if cases[..position].iter().any(|known| known == case) {
                panic!(
                    "the fixture lists the case {}::{} twice in the cell {key}: a case \
                     listed twice is a case the console shows twice, and the guard \
                     cannot tell which one the fixture means",
                    case.suite, case.case
                );
            }
        }

        conformances.push(Conformance {
            key: key.clone(),
            verified: field("verified").and_then(FixtureValue::as_flag),
            status: field("status")
                .and_then(FixtureValue::as_text)
                .map(str::to_string),
            reason: field("reason")
                .and_then(FixtureValue::as_text)
                .map(str::to_string),
            cases,
        });
    }
    conformances
}

/// The suites the fixture names in its conformance mock.
fn the_named_suites(fixture: &str) -> Vec<String> {
    let mut suites = Vec::new();
    for conformance in the_conformance_entries(fixture) {
        for case in conformance.cases {
            suites.push(case.suite);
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
    the_conformance_entries(&fixture);
}

/// The fixture declares every binding the guard reads once, in the form
/// the guard reads, and uses it only in the shapes the guard reads.
///
/// A binding the fixture declares twice is a truth the guard cannot
/// read: JavaScript keeps one of them —the last one in a scope, the
/// innermost one when a scope precedes the module-level declaration—
/// and the guard, reading the first, would tie the fixture to a truth
/// the fixture does not use. The shadow of a declaration does not have
/// to be a comment nor a string: an inner scope that declares the same
/// constant shadows the module-level one without saying anything, and
/// the whole chain of the frontend stays green while the fixture drifts.
///
/// A use of the binding in a shape the guard does not read is the same
/// danger from the other side: a destructuring or a parameter can bind
/// the name in a scope the guard does not model, and the fixture can
/// execute that shadow. The guard refuses to go on.
///
/// A mention of the binding is not a declaration: a regex or a text of
/// the markup that names it does not declare it twice.
#[test]
fn the_fixture_declares_every_binding_the_guard_reads_once() {
    let fixture = the_fixture();
    let whole = the_without_comments(&fixture);
    for marker in [
        "const DECLARED_FORMATS = [",
        "const MODES = [",
        "const PROTOCOL_ONLY = new Set([",
        UNSUPPORTED_NOTES,
        CELL_DIALECTS,
        REFUSED_DIALECTS,
        CELL_REQUIRES,
        "const SIGNED_URLS_REASON =",
        CONFORMANCE,
    ] {
        let name = the_binding_of(marker);
        let declarations = the_declarations_of(&whole, name);
        assert_eq!(
            declarations.len(),
            1,
            "the fixture declares the binding {name:?} {} times and the guard \
             cannot tell which one the fixture means: the ones at {:?}",
            declarations.len(),
            declarations
        );
        let at = declarations[0];
        assert!(
            whole[at..].starts_with(marker),
            "the fixture declares the binding {name:?} in another form: the guard \
             reads {marker:?} and the fixture declares {:?}",
            the_declaration_at(&whole, at)
        );
        the_unknown_use_is_not_read(&whole, name);
    }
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
///
/// The suite existing says nothing about the case inside it: that the
/// case is one the release declares, and a real test of the suite, is
/// what `every_case_the_fixture_names_is_a_case_the_release_declares`
/// ties.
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

/// The format and the modality of a cell key, when the release knows
/// both.
///
/// A key the release does not know is not a cell of its matrix, and the
/// checks of the conformance mock say so with their own message.
fn the_cell_of_when_known(key: &str) -> Option<(RepositoryFormat, RepositoryMode)> {
    let (format, mode) = key.split_once(':')?;
    let format = RepositoryFormat::declared()
        .iter()
        .find(|declared| declared.as_str() == format)?;
    let mode = RepositoryMode::all()
        .iter()
        .find(|declared| declared.as_str() == mode)?;
    Some((*format, *mode))
}

/// Every case the fixture names is a case the release declares.
///
/// The mock of the fixture is the evidence the console shows, and the
/// release declares the cases it accredits: the suite, the name of the
/// test, the client it drives and the modality it exercises. A case the
/// release does not declare is a case nobody ran, and a case that
/// belongs to another cell is evidence of another cell.
///
/// The case is then read from the disk with the very check the release
/// uses: the suite has to hold the test, the test has to speak of the
/// cell, and a case that declares a native client has to drive it.
#[test]
fn every_case_the_fixture_names_is_a_case_the_release_declares() {
    let fixture = the_fixture();
    let conformances = the_conformance_entries(&fixture);

    assert!(
        !conformances.is_empty(),
        "the conformance mock of the fixture declares no cell at all: the guard has \
         to be updated, or the mock has to declare the cells it reports"
    );

    for conformance in &conformances {
        let (format, mode) = the_cell_of_when_known(&conformance.key).unwrap_or_else(|| {
            panic!(
                "the fixture declares a conformance for the cell {}, and the release \
                 does not know that cell: the matrix of the release has no such \
                 format and modality",
                conformance.key
            )
        });
        let release = cell(format, mode);
        for case in &conformance.cases {
            let declared = release.cases.iter().find(|declared| {
                declared.suite == case.suite
                    && declared.case == case.case
                    && declared.client == case.client
                    && declared.modality == case.modality
            });
            let declared = declared.unwrap_or_else(|| {
                panic!(
                    "the fixture names the case {}::{} with the client {} and the \
                     modality {} for the cell {}, and the release does not declare \
                     it: the release declares {:?}",
                    case.suite,
                    case.case,
                    case.client,
                    case.modality,
                    conformance.key,
                    release.cases
                )
            });
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(format!("{}.rs", declared.suite));
            let content = std::fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!(
                    "the suite {} of the case {}::{} is not there ({path:?}): {error}",
                    declared.suite, case.suite, case.case
                )
            });
            verify_case(&release, declared, &content).unwrap_or_else(|mismatch| {
                panic!(
                    "the release refuses the case {}::{} the fixture names for the \
                     cell {}: {mismatch}",
                    declared.suite, declared.case, conformance.key
                )
            });

            // What the mock says a **verified** case observed is held to
            // the rule the release verifies with (HSP-389): a native case
            // verifies only on a pass that names the declared client —
            // through the catalog's own compatibility rule, not a copy of
            // it — and says the route the run exercised. A mock that
            // shows `verified` over an anonymous pass shows the
            // declaration wearing a green coat, and the guard refuses it
            // exactly where the verifier would. A case shown unverified
            // carries no such obligation: saying that nothing verified is
            // always allowed.
            if case.status.as_deref() == Some("verified") && declared.is_native_for(format) {
                let version = case.client_version.as_deref().unwrap_or_default();
                assert!(
                    client_version_is_compatible(&case.client, version),
                    "the fixture shows the case {}::{} of the cell {} as verified, and the \
                     client version it records ({version:?}) does not name the declared \
                     client `{}`: a native pass without the identity of the client that \
                     ran it is declared support, not observed client evidence",
                    case.suite,
                    case.case,
                    conformance.key,
                    case.client
                );
                assert!(
                    case.route
                        .as_deref()
                        .is_some_and(|route| route_is_of_format(format, route)),
                    "the fixture shows the case {}::{} of the cell {} as verified with a \
                     route that is not a route of the format `{}`: the route of another \
                     format is the route of another case, and the verifier refuses it \
                     (HSP-396 F08)",
                    case.suite,
                    case.case,
                    conformance.key,
                    format.as_str()
                );
            }
        }
    }
}

/// Every cell the conformance mock shows is shown with a case.
///
/// The API answers no conformance block with an empty list of cases: a
/// cell that declares no case gets no block at all, and the release
/// declares a case for every cell it serves. A cell of the mock with no
/// case is a cell shown with the evidence stripped out of it — the
/// console would print "Verified (observed)" over a cell for which it
/// lists no observation.
///
/// A comment is not a case: a list that holds a remark and nothing else
/// is an empty list, and an entry written between comment marks is not
/// an entry.
#[test]
fn every_cell_the_conformance_mock_shows_is_shown_with_a_case() {
    let fixture = the_fixture();
    let conformances = the_conformance_entries(&fixture);

    for conformance in &conformances {
        let declared = the_cell_of_when_known(&conformance.key)
            .map(|(format, mode)| cell(format, mode).cases)
            .unwrap_or(&[]);
        assert!(
            !conformance.cases.is_empty(),
            "the fixture shows the cell {} in the conformance mock with no case at all: \
             a cell of the mock is shown with the evidence that sustains it, and the \
             release declares {declared:?} for that cell",
            conformance.key
        );
    }
}

/// The conformance mock of the fixture names only cells the release
/// serves.
///
/// A conformance is evidence of a served cell: a cell the release
/// refuses has no evidence to give, and a cell that is not in the
/// matrix of the release is not a cell at all.
#[test]
fn the_conformance_mock_names_only_the_cells_the_release_serves() {
    let fixture = the_fixture();
    let conformances = the_conformance_entries(&fixture);
    let served = the_cells_the_release_serves();

    for conformance in &conformances {
        assert!(
            served.contains(&conformance.key),
            "the fixture declares a conformance for the cell {}, and the release does \
             not serve that cell: the evidence of a refused cell is evidence of \
             nothing",
            conformance.key
        );
    }
}

/// The conformance mock of the fixture accredits every cell the way the
/// release accredits it.
///
/// A cell is shown as verified only when the release accredits it with
/// a native client: a cell the release accredits by the protocol alone
/// is never verified in the fixture. The status of the mock says
/// `verified` if and only if the cell is verified and `unverified`
/// otherwise, and a cell that is not verified says why.
///
/// This is a rule about what the fixture may show, and it is stricter
/// than the answer of the API: since HSP-389 the verifier demands, for a
/// native case, the identity of the client that ran it, but a
/// **protocol** case still verifies on a bare pass, so a deployment that
/// carries such a report does answer `verified` for a cell accredited by
/// the protocol alone. The fixture is held to the narrower rule: what it
/// shows as verified is client evidence, and the console says so.
#[test]
fn the_conformance_mock_accredits_every_cell_the_way_the_release_accredits_it() {
    let fixture = the_fixture();
    let conformances = the_conformance_entries(&fixture);

    for conformance in &conformances {
        let (format, mode) = the_cell_of_when_known(&conformance.key).unwrap_or_else(|| {
            panic!(
                "the fixture declares a conformance for the cell {}, and the release \
                 does not know that cell: the matrix of the release has no such \
                 format and modality",
                conformance.key
            )
        });
        let release = cell(format, mode);
        let key = &conformance.key;
        let verified = conformance.verified.unwrap_or_else(|| {
            panic!("the fixture does not say whether the cell {key} is verified")
        });
        let status = conformance
            .status
            .as_deref()
            .unwrap_or_else(|| panic!("the fixture does not say the status of the cell {key}"));

        assert_eq!(
            status,
            if verified { "verified" } else { "unverified" },
            "the fixture says the status {status:?} for the cell {key} and says the \
             cell is verified ({verified}): the status is \"verified\" if and only if \
             the cell is verified, and \"unverified\" otherwise"
        );

        if verified {
            assert_eq!(
                release.status,
                Accreditation::NativeClient,
                "the fixture shows the cell {key} as verified, and the release accredits \
                 that cell as {}: only a cell the release accredits with a native client \
                 is shown as verified",
                release.status.wire_str()
            );
        } else {
            let reason = conformance.reason.as_deref().unwrap_or_default();
            assert!(
                !reason.trim().is_empty(),
                "the fixture says the cell {key} is not verified without saying why"
            );
        }
    }
}
