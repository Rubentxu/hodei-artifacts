//! The conformity of the raw content surface, **black box**.
//!
//! There are no mocks here: there is a real process, which is the service's
//! binary, started on a real port, and there are system tools
//! talking to it: `curl` and `sha256sum`.
//!
//! What is looked at is not a Rust function, but what a client
//! sees:
//!
//! - That what is published comes back **intact**: the hash of the file that
//!   comes out of `curl` is the hash of the file that went in, and it is stated by a
//!   program that has nothing to do with this service.
//! - That a process that **dies in the middle of an upload** does not leave a
//!   half-published path, and that on restarting the service picks up
//!   what was left and respects what is alive.
//! - That two simultaneous uploads **do not get mixed**: what is downloaded
//!   has the hash of what was uploaded, always.
//! - That two accounts with real tokens **do not see** each other, and that the
//!   account that does not have the repository cannot know whether it exists.
//!
//! And the result is written to a report, which is what remains six
//! months from now.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use hodei_trust_policy::{Requirement, TrustPolicy};
use support::{
    Case, Deployment, FIRST_ACCOUNT, FIRST_ONLY_REPOSITORY, FIRST_REPOSITORY, SECOND_ACCOUNT,
    SECOND_REPOSITORY,
};

/// The content of the first person: bytes that are not text, so that
/// the comparison is of bytes and not of lines.
fn the_content() -> Vec<u8> {
    (0u16..4096).map(|value| (value % 251) as u8).collect()
}

/// A different content for each writer, so that a mix
/// is noticed: each one has its own hash.
fn the_content_of(seed: u8) -> Vec<u8> {
    (0u16..8192)
        .map(|value| ((value as u8).wrapping_add(seed)) % 251)
        .collect()
}

/// A large content, so that the uploads really overlap.
///
/// A four-kilobyte body is uploaded before the next
/// `curl` connects, and then what is measured is not concurrency but
/// the idempotence of republishing.
fn a_big_content(seed: u8) -> Vec<u8> {
    the_content_of(seed).repeat(512)
}

/// The catalog seeder.
///
/// The embedded engine holds the lock on the database directory
/// while a connection is open, and the service is another process: the
/// seeding has to be in a process that ends. This test is the
/// one that runs in that process, and the rest of the time it does
/// nothing.
#[test]
fn the_catalog_can_be_seeded() {
    support::seed_if_asked();
}

/// A clean deployment with the catalog seeded.
fn a_deployment() -> Deployment {
    let deployment = Deployment::new();
    deployment.seed();
    deployment
}

/// The content's path inside the repository.
fn the_path(repository: &str, path: &str) -> String {
    format!("/repository/{repository}/{path}")
}

/// The report case, before running it.
///
/// It is recorded twice: at the start, with what is expected, and at the end,
/// with what was measured. If the test dies in between, the
/// report keeps the first record, which says `FAILURE`. A
/// report that only knows how to say `PASS` is not a report.
fn the_case(id: &str, given: &str, when: &str, command: &str) -> Case {
    Case {
        id: id.to_string(),
        given: given.to_string(),
        when: when.to_string(),
        command: command.to_string(),
        outcome: "en curso".to_string(),
        passed: false,
    }
}

/// A case's commands, as they were executed.
///
/// The report column carries the **real** command: what was executed,
/// with its flags. A summarized command is a paraphrase, and a
/// paraphrase is an opinion.
///
/// The credential is **redacted**: the report says `<alice>` where the
/// `curl` carried the token. A report is archived and shared, and a
/// token in a file is a credential in a file. What is
/// written is who acted, not what they authenticated with.
fn the_commands(curls: &[&support::Curl]) -> String {
    curls
        .iter()
        .map(|curl| curl.shown())
        .collect::<Vec<_>>()
        .join(" ; ")
}

// ---------------------------------------------------------------------------
// RAW-01 and RAW-02 — publish, download, describe and request a range.
// ---------------------------------------------------------------------------

