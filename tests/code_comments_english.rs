//! The comments of the code are written in English.
//!
//! The steering of the workspace says it: the code and its comments are in
//! English, and the product documentation is in Spanish. HSP-246 tried to
//! migrate the comments that were left in Spanish and closed without a
//! guard, so the Spanish came back with the next deliveries. This test is
//! the guard: it fails when a comment of the tree is in Spanish.
//!
//! The separation between code and comments is done with a lexer of its
//! own, not with a regular expression. A regular expression cannot tell a
//! comment from a string, and the tree has both: a Spanish sentence inside
//! a string literal is a message the product prints, and it is not a
//! comment; a Spanish sentence inside a block comment is a comment, and it
//! is.
//!
//! The lexer understands the Rust lexical elements that hide text from a
//! naive scan:
//!
//! - string literals with escapes, raw strings (`r"..."`, `r#"..."#`),
//!   byte strings (`b"..."`) and their raw form (`br#"..."#`);
//! - character literals (`'a'`, `'\n'`) and lifetimes (`'a`), which look
//!   alike and are not: the apostrophe of a lifetime does not open a
//!   character;
//! - block comments, which nest in Rust.
//!
//! The detection uses two unambiguous signals:
//!
//! 1. the characters that only Spanish uses: the accented vowels, the
//!    tilde of the n, and the question mark and the exclamation mark that
//!    open and close a question and a shout;
//! 2. words that do not exist in English, from a deliberately conservative
//!    list. A word that also exists in English, or that could be an
//!    identifier, is not in the list: the guard must not fail for a word
//!    that an English sentence legitimately uses.
//!
//! Three shapes are deliberately not a Spanish signal, because the tree
//! has them in English and the guard must stay quiet on them:
//!
//! - a word written in full capitals (`TODO`, `DEL`, `CUENTAN`): it is a
//!   marker or an acronym, not prose;
//! - a word glued to an asterisk on one side only (`O(la*lb)`): it is part
//!   of an expression, not prose;
//! - a word inside a quoted span of a comment (between double quotes or
//!   between backticks): the tree quotes the Spanish headings of its own
//!   guides, and a quotation is not a comment written in Spanish. The
//!   characters are still looked for everywhere: a character that only
//!   Spanish uses is a character in any position.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The characters that only Spanish uses.
///
/// The uppercase forms are in the list on their own: an upper-case vowel
/// and its lower-case form are two characters, and a scan of one does not
/// find the other.
const SPANISH_CHARACTERS: &str = "áéíóúüñÁÉÍÓÚÜÑ¿¡";

