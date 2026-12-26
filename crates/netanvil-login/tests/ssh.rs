//! Which signatures of SSH keys are a proof, and which are not.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use base64::prelude::{Engine, BASE64_STANDARD};
use common::*;
use netanvil_login::{Binding, Method, Prover, SshKey, SshKeygen, Step, Subject, Unproven};
use serde_json::{json, Value};

/// What the signatures in `tests/data` are for.
const RECORDED: Binding = Binding {
    connection: [7; 32],
    request: [8; 32],
};

/// Who that is for the method, or why it was refused.
async fn proven(message: Value, to: Binding) -> Result<String, String> {
    match SshKey.start(message, to).await {
        Ok(Step::Proven(Subject(subject))) => Ok(subject),
        Err(Unproven::Refused(why)) => Err(why),
        Ok(Step::Ask { .. }) | Err(Unproven::Unavailable(_)) => {
            panic!("one message is enough, and nobody else is asked")
        }
    }
}

async fn signed(key: &SshKeyPair, parts: &Parts) -> Result<String, String> {
    is_proof(&key.sign(&RECORDED.statement(), parts)).await
}

/// The same for a signature in its binary form.
async fn is_proof(signature: &[u8]) -> Result<String, String> {
    proven(json!({ "signature": in_lines(signature) }), RECORDED).await
}

fn all_kinds() -> [SshKeyPair; 4] {
    [
        SshKeyPair::ed25519(),
        SshKeyPair::p256(),
        SshKeyPair::ed25519().in_hardware("ssh:"),
        SshKeyPair::p256().in_hardware("ssh:work"),
    ]
}

/// A signature that is right except for this.
fn with(change: impl Fn(&mut Parts)) -> Parts {
    let mut parts = Parts::default();
    change(&mut parts);
    parts
}

/// Those in `tests/data` come from OpenSSH 9.6. The keys were deleted. The same
/// with others, and with the statement of `RECORDED` as the input:
///
/// ```text
/// ssh-keygen -Y sign -n netanvil-login -f KEY < STATEMENT > KEY.sig
/// ```
#[tokio::test]
async fn signatures_of_openssh_are_a_proof() {
    for (public, signature, fingerprint) in [
        (
            include_str!("data/ed25519.pub"),
            include_str!("data/ed25519.sig"),
            "SHA256:HDCBrwr/KquieD8c3jVpFrOTmF0gPqKBljCdr6V9e1A",
        ),
        (
            include_str!("data/p256.pub"),
            include_str!("data/p256.sig"),
            "SHA256:ZIQ74I1aXfh8Hi7+BhV1yFIleMGEP6dBOjbOj8srk8M",
        ),
    ] {
        let proof = SshKey::proof(public).unwrap();
        // As `ssh-keygen -l` shows it.
        assert_eq!(proof.subject, fingerprint);
        let message = json!({ "signature": signature });
        assert_eq!(proven(message.clone(), RECORDED).await, Ok(proof.subject));

        let mut others = [RECORDED; 2];
        others[0].connection[31] ^= 1;
        others[1].request[0] ^= 1;
        for other in others {
            let refused = proven(message.clone(), other).await.unwrap_err();
            assert!(refused.contains("wrong"), "{refused}");
        }
    }
}

/// The signatures themselves are right.
#[tokio::test]
async fn other_types_of_keys_are_refused() {
    for (public, signature, name) in [
        (
            include_str!("data/rsa.pub"),
            include_str!("data/rsa.sig"),
            "ssh-rsa",
        ),
        (
            include_str!("data/p384.pub"),
            include_str!("data/p384.sig"),
            "ecdsa-sha2-nistp384",
        ),
    ] {
        let message = json!({ "signature": signature });
        for refused in [
            SshKey::proof(public).unwrap_err(),
            proven(message, RECORDED).await.unwrap_err(),
        ] {
            assert!(refused.contains(name), "{refused}");
            assert!(refused.contains("Ed25519"), "{refused}");
        }
    }
    for no_key in ["", "ssh-ed25519", "-----BEGIN OPENSSH PRIVATE KEY-----"] {
        assert!(SshKey::proof(no_key).is_err());
    }
}

#[tokio::test]
async fn whoever_can_sign_with_a_key_is_its_owner() {
    for key in all_kinds() {
        let proof = SshKey::proof(&key.public_file()).unwrap();
        assert_eq!(proof, key.proof());
        for hash in ["sha512", "sha256"] {
            let signed = signed(&key, &with(|parts| parts.hash = hash)).await;
            assert_eq!(signed.as_ref(), Ok(&proof.subject));
        }
    }
}

