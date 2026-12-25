//! Requests for the certificates of a machine: the first of each kind, and all others
//! after it.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use netanvil_serve::{Kind, Mark, Usage};
use rustls::pki_types::CertificateDer;

use crate::certificate::{addresses, check_addresses, how_to_request};
use crate::files::{self, Rule, Step};
use crate::keys::PrivateKey;
use crate::tls::{certificates, check_kind, is_of_another_ca, parse, Trust, TrustedCa};
use crate::{Address, Ca, Details, Dir, Error, Fingerprint, Lifetime, Request};

/// A key of this machine, and a request for its certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsigned {
    pub kind: Kind,
    pub request: PathBuf,
    pub key: PathBuf,
    /// Of the public key.
    pub fingerprint: Fingerprint,
    pub addresses: Vec<Address>,
    /// Whether there is something of this kind already. It stays in use until the next
    /// certificate is there, see [`Dir::delivery`].
    pub is_next: bool,
    /// Whose the present certificate is, if there is one that says so.
    pub owner: Option<Mark>,
}

/// How far a machine has come on the way to a certificate.
enum Progress {
    /// Nobody has asked for one, or it is there.
    None,
    /// There are a key and a request for it.
    Requested(Unsigned),
    /// There is only the key for the next certificate.
    WithoutRequest,
    /// The key is in its place already, but not the certificate. Somebody was
    /// interrupted between the two.
    KeyInPlace(Unsigned),
}

impl Dir {
    /// Make a key, and a request for a certificate for it. The key stays here.
    pub fn new_request(&self, kind: Kind, addresses: &[Address]) -> Result<Unsigned, Error> {
        check_addresses(kind, addresses)?;
        files::create_dir_all(self.path())?;
        files::check_dir(self.path())?;
        let _lock = self.lock()?;
        self.finish(kind)?;
        // One at a time, so that nobody has the wrong one signed.
        if let Some(waiting) = self.waiting(kind)? {
            return Err(Error::Waiting(Box::new(waiting)));
        }
        self.begin(kind, addresses)
    }

    /// The same if nothing waits, while this directory is locked.
    fn begin(&self, kind: Kind, addresses: &[Address]) -> Result<Unsigned, Error> {
        let private = PrivateKey::new()?;
        let text = Request::create(&private, addresses)?;
        let (key, request) = (self.key(kind), self.request(kind));
        let mut is_next = false;
        for present in [&self.certificate(kind), &key, &request] {
            is_next |= files::exists(present)?;
        }
        let new = match is_next {
            true => (self.next_key(kind), self.next_request(kind)),
            false => (key.clone(), request),
        };
        // Whoever can read the present one needs this one as well.
        match is_next && files::exists(&key)? {
            true => files::create_key_like(&key, &new.0, private.pem()),
            false => files::create(&new.0, private.pem()),
        }?;
        files::create(&new.1, text).inspect_err(|_| files::remove(&new.0))?;
        Ok(Unsigned {
            kind,
            key: new.0,
            request: new.1,
            fingerprint: private.public()?.fingerprint(),
            addresses: addresses.to_vec(),
            is_next,
            owner: self.owner(kind),
        })
    }

    /// The request of this kind that was made last, if its certificate is not here yet.
    pub fn waiting(&self, kind: Kind) -> Result<Option<Unsigned>, Error> {
        match self.progress(kind)? {
            Progress::None => Ok(None),
            Progress::Requested(unsigned) => Ok(Some(unsigned)),
            Progress::WithoutRequest => Err(Error::file(&self.next_key(kind))(
                "its request is not here any more. If that is being signed, wait for the \
                 certificate and install it. Otherwise remove the key"
                    .into(),
            )),
            Progress::KeyInPlace(unsigned) => Err(Error::file(&unsigned.request)(
                "its key is in its place already, but the certificate is not, because \
                 'netanvil-cli certs install' or 'certs renew' was interrupted. Do that again"
                    .into(),
            )),
        }
    }

    fn progress(&self, kind: Kind) -> Result<Progress, Error> {
        let has = |path: &PathBuf| files::exists(path);
        let next = (self.next_key(kind), self.next_request(kind));
        let first = (self.key(kind), self.request(kind));
        Ok(match (has(&next.0)?, has(&next.1)?) {
            (true, true) => Progress::Requested(self.unsigned(kind, next, true)?),
            (true, false) => Progress::WithoutRequest,
            // The key gets its name before the certificate, and the request after both.
            (false, true) => {
                let unsigned = self.unsigned(kind, (first.0, next.1), true)?;
                let wanted = Some(unsigned.fingerprint);
                if self.key_of_certificate(kind) == wanted {
                    Progress::None
                } else if fingerprint_of(&unsigned.key).ok() == wanted {
                    Progress::KeyInPlace(unsigned)
                } else {
                    let why = format!("this is of no use without {}. Remove it", next.0.display());
                    return Err(Error::file(&unsigned.request)(why));
                }
            }
            // A key without its request may be one that somebody else has made.
            _ if !has(&self.certificate(kind))? && has(&first.0)? && has(&first.1)? => {
                Progress::Requested(self.unsigned(kind, first, false)?)
            }
            _ => Progress::None,
        })
    }

