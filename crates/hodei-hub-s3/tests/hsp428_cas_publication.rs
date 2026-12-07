//! The CAS publication against backends that lie in the three ways the
//! contract has to survive: a backend that accepts a precondition and
//! ignores it, a backend that keeps a digest stamp across a silent
//! content change, and a backend whose write acknowledgment dies on the
//! wire. All three run against the in-process loopback double, so every
//! case is deterministic and no container is needed.
//!
//! What the battery demands of a publication is that its verdict be
//! honest: what was overwritten is looked at before it is claimed, the
//! stamp never vouches for bytes that are within reach to read, a
//! settlement never derives a second copy of the content, and a lost
//! acknowledgment is settled by looking at the destination instead of
//! being reported as a failure of the content.

mod common;

use std::sync::Arc;

use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Region;
use hodei_evidence::ContentDigest;
use hodei_hub::blob::{BlobStore, CommitExpectation};
use hodei_hub_s3::{S3BackendProfile, S3BlobConfig, S3BlobStore};

use common::conditional_double::{ConditionalDouble, Conditions};

/// The bucket every store of the battery names; the double serves any.
const THE_BUCKET: &str = "publication-bucket";

/// Distinguishable content, different per case through the seed.
fn the_content(seed: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|offset| {
            seed.wrapping_add(offset as u8)
                .wrapping_mul(31)
                .wrapping_add(7)
        })
        .collect()
}

/// The CAS key the store computes for a digest, so the cases can plant
/// occupants and read the double's state under the same name.
fn the_key_of(digest: &ContentDigest) -> String {
    let hex = &digest.value;
    format!("blobs/{}/{}/{}", &hex[..2], &hex[2..4], hex)
}

/// A store over the double with the given profile: the profile decides
/// what the store sends and what it believes, never the vendor name.
async fn the_store(double: &Arc<ConditionalDouble>, profile: S3BackendProfile) -> S3BlobStore {
    let client = double.client().await;
    S3BlobStore::new(client, S3BlobConfig::new(THE_BUCKET).with_profile(profile))
        .expect("el almacen abre sobre el doble")
}

/// A raw client over the double, for the hands that plant occupants
/// from outside the store: another service sharing the bucket.
async fn the_raw_client(double: &Arc<ConditionalDouble>) -> Client {
    double.client().await
}

/// Plants an occupant at the CAS key of `digest`: bytes of another
/// content, stamped with the other content's digest, exactly as a
/// foreign writer would leave them.
async fn plant_a_foreign_occupant(double: &Arc<ConditionalDouble>, digest: &ContentDigest) {
    let other = the_content(digest.value.as_bytes()[0].wrapping_add(211), 4096);
    let stamp = ContentDigest::of_bytes(&other);
    let client = the_raw_client(double).await;
    client
        .put_object()
        .bucket(THE_BUCKET)
        .key(the_key_of(digest))
        .metadata("hodei-sha256", stamp.value.clone())
        .body(aws_sdk_s3::primitives::ByteStream::from(other))
        .send()
        .await
        .expect("el ocupacion ajena se planta");
}

/// The destination a write just landed on, with no condition to prove
/// it was free, is looked at before the publication claims anything:
/// the bytes at the key answer, whatever the metadata says. A backend
/// that ignores the conditions it accepts makes every write of a
/// conservative store land exactly like this -- over whatever occupant
/// was holding the key, with nothing asked and nothing proven.
#[tokio::test]
async fn an_unproven_write_verifies_the_destination_it_lands_on() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Unknown).await;
    let content = the_content(11, 4096);
    let digest = ContentDigest::of_bytes(&content);

    plant_a_foreign_occupant(&double, &digest).await;
    assert!(
        double.gets_served() == 0,
        "el escenario empieza sin lecturas servidas"
    );

    let published = store.put(&content).await.expect("la publicacion entra");
    assert_eq!(published, digest, "la identidad es la del contenido");

    // The verdict names what happened at the destination only when the
    // destination was looked at: the occupant it overwrote was never
    // asked what it held.
    assert!(
        double.gets_served() >= 1,
        "la escritura sin condicion verificada mira los bytes que dejó: \
         {} lecturas servidas",
        double.gets_served()
    );
    // The typed result of the publication is the written-and-verified
    // one: the write went in without a proven-free destination, and the
    // bytes answered before the verdict stood.
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.written_verified, 1,
        "la publicacion sin condicion se llama escrita y verificada: {settlements:?}"
    );
    assert_eq!(
        settlements.written_under_condition, 0,
        "sin condicion acreditada no hay veredicto de destino probado libre: {settlements:?}"
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("el contenido quedo en su clave");
    assert_eq!(served, content, "los bytes en la clave son los publicados");
}

