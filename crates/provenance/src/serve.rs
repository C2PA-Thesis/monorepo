//! The HTTP API the app talks to: pair or register a device key, hand in a
//! capture the phone signed, follow it while the server publishes it, and
//! verify any file.
//!
//! An upload is checked the way a reader would check it before it is stored:
//! the fingerprint must match the pixels, the receipt must be signed by a
//! trusted key, and the location proof must verify against the receipt's
//! envelope and the cell. The app proves the location itself, so the server
//! never sees the coordinate.
//!
//! The server listens twice. The plain listener on 127.0.0.1 is for this
//! machine; a tunnel in front of it would make every route reachable from the
//! internet unless it asks for [`Local`] or [`Direct`]. The TLS listener faces
//! the network for the app, which pins its key. The original is never served,
//! and the pairing token only to a [`Local`] request.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{
        ConnectInfo, DefaultBodyLimit, FromRequest, FromRequestParts, Path as UrlPath, Request,
        State,
    },
    http::{header, request::Parts, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use crop_proof::{Fingerprint, Rect, RgbImage, Size, Turn};
use p256::ecdsa::{signature::Verifier as _, Signature, VerifyingKey};
use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use tower_http::{services::ServeFile, set_header::SetResponseHeaderLayer};

use crate::{
    capture::{self, Capture, LocationSource, Source, Summary, Witness},
    devices::{Attested, DeviceInfo, DeviceKind},
    image,
    location::{check_resolution, LocationProof, Outline, PROVER_FILES},
    publish,
    receipt::{key_id, parse_public_key, Receipt, TrustedKeys},
    register::{
        registration_client_data, unix_now, Challenge, RegisterRequest, Registration, ServerInfo,
        TooMany, MAX_QUEUED,
    },
    verify::Verdict,
    Workspace,
};

/// A PNG of the original plus its JSON is well under this.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// How long an app pairing token stays valid.
pub const PAIRING_TTL: Duration = Duration::from_secs(5 * 60);

/// Refused app pairings, counted across tokens, before the token is replaced.
pub const PAIRING_ATTEMPTS: u32 = 5;

/// The default port of the TLS listener for the app.
pub const TLS_PORT: u16 = 8792;

/// Header of `/api/v2/pairing`: seconds until its token expires, so the body
/// stays exactly the pairing payload.
pub const EXPIRES_IN: &str = "x-expires-in";

type Listener = Box<dyn Fn(&Status) + Send + Sync>;

pub struct Server {
    workspace: Workspace,
    captures: PathBuf,
    /// The app's single-use pairing token.
    pairing: Mutex<Pairing>,
    /// How the app reaches the TLS listener, when it runs.
    lan: Option<Lan>,
    /// SHA-256 of each prover file, computed on first use.
    params: Mutex<Option<ParamDigests>>,
    /// Whether an accepted upload is published right away.
    publishes: bool,
    /// Captures this process has published or is publishing, by id.
    jobs: Mutex<HashMap<String, Status>>,
    /// One proof at a time: the crop proof already uses every core.
    prover: Mutex<()>,
    on_change: Option<Listener>,
    /// The laptop's own key id, which signs the demo's captures.
    laptop: Option<String>,
    attest: AttestPolicy,
    /// Set when phones may register without pairing.
    registration: Option<Registration>,
}

/// How app pairings with an App Attest attestation are checked.
struct AttestPolicy {
    /// Team ID and bundle id. Without it attestations are not checked.
    app_id: Option<String>,
    /// Refuse a `secure-enclave` pairing that carries no attestation.
    required: bool,
    /// Apple's App Attest root, DER. Tests put their own.
    root: Vec<u8>,
}

#[derive(Serialize)]
pub struct Paired {
    pub device: String,
    /// The kind as the server now shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// What this server did not check: the attestation at pairing, or the
    /// risk metric at registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The app pairs with a token from `GET /api/v2/pairing` and shows that it holds the
/// private key by signing the token.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppPairRequest {
    pub token: String,
    /// P-256 public key in PEM SubjectPublicKeyInfo.
    pub public_key: String,
    /// Base64 DER ECDSA-SHA256 signature over the token's UTF-8 bytes.
    pub signature: String,
    /// `secure-enclave` or `software`, as the app declares it.
    pub kind: DeviceKind,
    pub name: String,
    /// Only with `secure-enclave`, from a device that supports App Attest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<AppAttestation>,
}

/// What `DCAppAttestService.attestKey` returned, over
/// SHA-256 of [`pairing_client_data`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppAttestation {
    /// As `generateKey` returns it: base64 of SHA-256 of the attested key.
    pub key_id: String,
    /// The CBOR attestation object, base64.
    pub object: String,
}

/// What the app attests when it pairs: the pairing token and the id
/// of the key that will sign its receipts. The token is single use, so the
/// attestation cannot be replayed for another pairing or another key.
pub fn pairing_client_data(token: &str, device: &str) -> Vec<u8> {
    format!("io.github.c2pa-thesis.pair.v2\n{token}\n{device}").into_bytes()
}

/// The TLS listener's addresses and the pin of its key.
#[derive(Clone, Debug)]
pub struct Lan {
    /// `https://<lan-ip>:<port>`, one per address.
    pub urls: Vec<String>,
    /// SHA-256 of the SubjectPublicKeyInfo DER, hex.
    pub pin: String,
}

/// The addresses the pairing payload names: `extra` first, then one per
/// interface address. `extra` is for addresses no interface carries, like a
/// cloud instance's public IP behind NAT. The app pins the key instead of
/// checking the host name, so any host that reaches the listener works.
pub fn app_urls(addresses: &[Ipv4Addr], port: u16, extra: &[String]) -> Result<Vec<String>> {
    let mut urls = Vec::with_capacity(extra.len() + addresses.len());
    for url in extra {
        let host = url
            .strip_prefix("https://")
            .and_then(|rest| rest.split(['/', ':']).next())
            .unwrap_or_default();
        ensure!(
            !host.is_empty() && !url.contains(char::is_whitespace),
            "app URL {url:?} is not https://<host>[:port]"
        );
        urls.push(url.trim_end_matches('/').to_string());
    }
    urls.extend(
        addresses
            .iter()
            .map(|address| format!("https://{address}:{port}")),
    );
    let mut seen = HashSet::new();
    urls.retain(|url| seen.insert(url.clone()));
    Ok(urls)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamDigests {
    #[serde(rename = "proving.key")]
    pub proving_key: String,
    #[serde(rename = "circuit.r1cs")]
    pub circuit: String,
}

/// The pairing payload, what `GET /api/v2/pairing` returns.
/// Field order is the wire order.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppQr {
    pub v: u32,
    pub urls: Vec<String>,
    pub pin: String,
    pub token: String,
    pub params: ParamDigests,
}

/// A capture from the app, which proved the location on the phone. It
/// carries no secrets.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofUpload {
    /// Base64 PNG of the original the device fingerprinted, up to 2^19 pixels.
    pub original_png: String,
    pub receipt: Receipt,
    pub cell: String,
    pub resolution: u8,
    pub crop: Rect,
    #[serde(default)]
    pub turn: Turn,
    pub accuracy_meters: Option<f64>,
    pub location_proof: PhoneProof,
    #[serde(default)]
    pub location: Option<LocationSource>,
}

/// The base64 Groth16 proof, or the `{envelope, proof}` the Go library
/// returns. The envelope, when present, must be the receipt's.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PhoneProof {
    Proof(String),
    WithEnvelope(LocationProof),
}

#[derive(Serialize, Deserialize)]
pub struct Accepted {
    pub id: String,
    pub dir: PathBuf,
}

