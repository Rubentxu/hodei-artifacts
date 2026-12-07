//! El mantenimiento con límites reales y una transferencia común.
//!
//! Los casos focales, todos deterministas y sin contenedores, sobre stores
//! que mienten, se cuelgan o prohíben lo que el mantenimiento no debe pedir:
//!
//! - una fuente que declara sus sesiones y a la que se le rompe la apertura
//!   como se rompe una red NO puede degradar la transferencia a una lectura
//!   materializada del objeto entero: el fallo es tipado, el `get` completo
//!   nunca ocurre, y el origen queda intacto;
//! - el techo de un blob se aplica ANTES de verificar el destino y DURANTE
//!   toda lectura: un destino por encima del tope se niega sin una sola
//!   verificación, y un destino que miente en su longitud se para cuando los
//!   bytes pasan el techo, no después;
//! - una sesión que se rompe a mitad de transferencia nunca se re-ruta: el
//!   veredicto es el fallo, y origen, holds y referencias quedan como estaban.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::recovery::{
    Migrator, Moved, RecoveryError, RelocateOperation, Relocated, Relocator, RepairError,
    RepairOutcome, Repairer, Scrubber, Was,
};
use hodei_catalog::{
    CatalogError, ContentHold, ContentLedger, LocationEntry, LocationJournal, LocationLease, Phase,
};
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{
    BlobError, BlobReadSession, BlobStore, BlobWriteSession, FileBlobStore, ReadPolicy,
    ReadRequest, ReadSessionInfo,
};
use hodei_hub::reclaim::{BlobReclaim, ConditionalBlob};
use tempfile::TempDir;

