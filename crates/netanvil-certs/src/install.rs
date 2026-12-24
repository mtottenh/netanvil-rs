//! What comes back from the machine with the CA.

use std::path::PathBuf;
use std::time::SystemTime;

use netanvil_serve::Kind;
use rustls::pki_types::CertificateDer;

use crate::certificate::how_to_request;
use crate::files::{self, Rule, Step};
use crate::keys::{to_pem, PrivateKey};
use crate::tls::{believe, certificates, is_ca, Content, TrustedCa};
use crate::{Details, Dir, Error, Files, Fingerprint};

/// A certificate for a key of this machine, and the CA that has signed it. All of it
/// has been checked, but nothing has changed yet.
pub struct Delivery {
    dir: Dir,
    details: Details,
    /// With those between it and the CA.
    certificate: Vec<CertificateDer<'static>>,
    /// Whom this machine would trust, and whom it has trusted so far.
    trusted: Vec<TrustedCa>,
    trusted_before: Vec<CertificateDer<'static>>,
    before: Before,
}

/// What a machine has before a certificate is installed.
#[derive(PartialEq, Eq)]
struct Before {
    /// The CAs that it trusts.
    trusted: Option<Vec<u8>>,
    /// The key for the certificate, and where it is: that of the present certificate,
    /// or the one that [`Dir::new_request`] has made for the next.
    key: Vec<u8>,
    key_is_in: PathBuf,
}

impl Dir {
    /// Look at what came from the machine with the CA: the certificate for a key in
    /// this directory, and that of the CA, unless it is here already.
    ///
    /// Anybody could have made these files. So the certificate has to be for this key,
    /// and somebody has to say whether the CA is the right one.
    pub fn delivery(&self, files: &[PathBuf], now: SystemTime) -> Result<Delivery, Error> {
        let (mut own, mut cas) = (None, None);
        for path in files {
            let pem = files::read_untrusted(path)?;
            let certificates = certificates(&pem).map_err(Error::file(path))?;
            let (place, what) = match is_ca(&certificates[0]).map_err(Error::file(path))? {
                true => (&mut cas, "the CAs"),
                false => (&mut own, "a certificate for this machine"),
            };
            if place.replace((path, pem, certificates)).is_some() {
                let error = format!("it has {what}, and so has another one of these files");
                return Err(Error::file(path)(error));
            }
        }

        let Some((path, certificate, chain)) = own else {
            return Err(Error::Refused(
                "none of these files has a certificate for this machine. It is the one that \
                 'netanvil-cli certs sign' has made"
                    .into(),
            ));
        };
        let details = Details::read(&chain[0]).map_err(Error::file(path))?;
        let kind = details.mark.kind;
        let Some(before) = self.before(&details)? else {
            return Err(Error::file(path)(format!(
                "this is for the {kind} {}, but there is no {}. If this is the right machine, name \
                 the directory of the key with --certs. To make a key and a request: {}",
                details.mark.name,
                self.key(kind).display(),
                how_to_request(kind, Some(self.path()))
            )));
        };
        let (trusted, from) = match (cas, &before.trusted) {
            (Some((path, pem, _)), _) => (pem, path.clone()),
            (None, Some(pem)) => (pem.clone(), self.trusted()),
            (None, None) => {
                return Err(Error::Refused(format!(
                    "this machine trusts no CA yet. Copy {} from the machine with the CA as well, \
                     and name both files",
                    self.trusted().file_name().unwrap_or_default().display()
                )))
            }
        };
        let content = Content {
            trusted,
            certificate,
            key: before.key.clone(),
        };
        let files = Files {
            trusted: from,
            certificate: path.clone(),
            key: before.key_is_in.clone(),
        };
        let usable = files.check(content, kind, Some(self.path()), now)?;
        believe(&usable.cas, &chain, &details, now).map_err(Error::file(path))?;
        Ok(Delivery {
            dir: self.clone(),
            details,
            certificate: chain,
            trusted: usable.cas,
            trusted_before: match &before.trusted {
                Some(pem) => certificates(pem).map_err(Error::file(&self.trusted()))?,
                None => Vec::new(),
            },
            before,
        })
    }

