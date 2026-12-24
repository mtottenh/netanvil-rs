//! What comes back from the machine with the CA.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rustls::pki_types::CertificateDer;

use crate::files::{self, Rule};
use crate::keys::to_pem;
use crate::tls::{believe, certificates, is_ca, Content};
use crate::{Details, Dir, Error, Files, Fingerprint};

/// A certificate for a key of this machine, and the CA that has signed it. All of it
/// has been checked, but nothing has changed yet.
pub struct Delivery {
    dir: Dir,
    details: Details,
    /// Those that belong into each file.
    certificate: Vec<CertificateDer<'static>>,
    trusted: Vec<CertificateDer<'static>>,
    /// Whom this machine has trusted so far.
    trusted_before: Vec<CertificateDer<'static>>,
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
        let key = self.key(kind);
        if !files::exists(&key)? {
            return Err(Error::file(path)(format!(
                "this is for the {kind} {}, but there is no {}. If this is the right machine, name \
                 the directory of the key with --certs. To make a key and a request: netanvil-cli \
                 certs request --as {kind}",
                details.mark.name,
                key.display()
            )));
        }

        let before = self.trusted_now()?;
        let (trusted, from) = match cas {
            Some((path, pem, _)) => (pem, path.clone()),
            None if before.is_none() => {
                return Err(Error::Refused(format!(
                    "this machine trusts no CA yet. Copy {} from the machine with the CA as well, \
                     and name both files",
                    self.trusted().file_name().unwrap_or_default().display()
                )))
            }
            None => (before.clone().unwrap_or_default(), self.trusted()),
        };
        let content = Content {
            trusted,
            certificate,
            key: files::read(&key, Rule::Secret)?,
        };
        let files = Files {
            trusted: from,
            certificate: path.clone(),
            key,
        };
        let usable = files.check(content, kind, now)?;
        believe(&usable.cas, &chain, &details, now).map_err(Error::file(path))?;
        Ok(Delivery {
            dir: self.clone(),
            details,
            certificate: chain,
            trusted: usable.cas.into_iter().map(|ca| ca.der).collect(),
            trusted_before: match before {
                Some(pem) => certificates(&pem).map_err(Error::file(&self.trusted()))?,
                None => Vec::new(),
            },
        })
    }

    /// What says whom this machine trusts, if there is something.
    fn trusted_now(&self) -> Result<Option<Vec<u8>>, Error> {
        files::check_dir(self.path())?;
        let trusted = self.trusted();
        match files::exists(&trusted)? {
            true => files::read(&trusted, Rule::Trusted).map(Some),
            false => Ok(None),
        }
    }
}

impl Delivery {
    pub fn details(&self) -> &Details {
        &self.details
    }

    /// The CAs that this machine would trust from now on.
    pub fn new_cas(&self) -> Vec<Fingerprint> {
        missing(&self.trusted, &self.trusted_before)
    }

    /// The CAs that it would not trust any more.
    pub fn lost_cas(&self) -> Vec<Fingerprint> {
        missing(&self.trusted_before, &self.trusted)
    }

    /// Put everything in its place. What was there before is kept, with the ending
    /// `.old`.
    pub fn install(self) -> Result<(), Error> {
        let certificate = self.dir.certificate(self.details.mark.kind);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for (path, certificates) in [
            (self.dir.trusted(), &self.trusted),
            (certificate, &self.certificate),
        ] {
            // Nothing else that was in the file, such as a key.
            let pem = certificates.iter().map(|one| to_pem("CERTIFICATE", one));
            let pem = pem.collect::<String>().into_bytes();
            if files::exists(&path)? {
                let before = files::read(&path, Rule::Trusted)?;
                if before == pem {
                    continue;
                }
                old.push((with_ending(&path, ".old"), before));
            }
            new.push((path, pem));
        }
        files::replace_public(&[old, new].concat())
    }
}

fn missing(from: &[CertificateDer], others: &[CertificateDer]) -> Vec<Fingerprint> {
    let missing = from.iter().filter(|ca| !others.contains(ca));
    missing.map(|ca| Fingerprint::of(ca)).collect()
}

fn with_ending(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ending);
    name.into()
}
