//! What comes back from the machine with the CA.

use std::path::PathBuf;
use std::time::SystemTime;

use netanvil_serve::Kind;
use rustls::pki_types::CertificateDer;

use crate::ca::is_same_ca;
use crate::certificate::how_to_request;
use crate::files::{self, Rule, Step};
use crate::keys::{to_pem, PrivateKey};
use crate::tls::{believe, certificates, certificates_in, is_ca, OwnContent, Trust, TrustedCa};
use crate::{Details, Dir, Error, Files, Fingerprint, List};

/// Certificates and lists that belong on this machine. All of it has been checked, but
/// nothing has changed yet.
pub struct Delivery {
    dir: Dir,
    signed: Option<Signed>,
    /// Whom this machine would trust.
    trust: Trust,
    before: Before,
}

/// A certificate for a key of this machine.
struct Signed {
    details: Details,
    /// With those between it and the CA.
    chain: Vec<CertificateDer<'static>>,
}

/// What a machine has before something is installed.
struct Before {
    trust: Trust,
    /// `None` if there is no certificate to install.
    key: Option<Key>,
}

/// The key for a certificate.
#[derive(PartialEq, Eq)]
struct Key {
    pem: Vec<u8>,
    /// Where it is: that of the present certificate, or the one that
    /// [`Dir::new_request`] has made for the next.
    path: PathBuf,
}

impl Dir {
    /// Look at what came from the machine with the CA: the certificate for a key in
    /// this directory, that of the CA, and its list of revoked ones. The CA has to be
    /// here already if it is not among them.
    ///
    /// Anybody could have made these files. So the certificate has to be for this key,
    /// a CA has to have signed the list, and somebody has to say whether a new CA is the
    /// right one.
    pub fn delivery(&self, files: &[PathBuf], now: SystemTime) -> Result<Delivery, Error> {
        let (mut own, mut cas, mut lists) = (None, None, Vec::new());
        for path in files {
            let pem = files::read_untrusted(path)?;
            let certificates = certificates_in(&pem).map_err(Error::file(path))?;
            let new_lists = List::all_in(&pem).map_err(Error::file(path))?;
            if certificates.is_empty() && new_lists.is_empty() {
                let error = "there is neither a certificate nor a list of revoked ones in it";
                return Err(Error::file(path)(error.into()));
            }
            lists.extend(new_lists.into_iter().map(|list| (path, list)));
            let Some(first) = certificates.first() else {
                continue;
            };
            let (place, what) = match is_ca(first).map_err(Error::file(path))? {
                true => (&mut cas, "the CAs"),
                false => (&mut own, "a certificate for this machine"),
            };
            if place.replace((path, pem, certificates)).is_some() {
                let error = format!("it has {what}, and so has another one of these files");
                return Err(Error::file(path)(error));
            }
        }

        let own = match own {
            Some((path, pem, chain)) => {
                let details = Details::read(&chain[0]).map_err(Error::file(path))?;
                Some((path, pem, Signed { details, chain }))
            }
            None => None,
        };
        let details = own.as_ref().map(|(_, _, signed)| &signed.details);
        let before = self.before(details)?;
        let own = match (own, &before.key) {
            (Some((path, pem, signed)), Some(key)) => Some((path, pem, signed, key)),
            (Some((path, _, signed)), None) => {
                let mark = &signed.details.mark;
                return Err(Error::file(path)(format!(
                    "this is for the {} {}, but there is no {}. If this is the right machine, \
                     name the directory of the key with --certs. To make a key and a request: {}",
                    mark.kind,
                    mark.name,
                    self.key(mark.kind).display(),
                    how_to_request(mark.kind, Some(self.path()))
                )));
            }
            (None, _) => None,
        };
        let (from, cas) = match cas {
            Some((path, _, certificates)) => (path.clone(), certificates),
            None if before.trust.cas.is_empty() => {
                return Err(Error::Refused(format!(
                    "this machine trusts no CA yet. Copy {} from the machine with the CA as well, \
                     and name all these files",
                    self.trusted().file_name().unwrap_or_default().display()
                )))
            }
            None => {
                let cas = before.trust.cas.iter().map(|ca| ca.der.clone());
                (self.trusted(), cas.collect())
            }
        };
        let mut trust = cas
            .into_iter()
            .map(TrustedCa::read)
            .collect::<Result<_, _>>()
            .and_then(|cas| Trust::new(cas, before.trust.others.clone()))
            .map_err(Error::file(&from))?;
        // Those of CAs that would not be trusted any more are not needed.
        for list in before.trust.cas.iter().filter_map(TrustedCa::list) {
            for ca in &mut trust.cas {
                ca.take(list).map_err(Error::file(&self.revoked()))?;
            }
        }
        for (path, list) in lists {
            if !trust.take_new(&list).map_err(Error::file(path))? {
                let lists = self.revoked();
                return Err(Error::file(path)(format!(
                    "no CA in {} has signed this list. If it is that of a CA between one of them \
                     and the certificates, add it to {} yourself: cat {} >> {}",
                    from.display(),
                    lists.display(),
                    path.display(),
                    lists.display()
                )));
            }
        }

        // Where each of them is now, as errors name it.
        let files = Files {
            trusted: from,
            ..self.files(Kind::Agent)
        };
        files.check_cas(&trust, now)?;
        let mut signed = None;
        if let Some((path, pem, certificate, key)) = own {
            let kind = certificate.details.mark.kind;
            let files = Files {
                certificate: path.clone(),
                key: key.path.clone(),
                ..files
            };
            let content = OwnContent {
                certificate: pem,
                key: key.pem.clone(),
            };
            files.own(&content, kind, Some(self.path()), now)?;
            believe(&trust, &certificate.chain, &certificate.details, now)
                .map_err(Error::file(path))?;
            signed = Some(certificate);
        }
        Ok(Delivery {
            dir: self.clone(),
            signed,
            trust,
            before,
        })
    }