/// Where a capture is on its way from upload to a verified file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Stored, not published.
    Stored,
    /// Published by an earlier run; not checked by this one.
    Published,
    /// Waiting for another capture's proof to finish.
    Queued,
    Publishing,
    Verifying,
    /// Published, and every reader check passed.
    Accepted,
    /// Published, and a reader check refused it.
    Rejected,
    /// Publishing stopped with an error.
    Failed,
}

impl Phase {
    pub fn is_running(self) -> bool {
        matches!(self, Phase::Queued | Phase::Publishing | Phase::Verifying)
    }
}

/// The public view of one capture: nothing of the original, the coordinate or
/// the salt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub id: String,
    pub phase: Phase,
    /// Key id of the device that signed the receipt.
    pub device: String,
    /// What kind of key that is, when known.
    pub device_kind: Option<DeviceKind>,
    /// The App Attest environment, when the key paired with an attestation
    /// that verified.
    pub device_attested: Option<String>,
    pub captured_at: String,
    /// The original's size, from the signed fingerprint.
    pub original: Size,
    pub capture: Summary,
    /// Publish stages, then reader checks, each as `--json` prints it.
    pub events: Vec<Value>,
    /// Why publishing failed, or which check refused the file.
    pub error: Option<String>,
    /// The joint statement, once every check passed.
    pub claim: Option<Value>,
    /// Whether `signed.png` can be downloaded.
    pub published: bool,
}

/// What a reader learns from a file: each check as it ran, then the verdict.
#[derive(Serialize)]
pub struct Report {
    pub events: Vec<Value>,
    pub verdict: Verdict,
}

impl Server {
    pub fn new(workspace: Workspace, captures: PathBuf) -> Self {
        let laptop = workspace.device_key().and_then(|key| key.id()).ok();
        Self {
            workspace,
            captures,
            pairing: Mutex::new(Pairing::new(PAIRING_TTL)),
            laptop,
            lan: None,
            params: Mutex::new(None),
            publishes: false,
            jobs: Mutex::new(HashMap::new()),
            prover: Mutex::new(()),
            on_change: None,
            attest: AttestPolicy {
                app_id: None,
                required: false,
                root: app_attest::apple_root(),
            },
            registration: None,
        }
    }

    /// Checks App Attest attestations against `app_id` (Team ID, a period,
    /// the bundle id). With `required`, a `secure-enclave` pairing without
    /// one is refused.
    pub fn app_attest(mut self, app_id: Option<String>, required: bool) -> Result<Self> {
        if let Some(app_id) = &app_id {
            let team = app_id.split('.').next().unwrap_or_default();
            ensure!(
                team.len() == 10
                    && team.chars().all(|c| c.is_ascii_alphanumeric())
                    && app_id.len() > 11,
                "the App ID is the 10-character Team ID, a period and the bundle id, not {app_id}"
            );
        }
        ensure!(
            app_id.is_some() || !required,
            "requiring App Attest needs the App ID (--app-id)"
        );
        self.attest.app_id = app_id;
        self.attest.required = required;
        Ok(self)
    }

    /// Trusts another App Attest root instead of Apple's. Only for tests.
    #[doc(hidden)]
    pub fn app_attest_root(mut self, root: Vec<u8>) -> Self {
        self.attest.root = root;
        self
    }

    /// Lets phones register through `/api/v2/register` without pairing.
    /// Needs the App ID, from [`Server::app_attest`].
    pub fn registration(mut self, registration: Registration) -> Result<Self> {
        ensure!(
            self.attest.app_id.is_some(),
            "open registration needs the App ID (--app-id)"
        );
        self.registration = Some(registration);
        Ok(self)
    }

    /// Publishes and verifies every accepted upload in the background.
    pub fn publishing(mut self) -> Self {
        self.publishes = true;
        self
    }

    /// Lets the app pair over the TLS listener described by `lan`.
    pub fn lan(mut self, lan: Lan) -> Self {
        self.lan = Some(lan);
        self
    }

    /// How long an app pairing token lives, shorter in tests.
    pub fn pairing_ttl(self, ttl: Duration) -> Self {
        *self.pairing() = Pairing::new(ttl);
        self
    }