/// Publishing and downloading give the same content, and HEAD describes it without
/// fetching it.
///
/// The hash is stated by `sha256sum`, not by the code under test.
#[test]
fn the_content_that_is_published_comes_back_intact() {
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");
    let source = deployment.directory.path().join("source.bin");
    std::fs::write(&source, the_content()).expect("the source is written");
    let expected = support::sha256_of(&source);
    let path = the_path(FIRST_REPOSITORY, "dir/file.bin");

    // The `curl`s are built first: the report and the execution come
    // from the same construction, so the report cannot lie.
    let download_path = deployment.directory.path().join("downloaded.bin");
    let range_path = deployment.directory.path().join("ranged.bin");
    let upload = support::Curl::upload(port, &path, &token, &source, None);
    let download = support::Curl::download(port, &path, &token, Some(&download_path));
    let describe = support::Curl::describe(port, &path, &token);
    let range =
        support::Curl::with_header(port, &path, &token, ("range", "bytes=0-9"), &range_path);

    let mut case = the_case(
        "RAW-01, RAW-02",
        "un repositorio hosted limpio y un token válido",
        "se publica, se descarga, se describe y se pide un tramo con curl",
        &format!(
            "{} ; {}",
            the_commands(&[&upload, &download, &describe, &range]),
            support::sha256_command(&download_path)
        ),
    );
    support::record(case.clone());

    // The report's command has to be the one that is executed, with its
    // flags: a `HEAD` that is not in the command cannot be repeated.
    assert!(
        case.command.contains("--head"),
        "the command of the report does not have the HEAD: {}",
        case.command
    );
    assert!(
        case.command.contains("range: bytes=0-9"),
        "the command of the report does not have the range: {}",
        case.command
    );
    assert!(
        !case.command.contains(token.as_str()),
        "the real token must never reach the report: {}",
        case.command
    );

    let published = upload.run();
    assert_eq!(
        published.status,
        201,
        "the publication failed:\n{}",
        deployment.the_log()
    );

    let answer = download.run();
    assert_eq!(answer.status, 200);
    let measured = support::sha256_of(&download_path);
    assert_eq!(
        measured, expected,
        "the bytes that came back are not the bytes that went in"
    );

    // And the header says what the content measures, with the digest inside.
    let etag = answer.header("etag");
    assert_eq!(
        etag,
        Some(format!("\"sha256:{expected}\"")),
        "the ETag has to be the digest of the content"
    );

    // HEAD describes without fetching: same status, same size, and **zero**
    // body bytes. The zero is counted by `curl` itself.
    let described = describe.run();
    assert_eq!(described.status, 200);
    assert_eq!(
        described.header("content-length"),
        Some((the_content().len()).to_string()),
        "the HEAD has to say the size of the content"
    );
    assert_eq!(
        described.size, 0,
        "the HEAD has to come without a body, and the curl counted {} bytes",
        described.size
    );

    // And the range is a 206 with its Content-Range, and with **its bytes**: a
    // 206 with the right Content-Range and another asset's content
    // would be a range that lies.
    let ranged = range.run();
    assert_eq!(ranged.status, 206);
    assert_eq!(
        ranged.header("content-range"),
        Some(format!("bytes 0-9/{}", the_content().len()))
    );
    let ranged_bytes = std::fs::read(&range_path).expect("the range is written");
    assert_eq!(
        ranged_bytes,
        &the_content()[0..10],
        "the bytes of the range are not the bytes of the content"
    );
    assert_eq!(ranged.size, 10, "the range is ten bytes long");

    case.outcome = format!(
        "sha256sum idéntico ({measured}), ETag {}, HEAD {} con {} bytes de cuerpo, Range {} con {} y sus 10 bytes",
        etag.clone().unwrap_or_default(),
        described.status,
        described.size,
        ranged.status,
        ranged.header("content-range").unwrap_or_default()
    );
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// RAW-06 — the process dies in the middle of an upload.
// ---------------------------------------------------------------------------

/// A process that dies in the middle of an upload does not leave a
/// half-published path, and on restarting the service it picks up what was left.
///
/// The `curl` is rate-limited so that the upload lasts long enough
/// to be able to kill the service with the body half sent, and the harness waits
/// for the staging to **have bytes** before killing: an empty staging
/// means the upload had not started arriving, and killing then is not
/// killing an upload halfway.
#[test]
fn an_upload_that_is_interrupted_leaves_nothing_published() {
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    let cut_path = the_path(FIRST_REPOSITORY, "cut/file.bin");
    let keep_path = the_path(FIRST_REPOSITORY, "keep/file.bin");
    let published_path = deployment.directory.path().join("published.bin");
    let big_path = deployment.directory.path().join("big.bin");
    let after_path = deployment.directory.path().join("after.bin");

    // The cut shows in the command: the limited `curl` that stays
    // in progress, the `kill` and the real startup.
    let cut_upload = support::Curl::upload(port, &cut_path, &token, &big_path, Some("256K"));
    let keep_upload = support::Curl::upload(port, &keep_path, &token, &published_path, None);

    let mut case = the_case(
        "RAW-06",
        "un contenido publicado y una subida en curso",
        "el proceso se muere a mitad de la subida y se vuelve a arrancar",
        &format!(
            "{} ; {} ; kill -9 <servicio> ; <servicio> (arranque normal, con la caducidad por defecto)",
            keep_upload.shown(),
            cut_upload.shown()
        ),
    );
    support::record(case.clone());

    // A content that was published, so as to be able to check that it remains
    // intact after the cut.
    std::fs::write(&published_path, the_content()).expect("the source is written");
    let expected = support::sha256_of(&published_path);
    let answer = keep_upload.run();
    assert_eq!(answer.status, 201);

    // And now an upload that never gets to finish.
    std::fs::write(&big_path, the_content_of(7).repeat(128)).expect("the source is written");
    let mut upload = cut_upload.run_in_background();

    // Wait until the upload is **in progress**: the staging exists and
    // has bytes, meaning the service is writing the body.
    let deadline = Instant::now() + Duration::from_secs(30);
    while deployment.staging_bytes() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        deployment.staging_bytes() > 0,
        "the upload never reached the store:\n{}",
        deployment.the_log()
    );

    // And now the service is killed, with no chance to clean anything up.
    support::kill(&mut service);
    let _ = upload.wait();

    // The dead process's staging is still on disk: nobody cleaned it up.
    assert!(
        !deployment.staging_entries().is_empty(),
        "the staging of the interrupted upload was expected to be there"
    );

    // That staging is an abandoned file: it has been there for two hours, which is
    // more than the default expiry (one hour). And next to it a **live**
    // staging is left, like that of another process's upload, which is what
    // startup must not touch.
    //
    // The live one is also two hours old: if only its date protected it,
    // startup would take it away. What protects it is the **lock**,
    // which is what says that someone is writing it.
    let live = deployment.a_live_staging();
    deployment.age_the_staging(Duration::from_secs(2 * 3600));

    // On restart, the service cleans up what it finds expired and
    // respects what is alive. And it is restarted with the real
    // configuration: the default expiry, without touching anything.
    let mut service = deployment.start(&[]);
    let port = service.port;

    // The restart opens another port, so the later `curl`s are
    // built here: the report's command is the one that was executed, with
    // the port that was executed.
    let missing_command = support::Curl::download(port, &cut_path, &token, None);
    let again_command = support::Curl::upload(port, &cut_path, &token, &published_path, None);
    let after_command = support::Curl::download(port, &keep_path, &token, Some(&after_path));

    assert!(
        deployment.staging_entries().contains(&live),
        "the staging of a live upload was removed at the boot"
    );
    assert!(
        live.exists(),
        "the staging of a live upload was removed at the boot"
    );
    assert_eq!(
        deployment.staging_entries().len(),
        1,
        "the expired staging was not cleaned up: {:?}",
        deployment.staging_entries()
    );

    // The cut upload's path does not exist: it was not published halfway.
    let missing = missing_command.run();
    assert_eq!(
        missing.status, 404,
        "an interrupted upload must not publish a path"
    );

    // And publishing it again **works**: a `404` and a `409` together
    // would be a dangling asset, a path nobody can use. With the
    // `409` alone, all that is checked is that the address is free.
    let again = again_command.run();
    assert_eq!(
        again.status,
        201,
        "the interrupted path is not free:\n{}",
        deployment.the_log()
    );

    // And the content that was published is still the same.
    let answer = after_command.run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        support::sha256_of(&after_path),
        expected,
        "the content that was published did not survive the interruption"
    );

    // Startup says how many stagings it took away and how many it left, and the
    // report says so: it is the service's tally, not the harness's.
    let (removed, alive) = support::the_boot_cleanup(&deployment.the_log());
    assert_eq!(
        removed,
        Some(1),
        "the boot did not say that it removed the expired staging:\n{}",
        deployment.the_log()
    );
    assert_eq!(
        alive,
        Some(1),
        "the boot did not say that it left the live staging alone:\n{}",
        deployment.the_log()
    );

    case.command = format!(
        "{} ; {} ; kill -9 <servicio> ; <servicio> (arranque normal, con la caducidad por defecto) ; {} ; {} ; {}",
        keep_upload.shown(),
        cut_upload.shown(),
        missing_command.shown(),
        again_command.shown(),
        after_command.shown()
    );
    case.outcome = format!(
        "la ruta cortada no existe ({}), republicar en ella da {} (no 409), el staging caducado se limpió al arrancar y el vivo sigue —caducado y bloqueado, que es lo que lo salva—, y el contenido publicado sigue con el mismo sha256 ({expected})",
        missing.status, again.status
    );
    // The tallies are written as the service's log states them, with
    // the names of its fields: that way the report and the log can be
    // compared without translating.
    case.outcome.push_str(&format!(
        " (removed: {removed}, alive: {alive})",
        removed = removed.unwrap_or(0),
        alive = alive.unwrap_or(0)
    ));
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// CAS-02 and CAT-02 — simultaneous uploads.
// ---------------------------------------------------------------------------