/// The signature is right for what it says, but it says something else.
#[tokio::test]
async fn every_part_of_a_signature_counts() {
    for key in all_kinds() {
        for (parts, reason) in [
            // Such as one for a commit.
            (with(|p| p.namespace = "git"), "something else"),
            (with(|p| p.namespace = "netanvil-login2"), "something else"),
            (with(|p| p.namespace = ""), "damaged"),
            (with(|p| p.version = 2), "version unsupported: 2"),
            (with(|p| p.version = 0), "version unsupported: 0"),
            (with(|p| p.reserved = "something new"), "unknown form"),
            (with(|p| p.hash = "sha1"), "damaged"),
        ] {
            let refused = signed(&key, &parts).await.unwrap_err();
            assert!(refused.contains(reason), "{}: {refused}", key.kind());
        }

        // With the first line of another version.
        let own = RECORDED.statement();
        let other = String::from_utf8_lossy(&own).replace("login-v1", "login-v2");
        assert_ne!(other.as_bytes(), own);
        let signature = key.sign(other.as_bytes(), &Parts::default());
        let refused = is_proof(&signature).await.unwrap_err();
        assert!(refused.contains("wrong"), "{refused}");
    }
}

/// Everybody knows the public key of somebody else.
#[tokio::test]
async fn nobody_can_sign_for_somebody_else() {
    let keys = all_kinds();
    for (i, ann) in keys.iter().enumerate() {
        let eve = &all_kinds()[i];
        let refused = signed(eve, &with(|p| p.public = Some(ann.public()))).await;
        assert!(refused.unwrap_err().contains("wrong"), "{}", ann.kind());
    }
    // Not with another kind of key either, whatever it says that it is.
    for ann in &keys {
        for eve in keys.iter().filter(|eve| eve.kind() != ann.kind()) {
            for kind in [None, Some(ann.kind())] {
                let parts = with(|parts| {
                    parts.public = Some(ann.public());
                    parts.kind = kind;
                });
                assert!(signed(eve, &parts).await.is_err(), "{}", ann.kind());
            }
        }
        // The right key, but called something else.
        let refused = signed(ann, &with(|p| p.kind = Some("other@example.com"))).await;
        assert!(refused.is_err(), "{}", ann.kind());
    }
}

#[tokio::test]
async fn a_signature_with_one_wrong_bit_is_refused() {
    for key in all_kinds() {
        let good = key.sign(&RECORDED.statement(), &Parts::default());
        assert!(is_proof(&good).await.is_ok());
        for bit in 0..8 * good.len() {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(is_proof(&bad).await.is_err(), "{} {bit}", key.kind());
        }
        for length in [0, 1, good.len() / 2, good.len() - 1] {
            assert!(is_proof(&good[..length]).await.is_err());
        }
        assert!(is_proof(&[&good[..], &[0]].concat()).await.is_err());
    }
}

/// Change one part of a signature, and nothing else: its key, namespace, reserved
/// part, hash or signature.
fn change_part(signature: &[u8], part: usize, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let (head, mut rest) = signature.split_at(b"SSHSIG".len() + 4);
    let mut parts = Vec::new();
    while let Some((length, more)) = rest.split_first_chunk() {
        let (part, more) = more.split_at(u32::from_be_bytes(*length) as usize);
        parts.push(part.to_vec());
        rest = more;
    }
    assert_eq!(parts.len(), 5);
    change(&mut parts[part]);
    let parts: Vec<_> = parts.iter().map(string).collect();
    [head, &parts.concat()].concat()
}

/// It says nothing that its owner has not signed.
#[tokio::test]
async fn nothing_can_be_added_to_a_signature() {
    for key in all_kinds() {
        let good = key.sign(&RECORDED.statement(), &Parts::default());
        for part in 0..5 {
            let longer = change_part(&good, part, |part| part.push(0));
            assert!(is_proof(&longer).await.is_err(), "{} {part}", key.kind());
        }
        // One for a commit does not become one for a login.
        let commit = key.sign(&RECORDED.statement(), &with(|p| p.namespace = "git"));
        let other = change_part(&commit, 1, |part| *part = b"netanvil-login".into());
        let refused = is_proof(&other).await.unwrap_err();
        assert!(refused.contains("wrong"), "{refused}");
    }
}

/// Nobody writes a line of his own into the log, or onto the terminal of somebody
/// who adds his key.
#[tokio::test]
async fn a_refusal_stays_in_its_line() {
    let key = SshKeyPair::ed25519();
    let other_type = [string("a\nb@example.com"), string("")].concat();
    let file = format!("ssh-ed25519 {}", BASE64_STANDARD.encode(string("a\nb")));
    for refused in [
        signed(&key, &with(|p| p.hash = "a\nb")).await,
        signed(&key, &with(|p| p.public = Some(other_type.clone()))).await,
        SshKey::proof(&file).map(|proof| proof.subject),
    ] {
        let refused = refused.unwrap_err();
        assert!(refused.contains(r"a\nb"), "{refused}");
        assert!(!refused.contains('\n'), "{refused}");
    }
}

