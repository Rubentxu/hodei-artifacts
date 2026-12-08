//! An S3 server in the same process, built to answer one question the
//! real benches cannot: what the store does when the backend **accepts a
//! precondition and ignores it**, or refuses with a code the store does
//! not expect.
//!
//! LocalStack, RustFS and Garage honor the conditions they accept; the
//! failure mode the contract has to survive is the one the oracle names
//! ("a double that ignores the condition, and a double that answers
//! 409/412"): a server that speaks S3, greenlights `head_bucket`, and
//! then treats `If-None-Match` and `If-Match` as decoration. Against
//! such a backend, every silent degradation the store has is exposed
//! here.
//!
//! The surface is exactly what `S3BlobStore` uses --bucket and object
//! operations, multipart, copy-- with enough XML for the SDK to parse.
//! Signature verification does not exist here: the credentials are
//! fixed and nobody checks them, exactly like the LocalStack harness.

// The observers of the double's state (current version, bytes) are read
// by some suites and not by others; a support module is not dead when a
// suite that needs it has not landed yet.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::Region;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How the double treats the preconditions a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conditions {
    /// The preconditions are evaluated; a failed one answers 412
    /// `PreconditionFailed`. The control against which the ignoring
    /// doubles are read.
    Honored,
    /// The preconditions are accepted and **ignored**: every write
    /// proceeds. This is the backend the oracle warns about.
    Ignored,
    /// The store's precondition detection only knows the 412 family:
    /// a duplicate create-if-absent is refused with **409 Conflict**,
    /// the code AWS documents for concurrent conditional writers.
    Conflict409,
}

/// What the double answers: a whole response, or a response whose body
/// is written in chunks -- the object is streamed from the store it
/// lives in, never copied whole into the answer.
enum TheAnswer {
    /// The whole response, head and body.
    Whole(Vec<u8>),
    /// The head of the response and the body to write in chunks.
    Streamed { head: Vec<u8>, body: Arc<Vec<u8>> },
}

/// The size of the chunks a streamed body goes out in: small enough
/// that the reader never holds the object, big enough that the answer
/// is not a request per kilobyte.
const THE_CHUNK: usize = 64 * 1024;

/// One stored version of one key: bytes, its ETag and the metadata map.
struct Version {
    etag: String,
    /// The bytes, shared: a GET streams them from here without copying
    /// the object whole into the answering connection.
    bytes: Arc<Vec<u8>>,
    metadata: BTreeMap<String, String>,
}

struct Upload {
    key: String,
    parts: BTreeMap<i32, Vec<u8>>,
}

#[derive(Default)]
struct Bucket {
    /// The object's versions, oldest first; the last one is current.
    objects: HashMap<String, Vec<Version>>,
    uploads: HashMap<String, Upload>,
}

/// The in-process S3 double. `S3BlobStore` talks to it through a plain
/// `aws_sdk_s3::Client` over the loopback network, the same as it talks
/// to any other backend.
pub struct ConditionalDouble {
    conditions: Conditions,
    buckets: std::sync::Mutex<HashMap<String, Bucket>>,
    etag_counter: std::sync::atomic::AtomicU64,
    /// How many requests arrived carrying a precondition header
    /// (`If-None-Match`, `If-Match`, `x-amz-copy-source-if-match`):
    /// the observable difference between a store that sends what its
    /// declaration accredits and one that sends nothing unaccredited.
    conditional_requests: std::sync::atomic::AtomicU64,
    /// How many requests arrived carrying a `Content-MD5` integrity
    /// condition: the same observable difference, for the part
    /// checksum the declaration accredits or withholds.
    checksum_requests: std::sync::atomic::AtomicU64,
    /// How many object bodies the double actually stored through
    /// `PutObject`: the write count a settlement is read against.
    put_writes: std::sync::atomic::AtomicU64,
    /// How many object bodies the double actually stored through
    /// `CopyObject`: the copy count a publication is read against.
    copy_writes: std::sync::atomic::AtomicU64,
    /// How many object bodies the double served through `GetObject`.
    gets_served: std::sync::atomic::AtomicU64,
    /// How many write acknowledgments are still to be lost: the next
    /// `PutObject` that lands is stored and its connection is closed
    /// without an answer, until the count runs out.
    acks_to_lose: std::sync::atomic::AtomicU64,
    /// How many acknowledgments were lost so far.
    lost_acks: std::sync::atomic::AtomicU64,
    /// How many reads are still to be refused: the next `HeadObject` or
    /// `GetObject` that arrives is answered `403`, the code no client
    /// retries, so the store learns that it cannot look.
    reads_to_refuse: std::sync::atomic::AtomicU64,
    /// How many deletions are still to be refused: the next
    /// `DeleteObject` that arrives is answered `403`.
    deletes_to_refuse: std::sync::atomic::AtomicU64,
    /// How many reads were refused so far.
    refused_reads: std::sync::atomic::AtomicU64,
    /// How many deletions were refused so far.
    refused_deletes: std::sync::atomic::AtomicU64,
}