    /// Called whenever a capture changes phase.
    pub fn on_change(mut self, listener: impl Fn(&Status) + Send + Sync + 'static) -> Self {
        self.on_change = Some(Box::new(listener));
        self
    }

    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/api/v2/pairing", get(app_pairing))
            .route("/api/v2/pair", post(app_pair))
            .route("/api/v2/server", get(server_info))
            .route("/api/v2/challenge", post(challenge))
            .route("/api/v2/register", post(register))
            .route("/api/v2/captures", post(proof_upload))
            .route("/api/params/location/{file}", get(params))
            .route("/api/devices/{id}", get(device))
            .route("/api/cells/{cell}", get(outline))
            .route("/api/captures/{id}", get(status))
            .route("/api/captures/{id}/signed.png", get(signed))
            .route("/api/verify", post(verify))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(self)
            // The app polls a capture's status; a cached answer would go stale.
            .layer(SetResponseHeaderLayer::if_not_present(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            ))
    }

    /// The app's pairing payload and the seconds until its token expires.
    /// An expired token is replaced here, so the payload always holds one
    /// that works.
    pub fn app_qr(&self) -> Result<(AppQr, u64)> {
        let lan = self
            .lan
            .as_ref()
            .context("the TLS listener for the app is not running")?;
        let params = self.param_digests()?;
        let (token, expires_in) = self.pairing().current();
        Ok((
            AppQr {
                v: 1,
                urls: lan.urls.clone(),
                pin: lan.pin.clone(),
                token,
                params,
            },
            expires_in.as_secs(),
        ))
    }

    fn app_pair(&self, request: AppPairRequest) -> Result<Paired> {
        ensure!(
            matches!(
                request.kind,
                DeviceKind::SecureEnclave | DeviceKind::Software
            ),
            "kind must be secure-enclave or software"
        );
        let key = parse_public_key(&request.public_key)?;
        let checked = match possesses(&key, &request.signature, &request.token) {
            false => Err("the signature over the token does not match the public key".to_string()),
            true => self.check_attestation(&request, &key_id(&key)?),
        };
        // A failed check keeps the token, like a wrong signature.
        self.pairing().redeem(
            &request.token,
            checked.as_ref().map(drop).map_err(Clone::clone),
        )?;
        let attestation = checked.map_err(|error| anyhow!(error))?;
        let note = (request.attestation.is_some() && attestation.is_none()).then(|| {
            "this laptop does not check App Attest; start provenance serve with --app-id"
                .to_string()
        });
        let info = DeviceInfo {
            kind: request.kind,
            name: device_name(&request.name),
            paired_at: capture::now()?,
            attestation,
        };
        let device = self.workspace.devices().add(&key, &info)?;
        Ok(Paired {
            device,
            kind: Some(info.shown()),
            note,
        })
    }

    /// The verified attestation, or none when the pairing carried none or
    /// this laptop has no App ID to check it against.
    fn check_attestation(
        &self,
        request: &AppPairRequest,
        device: &str,
    ) -> Result<Option<Attested>, String> {
        let secure_enclave = request.kind == DeviceKind::SecureEnclave;
        let Some(sent) = &request.attestation else {
            return match self.attest.required && secure_enclave {
                true => Err("this laptop requires App Attest for a secure-enclave key, and the pairing carried no attestation".to_string()),
                false => Ok(None),
            };
        };
        if !secure_enclave {
            return Err(
                "only a secure-enclave key pairs with an App Attest attestation".to_string(),
            );
        }
        let Some(app_id) = &self.attest.app_id else {
            return Ok(None);
        };
        let verified =
            self.verify_attestation(sent, app_id, &pairing_client_data(&request.token, device))?;
        attested(app_id, &sent.key_id, &verified, None).map(Some)
    }

    /// Steps 1 to 11 of Apple's "Verify the attestation", over SHA-256 of
    /// `client_data`.
    fn verify_attestation(
        &self,
        sent: &AppAttestation,
        app_id: &str,
        client_data: &[u8],
    ) -> Result<app_attest::Attestation, String> {
        let key_id = BASE64
            .decode(&sent.key_id)
            .map_err(|_| "the App Attest key id is not base64".to_string())?;
        let object = BASE64
            .decode(&sent.object)
            .map_err(|_| "the App Attest attestation is not base64".to_string())?;
        let client_data_hash = Sha256::digest(client_data);
        app_attest::verify_with_root(
            &object,
            &app_attest::Expected {
                app_id,
                key_id: &key_id,
                client_data_hash: &client_data_hash,
            },
            unix_now(),
            &self.attest.root,
        )
        .map_err(|error| format!("the App Attest attestation does not verify: {error}"))
    }

    /// Trusts a phone that registered with a challenge from
    /// [`Registration::challenge`], without pairing.
    fn register(&self, request: RegisterRequest) -> Result<Paired> {
        let registration = self
            .registration
            .as_ref()
            .context("this server does not register devices")?;
        // Spent on the first attempt, whatever its outcome.
        ensure!(
            registration.take(&request.challenge),
            "the challenge is unknown, used or expired; ask for a new one"
        );
        ensure!(
            request.kind == DeviceKind::SecureEnclave,
            "only a secure-enclave key registers"
        );
        let key = parse_public_key(&request.public_key)?;
        ensure!(
            possesses(&key, &request.signature, &request.challenge),
            "the signature over the challenge does not match the public key"
        );
        let device = key_id(&key)?;
        let app_id = self
            .attest
            .app_id
            .as_deref()
            .context("registration needs the App ID")?;
        let sent = &request.attestation;
        let verified = self
            .verify_attestation(
                sent,
                app_id,
                &registration_client_data(&request.challenge, &device),
            )
            .map_err(|error| anyhow!(error))?;
        registration
            .check_category(&verified)
            .map_err(|error| anyhow!(error))?;
        // "make sure that the public key doesn't already have an association
        // with another user" (Validating apps..., Store the public key and receipt).
        let devices = self.workspace.devices();
        let reused = devices.list()?.into_iter().any(|other| {
            other.id != device
                && other
                    .info
                    .and_then(|info| info.attestation)
                    .is_some_and(|attested| attested.key_id == sent.key_id)
        });
        ensure!(
            !reused,
            "this App Attest key already registered another receipt key"
        );
        let risk_metric = registration
            .risk_metric(app_id, &verified, unix_now())
            .map_err(|error| anyhow!(error))?;
        let info = DeviceInfo {
            kind: DeviceKind::SecureEnclave,
            name: device_name(&request.name),
            paired_at: capture::now()?,
            attestation: Some(
                attested(app_id, &sent.key_id, &verified, risk_metric)
                    .map_err(|error| anyhow!(error))?,
            ),
        };
        let device = devices.add(&key, &info)?;
        Ok(Paired {
            device,
            kind: Some(info.shown()),
            note: risk_metric
                .is_none()
                .then(|| "this server does not check Apple's risk metric".to_string()),
        })
    }

    /// `GET /api/v2/server`.
    fn server_info(&self) -> Result<ServerInfo> {
        let lan = self
            .lan
            .as_ref()
            .context("the TLS listener for the app is not running")?;
        Ok(ServerInfo {
            v: 1,
            urls: lan.urls.clone(),
            params: self.param_digests()?,
            registration: self.registration.is_some(),
        })
    }

    fn pairing(&self) -> MutexGuard<'_, Pairing> {
        self.pairing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn param_digests(&self) -> Result<ParamDigests> {
        let mut cached = self.params.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(digests) = cached.as_ref() {
            return Ok(digests.clone());
        }
        let dir = self.workspace.location_tool().params().to_path_buf();
        let digest = |file: &str| -> Result<String> {
            let path = dir.join(file);
            let mut reader = fs::File::open(&path).with_context(|| {
                format!("reading {}; run `provenance setup` first", path.display())
            })?;
            let mut hasher = Sha256::new();
            std::io::copy(&mut reader, &mut hasher)?;
            Ok(hex::encode(hasher.finalize()))
        };
        let digests = ParamDigests {
            proving_key: digest(PROVER_FILES[0])?,
            circuit: digest(PROVER_FILES[1])?,
        };
        *cached = Some(digests.clone());
        Ok(digests)
    }

    fn is_trusted(&self, device: &str) -> Result<bool> {
        ensure!(
            !device.is_empty() && device.chars().all(|c| c.is_ascii_hexdigit()),
            "a device id is hex"
        );
        Ok(self.workspace.devices().is_trusted(device))
    }

    /// What kind of key signed a capture: the sidecar's, or for a key without
    /// one, a guess from how the capture was made. The laptop's key is known
    /// either way, as `devices` knows it.
    fn device_kind(&self, device: &str, source: Source) -> Option<DeviceKind> {
        if let Some(info) = self.workspace.devices().info(device) {
            return Some(info.kind);
        }
        if self.laptop.as_deref() == Some(device) {
            return Some(DeviceKind::Laptop);
        }
        match source {
            Source::Simulated => Some(DeviceKind::Laptop),
            Source::Phone => Some(DeviceKind::Browser),
        }
    }

    /// The original, once the receipt signature and its fingerprint check out.
    /// The signature goes first: fingerprinting is seconds of work that an
    /// unauthenticated request should not get for free.
    fn signed_original(&self, original_png: &str, receipt: &Receipt) -> Result<RgbImage> {
        receipt.verify(&TrustedKeys::load(&self.workspace.trusted_keys_dir())?)?;
        if let Some(registration) = &self.registration {
            registration.admit_upload(&receipt.device)?;
        }
        let png = BASE64
            .decode(original_png)
            .context("original_png is not base64")?;
        let original = image::decode_png(&png)?;
        ensure!(
            Fingerprint::of(&original)? == receipt.fingerprint,
            "the fingerprint does not match the pixels"
        );
        Ok(original)
    }

    /// Checks an upload from the app, which carries a location proof instead
    /// of secrets, and stores it.
    fn accept_proof(self: &Arc<Self>, upload: ProofUpload) -> Result<Accepted> {
        let original = self.signed_original(&upload.original_png, &upload.receipt)?;
        check_resolution(upload.resolution)?;
        upload.crop.check(original.size())?;
        let tool = self.workspace.location_tool();
        let region = tool.region(&upload.cell)?;
        ensure!(
            region.resolution == upload.resolution,
            "cell {} is at resolution {}, not {}",
            upload.cell,
            region.resolution,
            upload.resolution
        );
        let envelope = &upload.receipt.envelope;
        let proof = match upload.location_proof {
            PhoneProof::Proof(proof) => LocationProof {
                envelope: envelope.clone(),
                proof,
            },
            PhoneProof::WithEnvelope(proof) => {
                ensure!(
                    &proof.envelope == envelope,
                    "the location proof is for envelope {}, not the receipt's {envelope}",
                    proof.envelope
                );
                proof
            }
        };
        tool.verify(&upload.cell, envelope, &proof.proof).context(
            "the location proof does not verify for the receipt's envelope and this cell",
        )?;
        self.store(Capture {
            original,
            witness: Witness::Proof(proof),
            receipt: upload.receipt,
            summary: Summary {
                source: Source::Phone,
                cell: upload.cell,
                resolution: upload.resolution,
                crop: upload.crop,
                turn: upload.turn,
                accuracy_meters: upload.accuracy_meters,
                location: upload.location,
            },
        })
    }

    fn store(self: &Arc<Self>, capture: Capture) -> Result<Accepted> {
        let id = capture_id(&capture.receipt);
        let dir = self.captures.join(&id);
        ensure!(!dir.exists(), "capture {id} already exists");
        if self.publishes && self.registration.is_some() {
            let running = self
                .jobs()
                .values()
                .filter(|status| status.phase.is_running())
                .count();
            if running >= MAX_QUEUED {
                return Err(TooMany(format!(
                    "{running} captures are waiting for a proof; try again in a few minutes"
                ))
                .into());
            }
        }
        capture.write(&dir)?;
        if self.publishes {
            self.start(&id).map_err(|rejection| rejection.error)?;
        }
        Ok(Accepted { id, dir })
    }

    /// The capture directory for `id`, refusing anything that is not one.
    fn dir(&self, id: &str) -> Result<PathBuf, ApiError> {
        let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let dir = self.captures.join(id);
        match valid && dir.join("receipt.json").exists() {
            true => Ok(dir),
            false => Err(ApiError::not_found(format!("no capture {id}"))),
        }
    }

    fn status(&self, id: &str) -> Result<Status, ApiError> {
        if let Some(status) = self.jobs().get(id) {
            return Ok(status.clone());
        }
        let dir = self.dir(id)?;
        let (receipt, capture) = Capture::read_public(&dir)?;
        let published = dir.join("signed.png").exists();
        Ok(Status {
            id: id.to_string(),
            phase: if published {
                Phase::Published
            } else {
                Phase::Stored
            },
            device_kind: self.device_kind(&receipt.device, capture.source),
            device_attested: self
                .workspace
                .devices()
                .info(&receipt.device)
                .and_then(|info| info.attestation)
                .map(|attested| attested.environment),
            device: receipt.device,
            captured_at: receipt.captured_at,
            original: receipt.fingerprint.size,
            capture,
            events: Vec::new(),
            error: None,
            claim: None,
            published,
        })
    }

    /// Queues `id` for publishing on a thread of its own.
    fn start(self: &Arc<Self>, id: &str) -> Result<Status, ApiError> {
        let mut status = self.status(id)?;
        if status.phase.is_running() {
            return Err(anyhow!("capture {id} is already being published").into());
        }
        status.phase = Phase::Queued;
        status.events.clear();
        status.error = None;
        status.claim = None;
        self.jobs().insert(id.to_string(), status.clone());
        self.notify(&status);

        let server = Arc::clone(self);
        let id = id.to_string();
        thread::spawn(move || server.publish(&id));
        Ok(status)
    }

    fn publish(&self, id: &str) {
        let _turn = self.prover.lock().unwrap_or_else(PoisonError::into_inner);
        self.change(id, |status| status.phase = Phase::Publishing);
        let outcome = (|| -> Result<Verdict> {
            let dir = self.captures.join(id);
            let capture = Capture::read(&dir)?;
            let signed = publish::run(&self.workspace, &capture, &dir, &mut |event| {
                self.change(id, |status| status.events.push(event_json(&event)))
            })?;
            self.change(id, |status| {
                status.phase = Phase::Verifying;
                status.published = true;
            });
            Ok(self.workspace.verifier()?.verify(
                &signed,
                Some(&capture.summary.cell),
                &mut |event| self.change(id, |status| status.events.push(event_json(&event))),
            ))
        })();
        self.change(id, |status| match outcome {
            Ok(verdict) => match verdict.rejected {
                Some(step) => {
                    status.phase = Phase::Rejected;
                    status.error = Some(format!("{}: {}", step.check.title(), step.detail));
                }
                None => {
                    status.phase = Phase::Accepted;
                    status.claim = verdict.claim.as_ref().map(event_json);
                }
            },
            Err(error) => {
                status.phase = Phase::Failed;
                status.error = Some(format!("{error:#}"));
            }
        });
    }

    fn change(&self, id: &str, update: impl FnOnce(&mut Status)) {
        let mut jobs = self.jobs();
        let Some(status) = jobs.get_mut(id) else {
            return;
        };
        let before = status.phase;
        update(status);
        if status.phase != before {
            let status = status.clone();
            drop(jobs);
            self.notify(&status);
        }
    }

    fn notify(&self, status: &Status) {
        if let Some(listener) = &self.on_change {
            listener(status);
        }
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<String, Status>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the reader checks on `png`, as `provenance verify` would.
    fn verify(&self, png: &[u8]) -> Result<Report> {
        let mut file = tempfile::Builder::new().suffix(".png").tempfile()?;
        file.write_all(png)?;
        let mut events = Vec::new();
        let verdict = self
            .workspace
            .verifier()?
            .verify(file.path(), None, &mut |event| {
                events.push(event_json(&event))
            });
        Ok(Report { events, verdict })
    }
}