    fn unsigned(
        &self,
        kind: Kind,
        (key, request): (PathBuf, PathBuf),
        is_next: bool,
    ) -> Result<Unsigned, Error> {
        let asked = Request::read(&request)?;
        Ok(Unsigned {
            kind,
            key,
            request,
            fingerprint: asked.key.fingerprint(),
            addresses: asked.addresses,
            is_next,
            owner: self.owner(kind),
        })
    }

    /// Whoever wants another certificate need not have one that can be read.
    fn owner(&self, kind: Kind) -> Option<Mark> {
        Mark::read(&self.present(kind)?).ok()?
    }

    /// The key that the present certificate is for.
    fn key_of_certificate(&self, kind: Kind) -> Option<Fingerprint> {
        let certificate = self.present(kind)?;
        let key = Fingerprint::of(parse(&certificate).ok()?.public_key().raw);
        Some(key)
    }

    fn present(&self, kind: Kind) -> Option<CertificateDer<'static>> {
        let pem = files::read(&self.certificate(kind), Rule::Trusted).ok()?;
        certificates(&pem).ok()?.into_iter().next()
    }

    /// The last step on the way to a certificate for this key: its request, which was
    /// for the next one, becomes that of the present one.
    pub(crate) fn step_for_request(&self, kind: Kind, key: Fingerprint) -> Option<Step> {
        let (from, to) = (self.next_request(kind), self.request(kind));
        let is_done = Request::read(&from).is_ok_and(|asked| asked.key.fingerprint() == key);
        is_done.then_some(Step::Rename { from, to })
    }

    /// Do the last step if somebody was interrupted just before it. Otherwise nobody
    /// could ask for another certificate.
    fn finish(&self, kind: Kind) -> Result<(), Error> {
        let key = self.key_of_certificate(kind);
        let step = key.and_then(|key| self.step_for_request(kind, key));
        files::change(step.as_slice())
    }

    /// The same as [`Dir::new_request`] with the addresses of the present certificate.
    pub fn renew(&self, kind: Kind) -> Result<Unsigned, Error> {
        let addresses = self.present_addresses(kind)?;
        self.new_request(kind, &addresses)
    }

    fn present_addresses(&self, kind: Kind) -> Result<Vec<Address>, Error> {
        let certificate = self.certificate(kind);
        if !files::exists(&certificate)? {
            if let Some(waiting) = self.waiting(kind)? {
                return Err(Error::Waiting(Box::new(waiting)));
            }
            return Err(Error::file(&certificate)(format!(
                "there is nothing to renew. For the first one: {}",
                how_to_request(kind, Some(self.path()))
            )));
        }
        let pem = files::read(&certificate, Rule::Trusted)?;
        addresses_of(&pem, kind).map_err(Error::file(&certificate))
    }

    /// The CA in this directory if it has signed the certificate of this kind, and this
    /// machine trusts it. Then it can sign the next one as well.
    pub fn ca_of(&self, kind: Kind) -> Result<Option<Ca>, Error> {
        let certificate = self.certificate(kind);
        if !files::exists(&self.of_ca())? || !files::exists(&certificate)? {
            return Ok(None);
        }
        let ca = self.ca()?;
        let chain = certificates(&files::read(&certificate, Rule::Trusted)?);
        let chain = chain.map_err(Error::file(&certificate))?;
        let trusted = self.trusted_cas()?;
        let is_trusted = trusted.iter().any(|one| one.der == *ca.certificate());
        let only = Trust::new(vec![TrustedCa::read(ca.certificate().clone())?], Vec::new())?;
        let is_its_own = is_trusted && !is_of_another_ca(&only, &chain, kind);
        Ok(is_its_own.then_some(ca))
    }

    /// The same as [`Dir::renew`] with the CA in this directory, which signs at once. If
    /// that fails, the present certificate stays in use and nothing is left over.
    ///
    /// If there is a key or a request for the next certificate already, that is used:
    /// this may have been interrupted, or somebody has asked for other addresses.
    pub fn renew_here(
        &self,
        ca: &Ca,
        kind: Kind,
        lifetime: Option<Lifetime>,
        now: SystemTime,
    ) -> Result<Details, Error> {
        Lifetime::of(kind, lifetime)?;
        let _lock = self.lock()?;
        let Some(owner) = self.owner(kind) else {
            return Err(match self.waiting(kind)? {
                // Whoever signs that has to say it.
                Some(unsigned) => Error::Waiting(Box::new(unsigned)),
                None => Error::Refused(format!(
                    "the present certificate does not say whose it is, so the next one needs a \
                     name. Begin with a request: {}",
                    how_to_request(kind, Some(self.path()))
                )),
            });
        };
        self.finish(kind)?;
        let (unsigned, is_new) = match self.progress(kind)? {
            Progress::None => (self.begin(kind, &self.present_addresses(kind)?)?, true),
            Progress::WithoutRequest => (self.request_again(kind)?, false),
            Progress::Requested(unsigned) | Progress::KeyInPlace(unsigned) => (unsigned, false),
        };
        let signed = self.sign_here(ca, owner, &unsigned, lifetime, now);
        signed.map_err(|e| match is_new {
            true => {
                files::remove(&unsigned.key);
                files::remove(&unsigned.request);
                e
            }
            // Otherwise it would be the same the next time.
            false => Error::file(&unsigned.request)(format!(
                "{e}. This request was there before. To begin again, remove it and {}",
                unsigned.key.display()
            )),
        })
    }

    /// A request for the key of the next certificate. Another one may have been signed
    /// elsewhere by now, and that certificate is for the same key.
    fn request_again(&self, kind: Kind) -> Result<Unsigned, Error> {
        let (key, request) = (self.next_key(kind), self.next_request(kind));
        let text = Request::create(&private_key(&key)?, &self.present_addresses(kind)?)?;
        files::create(&request, text)?;
        self.unsigned(kind, (key, request), true)
    }

    fn sign_here(
        &self,
        ca: &Ca,
        owner: Mark,
        unsigned: &Unsigned,
        lifetime: Option<Lifetime>,
        now: SystemTime,
    ) -> Result<Details, Error> {
        let request = Request::read(&unsigned.request)?;
        // Or else another machine would get a certificate with the name of this one.
        if fingerprint_of(&unsigned.key)? != request.key.fingerprint() {
            let key = unsigned.key.display();
            return Err(Error::Refused(format!("this is not for the key {key}")));
        }
        let certificate = ca.sign(owner, &request.addresses, &request.key, lifetime, now)?;
        let details = certificate.details().clone();
        let place = files::unfinished_dir(self.path())?;
        let to = place.path().join("next.crt");
        self.give_out(ca, certificate, &to, now)?;
        self.delivery(&[to], now)?.put_in_place()?;
        Ok(details)
    }
}