/// Several uploads at once do not get mixed.
///
/// Three situations, because each fails in a different way:
///
/// - The same content to the same path: the effect is **one**, and what
///   is downloaded is that content.
/// - Different contents to different paths: each path has its own.
/// - Different contents to the same path: the address publishes once,
///   so one wins and the others receive a `409`.
///
/// What cannot happen is that what is downloaded is a mix: the
/// hash of what is downloaded has to be the hash of what was uploaded.
#[test]
fn simultaneous_uploads_do_not_mix_the_content() {
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");
    let directory = deployment.directory.path().to_path_buf();

    let same_path = the_path(FIRST_REPOSITORY, "same/file.bin");
    let same_download_path = directory.join("same-downloaded.bin");

    // This case's `curl`s are built before being executed, and the
    // report carries them as they are: the five competing for the same
    // path are the same command with the same limit flag.
    let same_upload = support::Curl::upload(
        port,
        &same_path,
        &token,
        &directory.join("same.bin"),
        Some("1M"),
    );
    let same_download =
        support::Curl::download(port, &same_path, &token, Some(&same_download_path));

    // The three groups of uploads and the three downloads: each group is a
    // command, and the number of times it is repeated is stated by the prose.
    let distinct_upload = support::Curl::upload(
        port,
        &the_path(FIRST_REPOSITORY, "distinct/0.bin"),
        &token,
        &directory.join("distinct-0.bin"),
        Some("1M"),
    );
    let distinct_download = support::Curl::download(
        port,
        &the_path(FIRST_REPOSITORY, "distinct/0.bin"),
        &token,
        Some(&directory.join("distinct-0-downloaded.bin")),
    );
    let contested_upload = support::Curl::upload(
        port,
        &the_path(FIRST_REPOSITORY, "contested/file.bin"),
        &token,
        &directory.join("contested-0.bin"),
        Some("1M"),
    );
    let contested_download = support::Curl::download(
        port,
        &the_path(FIRST_REPOSITORY, "contested/file.bin"),
        &token,
        Some(&directory.join("contested-downloaded.bin")),
    );

    let mut case = the_case(
        "CAS-02, CAT-02",
        "cinco peticiones con el mismo contenido, cuatro con contenidos distintos y cuatro disputando la misma ruta",
        "se publican todos a la vez y se descarga lo que hay",
        &format!(
            "{} (cinco en paralelo) ; {} (cuatro en paralelo) ; {} (cuatro en paralelo) ; {} ; {} ; {} ; {}",
            same_upload.shown(),
            distinct_upload.shown(),
            contested_upload.shown(),
            same_download.shown(),
            distinct_download.shown(),
            contested_download.shown(),
            support::sha256_command(&same_download_path)
        ),
    );
    support::record(case.clone());

    // --- The same content, to the same path, by five requests.
    let same = directory.join("same.bin");
    std::fs::write(&same, a_big_content(1)).expect("the source is written");
    let same_digest = support::sha256_of(&same);
    let mut uploads = Vec::new();
    for _ in 0..5 {
        uploads.push(same_upload.run_in_background());
    }

    // And the uploads **overlap**: there is more than one staging in progress, which
    // is what says the requests were in flight at the same time and that
    // each had its own staging. Without this check, what is
    // measured is a republish in a row.
    let deadline = Instant::now() + Duration::from_secs(30);
    while deployment.staging_entries().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        deployment.staging_entries().len() >= 2,
        "the uploads did not overlap: {:?}",
        deployment.staging_entries()
    );

    let mut same_statuses = Vec::new();
    for upload in uploads {
        same_statuses.push(support::wait_for_the_answer(upload).status);
    }
    assert!(
        same_statuses
            .iter()
            .all(|status| *status == 200 || *status == 201),
        "the same content published at once has to be idempotent: {same_statuses:?}\n{}",
        deployment.the_log()
    );

    let answer = same_download.run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        support::sha256_of(&same_download_path),
        same_digest,
        "the content of a simultaneous publication is not the content that was published"
    );

    // --- Different contents, to different paths.
    let mut uploads = Vec::new();
    let mut digests = Vec::new();
    for writer in 0..4u8 {
        let file = directory.join(format!("distinct-{writer}.bin"));
        std::fs::write(&file, a_big_content(writer)).expect("the source is written");
        digests.push((writer, support::sha256_of(&file)));
        uploads.push(
            support::Curl::upload(
                port,
                &the_path(FIRST_REPOSITORY, &format!("distinct/{writer}.bin")),
                &token,
                &file,
                Some("1M"),
            )
            .run_in_background(),
        );
    }
    let mut distinct_statuses = Vec::new();
    for upload in uploads {
        distinct_statuses.push(support::wait_for_the_answer(upload).status);
    }
    assert!(
        distinct_statuses
            .iter()
            .all(|status| *status == 200 || *status == 201),
        "distinct contents at distinct paths have to be published: {distinct_statuses:?}\n{}",
        deployment.the_log()
    );

    for (writer, digest) in &digests {
        let file = directory.join(format!("distinct-{writer}-downloaded.bin"));
        let answer = support::curl_download(
            port,
            &the_path(FIRST_REPOSITORY, &format!("distinct/{writer}.bin")),
            &token,
            Some(&file),
        );
        assert_eq!(answer.status, 200);
        assert_eq!(
            support::sha256_of(&file),
            *digest,
            "the content of the path {writer} is not the content that was published there"
        );
    }

    // --- Different contents, to the same path.
    let mut uploads = Vec::new();
    let mut contenders = Vec::new();
    for writer in 0..4u8 {
        let file = directory.join(format!("contested-{writer}.bin"));
        std::fs::write(&file, a_big_content(100 + writer)).expect("the source is written");
        contenders.push(support::sha256_of(&file));
        uploads.push(
            support::Curl::upload(
                port,
                &the_path(FIRST_REPOSITORY, "contested/file.bin"),
                &token,
                &file,
                Some("1M"),
            )
            .run_in_background(),
        );
    }
    let mut contested_statuses = Vec::new();
    for upload in uploads {
        contested_statuses.push(support::wait_for_the_answer(upload).status);
    }
    let created = contested_statuses
        .iter()
        .filter(|status| **status == 201)
        .count();
    let refused = contested_statuses
        .iter()
        .filter(|status| **status == 409)
        .count();
    assert_eq!(
        created,
        1,
        "a path that publishes once has to have exactly one winner: {contested_statuses:?}\n{}",
        deployment.the_log()
    );
    assert_eq!(
        refused, 3,
        "the publications that lost have to be refused: {contested_statuses:?}"
    );

    // And what remains is **one** of those that were published, whole.
    let file = directory.join("contested-downloaded.bin");
    let answer = support::curl_download(
        port,
        &the_path(FIRST_REPOSITORY, "contested/file.bin"),
        &token,
        Some(&file),
    );
    assert_eq!(answer.status, 200);
    let final_digest = support::sha256_of(&file);
    assert!(
        contenders.contains(&final_digest),
        "the content that survived is not any of the contents that were published"
    );

    // And no half-finished write remains.
    assert!(
        deployment.staging_entries().is_empty(),
        "a finished publication must not leave a staging behind: {:?}",
        deployment.staging_entries()
    );

    case.outcome = format!(
        "el mismo contenido es idempotente ({same_statuses:?}), las rutas distintas guardan lo suyo ({distinct_statuses:?}), la ruta disputada tiene {created} ganador y {refused} 409 ({contested_statuses:?}), y cada hash descargado es el hash de lo subido"
    );
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

// ---------------------------------------------------------------------------
// RAW-05 and CAT-03 — two accounts with real tokens.
// ---------------------------------------------------------------------------