    /// What there is, and which key a certificate is for.
    fn before(&self, details: Option<&Details>) -> Result<Before, Error> {
        let trust = self.trust()?.unwrap_or_default();
        let mut key = None;
        if let Some(details) = details {
            let kind = details.mark.kind;
            // If the next one fits, it does not matter what may be wrong with the present
            // one. If none of them fits, this will show that the present one does not.
            for path in [self.next_key(kind), self.key(kind)] {
                if !files::exists(&path)? {
                    continue;
                }
                let pem = files::read(&path, Rule::Secret)?;
                let public = PrivateKey::from_pem(&pem).and_then(|key| key.public());
                let fits = public.is_ok_and(|public| public.fingerprint() == details.key);
                key = Some(Key { pem, path });
                if fits {
                    break;
                }
            }
        }
        Ok(Before { trust, key })
    }
}

/// A CA that a machine trusts already, with another life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenewedCa {
    pub fingerprint: Fingerprint,
    pub until: SystemTime,
}

impl Delivery {
    /// The certificate for this machine, if there is one.
    pub fn details(&self) -> Option<&Details> {
        self.signed.as_ref().map(|signed| &signed.details)
    }

    /// The CAs that this machine would trust from now on. Whoever has the key of one of
    /// them controls it.
    pub fn new_cas(&self) -> Vec<Fingerprint> {
        let before = &self.before.trust.cas;
        let is_known = |new: &TrustedCa| before.iter().any(|old| is_or_becomes(old, new));
        let new = self.trust.cas.iter().filter(|ca| !is_known(ca));
        new.map(TrustedCa::fingerprint).collect()
    }

    /// The CAs that it would not trust any more.
    pub fn lost_cas(&self) -> Vec<Fingerprint> {
        let is_kept = |old: &TrustedCa| self.trust.cas.iter().any(|new| is_or_becomes(old, new));
        let lost = self.before.trust.cas.iter().filter(|ca| !is_kept(ca));
        lost.map(TrustedCa::fingerprint).collect()
    }

    /// The CAs that only have got another life. Nobody but the CA itself can do that.
    pub fn renewed_cas(&self) -> Vec<RenewedCa> {
        let before = &self.before.trust.cas;
        let is_renewed = |new: &&TrustedCa| {
            before.iter().all(|old| old.der != new.der)
                && before.iter().any(|old| is_or_becomes(old, new))
        };
        let renewed = self.trust.cas.iter().filter(is_renewed);
        renewed
            .map(|new| RenewedCa {
                fingerprint: new.fingerprint(),
                until: new.until(),
            })
            .collect()
    }

    /// The lists that this machine does not have yet.
    pub fn new_lists(&self) -> Vec<&List> {
        let known: Vec<_> = self.before.trust.lists().collect();
        self.trust.lists().filter(|l| !known.contains(l)).collect()
    }

    /// The other certificates of this machine that none of the CAs has signed which it
    /// would trust. Whoever trusts the same ones does not accept them.
    pub fn of_another_ca(&self) -> Result<Vec<Kind>, Error> {
        let new = self.details().map(|details| details.mark.kind);
        self.dir.not_signed_by(&self.trust, new)
    }