/// A publication that lands unconditionally on a backend that accredits
/// no condition and no stamp is ONE write: the settlement that follows
/// it checks the bytes at the destination, and never derives a second
/// copy of the content the publication itself just wrote. The route
/// through the staging key must behave exactly like the small one.
#[tokio::test]
async fn a_staging_publication_derives_no_second_copy_of_its_content() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Unknown).await;
    let content = the_content(17, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    let mut session = store.begin().await.expect("la sesion abre");
    session.append(&content).await.expect("los bytes entran");
    let committed = session
        .commit(CommitExpectation::of(&content))
        .await
        .expect("la publicacion staging entra");
    assert_eq!(committed, digest, "la identidad es la del contenido");

    // One publication, one copy: the settlement reads the destination
    // instead of writing it again.
    assert_eq!(
        double.copy_writes(),
        1,
        "la publicacion es una sola copia y el settle no deriva otra: {} copias",
        double.copy_writes()
    );
    // The verification of the unconditioned write is a read, not a
    // second write, and the typed verdict is the written-and-verified
    // one.
    assert!(
        double.gets_served() >= 1,
        "la escritura sin condicion verificada mira los bytes que dejo"
    );
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.written_verified, 1,
        "la publicacion staging sin condicion se llama escrita y verificada: {settlements:?}"
    );
    assert_eq!(
        settlements.settled_repaired, 0,
        "el settle de lo propio no repara lo que no probo roto: {settlements:?}"
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("el contenido quedo en su clave");
    assert_eq!(served, content, "los bytes en la clave son los publicados");
}

/// Two publications of the same content on a backend that accredits no
/// evidence cost one copy each: the second lands over an occupant that
/// is exactly the same bytes, and its settlement checks them by
/// streaming -- it does not repair what it has not proven broken.
#[tokio::test]
async fn two_staging_publications_of_one_content_cost_one_copy_each() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Unknown).await;
    let content = the_content(23, 2 * 1024 * 1024);
    let digest = ContentDigest::of_bytes(&content);

    for round in 1..=2 {
        let mut session = store.begin().await.expect("la sesion abre");
        session.append(&content).await.expect("los bytes entran");
        session
            .commit(CommitExpectation::of(&content))
            .await
            .unwrap_or_else(|error| panic!("la publicacion {round} entra: {error:?}"));
    }
    assert_eq!(
        double.copy_writes(),
        2,
        "una copia por publicacion y ninguna de mas: {} copias",
        double.copy_writes()
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("el contenido quedo en su clave");
    assert_eq!(served, content, "los bytes en la clave son los publicados");
}