fn private_key(path: &Path) -> Result<PrivateKey, Error> {
    PrivateKey::from_pem(&files::read(path, Rule::Secret)?).map_err(Error::file(path))
}

/// Of the public key that belongs to the private key in a file.
fn fingerprint_of(key: &Path) -> Result<Fingerprint, Error> {
    Ok(private_key(key)?.public()?.fingerprint())
}

/// Where the owner of a certificate is. It can be one from before there were marks.
fn addresses_of(pem: &[u8], kind: Kind) -> Result<Vec<Address>, String> {
    let chain = certificates(pem)?;
    if let Some(mark) = Mark::read(&chain[0])? {
        check_kind(&mark, kind)?;
    }
    match kind.usage() {
        Usage::Server => addresses(&parse(&chain[0])?),
        // Those of another program can have some.
        Usage::Client => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clock, Places, Scope};

    /// Where the CA is, nobody else can do the rest. There are as many cases as files that
    /// get their name one after the other.
    #[test]
    fn whoever_was_interrupted_renews_again() {
        let (kind, now) = (Kind::Leader, SystemTime::now());
        let read = |path: &Path| std::fs::read(path).unwrap();
        // How much there is of the next certificate: only its key, the request as well, or
        // also so many of the steps by which everything gets in its place.
        for done in [None, Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)] {
            let tmp = tempfile::tempdir().unwrap();
            let places = Places::new(Some(tmp.path().join("certs"))).unwrap();
            let dir = places.for_new_files().unwrap();
            let ca = Ca::new(Scope::ThisMachine, now).unwrap();
            dir.init(&ca, &[kind], now).unwrap();
            let first = read(&dir.key(kind));
            let next = dir.renew(kind).unwrap();
            let second = read(&next.key);
            match done {
                None => std::fs::remove_file(&next.request).unwrap(),
                Some(done) => {
                    let request = Request::read(&next.request).unwrap();
                    let owner = next.owner.clone().unwrap();
                    let certificate = ca.sign(owner, &[], &request.key, None, now).unwrap();
                    let signed = tmp.path().join("signed.crt");
                    dir.issue(&ca, certificate, &signed, now).unwrap();
                    let steps = dir.delivery(&[signed], now).unwrap().steps().unwrap();
                    assert_eq!(steps.len(), 5);
                    files::change(&steps[..done]).unwrap();
                }
            }

            let details = dir.renew_here(&ca, kind, None, now).unwrap();
            let clock = Clock::new(move || now);
            dir.files(kind).client(kind, Kind::Agent, clock).unwrap();
            let own = dir.own().unwrap().remove(0).unwrap();
            assert_eq!(own.serial, details.serial, "{done:?}");
            // From the fourth step on, there was only a name to change.
            let is_done = done >= Some(4);
            assert_eq!(read(&dir.key(kind)) == second, !is_done, "{done:?}");
            let last = if is_done { second } else { first };
            assert_eq!(read(&dir.old_key(kind)), last, "{done:?}");
            assert!(!next.key.exists() && !next.request.exists(), "{done:?}");
            let request = Request::read(&dir.request(kind)).unwrap();
            assert_eq!(request.key.fingerprint(), details.key, "{done:?}");
            let again = dir.renew_here(&ca, kind, None, now).unwrap();
            assert_ne!(again.key, details.key);
        }
    }
}