impl ConditionalDouble {
    /// A double with the given treatment of preconditions.
    pub fn with_conditions(conditions: Conditions) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            conditions,
            buckets: std::sync::Mutex::new(HashMap::new()),
            etag_counter: std::sync::atomic::AtomicU64::new(1),
            conditional_requests: std::sync::atomic::AtomicU64::new(0),
            checksum_requests: std::sync::atomic::AtomicU64::new(0),
            put_writes: std::sync::atomic::AtomicU64::new(0),
            copy_writes: std::sync::atomic::AtomicU64::new(0),
            gets_served: std::sync::atomic::AtomicU64::new(0),
            acks_to_lose: std::sync::atomic::AtomicU64::new(0),
            lost_acks: std::sync::atomic::AtomicU64::new(0),
            reads_to_refuse: std::sync::atomic::AtomicU64::new(0),
            deletes_to_refuse: std::sync::atomic::AtomicU64::new(0),
            refused_reads: std::sync::atomic::AtomicU64::new(0),
            refused_deletes: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// A double that accepts and ignores every precondition.
    pub fn ignoring_conditions() -> std::sync::Arc<Self> {
        Self::with_conditions(Conditions::Ignored)
    }

    /// How many object bodies the double stored through `PutObject`.
    pub fn put_writes(&self) -> u64 {
        self.put_writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many object bodies the double stored through `CopyObject`.
    pub fn copy_writes(&self) -> u64 {
        self.copy_writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many object bodies the double served through `GetObject`.
    pub fn gets_served(&self) -> u64 {
        self.gets_served.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many write acknowledgments were lost so far.
    pub fn lost_acks(&self) -> u64 {
        self.lost_acks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Arms the loss of the next `count` write acknowledgments: each
    /// `PutObject` that arrives is stored whole and its connection is
    /// closed without an answer. The write landed; the caller never
    /// learns of it from the wire.
    pub fn lose_the_next_acks(&self, count: u64) {
        self.acks_to_lose
            .store(count, std::sync::atomic::Ordering::Relaxed);
    }

    /// Corrupts the body of the current version of a key, one byte, and
    /// touches nothing else: the metadata a stamp check reads survives
    /// whole, exactly as a backend that keeps its user metadata across a
    /// silent content change would serve it. `false` when the key holds
    /// no object.
    pub fn corrupt_the_body(&self, bucket: &str, key: &str) -> bool {
        let mut buckets = self.buckets.lock().unwrap();
        let Some(versions) = buckets
            .get_mut(bucket)
            .and_then(|bucket| bucket.objects.get_mut(key))
        else {
            return false;
        };
        let Some(current) = versions.last_mut() else {
            return false;
        };
        let bytes = Arc::make_mut(&mut current.bytes);
        let Some(last) = bytes.last_mut() else {
            return false;
        };
        *last = last.wrapping_add(0x5A);
        true
    }

    /// How many requests carried a precondition so far.
    pub fn conditional_requests_seen(&self) -> u64 {
        self.conditional_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Arms the refusal of the next `count` reads: every `HeadObject`
    /// and every `GetObject` that arrives is answered `403 AccessDenied`,
    /// the code no client retries. The store learns that it cannot
    /// look, and the look it needed never happens.
    pub fn refuse_the_next_reads(&self, count: u64) {
        self.reads_to_refuse
            .store(count, std::sync::atomic::Ordering::Relaxed);
    }

    /// Arms the refusal of the next `count` deletions: every
    /// `DeleteObject` that arrives is answered `403 AccessDenied`. The
    /// deletion never happens, and the caller is told so.
    pub fn refuse_the_next_deletes(&self, count: u64) {
        self.deletes_to_refuse
            .store(count, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many reads were refused so far.
    pub fn refused_reads(&self) -> u64 {
        self.refused_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many deletions were refused so far.
    pub fn refused_deletes(&self) -> u64 {
        self.refused_deletes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The keys the bucket holds under the staging prefix: the
    /// leftovers a publication left behind, whether it is still there
    /// or not.
    pub fn staging_objects(&self, bucket: &str) -> Vec<String> {
        let buckets = self.buckets.lock().unwrap();
        let Some(bucket) = buckets.get(bucket) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = bucket
            .objects
            .keys()
            .filter(|key| key.starts_with("staging/"))
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// How many requests carried a `Content-MD5` so far.
    pub fn checksum_requests_seen(&self) -> u64 {
        self.checksum_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Counts one request when it carries any precondition header, and
    /// one when it carries the part checksum's integrity condition.
    fn count_conditional(&self, request: &Request) {
        let carries = ["if-none-match", "if-match", "x-amz-copy-source-if-match"]
            .iter()
            .any(|name| request.header(name).is_some());
        if carries {
            self.conditional_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if request.header("content-md5").is_some() {
            self.checksum_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn next_etag(&self) -> String {
        let number = self
            .etag_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("\"{number:x}{number:x}\"")
    }

    /// The ETag of the current version of a key, if it exists.
    pub fn current_etag(&self, bucket: &str, key: &str) -> Option<String> {
        let buckets = self.buckets.lock().unwrap();
        buckets
            .get(bucket)?
            .objects
            .get(key)
            .and_then(|versions| versions.last())
            .map(|version| version.etag.clone())
    }

    /// Whether an object exists, whatever its content.
    pub fn object_exists(&self, bucket: &str, key: &str) -> bool {
        let buckets = self.buckets.lock().unwrap();
        buckets
            .get(bucket)
            .is_some_and(|bucket| bucket.objects.contains_key(key))
    }

    /// The bytes of the current version of a key.
    pub fn current_bytes(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        let buckets = self.buckets.lock().unwrap();
        buckets
            .get(bucket)?
            .objects
            .get(key)
            .and_then(|versions| versions.last())
            .map(|version| version.bytes.as_ref().clone())
    }

    /// The HTTP endpoint the SDK client is pointed at.
    pub async fn serve(self: &std::sync::Arc<Self>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("el doble S3 escucha en el loopback");
        let address = listener.local_addr().expect("la direccion local");
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let this = this.clone();
                tokio::spawn(async move {
                    this.answer(stream).await;
                });
            }
        });
        format!("http://127.0.0.1:{}", address.port())
    }

    /// An SDK client against this double, path style, the same shape the
    /// deployment builds for a non-AWS endpoint.
    pub async fn client(self: &std::sync::Arc<Self>) -> Client {
        let endpoint = self.serve().await;
        let credentials = Credentials::from_keys("test", "test", None);
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(credentials)
            .load()
            .await;
        let s3_config = aws_sdk_s3::config::Builder::from(&sdk)
            .endpoint_url(&endpoint)
            .force_path_style(true)
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .build();
        Client::from_conf(s3_config)
    }

    /// Answers one HTTP connection. One request per connection keeps the
    /// parser honest; the SDK opens a new connection when the answer
    /// closes it. `None` is the lost acknowledgment: the work was done
    /// and the connection dies without an answer.
    async fn answer(self: std::sync::Arc<Self>, mut stream: TcpStream) {
        let Ok(request) = read_request(&mut stream).await else {
            return;
        };
        self.count_conditional(&request);
        let answer = self.route(&request).await;
        let Some(answer) = answer else {
            self.lost_acks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = stream.shutdown().await;
            return;
        };
        match answer {
            TheAnswer::Whole(bytes) => {
                let _ = stream.write_all(&bytes).await;
            }
            TheAnswer::Streamed { head, body } => {
                // The body goes out in chunks: the stored object is
                // never copied whole into the answering connection, so
                // a reader that streams it does not pay for a copy it
                // never asked for.
                let _ = stream.write_all(&head).await;
                for chunk in body.chunks(THE_CHUNK) {
                    let _ = stream.write_all(chunk).await;
                }
            }
        }
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;
    }

    async fn route(&self, request: &Request) -> Option<TheAnswer> {
        let (bucket, key) = split_path(&request.path);
        let query = Query::parse(&request.query);
        let Some(bucket) = bucket else {
            return Some(TheAnswer::Whole(xml_respond(
                400,
                "InvalidArgument",
                "the double serves bucketed paths",
            )));
        };
        Some(TheAnswer::Whole(match request.method.as_str() {
            "HEAD" if key.is_none() => respond(
                200,
                &[],
                &[
                    ("x-amz-bucket-region", "us-east-1"),
                    ("Content-Length", "0"),
                ],
                true,
            ),
            "HEAD" => {
                if self.refuse_a_read() {
                    xml_respond(403, "AccessDenied", "the read was refused")
                } else {
                    self.head_object(bucket, key.expect("the object key"))
                }
            }
            "PUT" if key.is_none() => respond(200, &[], &[("Content-Length", "0")], true),
            "PUT" if query.has("partNumber") => self.upload_part(bucket, &query, &request.body),
            "PUT" => {
                let key = key.expect("the object key");
                let source = request.header("x-amz-copy-source");
                match source {
                    Some(source) => self.copy_object(bucket, key, &source, request),
                    None => match self.put_object(bucket, key, request) {
                        Some(answer) => answer,
                        // The write landed and the acknowledgment died
                        // with the connection.
                        None => return None,
                    },
                }
            }
            "POST" if query.has("uploads") => {
                self.create_upload(bucket, key.expect("the object key"))
            }
            "POST" if query.has("uploadId") => {
                self.complete_upload(bucket, key.expect("the object key"), &query, request)
            }
            "DELETE" if query.has("uploadId") => respond(204, &[], &[], true),
            "DELETE" => {
                if self.refuse_a_delete() {
                    xml_respond(403, "AccessDenied", "the deletion was refused")
                } else {
                    self.delete_object(bucket, key.expect("the object key"), request)
                }
            }
            "GET" if key.is_none() && query.has("uploads") => self.list_uploads(bucket),
            "GET" if key.is_none() => self.list_objects(bucket),
            "GET" if query.has("uploadId") => self.list_parts(bucket, &query),
            "GET" => {
                if self.refuse_a_read() {
                    xml_respond(403, "AccessDenied", "the read was refused")
                } else {
                    return Some(self.get_object(bucket, key.expect("the object key"), request));
                }
            }
            _ => xml_respond(405, "MethodNotAllowed", "the double does not serve this"),
        }))
    }

    /// Spends one armed read refusal, if any is left: the read is
    /// answered with a refusal nobody retries.
    fn refuse_a_read(&self) -> bool {
        if self
            .reads_to_refuse
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            return false;
        }
        self.reads_to_refuse
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.refused_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Spends one armed deletion refusal, if any is left.
    fn refuse_a_delete(&self) -> bool {
        if self
            .deletes_to_refuse
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            return false;
        }
        self.deletes_to_refuse
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.refused_deletes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// The HEAD of an object: the metadata a `head_marker` or a stamp
    /// check reads, served the way S3 serves it (no body, all headers).
    fn head_object(&self, bucket: &str, key: &str) -> Vec<u8> {
        let buckets = self.buckets.lock().unwrap();
        let Some(version) = buckets
            .get(bucket)
            .and_then(|bucket| bucket.objects.get(key))
            .and_then(|versions| versions.last())
        else {
            return respond(404, &[], &[("Content-Length", "0")], true);
        };
        let mut headers: Vec<(String, String)> = vec![
            ("ETag".to_string(), version.etag.clone()),
            (
                "Last-Modified".to_string(),
                "Mon, 06 Dec 2026 00:00:00 GMT".to_string(),
            ),
            (
                "Content-Length".to_string(),
                version.bytes.len().to_string(),
            ),
        ];
        for (name, value) in &version.metadata {
            headers.push((format!("x-amz-meta-{name}"), value.clone()));
        }
        let borrowed: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        respond(200, &[], &borrowed, true)
    }

    fn put_object(&self, bucket: &str, key: &str, request: &Request) -> Option<Vec<u8>> {
        let exists = self.object_exists(bucket, key);
        if let Some(decision) = self.decide_put(&request.header("if-none-match"), exists) {
            // A refusal's answer can die on the wire too: the caller
            // cannot tell refused from landed without looking.
            if self.spend_an_armed_loss() {
                return None;
            }
            return Some(decision);
        }
        let etag = self.next_etag();
        let metadata = self.metadata_of(request);
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_default()
            .objects
            .entry(key.to_string())
            .or_default()
            .push(Version {
                etag: etag.clone(),
                bytes: Arc::new(request.body.clone()),
                metadata,
            });
        drop(buckets);
        self.put_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The armed acknowledgment loss: the write is IN, the answer
        // never leaves, and one armed loss is spent per silenced write.
        if self.spend_an_armed_loss() {
            return None;
        }
        Some(respond(200, &[], &[("ETag", &etag)], true))
    }

    /// Spends one armed acknowledgment loss, if any is left: the work
    /// is done and the answer never leaves.
    fn spend_an_armed_loss(&self) -> bool {
        let mut pending = self.acks_to_lose.load(std::sync::atomic::Ordering::Relaxed);
        while pending > 0 {
            match self.acks_to_lose.compare_exchange(
                pending,
                pending - 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(now) => pending = now,
            }
        }
        false
    }

    /// The precondition verdict of a conditional write, when the
    /// double's treatment of conditions produces a refusal.
    fn decide_put(&self, if_none_match: &Option<String>, exists: bool) -> Option<Vec<u8>> {
        let refusing = exists
            && if_none_match.as_deref() == Some("*")
            && self.conditions != Conditions::Ignored;
        if !refusing {
            return None;
        }
        Some(match self.conditions {
            Conditions::Conflict409 => xml_respond(
                409,
                "Conflict",
                "a concurrent conditional writer holds the key",
            ),
            _ => xml_respond(
                412,
                "PreconditionFailed",
                "at least one precondition failed",
            ),
        })
    }

    fn copy_object(&self, bucket: &str, key: &str, source: &str, request: &Request) -> Vec<u8> {
        let (source_bucket, source_key) = split_path(source.strip_prefix('/').unwrap_or(source));
        let (Some(source_bucket), Some(source_key)) = (source_bucket, source_key) else {
            eprintln!("DOUBLE COPY: bad source split");
            return xml_respond(400, "InvalidArgument", "copy source");
        };
        let current = {
            let buckets = self.buckets.lock().unwrap();
            buckets
                .get(source_bucket)
                .and_then(|bucket| bucket.objects.get(source_key))
                .and_then(|versions| versions.last())
                .map(|version| (Arc::clone(&version.bytes), version.etag.clone()))
        };
        let Some((bytes, source_etag)) = current else {
            return xml_respond(404, "NoSuchKey", "the copy source does not exist");
        };
        // The source condition is evaluated only when the double honors
        // conditions; the ignoring double copies whatever version is
        // current, which is exactly the degradation under test.
        let mismatch = self.conditions == Conditions::Honored
            && request
                .header("x-amz-copy-source-if-match")
                .is_some_and(|expected| expected != source_etag);
        if mismatch {
            return xml_respond(412, "PreconditionFailed", "the source version changed");
        }
        let exists = self.object_exists(bucket, key);
        if let Some(decision) = self.decide_put(&request.header("if-none-match"), exists) {
            return decision;
        }
        let etag = self.next_etag();
        let metadata = self.metadata_of(request);
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_default()
            .objects
            .entry(key.to_string())
            .or_default()
            .push(Version {
                etag: etag.clone(),
                bytes,
                metadata,
            });
        drop(buckets);
        self.copy_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let body = format!(
            "<CopyObjectResult><ETag>{etag}</ETag><LastModified>2026-12-06T00:00:00.000Z</LastModified></CopyObjectResult>"
        );
        respond(200, body.as_bytes(), &[("ETag", &etag)], false)
    }

    fn delete_object(&self, bucket: &str, key: &str, request: &Request) -> Vec<u8> {
        let buckets = self.buckets.lock().unwrap();
        let current = buckets
            .get(bucket)
            .and_then(|bucket| bucket.objects.get(key))
            .and_then(|versions| versions.last());
        let Some(current) = current else {
            // A plain DELETE of a missing key succeeds on S3; with an
            // `If-Match` to honor, the absence is the honest verdict.
            if self.conditions == Conditions::Honored && request.header("if-match").is_some() {
                return xml_respond(404, "NoSuchKey", "nothing to delete");
            }
            return respond(204, &[], &[], true);
        };
        let mismatch = self.conditions == Conditions::Honored
            && request
                .header("if-match")
                .is_some_and(|expected| expected != current.etag);
        if mismatch {
            return xml_respond(
                412,
                "PreconditionFailed",
                "the version to delete is not the current one",
            );
        }
        // Honored or ignored, the deletion proceeds: the ignoring double
        // is the backend under test, the honored one the control.
        drop(buckets);
        let mut buckets = self.buckets.lock().unwrap();
        if let Some(bucket) = buckets.get_mut(bucket) {
            bucket.objects.remove(key);
        }
        respond(204, &[], &[], true)
    }

    fn get_object(&self, bucket: &str, key: &str, request: &Request) -> TheAnswer {
        let wanted_range = request.header("range");
        let current = {
            let buckets = self.buckets.lock().unwrap();
            buckets
                .get(bucket)
                .and_then(|bucket| bucket.objects.get(key))
                .and_then(|versions| versions.last())
                .map(|version| (Arc::clone(&version.bytes), version.etag.clone()))
        };
        let Some((bytes, etag)) = current else {
            return TheAnswer::Whole(xml_respond(404, "NoSuchKey", "the key does not exist"));
        };
        if wanted_range.is_none() {
            self.gets_served
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(range) = wanted_range
            && let Some((first, last)) = parse_range(&range, bytes.len() as u64)
        {
            let window = bytes[first as usize..(last + 1) as usize].to_vec();
            let content_range = format!("bytes {first}-{last}/{}", bytes.len());
            return TheAnswer::Whole(respond(
                206,
                &window,
                &[("ETag", &etag), ("Content-Range", &content_range)],
                false,
            ));
        }
        // The whole object, streamed: the head declares its length and
        // the body goes out in chunks, so the reader decides what it
        // holds and the double never copies the object whole.
        let head = the_head(200, &[("ETag", &etag)], false, bytes.len());
        TheAnswer::Streamed { head, body: bytes }
    }

    fn create_upload(&self, bucket: &str, key: &str) -> Vec<u8> {
        let id = self.next_etag();
        let upload_id = format!("upload-{}", id.trim_matches('"'));
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_default()
            .uploads
            .insert(
                upload_id.clone(),
                Upload {
                    key: key.to_string(),
                    parts: BTreeMap::new(),
                },
            );
        let body = format!(
            "<InitiateMultipartUploadResult><Bucket>{bucket}</Bucket><Key>{key}</Key><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>"
        );
        respond(200, body.as_bytes(), &[], false)
    }

    fn upload_part(&self, bucket: &str, query: &Query, body: &[u8]) -> Vec<u8> {
        let Some(upload_id) = query.get("uploadId") else {
            return xml_respond(400, "InvalidArgument", "uploadId");
        };
        let number: i32 = query
            .get("partNumber")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut buckets = self.buckets.lock().unwrap();
        let Some(upload) = buckets
            .get_mut(bucket)
            .and_then(|bucket| bucket.uploads.get_mut(upload_id))
        else {
            return xml_respond(404, "NoSuchUpload", "the upload does not exist");
        };
        upload.parts.insert(number, body.to_vec());
        let etag = self.next_etag();
        respond(200, &[], &[("ETag", &etag)], true)
    }

    fn complete_upload(
        &self,
        bucket: &str,
        key: &str,
        query: &Query,
        request: &Request,
    ) -> Vec<u8> {
        let Some(upload_id) = query.get("uploadId") else {
            return xml_respond(400, "InvalidArgument", "uploadId");
        };
        let bytes = {
            let mut buckets = self.buckets.lock().unwrap();
            let Some(upload) = buckets
                .get_mut(bucket)
                .and_then(|bucket| bucket.uploads.remove(upload_id))
            else {
                return xml_respond(404, "NoSuchUpload", "the upload does not exist");
            };
            if upload.key != key {
                return xml_respond(400, "InvalidArgument", "the key does not match the upload");
            }
            let mut bytes = Vec::new();
            for part in upload.parts.values() {
                bytes.extend_from_slice(part);
            }
            bytes
        };
        let exists = self.object_exists(bucket, key);
        if let Some(decision) = self.decide_put(&request.header("if-none-match"), exists) {
            return decision;
        }
        let etag = self.next_etag();
        let mut buckets = self.buckets.lock().unwrap();
        buckets
            .entry(bucket.to_string())
            .or_default()
            .objects
            .entry(key.to_string())
            .or_default()
            .push(Version {
                etag: etag.clone(),
                bytes: Arc::new(bytes),
                metadata: BTreeMap::new(),
            });
        let body = format!(
            "<CompleteMultipartUploadResult><Location>http://localhost/{bucket}/{key}</Location><Bucket>{bucket}</Bucket><Key>{key}</Key><ETag>{etag}</ETag></CompleteMultipartUploadResult>"
        );
        respond(200, body.as_bytes(), &[], false)
    }

    fn list_parts(&self, bucket: &str, query: &Query) -> Vec<u8> {
        let Some(upload_id) = query.get("uploadId") else {
            return xml_respond(400, "InvalidArgument", "uploadId");
        };
        let buckets = self.buckets.lock().unwrap();
        let Some(upload) = buckets
            .get(bucket)
            .and_then(|bucket| bucket.uploads.get(upload_id))
        else {
            return xml_respond(404, "NoSuchUpload", "the upload does not exist");
        };
        let mut body = format!(
            "<ListPartsResult><Bucket>{bucket}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId><IsTruncated>false</IsTruncated>",
            upload.key
        );
        for (number, bytes) in &upload.parts {
            body.push_str(&format!(
                "<Part><PartNumber>{number}</PartNumber><Size>{}</Size><ETag>\"part\"</ETag><LastModified>2026-12-06T00:00:00.000Z</LastModified></Part>",
                bytes.len()
            ));
        }
        body.push_str("</ListPartsResult>");
        respond(200, body.as_bytes(), &[], false)
    }

    fn list_uploads(&self, bucket: &str) -> Vec<u8> {
        let buckets = self.buckets.lock().unwrap();
        let mut body = format!(
            "<ListMultipartUploadsResult><Bucket>{bucket}</Bucket><IsTruncated>false</IsTruncated>"
        );
        if let Some(bucket) = buckets.get(bucket) {
            for (upload_id, upload) in &bucket.uploads {
                body.push_str(&format!(
                    "<Upload><Key>{}</Key><UploadId>{upload_id}</UploadId><Initiated>2026-12-06T00:00:00.000Z</Initiated></Upload>",
                    upload.key
                ));
            }
        }
        body.push_str("</ListMultipartUploadsResult>");
        respond(200, body.as_bytes(), &[], false)
    }

    fn list_objects(&self, bucket: &str) -> Vec<u8> {
        let buckets = self.buckets.lock().unwrap();
        let mut keys: Vec<&String> = buckets
            .get(bucket)
            .map(|bucket| bucket.objects.keys().collect())
            .unwrap_or_default();
        keys.sort();
        let mut body = format!(
            "<ListBucketResult><Name>{bucket}</Name><Prefix></Prefix><KeyCount>{}</KeyCount><IsTruncated>false</IsTruncated>",
            keys.len()
        );
        for key in &keys {
            let size = buckets
                .get(bucket)
                .and_then(|bucket| bucket.objects.get(*key))
                .and_then(|versions| versions.last())
                .map(|version| version.bytes.len())
                .unwrap_or(0);
            body.push_str(&format!(
                "<Contents><Key>{key}</Key><Size>{size}</Size><ETag>\"listed\"</ETag><LastModified>2026-12-06T00:00:00.000Z</LastModified></Contents>"
            ));
        }
        body.push_str("</ListBucketResult>");
        respond(200, body.as_bytes(), &[], false)
    }

    /// The user metadata a request carried: the store's stamp travels
    /// under `x-amz-meta-`.
    fn metadata_of(&self, request: &Request) -> BTreeMap<String, String> {
        let mut metadata = BTreeMap::new();
        for (name, value) in &request.headers {
            if let Some(leaf) = name.strip_prefix("x-amz-meta-") {
                metadata.insert(leaf.to_string(), value.clone());
            }
        }
        metadata
    }
}

/// One parsed HTTP request: the line, the head's fields (lowercase
/// names) and the body, read to its declared length.
struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    /// One head field, by its lowercase name.
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

/// Reads one HTTP request, answering `100 Continue` first when the SDK
/// asks for it (it always does for the body-carrying operations).
async fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the connection closed before the head ended",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_head_end(&buffer) {
            break position;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut pieces = request_line.split(' ');
    let method = pieces.next().unwrap_or_default().to_string();
    let target = pieces.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    if headers
        .iter()
        .any(|(name, value)| name == "expect" && value.eq_ignore_ascii_case("100-continue"))
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }
    let length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target, String::new()),
    };
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// The offset of the `\r\n\r\n` that closes the head.
fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// `/bucket/key...` into its two pieces; a bare bucket has no key.
fn split_path(path: &str) -> (Option<&str>, Option<&str>) {
    let path = path.strip_prefix('/').unwrap_or(path);
    match path.split_once('/') {
        Some((bucket, key)) if !key.is_empty() => (Some(bucket), Some(key)),
        _ => {
            let bucket = path.split('/').next().unwrap_or_default();
            if bucket.is_empty() {
                (None, None)
            } else {
                (Some(bucket), None)
            }
        }
    }
}

/// The parsed query of a request; value-less flags (like `uploads`)
/// travel with an empty value.
struct Query<'a> {
    pairs: Vec<(&'a str, &'a str)>,
}

impl<'a> Query<'a> {
    fn parse(raw: &'a str) -> Self {
        let pairs = raw
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| match pair.split_once('=') {
                Some((name, value)) => (name, value),
                None => (pair, ""),
            })
            .collect();
        Self { pairs }
    }

    fn has(&self, name: &str) -> bool {
        self.pairs.iter().any(|(key, _)| *key == name)
    }

    fn get(&self, name: &str) -> Option<&'a str> {
        self.pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    }
}

/// `bytes=first-last` into the inclusive window, when it is a plain
/// first-to-last range inside the object.
fn parse_range(range: &str, length: u64) -> Option<(u64, u64)> {
    let raw = range.strip_prefix("bytes=")?;
    let (first, last) = raw.split_once('-')?;
    let first: u64 = first.parse().ok()?;
    let last: u64 = last.parse().ok()?;
    if first >= length {
        return None;
    }
    Some((first, last.min(length - 1)))
}

/// An S3 error body: the code is what `ProvideErrorMetadata` reports.
fn xml_error(code: &str, message: &str) -> String {
    format!("<Error><Code>{code}</Code><Message>{message}</Message></Error>")
}

/// A full error response: status, the XML body and its length.
fn xml_respond(status: u16, code: &str, message: &str) -> Vec<u8> {
    respond(status, xml_error(code, message).as_bytes(), &[], false)
}

/// One HTTP/1.1 response. A bodyless answer (HEAD, 204) carries no
/// auto Content-Length: its headers name whatever lengths are honest.
fn respond(status: u16, body: &[u8], headers: &[(&str, &str)], bodyless: bool) -> Vec<u8> {
    let mut bytes = the_head(status, headers, bodyless, body.len());
    if !bodyless {
        bytes.extend_from_slice(body);
    }
    bytes
}

/// The head of one HTTP/1.1 response, with the length of the body it
/// announces: a bodyless answer (HEAD, 204) carries no auto
/// Content-Length, and its headers name whatever lengths are honest.
fn the_head(status: u16, headers: &[(&str, &str)], bodyless: bool, body_length: usize) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        500 => "Internal Server Error",
        _ => "Unknown",
    };
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    if bodyless {
        out.push_str("Connection: close\r\n\r\n");
    } else {
        out.push_str(&format!("Content-Length: {body_length}\r\n"));
        out.push_str("Content-Type: application/xml\r\nConnection: close\r\n\r\n");
    }
    out.into_bytes()
}
