//! Proving who one is with an SSH key.
//!
//! The key signs what the proof is tied to, see [`Binding::statement`]. On the side
//! of the client, `ssh-keygen` does this. So the key can be in a file, in an SSH
//! agent or in hardware, and this program never sees it. The leader needs no other
//! program.

use std::ffi::OsString;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use base64::prelude::{Engine, BASE64_STANDARD};
use netanvil_certs::files;
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ssh_key::public::{EcdsaPublicKey, KeyData};
use ssh_key::{HashAlg, Mpint, PublicKey, SshSig};

use crate::method::BoxFuture;
use crate::start::sha256;
use crate::{Answer, Binding, Method, Proof, Prover, Step, Subject, Unproven};

/// Of the method, on both sides.
const ID: &str = "ssh-key";

/// What the signature is for. It is a part of what is signed, so a signature for
/// something else, such as a commit, is worth nothing here.
const NAMESPACE: &str = "netanvil-login";

const ACCEPTED: &str = "Ed25519 and ECDSA with P-256, also in hardware";

/// How the types of SSH certificates end. These hold a key and what a CA says about its
/// owner, but no list of users has such a CA.
const CERTIFICATE: &str = "-cert-v01@openssh.com";
const NO_CERTIFICATES: &str = "SSH certificates are not accepted. Use the file of the key itself";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    /// As `ssh-keygen -Y sign` writes it.
    signature: String,
}

/// Whoever can sign with an SSH key is its owner.
pub struct SshKey;

impl SshKey {
    /// What the owner of the key with this public part can prove. It is the content of a
    /// file like `id_ed25519.pub`. The name is the fingerprint that `ssh-keygen -l`
    /// shows.
    pub fn proof(public: &str) -> Result<Proof, String> {
        let kind = public.split_whitespace().next();
        if kind.is_some_and(|kind| kind.ends_with(CERTIFICATE)) {
            return Err(NO_CERTIFICATES.into());
        }
        let key = PublicKey::from_openssh(public.trim())
            .map_err(|e| quoted("this is not the public part of an SSH key", e))?;
        let Subject(subject) = Key::new(key.key_data())?.owner();
        Ok(Proof {
            method: ID.into(),
            subject,
        })
    }

    fn verify(message: Value, to: &Binding) -> Result<Subject, String> {
        let damaged = |e| quoted("the SSH signature is damaged", e);
        let message: Message = serde_json::from_value(message)
            .map_err(|_| format!("the message for {ID} is not an SSH signature"))?;
        let sent = content(&message.signature);
        let signature = SshSig::from_pem(&message.signature).map_err(|e| {
            if is_by_a_certificate(&sent) {
                return NO_CERTIFICATES.into();
            }
            damaged(e)
        })?;
        let version = signature.version();
        if version != SshSig::VERSION {
            return Err(damaged(ssh_key::Error::Version { number: version }));
        }
        let key = Key::new(signature.public_key())?;
        if signature.namespace() != NAMESPACE {
            return Err("the SSH signature was made for something else".into());
        }
        // The library passes over some mistakes, such as a wrong length of a part
        // whose end is clear anyway. Here every byte between the first and the last
        // line counts.
        if sent != BASE64_STANDARD.encode(key.written(&signature).map_err(damaged)?) {
            return Err("the SSH signature has an unknown form".into());
        }
        let signed = SshSig::signed_data(NAMESPACE, signature.hash_alg(), &to.statement())
            .map_err(damaged)?;
        key.check(&signed, &signature)?;
        Ok(key.owner())
    }
}

/// What is between the first line of a signature and the last one.
fn content(signature: &str) -> String {
    let mut lines = signature.lines();
    lines.next();
    lines.next_back();
    lines.collect()
}

/// `ssh-keygen` signs with one if somebody gives it that file, and then it says so in place of
/// the key. The library cannot read that.
fn is_by_a_certificate(content: &str) -> bool {
    let content = BASE64_STANDARD.decode(content).unwrap_or_default();
    let mut parts = content.windows(CERTIFICATE.len());
    parts.any(|part| part == CERTIFICATE.as_bytes())
}

