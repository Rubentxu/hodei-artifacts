//! Repository time machine (HSP-165, slice 1): `GET /api/v1/freezes/diff`.
//!
//! Explains what changed between two freezes of the same repository, citing the
//! historical facts each manifest recorded. The whole operation is a read:
//!
//! - it writes no decision, grant, hold or freeze (only the access audit event,
//!   as every authorised read does);
//! - Cedar decides **who** with the dedicated action `ExploreRepositoryHistory`
//!   on the origin repository, evaluated now, not as of the freeze;
//! - both freezes must belong to the caller's account (a freeze of another
//!   account is a 404, indistinguishable from absence);
//! - the answer is bounded: at most [`MAX_CHANGES`] differences are listed
//!   (totals stay exact) and only their digests are probed in the store and
//!   asked of the trust ledger, so an empty page touches neither and the
//!   cost of a page depends on its unique digests, not on the repository's
//!   accumulated history;
//! - any failure to establish the facts (store, trust ledger) is a 503, never a
//!   partial answer that reads as "nothing changed" or "the bytes exist".
//!
//! The bytes a freeze names may have been reclaimed since: that is reported as
//! `availability: gone` and nothing is reconstructed. Whether the trusted
//! channel admits a digest today is reported separately (`admitted_now`), so
//! historical identity and present permission are never merged.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use hodei_evidence::ContentDigest;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::audit::AuditResult;
use crate::handlers::correlation_id;
use crate::handlers::freezes::{FreezeErrorBody, FreezeFailure, audit, gate, load, registered, the_origin};
use crate::resolution::{ResolutionError, the_content_store, the_context};
use crate::time_machine::{Availability, Change, explain};

/// At most this many `exists` probes of one comparison are in flight at
/// once. Declared here so the bound is observable and tunable in one place:
/// the page can cite at most `2 * MAX_CHANGES` digests, and the probe is
/// paid per unique digest, never per change and never unbounded.
pub const MAX_CONCURRENT_EXISTS: usize = 8;

/// The query of `GET /api/v1/freezes/diff`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct DiffQuery {
    /// The earlier freeze (its id).
    pub from: String,
    /// The later freeze (its id).
    pub to: String,
}

/// What a manifest says about itself.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Side {
    /// The freeze id.
    pub id: String,
    /// When it was frozen.
    pub created_at: DateTime<Utc>,
    /// Who froze it.
    pub created_by: String,
    /// How many paths it names.
    pub entries: usize,
}

/// What is true of a digest today, apart from what the manifests recorded.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DigestState {
    /// Whether the store still holds the bytes.
    pub availability: Availability,
    /// Whether the trusted channel of the repository admits the digest now.
    /// `null` when the repository has no trusted channel to ask.
    pub admitted_now: Option<bool>,
}

/// The answer.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DiffResponse {
    /// The repository both freezes were taken from.
    pub repository: String,
    /// The earlier freeze.
    pub from: Side,
    /// The later freeze.
    pub to: Side,
    /// The differences, ordered by path, bounded.
    pub changes: Vec<Change>,
    /// The exact number of differences.
    pub total_changes: usize,
    /// Whether `changes` is a prefix of the total.
    pub truncated: bool,
    /// Paths named identically by both.
    pub unchanged: usize,
    /// Today's state of every digest cited in `changes`.
    pub digests: BTreeMap<String, DigestState>,
}

fn side(id: &str, manifest: &crate::freeze::FreezeManifest) -> Side {
    Side {
        id: id.to_string(),
        created_at: manifest.created_at,
        created_by: manifest.created_by.clone(),
        entries: manifest.entries.len(),
    }
}