/// Contenido determinista con variación: `size` bytes que nadie siembra a
/// mano, para que el digest no sea el de una semilla obvia.
fn the_content(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    let mut state: u64 = 0x243F6A8885A308D3;
    while bytes.len() < size {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(size);
    bytes
}

/// Cuántos ficheros hay en un directorio, o cero si no existe.
fn the_count_of(directory: &std::path::Path) -> usize {
    std::fs::read_dir(directory)
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// Una fuente que declara sus sesiones de lectura y a la que la apertura se
/// le rompe SIEMPRE, como se rompe una red. El `get` completo está PROHIBIDO
/// y se cuenta: el mantenimiento no debe pedirlo jamás. El resto se delega.
struct BrokenOpenSource {
    inner: FileBlobStore,
    gets: AtomicU64,
    opens: AtomicU64,
}

impl BrokenOpenSource {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
            opens: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    fn the_opens(&self) -> u64 {
        self.opens.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for BrokenOpenSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        _digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Err(BlobError::Unavailable(
            "the network between the stores broke".to_owned(),
        ))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// Un almacén que PROHÍBE la verificación y la lectura entera: el techo debe
/// aplicarse antes de que se le pida una sola de esas cosas. La longitud de
/// sus metadatos es la que declara.
struct ForbiddenProbeDestination {
    inner: FileBlobStore,
    the_length: u64,
}

impl ForbiddenProbeDestination {
    /// El almacén con su longitud (mentirosa) fijada de antemano.
    fn saying(inner: FileBlobStore, length: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            the_length: length,
        })
    }
}

#[async_trait]
impl BlobStore for ForbiddenProbeDestination {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, _digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        panic!("the destination was probed whole before the ceiling was applied");
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        _digest: &ContentDigest,
        _policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        panic!("the destination was verified before the ceiling was applied");
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Ok(self.the_length)
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        _digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        panic!("the destination was opened before the ceiling was applied");
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, _digest: &ContentDigest) -> Result<(), BlobError> {
        panic!("the destination was verified before the ceiling was applied");
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// Un destino que MIENTE en su longitud: los metadatos dicen pequeño y el
/// objeto real es enorme. El techo debe parar la lectura DURANTE, no dejar
/// pasar el objeto entero.
struct LyingLengthDestination {
    inner: FileBlobStore,
    the_length: u64,
}

impl LyingLengthDestination {
    fn over(inner: FileBlobStore, length: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            the_length: length,
        })
    }
}

#[async_trait]
impl BlobStore for LyingLengthDestination {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, _digest: &ContentDigest) -> Result<u64, BlobError> {
        Ok(self.the_length)
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// Una fuente cuya sesión sirve UN trozo y muere, como muere una conexión a
/// mitad de una transferencia. El `get` completo está prohibido y se cuenta:
/// un fallo a mitad de transferencia nunca se re-ruta.
struct MidBreakSource {
    inner: FileBlobStore,
    gets: AtomicU64,
}

impl MidBreakSource {
    fn over(inner: FileBlobStore) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }
}

/// La sesión que sirve el primer trozo y muere.
struct MidBreakSession {
    info: ReadSessionInfo,
    chunks: Vec<bytes::Bytes>,
    served: usize,
}

#[async_trait]
impl BlobReadSession for MidBreakSession {
    fn the_info(&self) -> &ReadSessionInfo {
        &self.info
    }

    async fn next_chunk(&mut self) -> Result<Option<bytes::Bytes>, BlobError> {
        if self.served < self.chunks.len() {
            let chunk = self.chunks[self.served].clone();
            self.served += 1;
            return Ok(Some(chunk));
        }
        Err(BlobError::Unavailable(
            "the source died mid-transfer".to_owned(),
        ))
    }

    fn bytes_read(&self) -> u64 {
        self.chunks
            .iter()
            .take(self.served)
            .map(|chunk| chunk.len() as u64)
            .sum()
    }

    async fn close(&mut self) -> Result<(), BlobError> {
        Ok(())
    }
}

#[async_trait]
impl BlobStore for MidBreakSource {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        _request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let total = self.inner.length(digest).await?;
        // Dos trozos y la muerte: la transferencia llega viva a mitad y
        // muere ahí.
        let bytes = self.inner.read_range(digest, 0, total).await?;
        let half = bytes.len() / 2;
        Ok(Box::new(MidBreakSession {
            info: ReadSessionInfo {
                digest: digest.clone(),
                total_length: total,
                offset: 0,
                length: total,
            },
            chunks: vec![
                bytes::Bytes::copy_from_slice(&bytes[..half]),
                bytes::Bytes::copy_from_slice(&bytes[half..]),
            ],
            served: 0,
        }))
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// Un destino cuya apertura de sesión falla a partir de la N-ésima: la
/// verificación abre la primera, la restauración se queda sin la segunda,
/// como le pasa a una red que se cae entre ambas. El `get` completo está
/// prohibido y se cuenta.
struct BreaksNthOpenDestination {
    inner: FileBlobStore,
    gets: AtomicU64,
    opens: AtomicU64,
    fail_open_from: u64,
}

impl BreaksNthOpenDestination {
    fn over(inner: FileBlobStore, fail_open_from: u64) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gets: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            fail_open_from,
        })
    }

    fn the_gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BlobStore for BreaksNthOpenDestination {
    async fn put(&self, bytes: &[u8]) -> Result<ContentDigest, BlobError> {
        self.inner.put(bytes).await
    }

    async fn get(&self, digest: &ContentDigest) -> Result<Vec<u8>, BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(digest).await
    }

    async fn exists(&self, digest: &ContentDigest) -> Result<bool, BlobError> {
        self.inner.exists(digest).await
    }

    async fn begin(&self) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin().await
    }

    async fn begin_declared(
        &self,
        expected: &ContentDigest,
    ) -> Result<Box<dyn BlobWriteSession>, BlobError> {
        self.inner.begin_declared(expected).await
    }

    async fn get_with(
        &self,
        digest: &ContentDigest,
        policy: ReadPolicy,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.get_with(digest, policy).await
    }

    async fn length(&self, digest: &ContentDigest) -> Result<u64, BlobError> {
        self.inner.length(digest).await
    }

    async fn read_range(
        &self,
        digest: &ContentDigest,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BlobError> {
        self.inner.read_range(digest, offset, length).await
    }

    async fn open_read(
        &self,
        digest: &ContentDigest,
        request: ReadRequest,
    ) -> Result<Box<dyn BlobReadSession>, BlobError> {
        let open = self.opens.fetch_add(1, Ordering::SeqCst) + 1;
        if open >= self.fail_open_from {
            return Err(BlobError::Unavailable(
                "the network to the destination broke".to_owned(),
            ));
        }
        self.inner.open_read(digest, request).await
    }

    fn opens_read_sessions(&self) -> bool {
        true
    }

    async fn verify(&self, digest: &ContentDigest) -> Result<(), BlobError> {
        self.inner.verify(digest).await
    }

    fn reclaimer(&self) -> Option<&dyn BlobReclaim> {
        self.inner.reclaimer()
    }

    fn conditional(&self) -> Option<&dyn ConditionalBlob> {
        self.inner.conditional()
    }
}