fn event_json(event: &impl Serialize) -> Value {
    serde_json::to_value(event).expect("events serialize")
}

/// Capture time, then a prefix of the fingerprint digest: sortable, and
/// distinct for two captures in the same second.
fn capture_id(receipt: &Receipt) -> String {
    let time: String = receipt
        .captured_at
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("{time}-{}", &receipt.fingerprint_digest()[..8])
}

/// Serves `router` on localhost until the process ends, and on every
/// address with TLS when `tls` gives a config and a port.
pub fn run(router: Router, port: u16, tls: Option<(Arc<rustls::ServerConfig>, u16)>) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("binding port {port}"))?;
        let plain = axum::serve(
            listener,
            router
                .clone()
                .into_make_service_with_connect_info::<SocketAddr>(),
        );
        let Some((config, tls_port)) = tls else {
            return plain.await.context("serving");
        };
        let secure = async move {
            axum_server::bind_rustls(
                SocketAddr::from(([0, 0, 0, 0], tls_port)),
                axum_server::tls_rustls::RustlsConfig::from_config(config),
            )
            .serve(router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .with_context(|| format!("serving TLS on port {tls_port}"))
        };
        let plain = async { plain.await.context("serving") };
        tokio::try_join!(plain, secure).map(drop)
    })
}

/// A request made on the laptop itself. One that came through the tunnel
/// names the tunnel's host and carries X-Forwarded-For, even though it
/// arrives from 127.0.0.1 like a local one. One that came over the local
/// network arrives from another address, whatever Host it names.
pub struct Local;

impl<S: Send + Sync> FromRequestParts<S> for Local {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        // Both listeners record the peer. A router served without it (a test
        // calling it directly) can only be reached from this process.
        let from_loopback = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .map_or(true, |ConnectInfo(peer)| peer.ip().is_loopback());
        match from_loopback && is_local(parts) {
            true => Ok(Local),
            false => Err(ApiError {
                status: StatusCode::FORBIDDEN,
                error: anyhow!("only the laptop running provenance serve can open this"),
            }),
        }
    }
}

/// A request that did not come through the tunnel: from the local network,
/// or from this laptop (the Simulator). App pairing asks for it, so refused
/// attempts from the internet cannot replace the current token.
pub struct Direct;