/// `GET /api/v1/freezes/diff?from=<id>&to=<id>`
#[utoipa::path(
    get,
    path = "/api/v1/freezes/diff",
    operation_id = "diff_freezes",
    tag = "freezes",
    summary = "Comparar dos freezes del mismo repositorio",
    description = "Requiere Bearer verificado y permiso Cedar `ExploreRepositoryHistory` sobre el repositorio origen, decidido ahora; la cuenta procede del principal verificado. Ambos freezes deben existir en la cuenta del llamador: el de otra cuenta es un 404, indistinguible de la ausencia. Es una operación de solo lectura que explica qué cambió entre los dos manifiestos, con el estado de hoy de cada digest citado: la disponibilidad en el almacén (`availability`) y lo que el canal de confianza admite hoy (`admitted_now`) van separados, porque la identidad histórica y el permiso presente nunca se mezclan. Los bytes reclamados por el recolector se reportan como `availability: gone` y nada se reconstruye. La lista de cambios acota a un máximo con `truncated` y los totales siguen exactos; cualquier fallo al establecer los hechos (almacén, canal de confianza) es un error, nunca una respuesta parcial que se lea como que nada cambió.",
    security(("bearer_auth" = [])),
    params(DiffQuery),
    responses(
        (status = 200, description = "La comparación: repositorio común, la ficha de cada freeze (id, fecha, autor, cuántas rutas nombra), los cambios ordenados por ruta y acotados, el total exacto, cuántas rutas nombran igual y el estado de hoy de cada digest citado.", body = DiffResponse, content_type = "application/json"),
        (status = 401, description = "Credencial ausente o inválida; texto plano.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío Bearer"))),
        (status = 403, description = "Cedar deniega `ExploreRepositoryHistory` sobre el repositorio origen; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 404, description = "Un id mal formado, un freeze sin hold registrado en la cuenta o un freeze de otra cuenta: ausencia, nunca fallback; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 410, description = "Un freeze está pasado su tiempo de vida y ya no protege ni sirve su contenido; objeto JSON con error E_FREEZE_EXPIRED.", body = FreezeErrorBody, content_type = "application/json"),
        (status = 422, description = "Los dos freezes pertenecen a repositorios distintos y no son comparables; objeto JSON con error E_FREEZE.", body = FreezeErrorBody, content_type = "application/json"),
        (status = 500, description = "Un freeze registrado cuyo manifiesto no verifica, o un digest citado malformado; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 501, description = "El deployment no ofrece la recolección que registra los freezes, o el repositorio origen no es hosted en esta entrega; texto plano.", body = String, content_type = "text/plain; charset=utf-8"),
        (status = 503, description = "El almacén, el canal de confianza o el proveedor de autenticación no están disponibles; texto plano.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiffQuery>,
) -> Result<Response, FreezeFailure> {
    let context = the_context(&state, &headers).await?;
    let correlation = correlation_id(&headers, &state.identity);
    // The account is checked first, from the registry alone, for both ids.
    registered(&state, &context, &query.from).await?;
    registered(&state, &context, &query.to).await?;
    // Nothing that depends on the state of the freezes (expired, other
    // repository) may be said before Cedar has decided, so the outcome of each
    // load is held back until the gate. The repository to authorize against is
    // the one of `from`, or of `to` when `from` cannot be read.
    let loaded_from = load(&state, &context, &query.from).await;
    let loaded_to = load(&state, &context, &query.to).await;
    let repository = match (&loaded_from, &loaded_to) {
        (Ok(loaded), _) | (_, Ok(loaded)) => loaded.manifest.repository.clone(),
        // No readable manifest names no repository to authorize against: a
        // lapsed freeze is then indistinguishable from absence, and only a
        // failure of the store itself is reported as such.
        (Err(a), Err(b)) => {
            return Err(match (a, b) {
                (FreezeFailure::Expired, FreezeFailure::Expired) => {
                    ResolutionError::NotFound.into()
                }
                (FreezeFailure::Expired, _) => loaded_to.err().expect("an error"),
                _ => loaded_from.err().expect("an error"),
            });
        }
    };
    let origin = the_origin(&state, &context, &repository).await?;
    let action = crate::actions::explore_repository_history();
    gate(&state, &context, &origin, action.clone(), &correlation)?;

    // Past the gate the caller may know the state of the freezes.
    let (loaded_from, loaded_to) = (loaded_from?, loaded_to?);
    if !loaded_from.active || !loaded_to.active {
        return Err(FreezeFailure::Expired);
    }
    let (from, to) = (loaded_from.manifest, loaded_to.manifest);
    if from.repository != to.repository {
        return Err(FreezeFailure::Plain(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the two freezes belong to different repositories and are not comparable",
        ));
    }

    let result = facts(&state, &from, &to, &origin).await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(failure) => {
            audit(
                &state,
                &context,
                &action.to_string(),
                &from.repository,
                AuditResult::Failed,
                &correlation,
            );
            return Err(failure);
        }
    };
    audit(
        &state,
        &context,
        &action.to_string(),
        &from.repository,
        AuditResult::Allowed,
        &correlation,
    );
    let (diff, digests) = outcome;
    let response = DiffResponse {
        repository: from.repository.clone(),
        from: side(&query.from, &from),
        to: side(&query.to, &to),
        changes: diff.changes,
        total_changes: diff.total_changes,
        truncated: diff.truncated,
        unchanged: diff.unchanged,
        digests,
    };
    Ok((StatusCode::OK, Json(response)).into_response())
}