    /// What there is for this certificate. `None` without any key of its kind.
    fn before(&self, details: &Details) -> Result<Option<Before>, Error> {
        if !files::exists(self.path())? {
            return Ok(None);
        }
        files::check_dir(self.path())?;
        let trusted = self.trusted();
        let trusted = match files::exists(&trusted)? {
            true => Some(files::read(&trusted, Rule::Trusted)?),
            false => None,
        };
        let kind = details.mark.kind;
        let mut found = None;
        // If the next one fits, it does not matter what may be wrong with the present
        // one. If none of them fits, this will show that the present one does not.
        for path in [self.next_key(kind), self.key(kind)] {
            if !files::exists(&path)? {
                continue;
            }
            let key = files::read(&path, Rule::Secret)?;
            let public = PrivateKey::from_pem(&key).and_then(|key| key.public());
            let fits = public.is_ok_and(|public| public.fingerprint() == details.key);
            found = Some((key, path));
            if fits {
                break;
            }
        }
        Ok(found.map(|(key, key_is_in)| Before {
            trusted,
            key,
            key_is_in,
        }))
    }
}

impl Delivery {
    pub fn details(&self) -> &Details {
        &self.details
    }

    /// The CAs that this machine would trust from now on.
    pub fn new_cas(&self) -> Vec<Fingerprint> {
        missing(&self.cas(), &self.trusted_before)
    }

    /// The CAs that it would not trust any more.
    pub fn lost_cas(&self) -> Vec<Fingerprint> {
        missing(&self.trusted_before, &self.cas())
    }

    fn cas(&self) -> Vec<CertificateDer<'static>> {
        self.trusted.iter().map(|ca| ca.der.clone()).collect()
    }

    /// The other certificates of this machine that none of the CAs has signed which it
    /// would trust. Whoever trusts the same ones does not accept them.
    pub fn of_another_ca(&self) -> Result<Vec<Kind>, Error> {
        let kind = self.details.mark.kind;
        self.dir.not_signed_by(&self.trusted, Some(kind))
    }

    /// Put everything in its place. What was there before is kept, with the ending
    /// `.old`.
    ///
    /// If this process is killed on the way, only a part of that may be done. The same
    /// once more then does the rest.
    pub fn install(self) -> Result<(), Error> {
        let _lock = self.dir.lock()?;
        self.put_in_place()
    }

    /// The same while the directory is locked.
    pub(crate) fn put_in_place(self) -> Result<(), Error> {
        // Somebody may have agreed to a change of what was there then.
        if self.dir.before(&self.details)?.as_ref() != Some(&self.before) {
            return Err(Error::Refused(format!(
                "somebody else has just changed the files in {}, so nothing was changed now. Try \
                 it again",
                self.dir.path().display()
            )));
        }
        files::change(&self.steps()?)?;
        // It was signed beside its request, and so will be the one after it.
        let signed = self.dir.next_certificate(self.details.mark.kind);
        let is_done = files::read_untrusted(&signed)
            .is_ok_and(|pem| certificates(&pem).is_ok_and(|chain| chain == self.certificate));
        if is_done {
            files::remove(&signed);
        }
        Ok(())
    }

    pub(crate) fn steps(&self) -> Result<Vec<Step>, Error> {
        let (dir, kind) = (&self.dir, self.details.mark.kind);
        let mut steps = Vec::new();
        let mut replace = |path: PathBuf, certificates: &[CertificateDer]| {
            // Nothing else that was in the file, such as a key.
            let pem = certificates.iter().map(|one| to_pem("CERTIFICATE", one));
            let pem = pem.collect::<String>().into_bytes();
            if files::exists(&path)? {
                let before = files::read(&path, Rule::Trusted)?;
                if before == pem {
                    return Ok(None);
                }
                steps.push(Step::Public(files::old(&path), before));
            }
            Ok::<_, Error>(Some(Step::Public(path, pem)))
        };
        let trusted = replace(dir.trusted(), &self.cas())?;
        let certificate = replace(dir.certificate(kind), &self.certificate)?;

        let (from, to) = (self.before.key_is_in.clone(), dir.key(kind));
        let key = (from != to).then(|| Step::Rename {
            from,
            to: to.clone(),
        });
        if key.is_some() && files::exists(&to)? {
            // Maybe it is replaced because others could read it.
            let before = files::read_untrusted(&to)?;
            steps.push(Step::Secret(files::old(&to), before));
        }
        // It may be what is left when this was interrupted before.
        let request = dir.step_for_request(kind, self.details.key);

        // The key and its certificate at once, as nothing can start between them.
        steps.extend([trusted, key, certificate, request].into_iter().flatten());
        Ok(steps)
    }
}