/// The words that do not exist in English.
///
/// The list is conservative on purpose: a word that also exists in English
/// (`error`, `no`, `es`, `un`, `al`, `se`, `lo`, `total`, `real`, `fin`)
/// or that could be an identifier does not enter, even when the context
/// is Spanish, so the guard does not fail for a word that an English
/// sentence legitimately uses.
#[rustfmt::skip]
const SPANISH_WORDS: &[&str] = &[
    "abajo", "acotada", "ademas", "ahora", "algo", "alguien", "almacen", "anade", "anadir",
    "anterior", "antes", "aqui", "archivo", "arriba", "asi", "aun", "aunque", "ayer", "bajo",
    "bien", "cada", "caso", "casos", "catalogo", "cerca", "cliente", "codigo", "como", "con",
    "contra", "correcto", "cosa", "cree", "cual", "cuales", "cuando", "cuanta", "cuantas",
    "cuanto", "cuantos", "dado", "dato", "datos", "debajo", "debe", "deben", "deberia", "del",
    "delante", "dentro", "descarga", "desde", "despues", "detras", "dice", "dicen", "dicho",
    "donde", "durante", "ejemplo", "el", "encima", "entonces", "entrada", "entrar", "entre",
    "esa", "ese", "esta", "estan", "estas", "este", "estos", "excepcion", "existe", "existen",
    "fallo", "falta", "faltan", "forma", "frontera", "fuera", "habia", "hace", "hacen",
    "hacer", "hacia", "hasta", "hay", "hecho", "hoy", "la", "las", "lejos", "linea", "lineas",
    "llegada", "llegar", "logica", "los", "luego", "mal", "manana", "manera", "mantenimiento",
    "mas", "materia", "mediante", "mejor", "mensaje", "mientras", "migracion", "misma",
    "mismo", "modo", "modulo", "mucho", "muy", "nada", "nadie", "ninguna", "ninguno", "nueva",
    "nuevo", "nunca", "otra", "otro", "para", "parte", "pasa", "pasan", "peor", "pero", "poco",
    "podria", "pone", "poner", "por", "porque", "presupuesto", "presupuestos", "primer",
    "primero", "promesa", "prueba", "pruebas", "publicacion", "puede", "pueden", "puesto",
    "que", "queda", "quedan", "quiere", "reparacion", "respuesta", "revisar", "salida",
    "salir", "segun", "sera", "seran", "sesion", "sesiones", "siempre", "sigue", "siguen",
    "siguiente", "sin", "sino", "sirve", "sirven", "sobre", "son", "subida", "tambien",
    "techo", "tenia", "tiene", "tienen", "toda", "todas", "todo", "todos", "trafico", "ultima",
    "ultimo", "una", "unas", "unica", "unico", "unos", "usa", "usado", "usan", "usar", "valor",
    "valores", "verificacion", "viene", "vienen", "visto", "ya",
];

/// The directories of the repository that hold Rust code.
const ROOTS: &[&str] = &["src", "tests", "crates"];

/// A line of comment, with the line of the file it is in.
#[derive(Debug)]
struct CommentLine {
    /// The line of the file, counted from one.
    line: usize,
    /// The text of the comment, without the markers of the comment.
    text: String,
}

/// The root of the repository.
fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The Rust files of the repository, in a stable order.
///
/// The walk covers `src`, `tests` and `crates`: the whole code of the
/// repository. A file that is not a `.rs` file is not code, and the
/// documentation of the product is in Spanish on purpose.
fn rust_files() -> Vec<PathBuf> {
    let root = manifest_dir();
    let mut found = Vec::new();
    for directory in ROOTS {
        collect_rust_files(&root.join(directory), &mut found);
    }
    found.sort();
    found
}

