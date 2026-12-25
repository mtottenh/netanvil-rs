//! A leader, and those who want to log in at it.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::prelude::{Engine, BASE64_STANDARD, BASE64_STANDARD_NO_PAD};
use netanvil_certs::Details;
use netanvil_login::{
    Answer, Binding, Failure, Granted, Issuer, Method, Proof, Prover, SshKey, Start, Unfinished,
    User, Users,
};
use netanvil_serve::Kind;
use rcgen::{CertificateParams, KeyPair};
use ring::digest::{digest, SHA256, SHA512};
use ring::rand::SystemRandom;
use ring::signature::{
    EcdsaKeyPair, Ed25519KeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING,
};
use serde_json::{json, Value};

pub const MINUTE: Duration = Duration::from_secs(60);
pub const HOUR: Duration = Duration::from_secs(60 * 60);
pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// The connection of all tests that need only one.
pub const CONNECTION: [u8; 32] = [7; 32];

/// When all tests begin. It is a whole second like the dates in certificates.
pub fn now() -> SystemTime {
    static NOW: LazyLock<SystemTime> =
        LazyLock::new(|| UNIX_EPOCH + Duration::from_secs(UNIX_EPOCH.elapsed().unwrap().as_secs()));
    *NOW
}

/// A clock that only goes on if a test wants it to.
#[derive(Clone)]
pub struct Clock(Arc<Mutex<SystemTime>>);

impl Clock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(now())))
    }

    pub fn time(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }

    pub fn go_on(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

/// The machine of a leader.
pub struct Leader {
    tmp: tempfile::TempDir,
    issuer: Issuer,
    pub clock: Clock,
    /// Who has logged in, as in an audit log.
    record: Mutex<Vec<String>>,
    pub disk_is_full: AtomicBool,
}

/// What a message has led to.
pub enum Outcome {
    /// To a certificate, in PEM form.
    Certificate(String),
    /// To another message.
    Unfinished(Unfinished),
}

impl Leader {
    pub fn new() -> Self {
        Self::with(vec![Box::new(SshKey)])
    }

    pub fn with(methods: Vec<Box<dyn Method>>) -> Self {
        Self::with_clock(Clock::new(), methods)
    }

    pub fn with_clock(clock: Clock, methods: Vec<Box<dyn Method>>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let [ca, users] = ["ca", "users.json"].map(|name| tmp.path().join(name));
        let issuer = Issuer::new(ca, users, methods);
        Self {
            tmp,
            issuer,
            clock,
            record: Mutex::default(),
            disk_is_full: AtomicBool::default(),
        }
    }

    /// The file with the list of users.
    pub fn list(&self) -> PathBuf {
        self.tmp.path().join("users.json")
    }

    pub fn users(&self) -> Users {
        Users::read(&self.list()).unwrap()
    }

    pub fn change(&self, change: impl FnOnce(&mut Vec<User>)) {
        let changed = Users::change(&self.list(), now(), |users| {
            change(users);
            Ok(())
        });
        changed.unwrap();
    }

    pub fn add(&self, name: &str, role: Kind, proof: Proof) {
        let user = User::new(name.parse().unwrap(), role, proof, now()).unwrap();
        self.change(|users| users.push(user));
    }

    fn write(&self, login: &Granted) -> Result<(), &'static str> {
        let Granted {
            user,
            proof,
            certificate,
        } = login;
        if self.disk_is_full.load(Ordering::Relaxed) {
            return Err("the disk is full");
        }
        let line = format!("{} {} {proof} {}", user.role, user.name, certificate.serial);
        self.record.lock().unwrap().push(line);
        Ok(())
    }

    pub fn record(&self) -> Vec<String> {
        self.record.lock().unwrap().clone()
    }

    pub async fn start(&self, start: Start) -> Result<Outcome, Failure> {
        let time = || self.clock.time();
        self.finish(self.issuer.start(start, CONNECTION, time).await?)
    }

    pub async fn next(
        &self,
        login: Unfinished,
        message: Value,
        connection: [u8; 32],
    ) -> Result<Outcome, Failure> {
        let time = || self.clock.time();
        let next = self.issuer.next(login, message, connection, time);
        self.finish(next.await?)
    }

    fn finish(&self, outcome: netanvil_login::Outcome) -> Result<Outcome, Failure> {
        let proven = match outcome {
            netanvil_login::Outcome::Proven(proven) => proven,
            netanvil_login::Outcome::Unfinished(login) => return Ok(Outcome::Unfinished(login)),
        };
        let write = |login: &Granted| self.write(login);
        let certificate = self.issuer.finish(proven, || self.clock.time(), write);
        certificate.map(Outcome::Certificate)
    }

    /// Log in with one message. That has to work.
    pub async fn log_in(&self, start: Start) -> Details {
        match self.start(start).await {
            Ok(outcome) => details(outcome),
            Err(failure) => panic!("{}", failure.reason()),
        }
    }

    /// Try to log in with one message, and get the reason why this did not work.
    pub async fn refusal(&self, start: Start) -> Failure {
        let failure = self.start(start).await.err();
        failure.expect("the login should have been refused")
    }
}