/// The comparison and today's state of the digests it cites. Any error stops
/// the whole answer.
async fn facts(
    state: &AppState,
    from: &crate::freeze::FreezeManifest,
    to: &crate::freeze::FreezeManifest,
    origin: &hodei_catalog::RepositoryDescriptor,
) -> Result<(crate::time_machine::Diff, BTreeMap<String, DigestState>), FreezeFailure> {
    let diff = explain(from, to);
    // The page is resolved first, exactly as before (order, bound and
    // totals are `explain`'s). Everything below is paid only for the
    // unique digests the page cites: an empty page consults neither the
    // trust ledger nor the content store.
    let cited: BTreeSet<String> = diff
        .changes
        .iter()
        .flat_map(|change| [change.from.as_ref(), change.to.as_ref()])
        .flatten()
        .map(|entry| entry.digest.clone())
        .collect();
    if cited.is_empty() {
        return Ok((diff, BTreeMap::new()));
    }
    let mut asked: Vec<ContentDigest> = Vec::with_capacity(cited.len());
    for digest in &cited {
        let hex = digest
            .strip_prefix("sha256:")
            .ok_or(ResolutionError::Internal)?;
        asked.push(ContentDigest::sha256(hex));
    }
    // One bounded trust read over the digests of the page, with the same
    // semantics and error treatment as the full-history read it replaces:
    // a ledger that fails or is absent stops the whole answer.
    let granted = crate::trust::servable_of(state, &from.account, origin, &asked)
        .await
        .map_err(crate::resolution::the_admission_error)?;
    let store = the_content_store(state)?;
    // One probe per unique digest, at most MAX_CONCURRENT_EXISTS of them
    // in flight. A probe that fails stops the whole answer, as before:
    // no partial map is ever returned.
    let mut futures = Vec::with_capacity(asked.len());
    for (digest, label) in asked.iter().zip(cited.iter()) {
        let store = store.clone();
        let digest = digest.clone();
        let label = label.clone();
        futures.push(async move { (label, store.exists(&digest).await) });
    }
    let mut probes = futures_util::stream::iter(futures).buffer_unordered(MAX_CONCURRENT_EXISTS);
    let mut present: BTreeMap<String, bool> = BTreeMap::new();
    while let Some((label, outcome)) = probes.next().await {
        present.insert(
            label.clone(),
            outcome.map_err(|_| ResolutionError::Unavailable)?,
        );
    }
    let mut digests = BTreeMap::new();
    for (digest, label) in asked.iter().zip(cited.iter()) {
        digests.insert(
            (*label).clone(),
            DigestState {
                availability: if present[label.as_str()] {
                    Availability::Present
                } else {
                    Availability::Gone
                },
                admitted_now: granted.as_ref().map(|set| set.contains(&digest.value)),
            },
        );
    }
    Ok((diff, digests))
}