/// Una fila del journal, en memoria: fase, fence y claim vivo.
struct JournalRow {
    phase: Phase,
    fence: u64,
    owner: Option<String>,
    token: Option<String>,
    lease_until: DateTime<Utc>,
}

/// El journal de ubicaciones en memoria, con la semántica de lease y fence
/// que la reubicación exige: un take-over acuña fence y token nuevos, el
/// mismo dueño renueva, otro dueño con claim vivo es conflicto.
struct MemoryJournal {
    rows: Mutex<HashMap<String, JournalRow>>,
    owners: Mutex<HashMap<String, Vec<(String, String)>>>,
    tokens: AtomicU64,
}

impl MemoryJournal {
    fn with_owners(digest: &ContentDigest, owners: &[(&str, &str)]) -> Arc<Self> {
        let key = digest.to_string();
        Arc::new(Self {
            rows: Mutex::new(HashMap::new()),
            owners: Mutex::new(
                [(
                    key,
                    owners
                        .iter()
                        .map(|(a, r)| (a.to_string(), r.to_string()))
                        .collect(),
                )]
                .into_iter()
                .collect(),
            ),
            tokens: AtomicU64::new(1),
        })
    }

    /// La fase que la fila del digest dice ahora.
    fn the_phase(&self, digest: &ContentDigest) -> Option<Phase> {
        self.rows
            .lock()
            .ok()
            .and_then(|rows| rows.get(&digest.to_string()).map(|row| row.phase))
    }
}

#[async_trait]
impl LocationJournal for MemoryJournal {
    async fn location_of(
        &self,
        digest: &ContentDigest,
    ) -> Result<Option<LocationEntry>, CatalogError> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        Ok(rows.get(&digest.to_string()).map(|row| LocationEntry {
            digest: digest.clone(),
            phase: row.phase,
            fence: row.fence,
            lease_until: row.lease_until,
        }))
    }

    async fn acquire_location(
        &self,
        digest: &ContentDigest,
        owner: &str,
        lease_for: Duration,
        now: DateTime<Utc>,
    ) -> Result<LocationLease, CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        let row = rows.entry(digest.to_string()).or_insert(JournalRow {
            phase: Phase::Origin,
            fence: 0,
            owner: None,
            token: None,
            lease_until: now - chrono::Duration::hours(1),
        });
        let lease_until = now + chrono::Duration::from_std(lease_for).unwrap();
        if row.lease_until > now {
            match row.owner.as_deref() {
                Some(live) if live == owner => {
                    row.lease_until = lease_until;
                    return Ok(LocationLease {
                        digest: digest.clone(),
                        fence: row.fence,
                        token: row.token.clone().unwrap_or_default(),
                        lease_until,
                    });
                }
                Some(_) => {
                    return Err(CatalogError::Conflict {
                        kind: "location",
                        key: digest.to_string(),
                        detail: "another writer holds the lease".to_string(),
                    });
                }
                None => {}
            }
        }
        row.fence += 1;
        let token = format!("token-{}", self.tokens.fetch_add(1, Ordering::SeqCst));
        row.owner = Some(owner.to_string());
        row.token = Some(token.clone());
        row.lease_until = lease_until;
        Ok(LocationLease {
            digest: digest.clone(),
            fence: row.fence,
            token,
            lease_until,
        })
    }

    async fn advance_location(
        &self,
        lease: &LocationLease,
        from: Phase,
        to: Phase,
    ) -> Result<LocationEntry, CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        let row = rows.get_mut(&lease.digest.to_string()).ok_or_else(|| {
            CatalogError::PreconditionFailed {
                kind: "location",
                key: lease.digest.to_string(),
                detail: "no row".to_string(),
            }
        })?;
        let live = row.token.as_deref() == Some(lease.token.as_str())
            && row.fence == lease.fence
            && row.lease_until > Utc::now();
        if !live || row.phase != from {
            return Err(CatalogError::PreconditionFailed {
                kind: "location",
                key: lease.digest.to_string(),
                detail: "the claim is not the live one, or the phase moved".to_string(),
            });
        }
        row.phase = to;
        Ok(LocationEntry {
            digest: lease.digest.clone(),
            phase: to,
            fence: row.fence,
            lease_until: row.lease_until,
        })
    }

    async fn release_location(&self, lease: &LocationLease) -> Result<(), CatalogError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal row is poisoned"))?;
        if let Some(row) = rows.get_mut(&lease.digest.to_string())
            && row.token.as_deref() == Some(lease.token.as_str())
        {
            row.owner = None;
            row.token = None;
        }
        Ok(())
    }

    async fn digest_owners(
        &self,
        digest: &ContentDigest,
    ) -> Result<Vec<(String, String)>, CatalogError> {
        let owners = self
            .owners
            .lock()
            .map_err(|_| CatalogError::unavailable("the journal owners are poisoned"))?;
        Ok(owners.get(&digest.to_string()).cloned().unwrap_or_default())
    }
}