/// A digest stamp that survives a silent content change does not vouch
/// for the bytes: the publication that arrives with the content in hand
/// settles a refused write by comparing the bytes, repairs the corrupt
/// occupant through the normal path, and never presents the corruption
/// as a deduplication.
#[tokio::test]
async fn a_stamp_that_survives_corruption_does_not_vouch_for_the_bytes() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(29, 8192);
    let digest = ContentDigest::of_bytes(&content);

    store.put(&content).await.expect("la primera publicacion");
    let corrupted = double.corrupt_the_body(THE_BUCKET, &the_key_of(&digest));
    assert!(corrupted, "el cuerpo a corromper estaba en su clave");

    // The refused write settles against an occupant whose stamp names
    // exactly this content and whose bytes are not that content.
    store
        .put(&content)
        .await
        .expect("la publicacion reparada entra");

    // The repair wrote the good content through the normal path: two
    // writes for two publications, and the corruption named by nobody.
    assert_eq!(
        double.put_writes(),
        2,
        "el settle reparo al ocupante corrupto en vez de creerle al stamp: {} escrituras",
        double.put_writes()
    );
    // The typed result says exactly that: the first publication went in
    // under the proven-free destination; the second was refused by the
    // evaluated precondition and settled as a repair.
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.written_under_condition, 1,
        "la primera publicacion entro con el destino probado libre: {settlements:?}"
    );
    assert_eq!(
        settlements.refused_precondition, 1,
        "el rechazo es el 412 que el servidor evaluo: {settlements:?}"
    );
    assert_eq!(
        settlements.settled_repaired, 1,
        "el ocupante corrupto se reparo, jamas se presento como dedupe: {settlements:?}"
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("el contenido quedo en su clave");
    assert_eq!(served, content, "el ocupante quedo reparado");
    let read_back = store.get(&digest).await.expect("el contenido se lee");
    assert_eq!(read_back, content, "lo que sale es lo que entro");
}

/// A write whose acknowledgment dies on the wire is not a failed
/// publication: the write landed, and the settlement that follows finds
/// it at the destination and names it -- the content is there, proven
/// by its bytes, and the caller is not sent to redo what is done.
#[tokio::test]
async fn a_lost_acknowledgment_is_settled_by_looking_at_the_destination() {
    let double = ConditionalDouble::with_conditions(Conditions::Honored);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(37, 4096);
    let digest = ContentDigest::of_bytes(&content);

    double.lose_the_next_acks(8);
    let published = store
        .put(&content)
        .await
        .expect("el acuse perdido se settle mirando al destino");
    assert_eq!(published, digest, "la identidad es la del contenido");

    assert!(
        double.lost_acks() >= 1,
        "el escenario perdio su acuse: {} acuses perdidos",
        double.lost_acks()
    );
    assert!(
        double.gets_served() >= 1,
        "el settle del acuse perdido miro al destino: {} lecturas",
        double.gets_served()
    );
    // The typed result names the lost acknowledgment as what it was --
    // not a failure of the content -- and the settle it fed: the
    // occupant proved to be the content, deduplicated.
    let settlements = store.the_settlement_snapshot();
    assert!(
        settlements.refused_lost_acks >= 1,
        "el acuse perdido se llama por su nombre: {settlements:?}"
    );
    assert_eq!(
        settlements.settled_deduplicated, 1,
        "lo que aterrizo se deduplica con prueba, no se reescribe: {settlements:?}"
    );
    let served = double
        .current_bytes(THE_BUCKET, &the_key_of(&digest))
        .expect("la escritura perdida habia aterrizado");
    assert_eq!(served, content, "lo que aterrizo es el contenido");
}

/// A write that truly never landed -- the endpoint is gone -- stays a
/// retryable failure: there is nothing at the destination to settle,
/// and the verdict says the store could not be reached, not that the
/// content failed.
#[tokio::test]
async fn a_write_that_never_landed_stays_a_retryable_failure() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("el puerto de loopback se toma solo para tomar su direccion");
    let address = listener.local_addr().expect("la direccion");
    drop(listener);
    let credentials = Credentials::from_keys("gone", "gone", None);
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(credentials)
        .load()
        .await;
    let client = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::from(&sdk)
            .endpoint_url(format!("http://{address}"))
            .force_path_style(true)
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build(),
    );
    let store = S3BlobStore::new(
        client,
        S3BlobConfig::new(THE_BUCKET).with_profile(S3BackendProfile::Localstack),
    )
    .expect("el almacen abre sin red");

    let content = the_content(41, 512);
    let error = store
        .put(&content)
        .await
        .expect_err("sin destino no hay publicacion");
    assert!(
        matches!(error, hodei_hub::blob::BlobError::Unavailable(_)),
        "el fallo de red es la tienda no disponible, no un veredicto de contenido: {error:?}"
    );
    // And the typed result of THAT write is the unsettled one: the
    // store refused to guess what happened, and nothing was retried
    // blind on its behalf.
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.settled_unsettled, 1,
        "sin destino que mirar el veredicto es el no settled: {settlements:?}"
    );
}