#[tokio::test]
async fn a_message_without_a_signature_is_refused() {
    let key = SshKeyPair::ed25519();
    let signature = in_lines(&key.sign(&RECORDED.statement(), &Parts::default()));
    for message in [
        Value::Null,
        json!({}),
        json!(signature),
        json!({ "signature": null }),
        json!({ "signature": "" }),
        json!({ "signature": signature.replace("SSH SIGNATURE", "PGP SIGNATURE") }),
        json!({ "signature": signature.repeat(2) }),
        json!({ "signature": format!("-\n{signature}") }),
        json!({ "signature": format!("{signature}-\n") }),
        json!({ "signature": format!("{signature}\n") }),
        json!({ "signature": signature, "role": "operator" }),
    ] {
        assert!(
            proven(message.clone(), RECORDED).await.is_err(),
            "{message}"
        );
    }
    let message = json!({ "signature": signature });
    assert_eq!(proven(message, RECORDED).await, Ok(key.proof().subject));
}

/// One whose owner is not there does not count.
#[tokio::test]
async fn somebody_has_to_touch_a_security_key() {
    const PRESENT: u8 = 1;
    const VERIFIED: u8 = 4;
    for key in all_kinds().iter().filter(|key| key.is_in_hardware()) {
        for flags in [PRESENT, PRESENT | VERIFIED] {
            assert!(signed(key, &with(|parts| parts.flags = flags))
                .await
                .is_ok());
        }
        for flags in [0, VERIFIED] {
            let refused = signed(key, &with(|parts| parts.flags = flags)).await;
            assert!(refused.unwrap_err().contains("touch"));
        }
    }
}

/// Whether `ssh-keygen` is there. It is not on every machine, but it must not go
/// unnoticed if it is missing everywhere.
fn has_openssh() -> bool {
    let there = Command::new("ssh-keygen").arg("-?").output().is_ok();
    assert!(there || std::env::var_os("CI").is_none(), "no ssh-keygen");
    there
}

/// With a key that is made here, from the first message to the proof.
#[tokio::test]
async fn ssh_keygen_signs_for_the_client() {
    if !has_openssh() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let new_key = |kind: &str| -> PathBuf {
        let key = dir.path().join(kind);
        let mut program = Command::new("ssh-keygen");
        program.args(["-q", "-t", kind, "-N", "", "-f"]).arg(&key);
        assert!(program.status().unwrap().success());
        key
    };
    for kind in ["ed25519", "ecdsa"] {
        let key = new_key(kind);
        let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
        let proof = SshKey::proof(&public).unwrap();
        let mut client = SshKeygen::new(key);
        assert_eq!(client.id(), SshKey.id());
        let message = client.first(&RECORDED).unwrap();
        assert_eq!(proven(message, RECORDED).await, Ok(proof.subject));
    }
    let error = SshKeygen::new(new_key("rsa")).first(&RECORDED).unwrap_err();
    assert!(error.contains("ssh-rsa"), "{error}");

    // A certificate of a CA of the company is no key.
    let mut program = Command::new("ssh-keygen");
    program.args(["-q", "-I", "ann", "-n", "ann", "-s"]);
    program.args(["ecdsa", "ed25519.pub"].map(|file| dir.path().join(file)));
    assert!(program.status().unwrap().success());
    let certificate = dir.path().join("ed25519-cert.pub");
    let content = std::fs::read_to_string(&certificate).unwrap();
    for refused in [
        SshKey::proof(&content).unwrap_err(),
        SshKeygen::new(certificate).first(&RECORDED).unwrap_err(),
    ] {
        assert!(refused.contains("SSH certificates"), "{refused}");
    }
    let mut client = SshKeygen::new(dir.path().join("missing"));
    let error = client.first(&RECORDED).unwrap_err();
    assert!(error.contains("missing"), "{error}");
}

/// The other tests make signatures themselves, as there is no security key on
/// this machine. So they have to be those that OpenSSH would make.
#[tokio::test]
async fn openssh_understands_the_signatures_of_these_tests() {
    if !has_openssh() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, content: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let statement = write("statement", "");
    std::fs::write(&statement, RECORDED.statement()).unwrap();
    for key in all_kinds() {
        let public = write("key.pub", &key.public_file());
        let shown = Command::new("ssh-keygen").arg("-lf").arg(&public).output();
        let shown = String::from_utf8(shown.unwrap().stdout).unwrap();
        assert_eq!(shown.split(' ').nth(1), Some(&*key.proof().subject));

        let allowed = write("allowed", &format!("ann {}", key.public_file()));
        let good = key.sign(&RECORDED.statement(), &Parts::default());
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        for (signature, accepted) in [(good, true), (bad, false)] {
            let signature = write("signature", &in_lines(&signature));
            assert_eq!(verify(&allowed, &signature, &statement), accepted);
        }
    }
}

fn verify(allowed: &Path, signature: &Path, statement: &Path) -> bool {
    let verified = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-I", "ann", "-n", "netanvil-login", "-f"])
        .arg(allowed)
        .arg("-s")
        .arg(signature)
        .stdin(std::fs::File::open(statement).unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    verified.unwrap().success()
}