/// El ledger de contenido en memoria: solo lo que la reubicación lee (los
/// holds).
struct MemoryLedger {
    holds: Mutex<Vec<ContentHold>>,
}

impl MemoryLedger {
    fn without_holds() -> Arc<Self> {
        Arc::new(Self {
            holds: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl ContentLedger for MemoryLedger {
    async fn content_roots(&self) -> Result<Vec<hodei_catalog::ContentRoot>, CatalogError> {
        Ok(Vec::new())
    }

    async fn holds(&self) -> Result<Vec<ContentHold>, CatalogError> {
        let holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        Ok(holds.clone())
    }

    async fn place_hold(&self, hold: &ContentHold) -> Result<(), CatalogError> {
        let mut holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        holds.retain(|placed| placed.id != hold.id);
        holds.push(hold.clone());
        Ok(())
    }

    async fn release_hold(&self, id: &str) -> Result<bool, CatalogError> {
        let mut holds = self
            .holds
            .lock()
            .map_err(|_| CatalogError::unavailable("the holds are poisoned"))?;
        let before = holds.len();
        holds.retain(|placed| placed.id != id);
        Ok(holds.len() != before)
    }

    async fn pending_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn last_swept_run(&self) -> Result<Option<hodei_catalog::GcRun>, CatalogError> {
        Ok(None)
    }

    async fn open_run(&self, _run: &hodei_catalog::GcRun) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "this ledger opens no collection run",
        ))
    }

    async fn complete_run(
        &self,
        _run_id: &str,
        _deleted: u64,
        _bytes_freed: u64,
        _at: DateTime<Utc>,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "this ledger closes no collection run",
        ))
    }

    async fn record_deletion(
        &self,
        _deletion: &hodei_catalog::GcDeletion,
    ) -> Result<(), CatalogError> {
        Err(CatalogError::unavailable(
            "this ledger records no deletion: nothing here deletes",
        ))
    }

    async fn deletion_of(
        &self,
        _digest: &ContentDigest,
    ) -> Result<Option<hodei_catalog::GcDeletion>, CatalogError> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Apertura rota: el fallo transitorio nunca degrada a lectura materializada.
// ---------------------------------------------------------------------------