/// The refusal family the reference documents for concurrent
/// conditional writers settles like the classic one: the occupant is
/// the content, the publication deduplicates, and the bytes at the key
/// are the published ones.
#[tokio::test]
async fn a_conflict_refusal_settles_like_a_precondition_refusal() {
    let double = ConditionalDouble::with_conditions(Conditions::Conflict409);
    let store = the_store(&double, S3BackendProfile::Localstack).await;
    let content = the_content(43, 2048);
    let digest = ContentDigest::of_bytes(&content);

    let first = store.put(&content).await.expect("la primera publicacion");
    let second = store.put(&content).await.expect("la segunda no es error");
    assert_eq!(first, second, "la identidad es el contenido");
    let read_back = store.get(&digest).await.expect("el contenido se lee");
    assert_eq!(read_back, content, "lo que sale es lo que entro");
    // The typed result names WHICH refusal the write met: the conflict
    // the reference documents, settled as the dedupe it is.
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.refused_conflict, 1,
        "el rechazo es el 409 de los escritores concurrentes: {settlements:?}"
    );
    assert_eq!(
        settlements.settled_deduplicated, 1,
        "y el ocupante se demuestra contenido: dedupe, no reescritura: {settlements:?}"
    );
}

/// An accreditation is its anchor's: a deployment that declares a
/// version the declaration does not cover runs the conservative path --
/// the store sends NO condition it cannot prove, so a backend that
/// would accept and ignore it receives nothing to ignore, and every
/// write it lands is settled by the bytes at the destination.
#[tokio::test]
async fn a_version_the_anchor_does_not_cover_sends_no_condition_and_verifies() {
    let double = ConditionalDouble::with_conditions(Conditions::Ignored);
    let client = double.client().await;
    let store = S3BlobStore::new(
        client,
        S3BlobConfig::new(THE_BUCKET)
            .with_profile(S3BackendProfile::Localstack)
            .with_backend_version(Some("4.13".to_owned())),
    )
    .expect("el almacen abre fuera del ancla");
    let content = the_content(47, 4096);
    let digest = ContentDigest::of_bytes(&content);

    let published = store.put(&content).await.expect("la publicacion entra");
    assert_eq!(published, digest, "la identidad es la del contenido");

    // Nothing unaccredited was sent: the withdrawn accreditation sends
    // no condition header at all.
    assert_eq!(
        double.conditional_requests_seen(),
        0,
        "la acreditacion retirada no envia la condicion que no puede probar"
    );
    // And the write it landed without proof is settled by the bytes.
    assert!(
        double.gets_served() >= 1,
        "la escritura sin condicion verificada mira los bytes que dejo"
    );
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.written_verified, 1,
        "el veredicto es el de escrita y verificada: {settlements:?}"
    );
    assert_eq!(
        settlements.written_under_condition, 0,
        "fuera del ancla no hay destino probado libre: {settlements:?}"
    );
}

/// The same deployment, back inside the anchor's coverage, may send the
/// condition its declaration accredits again: the version gate admits
/// exactly the anchor's own version and its patches.
#[tokio::test]
async fn a_version_the_anchor_covers_sends_the_accredited_condition() {
    let double = ConditionalDouble::with_conditions(Conditions::Ignored);
    let client = double.client().await;
    let store = S3BlobStore::new(
        client,
        S3BlobConfig::new(THE_BUCKET)
            .with_profile(S3BackendProfile::Localstack)
            .with_backend_version(Some("4.14.1".to_owned())),
    )
    .expect("el almacen abre bajo el ancla");
    let content = the_content(53, 4096);
    store.put(&content).await.expect("la publicacion entra");
    assert_eq!(
        double.conditional_requests_seen(),
        1,
        "bajo el ancla la condicion acreditada viaja"
    );
    let settlements = store.the_settlement_snapshot();
    assert_eq!(
        settlements.written_under_condition, 1,
        "el veredicto es el de destino probado libre por la condicion: {settlements:?}"
    );
    assert_eq!(
        double.gets_served(),
        0,
        "el destino probado libre no se relee detras de la condicion"
    );
}