pub fn details(outcome: Outcome) -> Details {
    match outcome {
        Outcome::Certificate(pem) => Details::from_pem(pem.as_bytes()).unwrap(),
        Outcome::Unfinished(_) => panic!("the login is not finished"),
    }
}

pub fn unfinished(outcome: Outcome) -> Unfinished {
    match outcome {
        Outcome::Certificate(_) => panic!("the login is finished already"),
        Outcome::Unfinished(login) => login,
    }
}

/// A certificate request for a new key.
pub fn request(params: CertificateParams) -> String {
    let key = KeyPair::generate().unwrap();
    params.serialize_request(&key).unwrap().pem().unwrap()
}

/// What somebody with this key sends to log in with this name.
pub fn start(name: &str, key: &SshKeyPair) -> Start {
    let request = request(CertificateParams::default());
    let mut prover = Signs(key, Parts::default());
    Start::new(name, request, CONNECTION, &mut prover).unwrap()
}

/// An SSH key of which both parts are here. With it, tests can make signatures
/// that `ssh-keygen` would not make, and be a security key.
pub struct SshKeyPair {
    pair: Pair,
    /// Only security keys have this.
    application: Option<&'static str>,
}

enum Pair {
    Ed25519(Ed25519KeyPair),
    P256(EcdsaKeyPair),
}

/// What a signature says.
pub struct Parts {
    pub version: u32,
    /// The public key that it names, if that is not the one that signs.
    pub public: Option<Vec<u8>>,
    pub namespace: &'static str,
    pub reserved: &'static str,
    pub hash: &'static str,
    /// What the signature says it is, if that is not the type of the key.
    pub kind: Option<&'static str>,
    /// Of a security key.
    pub flags: u8,
}

impl Default for Parts {
    fn default() -> Self {
        Self {
            version: 1,
            public: None,
            namespace: "netanvil-login",
            reserved: "",
            hash: "sha512",
            kind: None,
            flags: 1,
        }
    }
}

impl SshKeyPair {
    pub fn ed25519() -> Self {
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        Self {
            pair: Pair::Ed25519(key),
            application: None,
        }
    }

    pub fn p256() -> Self {
        let (algorithm, random) = (&ECDSA_P256_SHA256_FIXED_SIGNING, SystemRandom::new());
        let key = EcdsaKeyPair::generate_pkcs8(algorithm, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &random).unwrap();
        Self {
            pair: Pair::P256(key),
            application: None,
        }
    }

    /// The same in hardware.
    pub fn in_hardware(self, application: &'static str) -> Self {
        Self {
            application: Some(application),
            ..self
        }
    }