/// La migración de un origen cuya apertura de sesión se rompe como se rompe
/// una red falla tipada y NUNCA materializa el objeto con un `get`; el
/// destino queda vacío y el origen intacto.
#[tokio::test]
async fn a_transient_open_break_never_degrades_the_migration_to_a_materialized_read() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let broken = BrokenOpenSource::over(source);
    let migrator = Migrator::new(broken.clone(), destination.clone(), 1 << 20, 1 << 21);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::SourceFailed,
        "a transient open break is a typed failure, never a materialized copy"
    );
    assert_eq!(
        broken.the_gets(),
        0,
        "el mantenimiento jamás materializa el objeto: el get completo no ocurre"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing reached the destination"
    );
    assert_eq!(
        the_count_of(&destination.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
    broken.verify(&digest).await.expect("the origin is intact");
}

/// La reparación de un blob dañado desde una fuente cuya apertura de sesión
/// se rompe falla tipada y NUNCA materializa la fuente con un `get`; el
/// almacén queda exactamente como estaba.
#[tokio::test]
async fn a_transient_open_break_never_degrades_the_repair_to_a_materialized_read() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let broken = BrokenOpenSource::over(source);
    let repairer = Repairer::new(cas.clone(), broken.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::SourceFailed),
        "a transient open break is a typed failure, never a materialized read"
    );
    assert_eq!(
        broken.the_gets(),
        0,
        "el mantenimiento jamás materializa la fuente: el get completo no ocurre"
    );
    let still = std::fs::read(cas.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined: no publication was ever close"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// El juicio sobre el propio almacén, hecho por sesión, no se degrada al
/// veredicto materializado del almacén cuando su apertura se rompe: el
/// fallo es tipado y la fuente jamás llega a leerse.
#[tokio::test]
async fn a_broken_open_in_the_store_is_a_refusal_not_its_materialized_verdict() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas_file = FileBlobStore::new(tmp.path().join("cas")).expect("the CAS");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas_file
        .put(&content)
        .await
        .expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas_file.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let cas = BrokenOpenSource::over(
        FileBlobStore::new(tmp.path().join("cas")).expect("the CAS opens again"),
    );
    let counted = BrokenOpenSource::over(source);
    let repairer = Repairer::new(cas.clone(), counted.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::StoreFailed),
        "a broken open in the store refuses the judgment, it never takes its materialized verdict"
    );
    assert_eq!(
        counted.the_gets(),
        0,
        "the source is never asked: the repair stopped at the judgment"
    );
    let still =
        std::fs::read(cas_file.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
}

// ---------------------------------------------------------------------------
// El techo va antes que la verificación del destino y vive DURANTE la lectura.
// ---------------------------------------------------------------------------

/// El techo se aplica a los metadatos del destino ANTES de verificarlo: un
/// destino por encima del tope se niega sin que se le pida una sola
/// verificación o lectura entera, que este almacén prohíbe.
#[tokio::test]
async fn the_ceiling_of_the_destination_precedes_its_verification() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let destination = ForbiddenProbeDestination::saying(destination_file, 8 * (1 << 20));
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::TooLarge { max: 1 << 20 },
        "the ceiling is applied to the metadata, before any verification"
    );
    assert_eq!(report.pending, 1, "the digest stays pending");
}

/// Un destino que miente en su longitud (los metadatos dicen pequeño, el
/// objeto es enorme) se para DURANTE la lectura: los bytes que pasan el
/// techo acaban el veredicto, y nada se copia ni se verifica entero.
#[tokio::test]
async fn a_destination_that_lies_about_its_length_is_stopped_by_the_ceiling_of_the_read() {
    let huge = the_content(3 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&huge);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&huge)
        .await
        .expect("the destination holds the huge object");

    let destination = LyingLengthDestination::over(destination_file, 10);
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::TooLarge { max: 1 << 20 },
        "the ceiling stops the read while the bytes pass, never after"
    );
}

// ---------------------------------------------------------------------------
// La restauración de la reubicación: el fallback pertenece a la apertura,
// y solo a la apertura de un almacén que no declara sesiones.
// ---------------------------------------------------------------------------