/// Two accounts do not see each other, and the one that does not have the repository cannot
/// know whether it exists.
///
/// Both accounts have a repository with the **same key**, so
/// the same address with different tokens are two different contents:
/// it is isolation per account, measured with both URLs identical.
#[test]
fn two_accounts_do_not_see_each_other() {
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let first = support::token(FIRST_ACCOUNT, "alice");
    let second = support::token(SECOND_ACCOUNT, "bob");
    let directory = deployment.directory.path().to_path_buf();

    let shared_first = the_path(FIRST_REPOSITORY, "shared/file.bin");
    let shared_second = the_path(SECOND_REPOSITORY, "shared/file.bin");
    let only_first = the_path(FIRST_ONLY_REPOSITORY, "secret/file.bin");
    let carol = support::token(FIRST_ACCOUNT, "carol");

    // This case's `curl`s are built beforehand: the report carries the
    // two accounts and the request without credentials, each with its
    // redacted credential.
    let first_upload = support::Curl::upload(
        port,
        &shared_first,
        &first,
        &directory.join("first.bin"),
        None,
    );
    let second_upload = support::Curl::upload(
        port,
        &shared_second,
        &second,
        &directory.join("second.bin"),
        None,
    );
    let only_first_upload = support::Curl::upload(
        port,
        &only_first,
        &first,
        &directory.join("only-first.bin"),
        None,
    );
    let first_download = support::Curl::download(
        port,
        &shared_first,
        &first,
        Some(&directory.join("by-first.bin")),
    );
    let second_download = support::Curl::download(
        port,
        &shared_second,
        &second,
        Some(&directory.join("by-second.bin")),
    );
    let other_account = support::Curl::download(port, &only_first, &second, None);
    let uncovered = support::Curl::download(port, &shared_first, &carol, None);
    let anonymous = support::Curl::download(port, &only_first, "", None);

    let mut case = the_case(
        "RAW-05, CAT-03",
        "dos cuentas con tokens reales y repositorios con la misma clave",
        "las dos publican en la misma dirección y cada una descarga, y la otra busca un repositorio que no tiene",
        &the_commands(&[
            &first_upload,
            &second_upload,
            &only_first_upload,
            &first_download,
            &second_download,
            &other_account,
            &uncovered,
            &anonymous,
        ]),
    );
    support::record(case.clone());

    // Both accounts publish to the same address.
    let first_file = directory.join("first.bin");
    std::fs::write(&first_file, the_content_of(1)).expect("the source is written");
    let first_digest = support::sha256_of(&first_file);
    let answer = first_upload.run();
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    let second_file = directory.join("second.bin");
    std::fs::write(&second_file, the_content_of(2)).expect("the source is written");
    let second_digest = support::sha256_of(&second_file);
    let answer = second_upload.run();
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    // And the first account also publishes to a repository that the
    // second does not have. Without this, the second's `404` would not distinguish
    // "you cannot see it" from "nothing is published": someone would have
    // had to publish it.
    let only_first_file = directory.join("only-first.bin");
    std::fs::write(&only_first_file, the_content_of(3)).expect("the source is written");
    let answer = only_first_upload.run();
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    // And each downloads its own from the same address.
    let answer = first_download.run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        support::sha256_of(&directory.join("by-first.bin")),
        first_digest,
        "the first account did not get its own content"
    );

    let answer = second_download.run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        support::sha256_of(&directory.join("by-second.bin")),
        second_digest,
        "the second account did not get its own content"
    );

    // And what is at the other account's address cannot be read:
    // with the second's token, the first's address does not exist.
    let answer = other_account.run();
    assert_eq!(
        answer.status, 404,
        "a repository of another account must not exist for this one"
    );

    // And the denial is **coherent**: the same account, the same
    // repository and another person: the Cedar bundle does not cover it, so
    // the response is a 403 —which does say the repository exists— instead of
    // a 404 that would lie.
    let answer = uncovered.run();
    assert_eq!(
        answer.status,
        403,
        "a principal that the bundle does not cover has to be refused:\n{}",
        deployment.the_log()
    );

    // And without credentials nothing is said either.
    let answer = anonymous.run();
    assert_eq!(answer.status, 401);

    case.outcome = format!(
        "cada cuenta descarga su propio contenido (hash distinto en la misma dirección), el repositorio de la otra cuenta es {}, el principal que el bundle no cubre es {} y sin credencial es {}",
        404, 403, 401
    );
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

/// The report is written where the CI can read it.
#[test]
fn the_report_is_written_where_the_ci_can_read_it() {
    let path: PathBuf = support::Report::the_path();
    assert!(
        path.ends_with("raw-conformity.md"),
        "the report has a known name: {path:?}"
    );
    let parent = path.parent().expect("the report has a directory");
    std::fs::create_dir_all(parent).expect("the directory of the report");
    // And the report says what it does not certify, because a report that only
    // says what it does is propaganda.
    let report = support::Report::new();
    let markdown = report.as_markdown();
    assert!(markdown.contains("no** certifica"));
    assert!(markdown.contains("OCI"));
    assert!(markdown.contains("S3"));
    // And it says the credential is redacted, so that nobody reads the
    // column as if they were commands that can be copied as they are.
    assert!(
        markdown.contains("redactad"),
        "the report does not say that the credentials are redacted:\n{markdown}"
    );
}

// ---------------------------------------------------------------------------
// UNI-B01 — internal binary releases installed by `mise`.
//
// A release of an internal tool is **content at a path**: a tarball with a
// real executable, published through the same raw surface as any other
// bytes, with its digest declared and the path immutable. The version list
// the installer discovers is **derived** from what is committed, never
// kept. And the client here is the real `mise`, which resolves, downloads,
// verifies the checksum and installs by itself.
// ---------------------------------------------------------------------------

/// Writes a trust policy file and returns its path.
///
/// The requirements of the trusted channel are a matter of other suites:
/// here the channel is exercised as a door that is closed or open, and
/// any software satisfies the policy.
fn trust_policy_file(deployment: &Deployment, requirements: Vec<Requirement>) -> String {
    let policy = TrustPolicy::new("default", "1", requirements);
    let path = deployment.directory.path().join("trust-policy.json");
    std::fs::write(&path, serde_json::to_vec(&policy).expect("the policy")).expect("written");
    path.to_string_lossy().into_owned()
}

/// Where `mise` is, as an **absolute** path.
///
/// The consumer runs `mise` in an environment of its own, whose `PATH`
/// holds only the system directories: a bare `mise` found through the
/// `PATH` of whoever launched the tests would not be found **there**,
/// and the run would die looking for a command that its own harness
/// named. That is why this lookup never returns a name: it returns the
/// first absolute path that exists and answers `--version` — the one
/// stated in `HODEI_MISE_BIN` (resolved through the `PATH` when it is a
/// name), the one found in the `PATH`, or the usual place of a user
/// install. If none of them answers, the bare name travels, and
/// [`require_mise`] is the one that says it clearly.
fn the_mise() -> PathBuf {
    THE_MISE
        .get_or_init(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(stated) = std::env::var_os("HODEI_MISE_BIN") {
                let stated = PathBuf::from(stated);
                if stated.is_absolute() {
                    candidates.push(stated);
                } else {
                    // A name, not a path: the `PATH` of this process
                    // decides where it is.
                    candidates.extend(in_the_path(&stated.to_string_lossy()));
                }
            }
            candidates.extend(in_the_path("mise"));
            if let Some(home) = std::env::var_os("HOME") {
                candidates.push(PathBuf::from(home).join(".local/bin/mise"));
            }
            candidates
                .into_iter()
                .find(|candidate| {
                    candidate.is_file()
                        && Command::new(candidate)
                            .arg("--version")
                            .output()
                            .is_ok_and(|output| output.status.success())
                })
                .unwrap_or_else(|| PathBuf::from("mise"))
        })
        .clone()
}

/// The absolute paths where `name` lives in the `PATH` of this process.
fn in_the_path(name: &str) -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths)
                .map(|directory| directory.join(name))
                .collect()
        })
        .unwrap_or_default()
}

/// Where `mise` is: it is looked up **once**.
static THE_MISE: OnceLock<PathBuf> = OnceLock::new();

/// Requires the command-line `mise`.
fn require_mise() {
    let found = Command::new(the_mise())
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "the mise CLI is not installed: the mise suite needs `mise` in the PATH (or HODEI_MISE_BIN)"
    );
}

/// The tool the releases carry.
const TOOL: &str = "hodei-hello";

/// The repository the releases are published to.
const MISE_REPOSITORY: &str = FIRST_REPOSITORY;

/// The path of a release archive in the registry.
///
/// The convention of a release: `mise/{tool}/{version}/{file}`, with the
/// file named after the tool, the version and the platform it was built
/// for. The convention is what the installer's URL template spells, and
/// what the derived version list reads back.
fn the_release_path(tool: &str, version: &str, file: &str) -> String {
    the_path(MISE_REPOSITORY, &format!("mise/{tool}/{version}/{file}"))
}

/// The **asset path** of a release file: the path inside the repository,
/// as the catalog and the promotion API name it.
fn the_release_asset(tool: &str, version: &str, file: &str) -> String {
    format!("mise/{tool}/{version}/{file}")
}

/// The name of the archive of a release.
fn the_archive_name(tool: &str, version: &str) -> String {
    format!("{tool}-{version}-linux-x64.tar.gz")
}