/// These errors can repeat what they are about, and that is from somebody else.
fn quoted(what: &str, error: ssh_key::Error) -> String {
    format!("{what} ({:?})", error.to_string())
}

impl Method for SshKey {
    fn id(&self) -> &'static str {
        ID
    }

    fn start(&self, message: Value, to: Binding) -> BoxFuture<'_, Result<Step, Unproven>> {
        Box::pin(async move {
            Self::verify(message, &to)
                .map(Step::Proven)
                .map_err(Unproven::Refused)
        })
    }
}

/// A public key of an accepted type.
struct Key<'a> {
    data: &'a KeyData,
    kind: Kind,
    /// As `ring` wants it.
    bytes: &'a [u8],
    /// What a security key is for, which is usually `ssh:`. Other keys have none.
    application: Option<&'a str>,
}

enum Kind {
    Ed25519,
    P256,
}

impl<'a> Key<'a> {
    /// The only place that knows which types are accepted.
    fn new(data: &'a KeyData) -> Result<Self, String> {
        let (kind, bytes, application) = match data {
            KeyData::Ed25519(key) => (Kind::Ed25519, &key.0[..], None),
            KeyData::Ecdsa(EcdsaPublicKey::NistP256(key)) => (Kind::P256, key.as_bytes(), None),
            KeyData::SkEd25519(key) => {
                let bytes = &key.public_key().0[..];
                (Kind::Ed25519, bytes, Some(key.application()))
            }
            KeyData::SkEcdsaSha2NistP256(key) => {
                let bytes = key.ec_point().as_bytes();
                (Kind::P256, bytes, Some(key.application()))
            }
            _ => {
                let kind = data.algorithm();
                return Err(format!(
                    "SSH keys of type {:?} are not accepted, only {ACCEPTED}",
                    kind.as_str()
                ));
            }
        };
        Ok(Self {
            data,
            kind,
            bytes,
            application,
        })
    }

    fn owner(&self) -> Subject {
        Subject(self.data.fingerprint(HashAlg::Sha256).to_string())
    }

    /// The signature itself, and what a security key says beside it: a byte of flags
    /// and a counter.
    fn parts<'s>(&self, signature: &'s SshSig) -> (&'s [u8], &'s [u8]) {
        let bytes = signature.signature_bytes();
        match self.application {
            None => (bytes, &[]),
            Some(_) => bytes.split_at(bytes.len().saturating_sub(5)),
        }
    }

    /// How OpenSSH writes a signature by this key. Only the name of the hash and the
    /// signature itself can differ from one to the next.
    fn written(&self, signature: &SshSig) -> Result<Vec<u8>, ssh_key::Error> {
        // Everything has its length in front.
        let string = |part: &[u8]| [&(part.len() as u32).to_be_bytes()[..], part].concat();
        let (bytes, own) = self.parts(signature);
        let kind = string(self.data.algorithm().as_str().as_bytes());
        let parts = [
            &PublicKey::from(self.data.clone()).to_bytes()?,
            NAMESPACE.as_bytes(),
            // Reserved for something that does not exist yet.
            b"",
            signature.hash_alg().as_str().as_bytes(),
            &[&kind, &string(bytes), own].concat(),
        ];
        let head = [&b"SSHSIG"[..], &SshSig::VERSION.to_be_bytes()].concat();
        Ok([head, parts.map(string).concat()].concat())
    }

    /// Whether the owner has signed this.
    fn check(&self, signed: &[u8], signature: &SshSig) -> Result<(), &'static str> {
        let (bytes, own) = self.parts(signature);
        let is_right = match self.application {
            None => self.verify(signed, bytes),
            Some(application) => {
                let flags = own.first().copied().unwrap_or_default();
                if flags & SOMEBODY_IS_THERE == 0 {
                    return Err("nobody has touched the security key");
                }
                // It signs less, but also what it says itself.
                let signed = [&sha256(application.as_bytes()), own, &sha256(signed)];
                self.verify(&signed.concat(), bytes)
            }
        };
        is_right.then_some(()).ok_or("the SSH signature is wrong")
    }

    fn verify(&self, signed: &[u8], signature: &[u8]) -> bool {
        let verified = match self.kind {
            Kind::Ed25519 => UnparsedPublicKey::new(&ED25519, self.bytes).verify(signed, signature),
            Kind::P256 => match two_numbers(signature) {
                Some(both) => UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, self.bytes)
                    .verify(signed, &both),
                None => return false,
            },
        };
        verified.is_ok()
    }
}