/// El rollback restaura el origen desde el destino; si la apertura de la
/// restauración se rompe como se rompe una red, la restauración falla y
/// NUNCA se copia materializada: el origen queda intacto, la fase no avanza
/// y el destino no se lee entero.
#[tokio::test]
async fn a_restore_whose_open_breaks_never_falls_back_to_a_materialized_copy() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin_file = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&content)
        .await
        .expect("the destination holds the content");

    let destination = BreaksNthOpenDestination::over(destination_file, 3);
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        Arc::new(FileBlobStore::new(tmp.path().join("origin")).expect("the origin opens again")),
        destination.clone(),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90));

    // El interruptor deja las lecturas en el destino, con el origen intacto.
    // La apertura rota es la TERCERA: la primera la gasta el interruptor al
    // verificar el destino, la segunda el rollback al verificarlo de nuevo,
    // y la tercera --la de la restauración-- es la que se rompe.
    let place = relocator.reserve("acme").expect("a place");
    let switched = relocator
        .relocate(
            &place,
            RelocateOperation::Switch,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the switch runs");
    assert!(
        switched.entries[0].result.is_done(),
        "the switch succeeds: {switched:?}"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Switched),
        "the row is switched before the rollback"
    );

    let rolled = relocator
        .relocate(
            &place,
            RelocateOperation::Rollback,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the rollback runs");

    assert_eq!(
        rolled.entries[0].result,
        Relocated::OriginFailed,
        "a broken open in the restore is a typed failure, never a materialized copy"
    );
    assert_eq!(
        destination.the_gets(),
        0,
        "el destino jamás se materializa: el get completo no ocurre"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Switched),
        "the phase never advanced: the reads stay on the destination"
    );
    assert!(
        !origin_file.the_path_of(&digest).exists(),
        "the origin is untouched: no partial copy was published there"
    );
}

// ---------------------------------------------------------------------------
// Mitad de transferencia: la doctrina se conserva, sin re-ruta nunca.
// ---------------------------------------------------------------------------

/// Una fuente que muere a mitad de transferencia es el veredicto, jamás una
/// re-ruta a lectura materializada: el destino queda vacío, el staging sin
/// escrituras a medias y el origen intacto.
#[tokio::test]
async fn a_source_that_breaks_mid_transfer_is_never_rerouted() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let mid_break = MidBreakSource::over(source);
    let migrator = Migrator::new(mid_break.clone(), destination.clone(), 1 << 20, 4 << 20);
    let place = migrator.reserve("acme").expect("a place for the migration");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");

    assert_eq!(
        report.entries[0].moved,
        Moved::SourceFailed,
        "a mid-transfer break is the verdict, never a re-route"
    );
    assert_eq!(
        mid_break.the_gets(),
        0,
        "el fallo a mitad de sesión no se re-ruta: el get completo no ocurre"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing was published under the digest"
    );
    assert_eq!(
        the_count_of(&destination.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
    mid_break
        .verify(&digest)
        .await
        .expect("the origin is intact");
}

/// Una fuente que muere a mitad de la reparación deja el almacén exactamente
/// como estaba: el blob dañado sigue en su sitio, nada se cuantena, nada se
/// publica y el staging queda vacío.
#[tokio::test]
async fn a_source_that_breaks_mid_transfer_leaves_the_repair_exactly_as_it_was() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");

    let mid_break = MidBreakSource::over(source);
    let repairer = Repairer::new(cas.clone(), mid_break.clone(), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await;

    assert_eq!(
        outcome,
        Err(RepairError::SourceFailed),
        "a mid-transfer break is the verdict, never a re-route"
    );
    assert_eq!(
        mid_break.the_gets(),
        0,
        "el fallo a mitad de sesión no se re-ruta: el get completo no ocurre"
    );
    assert!(
        !cas.the_path_of(&digest).exists(),
        "nothing was published under the digest"
    );
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined"
    );
    assert_eq!(
        the_count_of(&cas.the_staging_dir()),
        0,
        "no partial write remains in the staging"
    );
}

/// El veredicto de la reparación conserva sus nombres: lo dañado se
/// cuantena y se publica verificado cuando la fuente es sana, para probar
/// que los casos de arriba fallan por lo que dicen y no por otra cosa.
#[tokio::test]
async fn a_healthy_repair_still_quarantines_and_publishes_verified_bytes() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    std::fs::write(cas.the_path_of(&digest), b"rot that is not the content")
        .expect("the blob is damaged");

    let repairer = Repairer::new(cas.clone(), Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30));
    let outcome = repairer.repair(&digest).await.expect("the repair succeeds");

    match outcome {
        RepairOutcome::Repaired {
            was, bytes_written, ..
        } => {
            assert_eq!(was, Was::Corrupt, "the blob was damaged");
            assert_eq!(bytes_written, content.len() as u64);
        }
        other => panic!("expected a repaired receipt, got {other:?}"),
    }
    cas.verify(&digest)
        .await
        .expect("the blob verifies after the repair");
}