/// Builds the archive of a release: a gzip tar that carries **one real
/// executable**.
///
/// The executable answers `--version` with the tool and its version, so
/// that what the installer runs at the end is what was published. The
/// digest is stated by `sha256sum`, a program that has nothing to do with
/// this service.
fn a_release(root: &Path, tool: &str, version: &str) -> (PathBuf, String) {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = root.join(format!("{tool}-{version}"));
    std::fs::create_dir_all(directory.join("bin")).expect("the skeleton of the release");
    let binary = directory.join("bin").join(tool);
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\ncase \"$1\" in --version) echo \"{tool} {version}\" ;; *) echo \"{tool} {version}\" ;; esac\n"
        ),
    )
    .expect("the executable is written");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .expect("the executable is executable");
    let archive = root.join(the_archive_name(tool, version));
    let status = Command::new("tar")
        .arg("czf")
        .arg(&archive)
        .arg(format!("{tool}-{version}"))
        .current_dir(root)
        .status()
        .expect("tar runs");
    assert!(status.success(), "the release archive is built");
    let digest = support::sha256_of(&archive);
    (archive, digest)
}

/// The checksum sidecar of a release, as `sha256sum` writes it.
fn the_checksum_file(archive_name: &str, digest: &str) -> Vec<u8> {
    format!("{digest}  {archive_name}\n").into_bytes()
}

/// Publishes one file of a release, with its digest declared.
///
/// The declared digest is the promise of the publisher: a body that does
/// not match it is refused, and a digest that is not declared is computed
/// by the service. The `curl` of the report is the `curl` that runs.
fn publish_the_release(
    port: u16,
    token: &str,
    path: &str,
    file: &Path,
    digest: &str,
) -> support::Answer {
    support::Curl::call_with_headers(
        port,
        "PUT",
        path,
        token,
        Some(file),
        &[("x-checksum-sha256", digest)],
        None,
    )
    .run()
}

/// The `mise.toml` of a consumer that pins one release.
///
/// The version, the URL template and the checksum are **pinned**: what is
/// installed is what the operator wrote down, and the checksum is the
/// digest the publisher declared. The `version_list_url` is the derived
/// list of the registry: `latest` and `ls-remote` read it from there.
///
/// The credential is **not** in the file: it travels in the `.netrc`.
fn a_mise_config(port: u16, version: &str, checksum: &str) -> String {
    let base = format!("http://127.0.0.1:{port}/repository/{MISE_REPOSITORY}/mise/{TOOL}");
    format!(
        "[tools]\n\
         \"http:{TOOL}\" = {{ version = \"{version}\", \
         url = \"{base}/{{{{ version }}}}/{TOOL}-{{{{ version }}}}-{{{{ os() }}}}-{{{{ arch() }}}}.tar.gz\", \
         checksum = \"sha256:{checksum}\", \
         version_list_url = \"{base}/versions.txt\" }}\n"
    )
}

/// The result of a `mise` run.
struct MiseRun {
    ok: bool,
    output: String,
}

/// An isolated `mise`: its project directory, its data, cache, config and
/// state directories, and its credential in the `.netrc`.
///
/// Nothing of the machine of whoever runs the tests is read or written:
/// the `HOME` is the project directory, and every `mise` directory of
/// state is one of the consumer. The credential lives in the `.netrc`
/// with `0600`, where `mise` reads it: it is never in `argv`, never in
/// the `mise.toml` and never in the lockfile.
struct Mise {
    root: PathBuf,
}

impl Mise {
    /// A consumer in its own directory.
    fn new(root: &Path, name: &str) -> Self {
        let root = root.join(name);
        for directory in ["data", "cache", "config", "state"] {
            std::fs::create_dir_all(root.join(directory)).expect("the mise directories");
        }
        Self { root }
    }

    /// Writes the `mise.toml` of the consumer.
    fn write_config(&self, config: &str) {
        std::fs::write(self.root.join("mise.toml"), config).expect("the mise.toml is written");
    }

    /// Writes the lockfile beside the `mise.toml`.
    fn write_lockfile(&self, lockfile: &str) {
        std::fs::write(self.root.join("mise.lock"), lockfile).expect("the mise.lock is written");
    }

    /// Writes the `.netrc` with the credential, and closes it.
    fn write_netrc(&self, token: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let netrc = self.root.join(".netrc");
        std::fs::write(
            &netrc,
            format!("machine 127.0.0.1\nlogin hodei\npassword {token}\n"),
        )
        .expect("the .netrc is written");
        std::fs::set_permissions(&netrc, std::fs::Permissions::from_mode(0o600))
            .expect("the .netrc is private");
    }

    /// The content of the lockfile, if there is one.
    fn the_lockfile(&self) -> String {
        std::fs::read_to_string(self.root.join("mise.lock")).unwrap_or_default()
    }

    /// How many tools the consumer has installed.
    ///
    /// An installer that fails must leave this at zero: the negative
    /// cases are not "the command said no", they are "nothing was
    /// installed".
    fn the_installs(&self) -> usize {
        let Ok(entries) = std::fs::read_dir(self.root.join("data/installs")) else {
            return 0;
        };
        entries.flatten().count()
    }

    /// Trusts the project config: a config a consumer has not trusted is
    /// a config `mise` refuses to read at all.
    fn trust(&self) {
        let outcome = self.run(&["trust", &self.root.to_string_lossy()]);
        assert!(
            outcome.ok,
            "the project config is trusted:\n{}",
            outcome.output
        );
    }

    /// Runs `mise` with every directory of state inside the consumer.
    fn run(&self, args: &[&str]) -> MiseRun {
        let output = Command::new(the_mise())
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/usr/sbin:/bin")
            .env("HOME", &self.root)
            .env("MISE_DATA_DIR", self.root.join("data"))
            .env("MISE_CACHE_DIR", self.root.join("cache"))
            .env("MISE_CONFIG_DIR", self.root.join("config"))
            .env("MISE_STATE_DIR", self.root.join("state"))
            .env("MISE_YES", "1")
            .output()
            .expect("mise runs");
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        MiseRun {
            ok: output.status.success(),
            output: text,
        }
    }

    /// Runs `mise` and asserts it succeeded.
    fn run_ok(&self, args: &[&str]) -> MiseRun {
        let run = self.run(args);
        assert!(
            run.ok,
            "`mise {}` did not succeed:\n{}",
            args.join(" "),
            run.output
        );
        run
    }

    /// Runs `mise` and asserts it **failed**: a negative case that does
    /// not fail is a guarantee that is not there.
    fn run_failed(&self, args: &[&str]) -> MiseRun {
        let run = self.run(args);
        assert!(
            !run.ok,
            "`mise {}` was expected to fail and succeeded:\n{}",
            args.join(" "),
            run.output
        );
        run
    }
}

/// The version the installed tool answers with.
///
/// The verification is not "the install command exited zero": the
/// installed binary is **executed**, and what it says is what was
/// published.
fn the_version_answer(consumer: &Mise) -> String {
    let run = consumer.run_ok(&["exec", &format!("http:{TOOL}"), "--", TOOL, "--version"]);
    let answer = run.output.trim();
    assert_eq!(
        answer,
        format!("{TOOL} 1.0.0"),
        "the installed tool answers with the version that was published"
    );
    answer.to_string()
}

/// The releases of the walkthrough: two versions, one platform.
///
/// The archive is built once per version and published with its declared
/// digest; the sidecar carries the digest `sha256sum` wrote, so that the
/// operator who writes the `mise.toml` copies it from the registry and
/// not from memory.
fn the_published_releases(
    deployment: &Deployment,
    port: u16,
    token: &str,
) -> Vec<(String, String)> {
    let staging = deployment.directory.path().join("releases");
    std::fs::create_dir_all(&staging).expect("the staging of the releases");
    let mut published = Vec::new();
    for version in ["1.0.0", "1.1.0"] {
        let (archive, digest) = a_release(&staging, TOOL, version);
        let name = the_archive_name(TOOL, version);
        let sidecar = staging.join(format!("{name}.sha256"));
        std::fs::write(&sidecar, the_checksum_file(&name, &digest))
            .expect("the sidecar is written");
        let sidecar_digest = support::sha256_of(&sidecar);
        // The files go **first**: the version list is derived from what is
        // committed, so a version cannot be listed before its files are
        // there. There is no index to publish out of order.
        for (path, file, declared) in [
            (
                the_release_path(TOOL, version, &name),
                archive.clone(),
                digest.clone(),
            ),
            (
                the_release_path(TOOL, version, &format!("{name}.sha256")),
                sidecar,
                sidecar_digest,
            ),
        ] {
            let answer = publish_the_release(port, token, &path, &file, &declared);
            assert_eq!(
                answer.status,
                201,
                "the publication of {path} failed:\n{}",
                deployment.the_log()
            );
        }
        published.push((version.to_string(), digest));
    }
    published
}