/// The flag with which a security key says that somebody has just touched it.
const SOMEBODY_IS_THERE: u8 = 1;

/// The two numbers of an ECDSA signature, with 32 bytes each. SSH writes them
/// without zeros in front, but with their length.
fn two_numbers(signature: &[u8]) -> Option<[u8; 64]> {
    let mut both = [0; 64];
    let mut rest = signature;
    for place in both.chunks_exact_mut(32) {
        let (length, more) = rest.split_first_chunk()?;
        let (number, more) = more.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        let number = Mpint::from_bytes(number).ok()?;
        let number = number.as_positive_bytes()?;
        let start = place.len().checked_sub(number.len())?;
        place[start..].copy_from_slice(number);
        rest = more;
    }
    rest.is_empty().then_some(both)
}

/// The side of the client. `ssh-keygen` asks for a passphrase or a touch if the key
/// needs one.
pub struct SshKeygen {
    program: OsString,
    key: PathBuf,
}

impl SshKeygen {
    /// With the key in this file. If an SSH agent has it, the file with the public
    /// part is enough.
    pub fn new(key: PathBuf) -> Self {
        Self {
            program: "ssh-keygen".into(),
            key,
        }
    }

    fn sign(&self, statement: &[u8]) -> Result<String, String> {
        let program = self.program.display();
        // It gets a file, so that its input stays the terminal. With another one, it
        // may ask for the passphrase in a window that nobody can see. The directory
        // is only for this user: whoever could change the file would choose what is
        // signed.
        let dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|e| format!("cannot make a temporary directory: {e}"))?;
        let file = dir.path().join("login");
        std::fs::write(&file, statement).map_err(|e| format!("{}: {e}", file.display()))?;
        let ended = Command::new(&self.program)
            .args(["-q", "-Y", "sign", "-n", NAMESPACE, "-f"])
            .arg(&self.key)
            .arg(&file)
            .stdout(Stdio::null())
            .status()
            .map_err(|e| format!("cannot run {program}, which is a part of OpenSSH: {e}"))?;
        if !ended.success() {
            // It has said why, but not what helps here.
            let (key, hint) = (self.key.display(), self.how_to_sign());
            return Err(format!("{program} could not sign with {key}. {hint}"));
        }
        std::fs::read_to_string(file.with_extension("sig"))
            .map_err(|e| format!("{program} wrote no signature: {e}"))
    }

    /// This goes by the name of the file alone, as nobody but `ssh-keygen` opens it.
    fn how_to_sign(&self) -> String {
        if self.key.extension().is_some_and(|end| end == "pub") {
            return "This is the public part, so an SSH agent has to have the key itself. Add it \
                    there with ssh-add, or use --ssh-key with the file of the key"
                .into();
        }
        format!(
            "If the key has a passphrase, somebody has to type it in a terminal, either now or \
             before that for an SSH agent: ssh-add {}",
            files::quoted(&self.key)
        )
    }
}