// ---------------------------------------------------------------------------
// La clase de mantenimiento del presupuesto conjunto: los movimientos del
// mantenimiento gastan SUS turnos, y no desplazan el tráfico interactivo.
// ---------------------------------------------------------------------------

/// Un presupuesto conjunto pequeño y determinista: un solo turno de
/// mantenimiento, espera cero para que una saturación rechace al momento.
fn a_joint_budget() -> hodei_artifacts_api::upload_budget::UploadBudget {
    use hodei_artifacts_api::upload_budget::{BudgetProfile, DataPlaneLimits};
    hodei_artifacts_api::upload_budget::UploadBudget::the_joint_budget(
        hodei_artifacts_api::upload_budget::UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 4096,
            max_in_flight_bytes: 64 * 1024 * 4,
            max_concurrent_uploads: 2,
            acquire_timeout: Duration::ZERO,
            retry_after_secs: 1,
        },
        DataPlaneLimits {
            profile: BudgetProfile::Balanced,
            max_concurrent_validations: 1,
            max_multipart_sessions: 2,
            max_multipart_bytes: 1024 * 1024,
            max_maintenance_transfers: 1,
            max_maintenance_bytes: 256 * 1024,
            max_concurrent_per_account: 0,
            max_spool_bytes: 0,
            replicas: 1,
            per_replica_bytes: 64 * 1024 * 4,
        },
    )
}

#[tokio::test]
async fn the_scrub_draws_the_maintenance_class_and_defers_before_read_when_saturated() {
    let tmp = TempDir::new().expect("the temp dir");
    let inner = FileBlobStore::new(tmp.path().join("cas")).expect("the CAS");
    inner
        .put(&the_content(4096))
        .await
        .expect("the blob is stored");
    let store = BrokenOpenSource::over(inner);
    let ledger = MemoryLedger::without_holds();
    let budget = a_joint_budget();
    let scrubber = Scrubber::new(ledger, store.clone(), Duration::from_secs(60))
        .expect("the scrubber")
        .with_maintenance_budget(budget.clone());
    let _held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the maintenance class admits its holder");

    let result = scrubber.run().await;
    assert!(matches!(result, Err(RecoveryError::Deferred)));
    assert_eq!(store.the_opens(), 0);
    assert_eq!(store.the_gets(), 0);

    drop(_held);
    assert!(matches!(scrubber.run().await, Err(RecoveryError::Store(_))));
    assert_eq!(store.the_opens(), 1);
    assert_eq!(store.the_gets(), 0);
    budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the maintenance slot is released after the read fails");
}

/// La migración dibuja la clase de mantenimiento: con el único turno
/// ocupado, la transferencia no se admite y se pide de nuevo; con el turno
/// libre, migra y el turno vuelve al pulso.
#[tokio::test]
async fn the_migration_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    let destination =
        Arc::new(FileBlobStore::new(tmp.path().join("destination")).expect("the destination"));
    source
        .put(&content)
        .await
        .expect("the origin holds the content");

    let budget = a_joint_budget();
    let migrator = Migrator::new(Arc::new(source), destination.clone(), 1 << 20, 4 << 20)
        .with_maintenance_budget(budget.clone());
    let place = migrator.reserve("acme").expect("a place for the migration");

    // El turno de mantenimiento está ocupado: la migración se aplaza, y
    // nada se mueve.
    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::Deferred,
        "a saturated maintenance class defers the transfer, it never bypasses its turn"
    );
    assert!(
        !destination.the_path_of(&digest).exists(),
        "nothing moved while the class was saturated"
    );
    drop(held);

    // El turno libre: la migración pasa, y el turno vuelve al pulso.
    let pulse_before = budget.the_budget_pulse();
    assert_eq!(pulse_before.available_maintenance_transfers, Some(1));
    let report = migrator
        .migrate(&place, std::slice::from_ref(&digest))
        .await
        .expect("the migration runs");
    assert_eq!(
        report.entries[0].moved,
        Moved::Migrated {
            bytes: content.len() as u64
        },
        "a free maintenance class admits the transfer"
    );
    let pulse_after = budget.the_budget_pulse();
    assert_eq!(
        pulse_after.available_maintenance_transfers,
        Some(1),
        "the turn comes back when the transfer dies"
    );
    assert_eq!(
        pulse_after.available_pool_bytes, pulse_before.available_pool_bytes,
        "the streaming window of the transfer comes back with it"
    );
}