/// The walkthrough a release takes from the registry to `mise exec`.
///
/// Two versions are published with their digests; the version list is
/// **derived** (there is no index asset to publish); the real `mise`
/// resolves the versions, installs the pinned one, executes it, records
/// the lockfile and installs it again on a clean machine from the
/// lockfile alone.
#[test]
fn a_release_published_in_the_registry_is_installed_by_mise() {
    require_mise();
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");
    let released = the_published_releases(&deployment, port, &token);
    let digest_of_100 = released
        .iter()
        .find(|(version, _)| version == "1.0.0")
        .map(|(_, digest)| digest.clone())
        .expect("the 1.0.0 release");

    // The derived version list: both versions, sorted the way a person
    // reads them, with the digest of the **document** in the ETag.
    let list_path = the_release_path(TOOL, "versions.txt", "")
        .trim_end_matches('/')
        .to_string();
    let list_file = deployment.directory.path().join("versions.txt");
    let listed = support::Curl::download(port, &list_path, &token, Some(&list_file)).run();
    assert_eq!(
        listed.status,
        200,
        "the derived version list is served:\n{}",
        deployment.the_log()
    );
    let list_body =
        String::from_utf8_lossy(&std::fs::read(&list_file).expect("the list")).into_owned();
    assert!(
        list_body.lines().eq(["1.0.0", "1.1.0"]),
        "the derived list names the versions that were committed: {list_body:?}"
    );
    assert!(
        listed.header("etag").is_some(),
        "the derived list carries the ETag of the document"
    );

    // The consumer: pins 1.0.0, reads the versions from the registry,
    // authenticates through the `.netrc`.
    let root = deployment.directory.path().join("consumers");
    let consumer = Mise::new(&root, "operator");
    consumer.write_config(&a_mise_config(port, "1.0.0", &digest_of_100));
    consumer.write_netrc(&token);
    consumer.trust();

    let mut case = the_case(
        "UNI-B01-01",
        &format!("dos versiones de {TOOL} publicadas con su digest y mise 2026.8.6"),
        "mise resuelve, instala la version fijada, la ejecuta y la bloquea en mise.lock",
        &format!(
            "mise install ; mise exec http:{TOOL} -- {TOOL} --version ; mise ls-remote http:{TOOL} ; mise lock"
        ),
    );
    support::record(case.clone());

    let installed = consumer.run_ok(&["install"]);
    assert!(
        installed.output.contains("installed"),
        "the install says what it installed:\n{}",
        installed.output
    );
    let answered = the_version_answer(&consumer);

    // The versions the installer discovers come from the registry, and
    // both released versions are there.
    let remote = consumer.run_ok(&["ls-remote", &format!("http:{TOOL}")]);
    for (version, _) in &released {
        assert!(
            remote.output.contains(version),
            "`mise ls-remote` has to name {version}:\n{}",
            remote.output
        );
    }

    // The lockfile records the URL and the digest, and carries no
    // credential: what it records is what was downloaded, from where, and
    // what its bytes hashed to.
    consumer.run_ok(&["lock"]);
    let lockfile = consumer.the_lockfile();
    assert!(
        lockfile.contains(&format!("checksum = \"sha256:{digest_of_100}\"")),
        "the lockfile records the digest: {lockfile}"
    );
    assert!(
        lockfile.contains(&format!("/repository/{MISE_REPOSITORY}/mise/{TOOL}/1.0.0/")),
        "the lockfile records the URL of the release: {lockfile}"
    );
    assert!(
        !lockfile.contains(&token),
        "the lockfile must not carry the credential"
    );
    let config = std::fs::read_to_string(consumer.root.join("mise.toml")).expect("the config");
    assert!(
        !config.contains(&token),
        "the mise.toml must not carry the credential"
    );

    case.outcome = format!(
        "mise exec respondio \"{answered}\", ls-remote nombro 1.0.0 y 1.1.0, mise.lock con url y checksum"
    );
    case.passed = true;
    support::record(case);

    // A clean machine installs from the lockfile alone: same project,
    // empty cache, same registry. And what it installs is what was
    // locked.
    let clean = Mise::new(&root, "clean-machine");
    clean.write_config(&config);
    clean.write_lockfile(&lockfile);
    clean.write_netrc(&token);
    clean.trust();
    let mut case = the_case(
        "UNI-B01-02",
        "un mise.lock con url y checksum y una cache vacia",
        "mise install --locked reinstala desde el registro y verifica el checksum",
        "mise install --locked ; mise exec http:hodei-hello -- hodei-hello --version",
    );
    support::record(case.clone());
    clean.run_ok(&["install", "--locked"]);
    assert!(
        clean.the_installs() >= 1,
        "the clean machine has the tool installed"
    );
    let answered_clean = the_version_answer(&clean);
    case.outcome = format!("mise exec respondio \"{answered_clean}\" con cero descargas externas");
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

/// A tampered lockfile, a wrong credential and an incompatible variant
/// install **nothing**.
///
/// The checksum in the lockfile is the client's last word about what it
/// accepts: a lockfile whose digest was edited is refused with the
/// expected and the actual digest, and the tool is not installed. A
/// credential that does not authenticate is refused by the registry, and
/// the tool is not installed either. And a release that does not name the
/// consumer's platform is refused before the first byte. In every case
/// the negative is not the exit code alone: the installs directory stays
/// empty, and the installed binary cannot be executed.
#[test]
fn a_tampered_lockfile_or_a_wrong_credential_installs_nothing() {
    require_mise();
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    // One release, published with its digest.
    let staging = deployment.directory.path().join("releases");
    std::fs::create_dir_all(&staging).expect("the staging");
    let (archive, digest) = a_release(&staging, TOOL, "1.0.0");
    let name = the_archive_name(TOOL, "1.0.0");
    let answer = publish_the_release(
        port,
        &token,
        &the_release_path(TOOL, "1.0.0", &name),
        &archive,
        &digest,
    );
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    // The operator consumer resolves and records the lockfile: it is this
    // lockfile, edited afterwards, that the clean machine refuses.
    let root = deployment.directory.path().join("consumers");
    let operator = Mise::new(&root, "operator");
    operator.write_config(&a_mise_config(port, "1.0.0", &digest));
    operator.write_netrc(&token);
    operator.trust();
    operator.run_ok(&["lock"]);
    let lockfile = operator.the_lockfile();
    assert!(lockfile.contains(&digest), "the lock is the real one");

    // The clean machine receives the project **and** an edited digest.
    let tampered = lockfile.replace(&digest, &"0".repeat(64));
    assert_ne!(tampered, lockfile, "the digest was edited");
    let victim = Mise::new(&root, "tampered");
    victim.write_config(&a_mise_config(port, "1.0.0", &digest));
    victim.write_lockfile(&tampered);
    victim.write_netrc(&token);
    victim.trust();

    let mut case = the_case(
        "UNI-B01-03",
        "un mise.lock cuyo checksum fue manipulado",
        "mise install --locked se niega y no instala nada",
        "mise install --locked ; mise exec http:hodei-hello -- hodei-hello --version",
    );
    support::record(case.clone());
    let refused = victim.run_failed(&["install", "--locked"]);
    assert!(
        refused.output.contains("Checksum mismatch"),
        "the refusal names the mismatch:\n{}",
        refused.output
    );
    assert!(
        refused.output.contains(&digest),
        "the refusal says what the content hashes to:\n{}",
        refused.output
    );
    assert_eq!(
        victim.the_installs(),
        0,
        "a refused checksum installs nothing"
    );
    victim.run_failed(&["exec", &format!("http:{TOOL}"), "--", TOOL, "--version"]);
    case.outcome =
        "install --locked exit 1 con Expected/Actual, installs vacio, exec falla".to_string();
    case.passed = true;
    support::record(case);

    // The same project with a credential that is not valid: the registry
    // refuses the download, and again nothing is installed.
    let stranger = Mise::new(&root, "wrong-credential");
    stranger.write_config(&a_mise_config(port, "1.0.0", &digest));
    stranger.write_netrc("a-credential-that-is-not-valid");
    stranger.trust();
    let mut case = the_case(
        "UNI-B01-04",
        "una .netrc con una credencial que el registro no acepta",
        "mise install se niega con el 401 del registro y no instala nada",
        "mise install",
    );
    support::record(case.clone());
    let refused = stranger.run_failed(&["install"]);
    assert!(
        refused.output.contains("401"),
        "the refusal says what the registry answered:\n{}",
        refused.output
    );
    assert_eq!(
        stranger.the_installs(),
        0,
        "a refused credential installs nothing"
    );
    case.outcome = "mise install exit 1 con HTTP 401, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    // And a release that does not name **this** platform: a consumer that
    // asks for a variant that was never released is refused before a
    // single byte is downloaded, and installs nothing. The incompatible
    // variant is not a download that fails late; it is a resolution that
    // never starts.
    let other_platform = Mise::new(&root, "other-platform");
    other_platform.write_config(&format!(
        "[tools]\n\
         \"http:{TOOL}\" = {{ version = \"1.0.0\", platforms.macos-x64 = {{ \
         url = \"http://127.0.0.1:{port}/repository/{MISE_REPOSITORY}/mise/{TOOL}/1.0.0/{name}\", \
         checksum = \"sha256:{digest}\" }} }}\n"
    ));
    other_platform.write_netrc(&token);
    other_platform.trust();
    let mut case = the_case(
        "UNI-B01-11",
        "un consumidor linux-x64 y una release que solo nombra macos-x64",
        "mise install se niega antes de descargar y no instala nada",
        "mise install",
    );
    support::record(case.clone());
    let refused = other_platform.run_failed(&["install"]);
    assert!(
        refused.output.contains("No URL for platform"),
        "the refusal names the missing platform:\n{}",
        refused.output
    );
    assert_eq!(
        other_platform.the_installs(),
        0,
        "an incompatible variant installs nothing"
    );
    case.outcome =
        "mise install exit 1 con No URL for platform linux-x64, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

/// The authorization of the read travels to `mise`: Cedar decides who
/// downloads, and an account that does not own the repository cannot even
/// know it exists.
///
/// The policy of this deployment names **alice** alone. Bob, of the same
/// account, is a `403`; Mallory, of another account, is a `404` — the
/// answer that does not say whether the repository exists. In both cases
/// `mise` fails and installs nothing.
#[test]
fn mise_fails_when_cedar_or_the_account_denies_the_download() {
    require_mise();
    let deployment = a_deployment();
    // Only alice reads and writes this deployment's repositories. Mallory,
    // of another account, may download in general: what stops her is the
    // account isolation, not Cedar, so the `404` that does not reveal the
    // repository is the answer she gets.
    let mut policy = String::new();
    for action in ["UploadAsset", "DownloadAsset"] {
        policy.push_str(&format!(
            "permit(principal == Iam::User::\"hrn:hodei:iam::{FIRST_ACCOUNT}:User/alice\", action == Artifacts::Action::\"{action}\", resource);\n"
        ));
    }
    policy.push_str(&format!(
        "permit(principal == Iam::User::\"hrn:hodei:iam::{SECOND_ACCOUNT}:User/mallory\", action == Artifacts::Action::\"DownloadAsset\", resource);\n"
    ));
    deployment.write_policy(&policy);
    let mut service = deployment.start(&[]);
    let port = service.port;
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let staging = deployment.directory.path().join("releases");
    std::fs::create_dir_all(&staging).expect("the staging");
    let (archive, digest) = a_release(&staging, TOOL, "1.0.0");
    let name = the_archive_name(TOOL, "1.0.0");
    let answer = publish_the_release(
        port,
        &alice,
        &the_release_path(TOOL, "1.0.0", &name),
        &archive,
        &digest,
    );
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    let config = a_mise_config(port, "1.0.0", &digest);
    let root = deployment.directory.path().join("consumers");

    // Bob, of the same account, without the grant: Cedar says no, and
    // `mise` says so.
    let bob = support::token(FIRST_ACCOUNT, "bob");
    let bob_consumer = Mise::new(&root, "bob");
    bob_consumer.write_config(&config);
    bob_consumer.write_netrc(&bob);
    bob_consumer.trust();
    let mut case = the_case(
        "UNI-B01-05",
        "un usuario del resourceAccount sin permiso de descarga (Cedar)",
        "mise install se niega con el 403 y no instala nada",
        "mise install",
    );
    support::record(case.clone());
    let refused = bob_consumer.run_failed(&["install"]);
    assert!(
        refused.output.contains("403"),
        "the refusal says what the registry answered:\n{}",
        refused.output
    );
    assert_eq!(bob_consumer.the_installs(), 0);
    case.outcome = "mise install exit 1 con HTTP 403, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    // Mallory, of another account: the same `404` as a repository that
    // never existed, and `mise` installs nothing.
    let mallory = support::token(SECOND_ACCOUNT, "mallory");
    let mallory_consumer = Mise::new(&root, "mallory");
    mallory_consumer.write_config(&config);
    mallory_consumer.write_netrc(&mallory);
    mallory_consumer.trust();
    let mut case = the_case(
        "UNI-B01-06",
        "una cuenta ajena a la del repositorio",
        "mise install recibe el 404 que no revela la existencia del repositorio",
        "mise install",
    );
    support::record(case.clone());
    let refused = mallory_consumer.run_failed(&["install"]);
    assert!(
        refused.output.contains("404"),
        "the refusal says what the registry answered:\n{}",
        refused.output
    );
    assert_eq!(mallory_consumer.the_installs(), 0);
    case.outcome = "mise install exit 1 con HTTP 404, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

/// The trusted channel decides **which software** is served: a release
/// nobody promoted does not exist for `mise`, promotion makes it
/// installable, and revocation closes the door again.
#[test]
fn the_trusted_channel_hides_an_unpromoted_release_from_mise() {
    require_mise();
    let deployment = Deployment::new();
    // The repository of the releases is served through the **trusted**
    // channel: publishing is not serving.
    deployment.seed_trusted(&[], &[MISE_REPOSITORY]);
    let policy = trust_policy_file(&deployment, Vec::new());
    let mut service = deployment.start(&[("HODEI_TRUST__POLICY_FILE", &policy)]);
    let port = service.port;
    let alice = support::token(FIRST_ACCOUNT, "alice");

    let staging = deployment.directory.path().join("releases");
    std::fs::create_dir_all(&staging).expect("the staging");
    let (archive, digest) = a_release(&staging, TOOL, "1.0.0");
    let name = the_archive_name(TOOL, "1.0.0");
    let sidecar = staging.join(format!("{name}.sha256"));
    std::fs::write(&sidecar, the_checksum_file(&name, &digest)).expect("the sidecar");
    let sidecar_digest = support::sha256_of(&sidecar);
    for (path, file, declared) in [
        (
            the_release_path(TOOL, "1.0.0", &name),
            archive.clone(),
            digest.clone(),
        ),
        (
            the_release_path(TOOL, "1.0.0", &format!("{name}.sha256")),
            sidecar,
            sidecar_digest.clone(),
        ),
    ] {
        let answer = publish_the_release(port, &alice, &path, &file, &declared);
        assert_eq!(answer.status, 201, "{}", deployment.the_log());
    }

    // A consumer that asks for the release before anyone promoted it: the
    // version list does not name the version, and the download is the
    // `404` of content that does not exist. Nothing is installed.
    let root = deployment.directory.path().join("consumers");
    let config = a_mise_config(port, "1.0.0", &digest);
    let eager = Mise::new(&root, "unpromoted");
    eager.write_config(&config);
    eager.write_netrc(&alice);
    eager.trust();
    let mut case = the_case(
        "UNI-B01-07",
        "una release publicada en un repositorio de canal trusted sin promocion",
        "mise install no la encuentra y no instala nada",
        "mise install",
    );
    support::record(case.clone());
    let refused = eager.run_failed(&["install"]);
    assert!(
        refused.output.contains("404"),
        "the unpromoted release does not exist for mise:\n{}",
        refused.output
    );
    assert_eq!(eager.the_installs(), 0);
    case.outcome = "mise install exit 1 con HTTP 404, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    // The operator promotes **every digest** of the release: the tarball
    // and its sidecar, each through the asset path that names it.
    // Promotion is what makes the software servable.
    let promoted: [(String, &str); 2] = [
        (the_release_asset(TOOL, "1.0.0", &name), &digest),
        (
            the_release_asset(TOOL, "1.0.0", &format!("{name}.sha256")),
            &sidecar_digest,
        ),
    ];
    for (promoted_path, promoted_digest) in &promoted {
        let body = serde_json::json!({
            "repository": MISE_REPOSITORY,
            "path": promoted_path,
            "digest": format!("sha256:{promoted_digest}"),
        })
        .to_string();
        let sent = deployment.directory.path().join("promotion.json");
        std::fs::write(&sent, body.as_bytes()).expect("the promotion is written");
        let answer = support::Curl::call(
            port,
            "POST",
            "/api/v1/promotions",
            &alice,
            Some(&sent),
            Some("application/json"),
            None,
        )
        .run();
        assert_eq!(
            answer.status,
            200,
            "the promotion of {promoted_digest} failed:\n{}",
            deployment.the_log()
        );
    }

    // The same consumer, retried: the version is listed and the release
    // installs, and what is installed is what was published.
    let mut case = the_case(
        "UNI-B01-08",
        "la release promovida al canal trusted",
        "mise install la resuelve, verifica el checksum y la instala",
        "mise install ; mise exec http:hodei-hello -- hodei-hello --version",
    );
    support::record(case.clone());
    eager.run_ok(&["install"]);
    assert!(
        eager.the_installs() >= 1,
        "the promoted release is installed"
    );
    let answered = the_version_answer(&eager);
    case.outcome = format!("mise exec respondio \"{answered}\"");
    case.passed = true;
    support::record(case);

    // Revocation closes the door on the next request: a new consumer
    // cannot install what was withdrawn.
    let body = serde_json::json!({
        "repository": MISE_REPOSITORY,
        "digest": format!("sha256:{digest}"),
        "reason": "the release was withdrawn",
    })
    .to_string();
    let sent = deployment.directory.path().join("revocation.json");
    std::fs::write(&sent, body.as_bytes()).expect("the revocation is written");
    let answer = support::Curl::call(
        port,
        "POST",
        "/api/v1/promotions/revoke",
        &alice,
        Some(&sent),
        Some("application/json"),
        None,
    )
    .run();
    assert_eq!(answer.status, 200, "{}", deployment.the_log());

    let late = Mise::new(&root, "revoked");
    late.write_config(&config);
    late.write_netrc(&alice);
    late.trust();
    let mut case = the_case(
        "UNI-B01-09",
        "la release cuyo digest fue revocado",
        "mise install vuelve a no encontrarla y no instala nada",
        "mise install",
    );
    support::record(case.clone());
    let refused = late.run_failed(&["install"]);
    assert!(
        refused.output.contains("404"),
        "a revoked release is not served:\n{}",
        refused.output
    );
    assert_eq!(late.the_installs(), 0);
    case.outcome = "mise install exit 1 con HTTP 404, installs vacio".to_string();
    case.passed = true;
    support::record(case);

    support::stop(&mut service);
}

/// The path of a release is **immutable**: the same address publishes
/// once, and publishing other content there is a conflict.
///
/// A registry that let a release be rewritten would let an attacker
/// replace a version everybody pinned. The digest pinned in a `mise.lock`
/// stays true because the bytes behind the URL cannot change.
#[test]
fn the_path_of_a_release_is_immutable() {
    let deployment = a_deployment();
    let mut service = deployment.start(&[]);
    let port = service.port;
    let token = support::token(FIRST_ACCOUNT, "alice");

    let staging = deployment.directory.path().join("releases");
    std::fs::create_dir_all(&staging).expect("the staging");
    let (archive, digest) = a_release(&staging, TOOL, "1.0.0");
    let name = the_archive_name(TOOL, "1.0.0");
    let path = the_release_path(TOOL, "1.0.0", &name);
    let answer = publish_the_release(port, &token, &path, &archive, &digest);
    assert_eq!(answer.status, 201, "{}", deployment.the_log());

    // Other content, valid and with its own declared digest, at the same
    // address: refused with the conflict of an address that publishes
    // once.
    let other = staging.join("other.bin");
    std::fs::write(&other, b"content that was never released").expect("the content");
    let other_digest = support::sha256_of(&other);
    let rewritten = support::Curl::call_with_headers(
        port,
        "PUT",
        &path,
        &token,
        Some(&other),
        &[("x-checksum-sha256", &other_digest)],
        None,
    )
    .run();
    let mut case = the_case(
        "UNI-B01-10",
        "una ruta de release ya ocupada y otro contenido con su propio digest",
        "el registro responde 409 y no cambia un byte",
        &format!(
            "{} ; {}",
            // The command of the report is built like the one that ran,
            // with the real credential: `shown()` is what redacts it.
            support::Curl::call_with_headers(
                port,
                "PUT",
                &path,
                &token,
                Some(&other),
                &[("x-checksum-sha256", &other_digest)],
                None
            )
            .shown(),
            support::sha256_command(&archive)
        ),
    );
    support::record(case.clone());
    assert_eq!(
        rewritten.status,
        409,
        "rewriting a release is a conflict:\n{}",
        deployment.the_log()
    );

    // And the bytes behind the URL are still the released ones, as
    // `sha256sum` says.
    let downloaded = deployment.directory.path().join("downloaded.tar.gz");
    let answer = support::Curl::download(port, &path, &token, Some(&downloaded)).run();
    assert_eq!(answer.status, 200);
    assert_eq!(
        support::sha256_of(&downloaded),
        digest,
        "the bytes of the release did not change"
    );

    // Publishing **the same** content again is the echo of a retry, not a
    // rewrite: the same digest, answered without a conflict.
    let repeated = publish_the_release(port, &token, &path, &archive, &digest);
    assert_eq!(repeated.status, 200);

    // And the version list keeps naming the version, with the same
    // document it named before the attempts.
    let list_path = the_release_path(TOOL, "versions.txt", "")
        .trim_end_matches('/')
        .to_string();
    let list_file = deployment.directory.path().join("versions.txt");
    let listed = support::Curl::download(port, &list_path, &token, Some(&list_file)).run();
    assert_eq!(listed.status, 200);
    let list_body =
        String::from_utf8_lossy(&std::fs::read(&list_file).expect("the list")).into_owned();
    assert!(
        list_body.lines().eq(["1.0.0"]),
        "the derived list still names exactly what is committed: {list_body:?}"
    );

    case.outcome =
        "409 en la reescritura, sha256sum identico, republicacion identica 200".to_string();
    case.passed = true;
    assert!(
        !case.command.contains(&token),
        "the real token must never reach the report: {}",
        case.command
    );
    support::record(case);

    support::stop(&mut service);
}
