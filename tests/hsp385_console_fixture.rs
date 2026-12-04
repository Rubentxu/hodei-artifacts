//! La guarda de AC#4 (HSP-385): el fixture de la consola no puede
//! afirmar una verdad que el API contradiga.
//!
//! El fixture `frontend/src/features/console/__tests__/components/
//! CapabilityExplorer.test.tsx` es la **segunda verdad** de la matriz de
//! capacidades: el componente de producción deriva la matriz del payload
//! del API y no tiene listas propias, así que la copia manual del test es
//! el único sitio donde la verdad se duplica. Como es una copia a mano,
//! deriva — y ha derivado ya dos veces: `apm:proxy` seguía declarada como
//! no soportada después de que HSP-379 la sirviera, y `galaxy:group`
//! seguía declarada como no soportada cuando HSP-376 la sirvíó. Además,
//! la acreditación se duplicaba también: el fixture afirmaba cliente
//! nativo para dos celdas que el API acredita solo por protocolo.
//!
//! Esta comprobación ata las tres listas del fixture a la verdad del
//! backend, que se deriva del código:
//!
//! - `DECLARED_FORMATS` contra `RepositoryFormat::declared()`;
//! - las claves de `UNSUPPORTED_NOTES` contra las celdas que
//!   `serves_modes()` no sirve;
//! - `PROTOCOL_ONLY` contra las celdas que el registro acredita solo por
//!   protocolo.
//!
//! La guarda es deliberadamente **estrecha**: lee el fixture con un
//! parser que reconoce la forma que el fixture tiene hoy. Si esa forma
//! cambia, la comprobación se pone roja diciendo que hay que
//! actualizar la guarda: eso es lo correcto, no un falso positivo.
//!
//! La deriva ya ocurrió dos veces. Sin esta comprobación vuelve a
//! colarse sin que ninguna prueba se entere.

use std::collections::BTreeSet;

use hodei_catalog::conformance::{Accreditation, cell};
use hodei_catalog::{RepositoryFormat, RepositoryMode};

/// The fixture of the console that mirrors the matrix of capabilities.
const FIXTURE: &str =
    "frontend/src/features/console/__tests__/components/CapabilityExplorer.test.tsx";

/// The fixture says nothing: there is nothing to tie to the backend.
fn the_fixture() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("the fixture of the console is not there ({path:?}): {error}")
    })
}

/// The block of the fixture that starts at the marker and ends before the
/// end marker.
fn the_block<'a>(fixture: &'a str, start: &str, end: &str) -> &'a str {
    let from = fixture.find(start).unwrap_or_else(|| {
        panic!("the fixture no longer declares {start:?}: the guard has to be updated")
    });
    let rest = &fixture[from + start.len()..];
    let to = rest.find(end).unwrap_or_else(|| {
        panic!("the fixture no longer closes the block of {start:?}: the guard has to be updated")
    });
    &rest[..to]
}

/// The formats the fixture declares, in the order it declares them.
fn the_declared_formats(fixture: &str) -> Vec<String> {
    the_block(fixture, "const DECLARED_FORMATS = [", "]")
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            let value = line.strip_prefix('\'')?;
            let value = value.strip_suffix(',').unwrap_or(value);
            Some(value.strip_suffix('\'')?.to_string())
        })
        .collect()
}

/// The cells the fixture declares as not supported.
fn the_unsupported_cells(fixture: &str) -> Vec<String> {
    the_block(fixture, "const UNSUPPORTED_NOTES", "};")
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with('\'') || !line.ends_with("':") {
                return None;
            }
            Some(line[1..line.len() - 2].to_string())
        })
        .collect()
}

/// The cells the fixture declares as accredited by protocol only.
fn the_protocol_only_cells(fixture: &str) -> Vec<String> {
    the_block(fixture, "const PROTOCOL_ONLY = new Set([", "])")
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            let value = line.strip_prefix('\'')?;
            let value = value.strip_suffix(',').unwrap_or(value);
            Some(value.strip_suffix('\'')?.to_string())
        })
        .collect()
}

/// The cells the release does not serve: the format is declared, and the
/// modality is not one it serves.
fn the_cells_the_release_does_not_serve() -> BTreeSet<String> {
    let mut refused = BTreeSet::new();
    for format in RepositoryFormat::declared() {
        for mode in RepositoryMode::all() {
            if !format.serves_modes().contains(mode) {
                refused.insert(format!("{}:{}", format.as_str(), mode.as_str()));
            }
        }
    }
    refused
}

/// The cells the release accredits by protocol only: the cell is served,
/// and no case of it exercises the native client of its format.
fn the_cells_the_release_accredits_by_protocol_only() -> BTreeSet<String> {
    let mut protocol_only = BTreeSet::new();
    for format in RepositoryFormat::declared() {
        for mode in RepositoryMode::all() {
            if !format.serves_modes().contains(mode) {
                continue;
            }
            if cell(*format, *mode).status == Accreditation::ProtocolOnly {
                protocol_only.insert(format!("{}:{}", format.as_str(), mode.as_str()));
            }
        }
    }
    protocol_only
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
         has to be updated, or the fixture has to declare them all"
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
    let refused = the_unsupported_cells(&fixture);
    let served = the_cells_the_release_does_not_serve();

    let said: BTreeSet<String> = refused.iter().cloned().collect();
    assert_eq!(
        said, served,
        "the fixture and the release do not say the same thing about the cells that \
         are not supported: the fixture says {said:?} and the release says {served:?}"
    );

    // The refusal is also a promise about the reason: a cell that the
    // release does not serve has to be refused, not served.
    for key in &refused {
        let (format, mode) = the_cell_of(key);
        assert!(
            !format.serves_modes().contains(&mode),
            "the fixture declares {key} as not supported, and the release serves it"
        );
    }
}

/// The fixture accredits by protocol only exactly the cells the release
/// accredits by protocol only.
#[test]
fn the_fixture_accredits_by_protocol_only_what_the_release_accredits_by_protocol_only() {
    let fixture = the_fixture();
    let said = the_protocol_only_cells(&fixture);
    let release = the_cells_the_release_accredits_by_protocol_only();

    let said: BTreeSet<String> = said.iter().cloned().collect();
    assert_eq!(
        said, release,
        "the fixture and the release do not say the same thing about the \
         accreditation: the fixture says {said:?} and the release says {release:?}"
    );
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