/// La reparación dibuja la clase de mantenimiento: con el único turno
/// ocupado responde `Deferred` y el almacén queda exactamente como estaba.
#[tokio::test]
async fn the_repair_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let cas = Arc::new(FileBlobStore::new(tmp.path().join("cas")).expect("the CAS"));
    let source = FileBlobStore::new(tmp.path().join("source")).expect("the source");
    source
        .put(&content)
        .await
        .expect("the source holds the content");
    cas.put(&content).await.expect("the CAS holds the content");
    let damaged = b"rot that is not the content".to_vec();
    std::fs::write(cas.the_path_of(&digest), &damaged).expect("the blob is damaged");

    let budget = a_joint_budget();
    let repairer = Repairer::new(cas.clone(), Arc::new(source), 1 << 20)
        .with_io_timeout(Duration::from_secs(30))
        .with_maintenance_budget(budget.clone());

    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let outcome = repairer.repair(&digest).await;
    assert_eq!(
        outcome,
        Err(RepairError::Deferred),
        "a saturated maintenance class defers the repair, it never bypasses its turn"
    );
    let still = std::fs::read(cas.the_path_of(&digest)).expect("the damaged blob is still there");
    assert_eq!(still, damaged, "the store is left exactly as it was");
    assert_eq!(
        the_count_of(&tmp.path().join("cas").join("quarantine")),
        0,
        "nothing was quarantined while the class was saturated"
    );
    drop(held);
    // El turno libre: la reparación pasa y publica verificado.
    let outcome = repairer.repair(&digest).await;
    assert!(
        matches!(outcome, Ok(RepairOutcome::Repaired { .. })),
        "a free maintenance class admits the repair: {outcome:?}"
    );
    cas.verify(&digest)
        .await
        .expect("the blob verifies after the repair");
}

/// La reubicación dibuja la clase de mantenimiento: con el único turno
/// ocupado el digest se aplaza, y la fila del journal no se toca.
#[tokio::test]
async fn the_relocation_draws_the_maintenance_class_and_defers_when_it_is_saturated() {
    let content = the_content(4096);
    let digest = ContentDigest::of_bytes(&content);
    let tmp = TempDir::new().expect("the temp dir");
    let origin = FileBlobStore::new(tmp.path().join("origin")).expect("the origin");
    let destination_file =
        FileBlobStore::new(tmp.path().join("destination")).expect("the destination");
    destination_file
        .put(&content)
        .await
        .expect("the destination holds the content");

    let budget = a_joint_budget();
    let journal = MemoryJournal::with_owners(&digest, &[("acme", "repo")]);
    let ledger = MemoryLedger::without_holds();
    let relocator = Relocator::new(
        Arc::new(origin),
        Arc::new(destination_file),
        journal.clone() as Arc<dyn LocationJournal>,
        ledger as Arc<dyn ContentLedger>,
        1 << 20,
    )
    .with_lease(Duration::from_secs(90))
    .with_maintenance_budget(budget.clone());

    let held = budget
        .acquire_maintenance(hodei_hub::blob::READ_CHUNK_BYTES)
        .await
        .expect("the class admits its own holder");
    let place = relocator.reserve("acme").expect("a place");
    let report = relocator
        .relocate(
            &place,
            RelocateOperation::Switch,
            std::slice::from_ref(&digest),
        )
        .await
        .expect("the relocation runs");
    assert_eq!(
        report.entries[0].result,
        Relocated::Deferred,
        "a saturated maintenance class defers the digest, it never bypasses its turn"
    );
    assert_eq!(
        journal.the_phase(&digest),
        Some(Phase::Origin),
        "no phase advanced while the class was saturated: the row waits where it was"
    );
    drop(held);
}