impl<S: Send + Sync> FromRequestParts<S> for Direct {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let from_loopback = ConnectInfo::<SocketAddr>::from_request_parts(parts, state)
            .await
            .map_or(true, |ConnectInfo(peer)| peer.ip().is_loopback());
        // The tunnel always forwards a Host; only a test omits it.
        let named = parts.headers.contains_key(header::HOST) || parts.uri.authority().is_some();
        let tunneled = parts.headers.contains_key("x-forwarded-for")
            || (from_loopback && named && !is_local(parts));
        match tunneled {
            false => Ok(Direct),
            true => Err(ApiError {
                status: StatusCode::FORBIDDEN,
                error: anyhow!(
                    "the app pairs over the local network or on this laptop, not through the tunnel"
                ),
            }),
        }
    }
}

fn is_local(parts: &Parts) -> bool {
    // HTTP/2, which the TLS listener offers, names the host in :authority
    // and sends no Host header.
    let host = parts
        .headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| parts.uri.authority().map(|authority| authority.as_str()))
        .unwrap_or_default();
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    !parts.headers.contains_key("x-forwarded-for") && matches!(name, "localhost" | "127.0.0.1")
}

type ApiResult<T> = std::result::Result<Json<T>, ApiError>;

/// [`Json`], with a body that does not parse answered as `{"error": "..."}`
/// like every other failure, keeping axum's status.
pub struct JsonBody<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(JsonBody(value)),
            Err(rejection) => Err(ApiError {
                status: rejection.status(),
                error: anyhow!(rejection.body_text()),
            }),
        }
    }
}

/// [`Bytes`], with a body over the limit answered as `{"error": "..."}`.
pub struct RawBody(Bytes);

impl<S: Send + Sync> FromRequest<S> for RawBody {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Bytes::from_request(request, state).await {
            Ok(bytes) => Ok(RawBody(bytes)),
            Err(rejection) => Err(ApiError {
                status: rejection.status(),
                error: anyhow!(rejection.body_text()),
            }),
        }
    }
}

/// The bare pairing payload, for the Simulator, which reaches this laptop's
/// 127.0.0.1.
async fn app_pairing(_: Local, State(server): State<Arc<Server>>) -> Result<Response, ApiError> {
    let (qr, expires_in) = blocking(move || server.app_qr()).await?;
    Ok((
        [
            (
                header::HeaderName::from_static(EXPIRES_IN),
                header::HeaderValue::from(expires_in),
            ),
            (
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            ),
        ],
        Json(qr),
    )
        .into_response())
}

async fn app_pair(
    _: Direct,
    State(server): State<Arc<Server>>,
    JsonBody(request): JsonBody<AppPairRequest>,
) -> ApiResult<Paired> {
    Ok(Json(server.app_pair(request)?))
}

async fn server_info(State(server): State<Arc<Server>>) -> ApiResult<ServerInfo> {
    Ok(Json(blocking(move || server.server_info()).await?))
}

async fn challenge(State(server): State<Arc<Server>>) -> ApiResult<Challenge> {
    match &server.registration {
        Some(registration) => Ok(Json(registration.challenge()?)),
        None => Err(not_registering()),
    }
}

async fn register(
    State(server): State<Arc<Server>>,
    JsonBody(request): JsonBody<RegisterRequest>,
) -> ApiResult<Paired> {
    if server.registration.is_none() {
        return Err(not_registering());
    }
    // Apple's risk metric is a network call.
    Ok(Json(blocking(move || server.register(request)).await?))
}

fn not_registering() -> ApiError {
    ApiError::not_found(
        "this server does not register devices; pair with a token from /api/v2/pairing instead"
            .to_string(),
    )
}

async fn proof_upload(
    State(server): State<Arc<Server>>,
    JsonBody(upload): JsonBody<ProofUpload>,
) -> ApiResult<Accepted> {
    Ok(Json(blocking(move || server.accept_proof(upload)).await?))
}

/// The public parameters the app proves with, streamed, with range requests.
async fn params(
    State(server): State<Arc<Server>>,
    UrlPath(file): UrlPath<String>,
    request: Request,
) -> Result<Response, ApiError> {
    if !PROVER_FILES.contains(&file.as_str()) {
        return Err(ApiError::not_found(format!("no parameter file {file}")));
    }
    let path = server.workspace.location_tool().params().join(&file);
    if !path.exists() {
        return Err(ApiError::not_found(format!(
            "{file} is not there; run `provenance setup`"
        )));
    }
    let mut response = ServeFile::new(path)
        .oneshot(request)
        .await
        .map(|response| response.map(Body::new))
        .context("serving a parameter file")?;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/octet-stream"),
    );
    Ok(response)
}