    /// Put everything in its place. A certificate or key that was there before is kept,
    /// with the ending `.old`.
    ///
    /// If this process is killed on the way, only a part of that may be done. The same
    /// once more then does the rest.
    pub fn install(self) -> Result<(), Error> {
        files::create_dir_all(self.dir.path())?;
        let _lock = self.dir.lock()?;
        self.put_in_place()
    }

    /// The same while the directory is locked.
    pub(crate) fn put_in_place(mut self) -> Result<(), Error> {
        let present = self.dir.before(self.details())?;
        // Somebody may have agreed to a change of what was there then.
        if !self.before.is_like(&present) {
            return Err(Error::Refused(format!(
                "somebody else has just changed the files in {}, so nothing was changed now. Try \
                 it again",
                self.dir.path().display()
            )));
        }
        // A newer list replaces nothing of that, and must not be lost.
        let kept = self.trust.keep(&present.trust);
        kept.map_err(Error::file(&self.dir.revoked()))?;
        self.before = present;

        files::change(&self.steps()?)?;
        if let Some(signed) = &self.signed {
            // It was signed beside its request, and so will be the one after it.
            let path = self.dir.next_certificate(signed.details.mark.kind);
            let is_done = files::read_untrusted(&path)
                .is_ok_and(|pem| certificates(&pem).is_ok_and(|chain| chain == signed.chain));
            if is_done {
                files::remove(&path);
            }
        }
        Ok(())
    }

    pub(crate) fn steps(&self) -> Result<Vec<Step>, Error> {
        let dir = &self.dir;
        let mut steps = Vec::new();
        let mut replace = |path: PathBuf, certificates: Vec<&CertificateDer>| {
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
        let cas = self.trust.cas.iter().map(|ca| &ca.der);
        let mut new = vec![replace(dir.trusted(), cas.collect())?];
        // A new list says all that the one before does.
        new.push((!self.new_lists().is_empty()).then(|| {
            let lists: Vec<_> = self.trust.lists().cloned().collect();
            Step::Public(dir.revoked(), List::to_pem(&lists).into_bytes())
        }));
        if let (Some(Signed { details, chain }), Some(key)) = (&self.signed, &self.before.key) {
            let kind = details.mark.kind;
            let certificate = replace(dir.certificate(kind), chain.iter().collect())?;
            let to = dir.key(kind);
            let key = (key.path != to).then(|| Step::Rename {
                from: key.path.clone(),
                to: to.clone(),
            });
            if key.is_some() && files::exists(&to)? {
                // Maybe it is replaced because others could read it.
                let before = files::read_untrusted(&to)?;
                steps.push(Step::Secret(files::old(&to), before));
            }
            // It may be what is left when this was interrupted before.
            let request = dir.step_for_request(kind, details.key);
            // The key and its certificate at once, as nothing can start between them.
            new.extend([key, certificate, request]);
        }
        steps.extend(new.into_iter().flatten());
        Ok(steps)
    }
}

impl Before {
    /// Whether what a delivery replaces is still the same.
    fn is_like(&self, other: &Self) -> bool {
        let cas = |before: &Self| {
            let cas = before.trust.cas.iter().map(|ca| ca.der.clone());
            cas.collect::<Vec<_>>()
        };
        cas(self) == cas(other) && self.key == other.key
    }
}

/// Whether these are one CA, or the same CA that has got another life.
fn is_or_becomes(old: &TrustedCa, new: &TrustedCa) -> bool {
    old.der == new.der || is_same_ca(&old.der, &new.der).unwrap_or(false)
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
        // How many steps are done. There are three old files, and five new ones.
        for done in 0..=8 {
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
                cluster.issue(&ca, certificate, &to, now).unwrap();
                [to, cluster.trusted(), cluster.revoked()]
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
            assert_eq!(steps.len(), 8);
            files::change(&steps[..done]).unwrap();

            if done == 6 {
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
        cluster.issue(&ca, certificate, &to, now).unwrap();
        assert!(next.request.exists());
        assert_eq!(cluster.waiting(Kind::Metrics).unwrap(), None);

        let after = cluster.renew(Kind::Metrics).unwrap();
        assert_ne!(after.fingerprint, next.fingerprint);
        let last = Request::read(&cluster.request(Kind::Metrics)).unwrap();
        assert_eq!(last.key.fingerprint(), next.fingerprint);
    }
}