/// The Rust files under a directory, recursively.
fn collect_rust_files(directory: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

/// The path of a file, relative to the root of the repository.
fn relative(path: &Path) -> String {
    let root = manifest_dir();
    path.strip_prefix(&root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The comments of a file, line by line.
///
/// The lexer is the point of this function: it tells a comment from the
/// text that only looks like one.
fn comment_lines(text: &str) -> Vec<CommentLine> {
    let bytes = text.as_bytes();
    let mut found: Vec<CommentLine> = Vec::new();
    let mut line = 1usize;
    let mut index = 0usize;

    while index < bytes.len() {
        match bytes[index] {
            b'\n' => {
                line += 1;
                index += 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                let start = index + 2;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'\n' {
                    end += 1;
                }
                found.push(CommentLine {
                    line,
                    text: strip_line_markers(&text[start..end]),
                });
                index = end;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let (content, end) = block_comment(text, index);
                for (offset, part) in content.split('\n').enumerate() {
                    found.push(CommentLine {
                        line: line + offset,
                        text: strip_block_markers(part),
                    });
                }
                line += content.matches('\n').count();
                index = end;
            }
            _ => {
                if let Some(length) = string_length(text, index) {
                    // A raw string can hold newlines, and the line of the
                    // text after it depends on how many it holds.
                    line += text[index..index + length].matches('\n').count();
                    index += length;
                } else if let Some(length) = char_literal_length(text, index) {
                    index += length;
                } else {
                    index += 1;
                }
            }
        }
    }

    found
}

/// The content of a block comment and the position after it.
///
/// The block comments of Rust nest, so the closing `*/` is the one that
/// closes the outermost comment.
fn block_comment(text: &str, start: usize) -> (&str, usize) {
    let bytes = text.as_bytes();
    let content_start = start + 2;
    let mut depth = 1usize;
    let mut index = content_start;
    while index < bytes.len() {
        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
            depth += 1;
            index += 2;
        } else if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
            depth -= 1;
            index += 2;
            if depth == 0 {
                break;
            }
        } else {
            index += 1;
        }
    }
    let content_end = if index >= bytes.len() {
        bytes.len()
    } else {
        index - 2
    };
    (&text[content_start..content_end], index)
}

/// The text of a line comment, without its markers.
///
/// The markers of a documentation comment are three slashes, so at most
/// three slashes are removed: a line of four slashes is a comment that
/// starts with a slash.
fn strip_line_markers(text: &str) -> String {
    let mut removed = 0usize;
    let mut characters = text.chars();
    while removed < 3 {
        match characters.next() {
            Some('/') => removed += 1,
            _ => break,
        }
    }
    text[removed..].to_string()
}

/// The text of a line of a block comment, without its markers.
///
/// The documentation blocks of Rust put a star at the start of every line,
/// and the last line carries the closing of the block.
fn strip_block_markers(text: &str) -> String {
    let trimmed = text.trim_start();
    let without_star = trimmed.strip_prefix('*').unwrap_or(trimmed);
    without_star
        .trim_end()
        .trim_end_matches("*/")
        .trim_end()
        .to_string()
}

/// The length of the string literal that starts at a position.
///
/// The literal can be a plain string, a byte string or a raw string, with
/// any number of hashes. A raw string has no escapes: it ends at the
/// quote that closes its hashes.
fn string_length(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut cursor = index;
    let mut raw = false;
    let mut hashes = 0usize;

    match bytes.get(cursor) {
        Some(b'"') => {
            cursor += 1;
        }
        Some(b'r') => {
            raw = true;
            cursor += 1;
            while bytes.get(cursor) == Some(&b'#') {
                hashes += 1;
                cursor += 1;
            }
            if bytes.get(cursor) != Some(&b'"') {
                return None;
            }
            cursor += 1;
        }
        Some(b'b') | Some(b'c') => match bytes.get(cursor + 1) {
            Some(b'r') => {
                raw = true;
                cursor += 2;
                while bytes.get(cursor) == Some(&b'#') {
                    hashes += 1;
                    cursor += 1;
                }
                if bytes.get(cursor) != Some(&b'"') {
                    return None;
                }
                cursor += 1;
            }
            Some(b'"') => {
                cursor += 2;
            }
            _ => return None,
        },
        _ => return None,
    }

    if raw {
        let closing = format!("\"{}", "#".repeat(hashes));
        match text[cursor..].find(&closing) {
            Some(position) => Some(cursor + position + closing.len() - index),
            None => Some(text.len() - index),
        }
    } else {
        let mut position = cursor;
        while position < bytes.len() {
            match bytes[position] {
                b'\\' => position += 2,
                b'"' => return Some(position + 1 - index),
                b'\n' => return Some(position - index),
                _ => position += 1,
            }
        }
        Some(bytes.len() - index)
    }
}

/// The length of the character literal that starts at a position.
///
/// A lifetime looks like a character literal and is not one: the
/// apostrophe of `'a` is not followed by a closing apostrophe, and the
/// text of a lifetime is code.
fn char_literal_length(text: &str, index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(index) != Some(&b'\'') {
        return None;
    }
    let mut cursor = index + 1;
    if cursor >= bytes.len() {
        return None;
    }

    if bytes[cursor] == b'\\' {
        cursor += 1;
        match bytes.get(cursor) {
            Some(b'x') => cursor += 3,
            Some(b'u') => {
                cursor += 1;
                if bytes.get(cursor) == Some(&b'{') {
                    while cursor < bytes.len() && bytes[cursor] != b'}' {
                        cursor += 1;
                    }
                    if cursor < bytes.len() {
                        cursor += 1;
                    }
                } else {
                    cursor += 4;
                }
            }
            Some(_) => cursor += 1,
            None => return None,
        }
    } else {
        cursor += 1;
        while cursor < bytes.len() && (bytes[cursor] & 0xC0) == 0x80 {
            cursor += 1;
        }
    }

    if bytes.get(cursor) == Some(&b'\'') {
        Some(cursor + 1 - index)
    } else {
        None
    }
}

/// The words of a comment that are Spanish signals.
///
/// The quoted spans are the text between double quotes and the text
/// between backticks: the tree quotes its own Spanish headings, and a
/// quotation is not a comment written in Spanish.
fn spanish_words(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut words = Vec::new();
    let mut in_quotes = false;
    let mut in_backticks = false;
    let mut index = 0usize;

    while index < bytes.len() {
        if in_backticks {
            // Inside a quoted span of backticks only a backtick closes it:
            // the quotes of a code sample are part of the sample.
            if bytes[index] == b'`' {
                in_backticks = false;
            }
            index += 1;
            continue;
        }
        if in_quotes {
            if bytes[index] == b'"' {
                in_quotes = false;
            }
            index += 1;
            continue;
        }

        match bytes[index] {
            b'"' => {
                in_quotes = true;
                index += 1;
            }
            b'`' => {
                in_backticks = true;
                index += 1;
            }
            _ if bytes[index].is_ascii_alphanumeric()
                || bytes[index] == b'_'
                || bytes[index] == b'\''
                || bytes[index] >= 0x80 =>
            {
                let start = index;
                while index < bytes.len()
                    && (bytes[index].is_ascii_alphanumeric()
                        || bytes[index] == b'_'
                        || bytes[index] == b'\''
                        || bytes[index] >= 0x80)
                {
                    index += 1;
                }
                let word = &text[start..index];
                if is_a_signal(word, text, start, index) {
                    words.push(word.to_lowercase());
                }
            }
            _ => {
                index += 1;
            }
        }
    }

    words
}

/// Whether a word of a comment is a Spanish signal.
///
/// Three shapes are not a signal: a word in full capitals, a word glued to
/// an asterisk on one side only, and a word that is not in the list.
fn is_a_signal(word: &str, text: &str, start: usize, end: usize) -> bool {
    let letters: Vec<char> = word.chars().filter(|c| c.is_alphabetic()).collect();
    if !letters.is_empty() && letters.iter().all(|c| c.is_uppercase()) {
        return false;
    }

    let left = text[..start].chars().next_back();
    let right = text[end..].chars().next();
    let asterisk_left = left == Some('*');
    let asterisk_right = right == Some('*');
    if asterisk_left != asterisk_right {
        return false;
    }

    SPANISH_WORDS.contains(&word.to_lowercase().as_str())
}

/// Why a comment is in Spanish, if it is.
///
/// The characters are looked for in the whole comment, quotes included: a
/// Spanish word that a comment quotes is still a comment written in
/// Spanish. The words are looked for outside the quoted spans.
fn spanish_offence(text: &str) -> Option<String> {
    let mut reasons: Vec<String> = Vec::new();

    let characters: BTreeSet<char> = text
        .chars()
        .filter(|character| SPANISH_CHARACTERS.contains(*character))
        .collect();
    if !characters.is_empty() {
        let listed: Vec<String> = characters.iter().map(|c| c.to_string()).collect();
        reasons.push(format!(
            "the characters {} only exist in Spanish",
            listed.join(", ")
        ));
    }

    let words = spanish_words(text);
    if !words.is_empty() {
        let distinct: BTreeSet<&String> = words.iter().collect();
        let listed: Vec<String> = distinct.into_iter().cloned().collect();
        reasons.push(format!(
            "the words {} do not exist in English",
            listed.join(", ")
        ));
    }

    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

/// The comments of the tree that are in Spanish.
///
/// Every offence names the file, the line and the text of the comment.
fn offences() -> Vec<String> {
    let mut found = Vec::new();
    for path in rust_files() {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for comment in comment_lines(&text) {
            let Some(reason) = spanish_offence(&comment.text) else {
                continue;
            };
            found.push(format!(
                "{}:{}: {} -- {reason}",
                relative(&path),
                comment.line,
                comment.text.trim(),
            ));
        }
    }
    found
}

/// The comments of the code are in English.
#[test]
fn the_comments_of_the_code_are_in_english() {
    let found = offences();
    if !found.is_empty() {
        println!("comments in Spanish:");
        for offence in &found {
            println!("  {offence}");
        }
    }
    assert!(
        found.is_empty(),
        "the comments of the code are in Spanish: the steering of the workspace says that the \
         code and its comments are in English, and the documentation of the product is in \
         Spanish. These {} comment(s) are in Spanish:\n{}",
        found.len(),
        found.join("\n")
    );
}

/// The lexer tells a comment from the text that only looks like one.
///
/// A Spanish sentence inside a string is a message the product prints, and
/// it is not a comment.
#[test]
fn the_lexer_does_not_read_a_string_as_a_comment() {
    let source = concat!(
        "let a = \"el grafo no esta envenenado\";\n",
        "let b = r#\"el grafo no esta envenenado\"#;\n",
        "let c = br#\"el grafo no esta envenenado\"#;\n",
        "let d = b\"el grafo no esta envenenado\";\n",
        "let e = 'a';\n",
        "let f = '\\n';\n",
        "fn lifetime<'a>(value: &'a str) -> &'a str { value }\n",
    );
    let comments = comment_lines(source);
    assert!(
        comments.is_empty(),
        "the lexer found comments in a source that has none: {comments:?}"
    );
}

/// A Spanish comment inside a block comment is a comment.
///
/// The block comments of Rust nest, so the Spanish of an inner block is
/// inside the outer block and is still read.
#[test]
fn the_lexer_reads_a_block_comment_and_its_nesting() {
    let source = "/* outer /* inner */ outer\n   la segunda linea del bloque */\n";
    let comments = comment_lines(source);
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0].line, 1);
    assert_eq!(comments[1].line, 2);
    assert!(
        spanish_offence(&comments[1].text).is_some(),
        "the Spanish of a block comment was not detected: {:?}",
        comments[1].text
    );
}

/// The guard is not quiet on a Spanish comment.
#[test]
fn the_guard_detects_a_spanish_comment() {
    let comment = "// TODO: revisar la logica del presupuesto";
    assert!(
        spanish_offence(comment).is_some(),
        "a Spanish comment was not detected: {comment}"
    );
}

/// The guard is quiet on an English comment.
#[test]
fn the_guard_accepts_an_english_comment() {
    let comment = "// TODO: review the logic of the budget";
    assert!(
        spanish_offence(comment).is_none(),
        "an English comment was reported: {comment}"
    );
}

/// The guard is quiet on the shapes that are not Spanish.
///
/// The guard is a word list and a character list. A comment that names a
/// word of the list in English prose is still English, and a comment that
/// is entirely in capitals is a marker.
#[test]
fn the_guard_ignores_the_shapes_that_are_not_spanish() {
    for comment in [
        "// TODO: Add more routes as needed",
        "// neither a `todo!()`, nor a test file",
        "// the O(la*lb) matrix is the honest size",
        "// the C0/DEL/C1 Unicode controls",
        "// the heading \"Ejemplo con cliente nativo\" of the guide",
    ] {
        assert!(
            spanish_offence(comment).is_none(),
            "an English comment was reported: {comment}"
        );
    }
}