async fn device(
    State(server): State<Arc<Server>>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Value> {
    Ok(Json(json!({ "trusted": server.is_trusted(&id)? })))
}

async fn outline(
    State(server): State<Arc<Server>>,
    UrlPath(cell): UrlPath<String>,
) -> ApiResult<Outline> {
    Ok(Json(
        blocking(move || server.workspace.location_tool().outline(&cell)).await?,
    ))
}

async fn status(
    State(server): State<Arc<Server>>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Status> {
    Ok(Json(server.status(&id)?))
}

async fn signed(
    State(server): State<Arc<Server>>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, ApiError> {
    png(&server.dir(&id)?.join("signed.png"))
}

async fn verify(State(server): State<Arc<Server>>, RawBody(body): RawBody) -> ApiResult<Report> {
    Ok(Json(blocking(move || server.verify(&body)).await?))
}

fn png(path: &Path) -> Result<Response, ApiError> {
    let bytes = fs::read(path)
        .map_err(|_| ApiError::not_found(format!("{} is not there yet", shown(path))))?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

fn shown(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// The location tool and the fingerprint take seconds; keep them off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("a request worker panicked")?
}

/// The app's pairing token: single use, short lived, and replaced after
/// [`PAIRING_ATTEMPTS`] refused attempts, so a token seen over a shoulder or
/// guessed at cannot be tried for long.
struct Pairing {
    token: String,
    issued: Instant,
    ttl: Duration,
    /// Refused attempts since the token was last replaced for them.
    failures: u32,
}

impl Pairing {
    fn new(ttl: Duration) -> Self {
        Self {
            token: random_token(),
            issued: Instant::now(),
            ttl,
            failures: 0,
        }
    }

    fn rotate(&mut self) {
        self.token = random_token();
        self.issued = Instant::now();
    }

    fn expired(&self) -> bool {
        self.issued.elapsed() >= self.ttl
    }

    /// The token to show, and how long it has left.
    fn current(&mut self) -> (String, Duration) {
        if self.expired() {
            self.rotate();
        }
        (
            self.token.clone(),
            self.ttl.saturating_sub(self.issued.elapsed()),
        )
    }

    /// Spends the token when it is the current one, unexpired, and `check`
    /// passed (possession of the key, and the attestation if any). Anything
    /// else counts as a refused attempt.
    fn redeem(&mut self, token: &str, check: Result<(), String>) -> Result<()> {
        let matches = equal_in_constant_time(token.as_bytes(), self.token.as_bytes());
        let reason = match (matches, self.expired(), check) {
            (true, false, Ok(())) => {
                self.rotate();
                return Ok(());
            }
            (false, _, _) => {
                "the pairing token is wrong or was used already; fetch a new one from /api/v2/pairing".to_string()
            }
            (true, true, _) => "the pairing token expired; fetch a new one from /api/v2/pairing".to_string(),
            (true, false, Err(reason)) => reason,
        };
        self.failures += 1;
        if self.failures >= PAIRING_ATTEMPTS {
            self.failures = 0;
            self.rotate();
        }
        bail!(reason)
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Whether `signature` (base64 DER) is `key`'s over `message`.
fn possesses(key: &VerifyingKey, signature: &str, message: &str) -> bool {
    BASE64
        .decode(signature)
        .ok()
        .and_then(|der| Signature::from_der(&der).ok())
        .is_some_and(|signature| key.verify(message.as_bytes(), &signature).is_ok())
}

/// What the sidecar records of a verified attestation.
fn attested(
    app_id: &str,
    key_id: &str,
    verified: &app_attest::Attestation,
    risk_metric: Option<u32>,
) -> Result<Attested, String> {
    Ok(Attested {
        environment: verified.environment.as_str().to_string(),
        app_id: app_id.to_string(),
        key_id: key_id.to_string(),
        validation_category: verified.validation_category,
        bundle_version: verified.bundle_version.clone(),
        verified_at: capture::now().map_err(|error| error.to_string())?,
        risk_metric,
    })
}

fn equal_in_constant_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// The name the app gave, as `devices` shows it.
fn device_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    match name.is_empty() {
        true => "phone".to_string(),
        false => name,
    }
}

/// Every failure is the client's problem to read, as `{"error": "..."}`.
pub struct ApiError {
    status: StatusCode,
    error: anyhow::Error,
}

impl ApiError {
    fn not_found(message: String) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            error: anyhow!(message),
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(error: E) -> Self {
        let error = error.into();
        let status = match error.is::<TooMany>() {
            true => StatusCode::TOO_MANY_REQUESTS,
            false => StatusCode::BAD_REQUEST,
        };
        Self { status, error }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": format!("{:#}", self.error) });
        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_spent_once() {
        let mut pairing = Pairing::new(PAIRING_TTL);
        let (token, left) = pairing.current();
        assert_eq!(token.len(), 32);
        assert!(left <= PAIRING_TTL);
        pairing.redeem(&token, Ok(())).unwrap();
        let error = pairing.redeem(&token, Ok(())).unwrap_err();
        assert!(error.to_string().contains("used already"), "{error}");
        assert_ne!(pairing.current().0, token);
    }

    #[test]
    fn a_token_without_possession_is_refused_and_kept() {
        let mut pairing = Pairing::new(PAIRING_TTL);
        let (token, _) = pairing.current();
        let error = pairing
            .redeem(
                &token,
                Err("the signature over the token does not match".to_string()),
            )
            .unwrap_err();
        assert!(error.to_string().contains("signature"), "{error}");
        pairing.redeem(&token, Ok(())).unwrap();
    }

    #[test]
    fn an_expired_token_is_refused_and_replaced() {
        let mut pairing = Pairing::new(Duration::ZERO);
        let token = pairing.token.clone();
        let error = pairing.redeem(&token, Ok(())).unwrap_err();
        assert!(error.to_string().contains("expired"), "{error}");
        assert_ne!(pairing.current().0, token);
    }

    #[test]
    fn five_refusals_replace_the_token() {
        let mut pairing = Pairing::new(PAIRING_TTL);
        let (token, _) = pairing.current();
        for _ in 1..PAIRING_ATTEMPTS {
            assert!(pairing.redeem("00", Ok(())).is_err());
            assert_eq!(pairing.current().0, token);
        }
        assert!(pairing.redeem("00", Ok(())).is_err());
        let (replaced, _) = pairing.current();
        assert_ne!(replaced, token);
        assert!(pairing.redeem(&token, Ok(())).is_err());
        pairing.redeem(&replaced, Ok(())).unwrap();
    }

    mod attest {
        use app_attest::testing::{Forge, Options};
        use p256::{
            ecdsa::{signature::Signer, SigningKey},
            pkcs8::{EncodePublicKey, LineEnding},
        };

        use super::*;

        const APP_ID: &str = "ABCDE12345.io.github.c2pa-thesis.capture";

        struct Phone {
            key: SigningKey,
            device: String,
        }

        impl Phone {
            fn new() -> Self {
                let key = SigningKey::random(&mut OsRng);
                let device = key_id(key.verifying_key()).unwrap();
                Self { key, device }
            }

            fn request(
                &self,
                token: &str,
                kind: DeviceKind,
                attestation: Option<AppAttestation>,
            ) -> AppPairRequest {
                let signature: Signature = self.key.sign(token.as_bytes());
                AppPairRequest {
                    token: token.to_string(),
                    public_key: self
                        .key
                        .verifying_key()
                        .to_public_key_pem(LineEnding::LF)
                        .unwrap(),
                    signature: BASE64.encode(signature.to_der()),
                    kind,
                    name: "Test iPhone".to_string(),
                    attestation,
                }
            }
        }

        /// An attestation over `client_data`, as the app would send it.
        fn attest(forge: &Forge, client_data: &[u8]) -> AppAttestation {
            let forged = forge.attest(&Options::new(APP_ID, &Sha256::digest(client_data)));
            AppAttestation {
                key_id: BASE64.encode(&forged.key_id),
                object: BASE64.encode(&forged.object),
            }
        }

        fn server(
            home: &std::path::Path,
            forge: &Forge,
            app_id: Option<&str>,
            required: bool,
        ) -> Server {
            fs::create_dir_all(home.join("trusted")).unwrap();
            Server::new(Workspace::new(home), home.join("captures"))
                .app_attest(app_id.map(str::to_string), required)
                .unwrap()
                .app_attest_root(forge.root().to_vec())
        }

        fn current_token(server: &Server) -> String {
            server.pairing().current().0
        }

        #[test]
        fn client_data_is_fixed() {
            // Pinned in the app's tests too (ProvenanceCaptureTests).
            let data = pairing_client_data("0123456789abcdef0123456789abcdef", &"ab".repeat(32));
            assert_eq!(
                hex::encode(Sha256::digest(data)),
                "16506113a77c759bbec2f3084dd656b07268fbf4f5df890834bf3aa7f92981bc"
            );
        }

        #[test]
        fn an_attested_key_is_recorded() {
            let home = tempfile::tempdir().unwrap();
            let forge = Forge::new();
            let server = server(home.path(), &forge, Some(APP_ID), true);
            let phone = Phone::new();
            let token = current_token(&server);
            let attestation = attest(&forge, &pairing_client_data(&token, &phone.device));
            let key_id = attestation.key_id.clone();
            let paired = server
                .app_pair(phone.request(&token, DeviceKind::SecureEnclave, Some(attestation)))
                .unwrap();
            assert_eq!(paired.device, phone.device);
            assert_eq!(
                paired.kind.as_deref(),
                Some("attested: secure-enclave (development)")
            );
            assert!(paired.note.is_none());
            let info = server.workspace.devices().info(&phone.device).unwrap();
            let attested = info.attestation.unwrap();
            assert_eq!(attested.environment, "development");
            assert_eq!(attested.app_id, APP_ID);
            assert_eq!(attested.key_id, key_id);
            assert_eq!(attested.validation_category, Some(3));
        }

        #[test]
        fn an_attestation_for_another_token_or_key_is_refused_and_the_token_kept() {
            let home = tempfile::tempdir().unwrap();
            let forge = Forge::new();
            let server = server(home.path(), &forge, Some(APP_ID), false);
            let phone = Phone::new();
            let other = Phone::new();
            let token = current_token(&server);
            for client_data in [
                pairing_client_data(&"0".repeat(32), &phone.device),
                pairing_client_data(&token, &other.device),
            ] {
                let error = server
                    .app_pair(phone.request(
                        &token,
                        DeviceKind::SecureEnclave,
                        Some(attest(&forge, &client_data)),
                    ))
                    .err()
                    .unwrap();
                assert!(error.to_string().contains("does not verify"), "{error}");
                assert!(!server.workspace.devices().is_trusted(&phone.device));
            }
            // An attestation under another root.
            let error = server
                .app_pair(phone.request(
                    &token,
                    DeviceKind::SecureEnclave,
                    Some(attest(
                        &Forge::new(),
                        &pairing_client_data(&token, &phone.device),
                    )),
                ))
                .err()
                .unwrap();
            assert!(error.to_string().contains("pinned Apple root"), "{error}");
            assert_eq!(
                current_token(&server),
                token,
                "a refused attestation spent the token"
            );
            server
                .app_pair(phone.request(&token, DeviceKind::SecureEnclave, None))
                .unwrap();
            let info = server.workspace.devices().info(&phone.device).unwrap();
            assert_eq!(info.shown(), "declared: secure-enclave");
        }

        #[test]
        fn a_missing_attestation_is_refused_only_when_required() {
            let home = tempfile::tempdir().unwrap();
            let forge = Forge::new();
            let server = server(home.path(), &forge, Some(APP_ID), true);
            let phone = Phone::new();
            let token = current_token(&server);
            let error = server
                .app_pair(phone.request(&token, DeviceKind::SecureEnclave, None))
                .err()
                .unwrap();
            assert!(error.to_string().contains("requires App Attest"), "{error}");
            // The Simulator's software key has nothing to attest.
            let paired = server
                .app_pair(phone.request(&token, DeviceKind::Software, None))
                .unwrap();
            assert_eq!(paired.kind.as_deref(), Some("software"));
        }

        #[test]
        fn a_software_key_with_an_attestation_is_refused() {
            let home = tempfile::tempdir().unwrap();
            let forge = Forge::new();
            let server = server(home.path(), &forge, Some(APP_ID), false);
            let phone = Phone::new();
            let token = current_token(&server);
            let attestation = attest(&forge, &pairing_client_data(&token, &phone.device));
            let error = server
                .app_pair(phone.request(&token, DeviceKind::Software, Some(attestation)))
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("only a secure-enclave key"),
                "{error}"
            );
        }

        #[test]
        fn without_an_app_id_the_attestation_is_not_checked() {
            let home = tempfile::tempdir().unwrap();
            let forge = Forge::new();
            let server = server(home.path(), &forge, None, false);
            let phone = Phone::new();
            let token = current_token(&server);
            let attestation = attest(&forge, b"anything");
            let paired = server
                .app_pair(phone.request(&token, DeviceKind::SecureEnclave, Some(attestation)))
                .unwrap();
            assert_eq!(paired.kind.as_deref(), Some("declared: secure-enclave"));
            assert!(paired.note.unwrap().contains("--app-id"));
        }

        #[test]
        fn app_ids_are_checked() {
            let home = tempfile::tempdir().unwrap();
            let make = || Server::new(Workspace::new(home.path()), home.path().join("captures"));
            assert!(make()
                .app_attest(Some("io.github.c2pa-thesis.capture".to_string()), false)
                .is_err());
            assert!(make()
                .app_attest(Some("ABCDE12345.".to_string()), false)
                .is_err());
            assert!(make().app_attest(None, true).is_err());
            assert!(make().app_attest(Some(APP_ID.to_string()), true).is_ok());
        }
    }

    mod register {
        use app_attest::{
            receipt::verify_receipt_with_root,
            testing::{Forge, Options, ReceiptOptions},
            Environment,
        };
        use axum::http::Request as HttpRequest;
        use p256::{
            ecdsa::{signature::Signer, SigningKey},
            pkcs8::{EncodePublicKey, LineEnding},
        };

        use super::*;
        use crate::register::{MetricSource, MAX_RISK_METRIC, RECEIPT_MAX_AGE};

        const APP_ID: &str = "ABCDE12345.io.github.c2pa-thesis.capture";

        /// Apple's endpoint, answering with a receipt forged under the test root.
        struct FakeApple {
            forge: Arc<Forge>,
            metric: u32,
            app_id: String,
            age: i64,
        }

        impl MetricSource for FakeApple {
            fn fetch(&self, receipt: &[u8], _: Environment) -> Result<Vec<u8>, String> {
                let now = unix_now();
                let attest = verify_receipt_with_root(receipt, now, self.forge.root())
                    .map_err(|error| error.to_string())?;
                let mut options =
                    ReceiptOptions::new(&self.app_id, &attest.attested_certificate, now - self.age);
                options.risk_metric = Some(self.metric);
                Ok(self.forge.receipt(&options))
            }
        }

        fn apple(forge: &Arc<Forge>, metric: u32) -> FakeApple {
            FakeApple {
                forge: Arc::clone(forge),
                metric,
                app_id: APP_ID.to_string(),
                age: 5,
            }
        }

        fn server(home: &std::path::Path, forge: &Arc<Forge>, apple: Option<FakeApple>) -> Server {
            fs::create_dir_all(home.join("trusted")).unwrap();
            let metric = apple.map(|apple| Box::new(apple) as Box<dyn MetricSource>);
            Server::new(Workspace::new(home), home.join("captures"))
                .app_attest(Some(APP_ID.to_string()), false)
                .unwrap()
                .app_attest_root(forge.root().to_vec())
                .registration(
                    Registration::new(metric, MAX_RISK_METRIC).receipt_root(forge.root().to_vec()),
                )
                .unwrap()
        }

        struct Phone {
            key: SigningKey,
            device: String,
        }

        impl Phone {
            fn new() -> Self {
                let key = SigningKey::random(&mut OsRng);
                let device = key_id(key.verifying_key()).unwrap();
                Self { key, device }
            }

            fn request(&self, challenge: &str, attestation: AppAttestation) -> RegisterRequest {
                let signature: Signature = self.key.sign(challenge.as_bytes());
                RegisterRequest {
                    challenge: challenge.to_string(),
                    public_key: self
                        .key
                        .verifying_key()
                        .to_public_key_pem(LineEnding::LF)
                        .unwrap(),
                    signature: BASE64.encode(signature.to_der()),
                    kind: DeviceKind::SecureEnclave,
                    name: "Test iPhone".to_string(),
                    attestation,
                }
            }

            /// A registration as the app makes it.
            fn register(
                &self,
                server: &Server,
                forge: &Forge,
                category: Option<u32>,
            ) -> Result<Paired> {
                let challenge = challenge(server);
                let client_data = registration_client_data(&challenge, &self.device);
                server.register(self.request(&challenge, attest(forge, &client_data, category)))
            }
        }

        fn attest(forge: &Forge, client_data: &[u8], category: Option<u32>) -> AppAttestation {
            let mut options = Options::new(APP_ID, &Sha256::digest(client_data));
            options.validation_category = category;
            let forged = forge.attest(&options);
            AppAttestation {
                key_id: BASE64.encode(&forged.key_id),
                object: BASE64.encode(&forged.object),
            }
        }

        fn challenge(server: &Server) -> String {
            server
                .registration
                .as_ref()
                .unwrap()
                .challenge()
                .unwrap()
                .challenge
        }

        fn refused(result: Result<Paired>) -> String {
            result
                .err()
                .expect("the registration went through")
                .to_string()
        }

        #[test]
        fn registers_with_a_challenge_and_records_the_metric() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let server = server(home.path(), &forge, Some(apple(&forge, 2)));
            let phone = Phone::new();
            let paired = phone.register(&server, &forge, Some(3)).unwrap();
            assert_eq!(paired.device, phone.device);
            assert_eq!(
                paired.kind.as_deref(),
                Some("attested: secure-enclave (development)")
            );
            assert!(paired.note.is_none());
            let attested = server
                .workspace
                .devices()
                .info(&phone.device)
                .unwrap()
                .attestation
                .unwrap();
            assert_eq!(attested.risk_metric, Some(2));
            assert_eq!(attested.validation_category, Some(3));
            assert!(server.workspace.devices().is_trusted(&phone.device));
        }

        #[test]
        fn a_challenge_is_spent_by_a_refused_attempt() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let server = server(home.path(), &forge, None);
            let phone = Phone::new();
            let other = Phone::new();
            let challenge = challenge(&server);
            let attestation = attest(
                &forge,
                &registration_client_data(&challenge, &phone.device),
                Some(3),
            );
            // Signed by another key.
            let mut request = phone.request(&challenge, attestation);
            request.signature = other
                .request(&challenge, attest(&forge, b"", None))
                .signature;
            assert!(refused(server.register(request)).contains("signature over the challenge"));
            let attestation = attest(
                &forge,
                &registration_client_data(&challenge, &phone.device),
                Some(3),
            );
            assert!(
                refused(server.register(phone.request(&challenge, attestation)))
                    .contains("unknown, used or expired")
            );
            assert!(!server.workspace.devices().is_trusted(&phone.device));
        }

        #[test]
        fn an_attestation_for_pairing_or_another_key_is_refused() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let server = server(home.path(), &forge, None);
            let phone = Phone::new();
            let other = Phone::new();
            for client_data in [
                |c: &str, d: &str| pairing_client_data(c, d),
                |c: &str, _: &str| registration_client_data(c, &"0".repeat(64)),
            ] {
                let challenge = challenge(&server);
                let attestation = attest(&forge, &client_data(&challenge, &phone.device), Some(3));
                assert!(
                    refused(server.register(phone.request(&challenge, attestation)))
                        .contains("does not verify")
                );
            }
            let challenge = challenge(&server);
            let attestation = attest(
                &forge,
                &registration_client_data(&challenge, &other.device),
                Some(3),
            );
            assert!(
                refused(server.register(phone.request(&challenge, attestation)))
                    .contains("does not verify")
            );
            // Under another root.
            let challenge = self::challenge(&server);
            let attestation = attest(
                &Forge::new(),
                &registration_client_data(&challenge, &phone.device),
                Some(3),
            );
            assert!(
                refused(server.register(phone.request(&challenge, attestation)))
                    .contains("pinned Apple root")
            );
        }

        #[test]
        fn categories_follow_the_policy() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let server = server(home.path(), &forge, None);
            for category in [Some(2), Some(3), Some(4), None] {
                let paired = Phone::new().register(&server, &forge, category).unwrap();
                assert!(paired.note.unwrap().contains("risk metric"));
            }
            for category in [1, 5, 6, 10] {
                let error = refused(Phone::new().register(&server, &forge, Some(category)));
                assert!(error.contains(&format!("category {category}")), "{error}");
            }
        }

        #[test]
        fn an_app_attest_key_registers_one_receipt_key() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let server = server(home.path(), &forge, None);
            let phone = Phone::new();
            let challenge = challenge(&server);
            let attestation = attest(
                &forge,
                &registration_client_data(&challenge, &phone.device),
                Some(3),
            );
            // Another receipt key already registered with that App Attest key.
            let earlier = Phone::new();
            let mut info = DeviceInfo {
                kind: DeviceKind::SecureEnclave,
                name: "earlier".to_string(),
                paired_at: capture::now().unwrap(),
                attestation: None,
            };
            let mut attested = server
                .workspace
                .devices()
                .info(
                    &Phone::new()
                        .register(&server, &forge, Some(3))
                        .unwrap()
                        .device,
                )
                .unwrap()
                .attestation
                .unwrap();
            attested.key_id = attestation.key_id.clone();
            info.attestation = Some(attested);
            server
                .workspace
                .devices()
                .add(earlier.key.verifying_key(), &info)
                .unwrap();
            assert!(
                refused(server.register(phone.request(&challenge, attestation)))
                    .contains("already registered another receipt key")
            );
        }

        #[test]
        fn the_risk_metric_is_checked() {
            let home = tempfile::tempdir().unwrap();
            let forge = Arc::new(Forge::new());
            let phone = Phone::new();

            let server = self::server(
                home.path(),
                &forge,
                Some(apple(&forge, MAX_RISK_METRIC + 1)),
            );
            assert!(refused(phone.register(&server, &forge, Some(3))).contains("attested keys"));

            let mut stale = apple(&forge, 1);
            stale.age = RECEIPT_MAX_AGE + 30;
            let server = self::server(home.path(), &forge, Some(stale));
            assert!(refused(phone.register(&server, &forge, Some(3))).contains("five minutes"));

            let mut other_app = apple(&forge, 1);
            other_app.app_id = "ABCDE12345.io.example.other".to_string();
            let server = self::server(home.path(), &forge, Some(other_app));
            assert!(refused(phone.register(&server, &forge, Some(3))).contains("not ABCDE12345"));

            let other_root = Arc::new(Forge::new());
            let foreign = FakeApple {
                forge: Arc::clone(&forge),
                metric: 1,
                app_id: APP_ID.to_string(),
                age: 5,
            };
            let server = Server::new(Workspace::new(home.path()), home.path().join("captures"))
                .app_attest(Some(APP_ID.to_string()), false)
                .unwrap()
                .app_attest_root(forge.root().to_vec())
                .registration(
                    Registration::new(Some(Box::new(foreign)), MAX_RISK_METRIC)
                        .receipt_root(other_root.root().to_vec()),
                )
                .unwrap();
            assert!(refused(phone.register(&server, &forge, Some(3))).contains("Apple's receipt"));
            assert!(!server.workspace.devices().is_trusted(&phone.device));
        }

        #[test]
        fn closed_registration_answers_404_and_needs_an_app_id() {
            let home = tempfile::tempdir().unwrap();
            let make = || Server::new(Workspace::new(home.path()), home.path().join("captures"));
            assert!(make()
                .registration(Registration::new(None, MAX_RISK_METRIC))
                .is_err());
            let router = Arc::new(make()).router();
            let response = tokio::runtime::Runtime::new().unwrap().block_on(
                router.oneshot(
                    HttpRequest::post("/api/v2/challenge")
                        .body(Body::empty())
                        .unwrap(),
                ),
            );
            assert_eq!(response.unwrap().status(), StatusCode::NOT_FOUND);
        }

        #[test]
        fn too_many_maps_to_429() {
            let error: ApiError = anyhow::Error::from(TooMany("slow down".into())).into();
            assert_eq!(error.status, StatusCode::TOO_MANY_REQUESTS);
            let error: ApiError = anyhow!("bad").into();
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn app_urls_put_given_addresses_first_and_refuse_anything_but_https() {
        let lan = [Ipv4Addr::new(172, 31, 5, 9)];
        assert_eq!(
            app_urls(&lan, 8792, &[]).unwrap(),
            ["https://172.31.5.9:8792"]
        );
        assert_eq!(
            app_urls(
                &lan,
                8792,
                &[
                    "https://3.14.15.92:8792/".to_string(),
                    "https://172.31.5.9:8792".to_string(),
                ]
            )
            .unwrap(),
            ["https://3.14.15.92:8792", "https://172.31.5.9:8792"]
        );
        for bad in [
            "http://3.14.15.92:8792",
            "3.14.15.92:8792",
            "https://",
            "https://:8792",
            "https://a b",
        ] {
            assert!(app_urls(&lan, 8792, &[bad.to_string()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(device_name("  Pato's iPhone\n"), "Pato's iPhone");
        assert_eq!(device_name("\u{7}"), "phone");
        assert_eq!(device_name(&"x".repeat(100)).len(), 64);
    }
}