impl Prover for SshKeygen {
    fn id(&self) -> &'static str {
        ID
    }

    fn first(&mut self, to: &Binding) -> Result<Value, String> {
        let signature = self.sign(&to.statement())?;
        let message = serde_json::json!({ "signature": signature });
        // The leader would not say what is wrong with it.
        SshKey::verify(message.clone(), to)?;
        Ok(message)
    }

    fn answer(&mut self, _: Value) -> Result<Answer, String> {
        Err(format!(
            "the leader asks something, but {ID} has no more to say"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    use super::*;

    /// What `tests/data/ed25519.sig` is for.
    const TO: Binding = Binding {
        connection: [7; 32],
        request: [8; 32],
    };

    /// A script takes the place of `ssh-keygen`. This is one test, because no
    /// other process may be started while the script is written.
    #[test]
    fn ssh_keygen_is_asked_to_sign() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let (program, key) = (path("ssh-keygen"), path("my key"));
        let mut client = SshKeygen::new(key.clone());
        client.program = program.clone().into();
        let recorded = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ed25519.sig");
        // Otherwise the input could be `/dev/null`, which the script would take for
        // that of any other program.
        let input = File::open(recorded).unwrap();
        // SAFETY: both are open, and no other test has an input.
        assert_eq!(unsafe { libc::dup2(input.as_raw_fd(), 0) }, 0);
        // The last argument is the file to sign.
        let mut run = |script: &str| {
            std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
            client.first(&TO)
        };

        let good = run(&format!(
            "cd {} || exit\n\
             printf '%s\\n' \"$@\" > args\n\
             cp \"$8\" signed && stat -c %a \"${{8%/*}}\" > mode\n\
             [ /dev/stdin -ef '{recorded}' ] && echo same > input\n\
             echo something\n\
             cp '{recorded}' \"$8.sig\"",
            dir.path().display()
        ));
        let signature = std::fs::read_to_string(recorded).unwrap();
        assert_eq!(good, Ok(serde_json::json!({ "signature": signature })));
        let written = |name: &str| std::fs::read_to_string(path(name)).unwrap();
        let args = written("args");
        let (args, file) = args.trim_end().rsplit_once('\n').unwrap();
        let expected = ["-q", "-Y", "sign", "-n", "netanvil-login", "-f"].join("\n");
        assert_eq!(args, format!("{expected}\n{}", key.display()));
        assert_eq!(std::fs::read(path("signed")).unwrap(), TO.statement());
        // Nobody else can change it, and it can ask for a passphrase.
        assert_eq!((&*written("mode"), &*written("input")), ("700\n", "same\n"));
        assert!(!std::path::Path::new(file).parent().unwrap().exists());

        for (script, reason) in [
            // It has said why, for example that the passphrase was wrong.
            ("exit 1", "could not sign with"),
            ("cp 'RECORDED' \"$8.sig\"; exit 1", "could not sign with"),
            ("exit 0", "no signature"),
            ("printf '\\377' > \"$8.sig\"", "no signature"),
            ("echo > \"$8.sig\"", "damaged"),
            // One for something else.
            ("tr A B < 'RECORDED' > \"$8.sig\"", "SSH signature"),
        ] {
            let error = run(&script.replace("RECORDED", recorded)).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        let error = run("exit 1").unwrap_err();
        let command = format!("ssh-add '{}'", key.display());
        assert!(error.ends_with(&command), "{error}");
        client.key = path("my key.pub");
        let error = client.first(&TO).unwrap_err();
        assert!(error.contains("This is the public part"), "{error}");
        client.program = path("missing").into();
        let error = client.first(&TO).unwrap_err();
        assert!(error.contains("missing"), "{error}");
        assert!(client.answer(Value::Null).is_err());
    }

    #[test]
    fn both_numbers_of_a_signature_have_their_place() {
        let string = |bytes: &[u8]| {
            let length = (bytes.len() as u32).to_be_bytes();
            [&length[..], bytes].concat()
        };
        let large = [&[0], &[0xff; 32][..]].concat();
        let both = [string(&[1]), string(&large)].concat();
        let mut expected = [0; 64];
        expected[31] = 1;
        expected[32..].fill(0xff);
        assert_eq!(two_numbers(&both), Some(expected));

        let one = string(&[1]);
        let too_large = [&[1], &[0; 32][..]].concat();
        for bad in [
            Vec::new(),
            one.clone(),
            [&one[..], &one, &[0]].concat(),
            [&one[..], &one, &one].concat(),
            [&one[..], &one[..4]].concat(),
            // Not as large as it says.
            [&one[..], &u32::MAX.to_be_bytes(), &[1]].concat(),
            // Zero, less than zero, and with a zero in front.
            [&one[..], &string(&[])].concat(),
            [&one[..], &string(&[0x80])].concat(),
            [&one[..], &string(&[0, 1])].concat(),
            [&one[..], &string(&too_large)].concat(),
        ] {
            assert_eq!(two_numbers(&bad), None, "{bad:?}");
        }
    }
}