fn missing(from: &[CertificateDer], others: &[CertificateDer]) -> Vec<Fingerprint> {
    let missing = from.iter().filter(|ca| !others.contains(ca));
    missing.map(|ca| Fingerprint::of(ca)).collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{Ca, Places, Request, Scope, Unsigned};

    fn dir(path: PathBuf) -> Dir {
        Places::new(Some(path)).unwrap().for_new_files().unwrap()
    }

    /// Whatever was done by the time somebody was interrupted.
    #[test]
    fn whoever_was_interrupted_does_the_same_again() {
        let now = SystemTime::now();
        // How many steps are done. There are three old files, and four new ones.
        for done in 0..=7 {
            let tmp = tempfile::tempdir().unwrap();
            let [first, second] = ["first", "second"].map(|name| {
                let cluster = dir(tmp.path().join(name));
                let ca = Ca::new(Scope::Cluster, now).unwrap();
                cluster.init(&ca, &[], now).unwrap();
                cluster
            });
            let sign = |cluster: &Dir, unsigned: &Unsigned| {
                let request = Request::read(&unsigned.request).unwrap();
                let mark = "netanvil:leader:a".parse().unwrap();
                let ca = cluster.ca().unwrap();
                let certificate = ca.sign(mark, &[], &request.key, None, now).unwrap();
                let to = cluster.path().join("leader.crt");
                cluster.issue(certificate, &to).unwrap();
                [to, cluster.trusted()]
            };
            let machine = dir(tmp.path().join("machine"));
            let unsigned = machine.new_request(Kind::Leader, &[]).unwrap();
            let files = sign(&first, &unsigned);
            machine.delivery(&files, now).unwrap().install().unwrap();
            let present = [
                machine.key(Kind::Leader),
                machine.certificate(Kind::Leader),
                machine.trusted(),
            ];
            let read = |path: &Path| std::fs::read(path).unwrap();
            let old = present.each_ref().map(|path| read(path));

            // Another key, and another CA.
            let next = machine.renew(Kind::Leader).unwrap();
            let files = sign(&second, &next);
            let new = [read(&next.key), read(&files[0]), read(&files[1])];
            let steps = machine.delivery(&files, now).unwrap().steps().unwrap();
            assert_eq!(steps.len(), 7);
            files::change(&steps[..done]).unwrap();

            if done == 5 {
                // The key is there, but not its certificate.
                let error = machine.renew(Kind::Leader).unwrap_err().to_string();
                assert!(error.contains("was interrupted. Do that again"), "{error}");
            }
            machine.delivery(&files, now).unwrap().install().unwrap();
            assert_eq!(present.each_ref().map(|path| read(path)), new, "{done}");
            let kept = present.each_ref().map(|path| files::old(path));
            assert_eq!(kept.map(|path| read(&path)), old, "{done}");
            let request = Request::read(&machine.request(Kind::Leader)).unwrap();
            assert_eq!(request.key.fingerprint(), next.fingerprint, "{done}");
            assert!(!next.key.exists() && !next.request.exists(), "{done}");
            machine.renew(Kind::Leader).unwrap();
        }
    }

    /// Only the name of its request was missing when somebody was interrupted. Later,
    /// nobody remembers that.
    #[test]
    fn whoever_was_interrupted_at_the_end_can_go_on() {
        let now = SystemTime::now();
        let tmp = tempfile::tempdir().unwrap();
        let cluster = dir(tmp.path().join("cluster"));
        let ca = Ca::new(Scope::Cluster, now).unwrap();
        cluster.init(&ca, &[Kind::Metrics], now).unwrap();
        let next = cluster.renew(Kind::Metrics).unwrap();
        std::fs::rename(&next.key, cluster.key(Kind::Metrics)).unwrap();
        let request = Request::read(&next.request).unwrap();
        let mark = "netanvil:metrics:a".parse().unwrap();
        let certificate = ca.sign(mark, &[], &request.key, None, now).unwrap();
        std::fs::remove_file(cluster.certificate(Kind::Metrics)).unwrap();
        let to = cluster.certificate(Kind::Metrics);
        cluster.issue(certificate, &to).unwrap();
        assert!(next.request.exists());
        assert_eq!(cluster.waiting(Kind::Metrics).unwrap(), None);

        let after = cluster.renew(Kind::Metrics).unwrap();
        assert_ne!(after.fingerprint, next.fingerprint);
        let last = Request::read(&cluster.request(Kind::Metrics)).unwrap();
        assert_eq!(last.key.fingerprint(), next.fingerprint);
    }
}