    pub fn kind(&self) -> &'static str {
        match (&self.pair, self.application) {
            (Pair::Ed25519(_), None) => "ssh-ed25519",
            (Pair::Ed25519(_), Some(_)) => "sk-ssh-ed25519@openssh.com",
            (Pair::P256(_), None) => "ecdsa-sha2-nistp256",
            (Pair::P256(_), Some(_)) => "sk-ecdsa-sha2-nistp256@openssh.com",
        }
    }

    pub fn public(&self) -> Vec<u8> {
        let mut public = string(self.kind());
        match &self.pair {
            Pair::Ed25519(key) => public.extend(string(key.public_key())),
            Pair::P256(key) => {
                public.extend(string("nistp256"));
                public.extend(string(key.public_key()));
            }
        }
        public.extend(self.application.map(string).unwrap_or_default());
        public
    }

    /// The content of a file like `id_ed25519.pub`.
    pub fn public_file(&self) -> String {
        let public = BASE64_STANDARD.encode(self.public());
        format!("{} {public} ann@laptop\n", self.kind())
    }

    /// With the fingerprint of the key.
    pub fn proof(&self) -> Proof {
        let hash = digest(&SHA256, &self.public());
        Proof {
            method: "ssh-key".into(),
            subject: format!("SHA256:{}", BASE64_STANDARD_NO_PAD.encode(hash)),
        }
    }

    pub fn is_in_hardware(&self) -> bool {
        self.application.is_some()
    }

    /// What `ssh-keygen -Y sign` would write, but without the form of [`in_lines`].
    pub fn sign(&self, statement: &[u8], parts: &Parts) -> Vec<u8> {
        let hash = match parts.hash {
            "sha256" => digest(&SHA256, statement),
            _ => digest(&SHA512, statement),
        };
        let told = [
            string(parts.namespace),
            string(parts.reserved),
            string(parts.hash),
        ]
        .concat();
        let signed = [b"SSHSIG", &told[..], &string(hash)].concat();
        let (mut signature, mut moment) = match self.application {
            None => (self.sign_bytes(&signed), Vec::new()),
            Some(application) => {
                let moment = [&[parts.flags][..], &42u32.to_be_bytes()].concat();
                let application = digest(&SHA256, application.as_bytes());
                let signed = digest(&SHA256, &signed);
                let signed = [application.as_ref(), &moment, signed.as_ref()].concat();
                (self.sign_bytes(&signed), moment)
            }
        };
        let kind = parts.kind.unwrap_or(self.kind());
        if !kind.starts_with("sk-") {
            // Only those of security keys have something after the signature.
            signature.append(&mut moment);
        }
        let signature = [string(kind), string(signature), moment].concat();
        let version = parts.version.to_be_bytes();
        let public = parts.public.clone().unwrap_or(self.public());
        let all = [
            b"SSHSIG",
            &version[..],
            &string(public),
            &told,
            &string(signature),
        ];
        all.concat()
    }

    fn sign_bytes(&self, signed: &[u8]) -> Vec<u8> {
        match &self.pair {
            Pair::Ed25519(key) => key.sign(signed).as_ref().into(),
            Pair::P256(key) => {
                let both = key.sign(&SystemRandom::new(), signed).unwrap();
                let (r, s) = both.as_ref().split_at(32);
                [number(r), number(s)].concat()
            }
        }
    }
}

/// With its length in front, like everything in the formats of SSH.
pub fn string(content: impl AsRef<[u8]>) -> Vec<u8> {
    let content = content.as_ref();
    let length = u32::try_from(content.len()).unwrap();
    [&length.to_be_bytes(), content].concat()
}

/// A number has no zeros in front, except one if it would look negative.
fn number(bytes: &[u8]) -> Vec<u8> {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    let bytes = &bytes[zeros..];
    match bytes.first() {
        Some(first) if first & 0x80 != 0 => string([&[0], bytes].concat()),
        _ => string(bytes),
    }
}

/// As text, with the usual first and last line.
pub fn in_lines(signature: &[u8]) -> String {
    let text = BASE64_STANDARD.encode(signature);
    let lines = text.as_bytes().chunks(70);
    let lines: Vec<_> = lines
        .map(|line| std::str::from_utf8(line).unwrap())
        .collect();
    let (begin, end) = (
        "-----BEGIN SSH SIGNATURE-----",
        "-----END SSH SIGNATURE-----",
    );
    format!("{begin}\n{}\n{end}\n", lines.join("\n"))
}

/// The side of the client, with a key that tests have made.
pub struct Signs<'a>(pub &'a SshKeyPair, pub Parts);

impl Prover for Signs<'_> {
    fn id(&self) -> &'static str {
        "ssh-key"
    }

    fn first(&mut self, to: &Binding) -> Result<Value, String> {
        let signature = self.0.sign(&to.statement(), &self.1);
        Ok(json!({ "signature": in_lines(&signature) }))
    }

    fn answer(&mut self, _: Value) -> Result<Answer, String> {
        unreachable!("one message is enough")
    }
}
