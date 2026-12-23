//! Sets and lists of CPUs.

use crate::CpuId;

type Word = libc::c_ulong;
const BITS: usize = Word::BITS as usize;

/// No machine has a CPU with this number. Limits what a list like `0-4294967295`
/// can do.
pub(crate) const MAX_CPUS: usize = 1 << 20;

/// A set of CPUs of any size.
#[derive(Clone, Default)]
pub struct CpuSet {
    /// In the format of the kernel. There can be zeros at the end.
    words: Vec<Word>,
}

impl CpuSet {
    pub fn contains(&self, cpu: CpuId) -> bool {
        let word = self.words.get(cpu.0 / BITS);
        word.is_some_and(|word| word >> (cpu.0 % BITS) & 1 == 1)
    }

    pub fn len(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// In ascending order.
    pub fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        let all = (0..self.words.len() * BITS).map(CpuId);
        all.filter(|&cpu| self.contains(cpu))
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn words(&self) -> &[Word] {
        &self.words
    }

    /// Get a set from a function that fails with `EINVAL` if there is not
    /// enough space for all CPUs that the kernel could have.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn read_words(
        mut get: impl FnMut(&mut [Word]) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        let mut words = vec![0; 1024 / BITS];
        loop {
            match get(&mut words) {
                Ok(()) => return Ok(Self { words }),
                Err(e)
                    if e.raw_os_error() == Some(libc::EINVAL) && words.len() * BITS < MAX_CPUS =>
                {
                    words = vec![0; words.len() * 2];
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Extend<CpuId> for CpuSet {
    fn extend<T: IntoIterator<Item = CpuId>>(&mut self, cpus: T) {
        for CpuId(cpu) in cpus {
            if cpu / BITS >= self.words.len() {
                self.words.resize(cpu / BITS + 1, 0);
            }
            self.words[cpu / BITS] |= 1 << (cpu % BITS);
        }
    }
}

impl FromIterator<CpuId> for CpuSet {
    fn from_iter<T: IntoIterator<Item = CpuId>>(cpus: T) -> Self {
        let mut set = Self::default();
        set.extend(cpus);
        set
    }
}

impl PartialEq for CpuSet {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for CpuSet {}

/// Like `0-3,8`.
impl std::fmt::Display for CpuSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&format_cpu_list(&self.iter().collect::<Vec<_>>()))
    }
}

impl std::fmt::Debug for CpuSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CpuSet({self})")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseCpuListError {
    #[error("'{0}' is not the number of a CPU")]
    Number(String),
    #[error("'{0}' is not a range of CPUs")]
    Range(String),
}

/// Parse a list like `0-3,8`, as used by the kernel and `taskset`. Keeps the
/// order.
pub fn parse_cpu_list(text: &str) -> Result<Vec<CpuId>, ParseCpuListError> {
    let parse = |number: &str| match number.trim().parse::<usize>() {
        Ok(cpu) if cpu < MAX_CPUS => Ok(cpu),
        _ => Err(ParseCpuListError::Number(number.into())),
    };
    let mut cpus = Vec::new();
    if text.trim().is_empty() {
        return Ok(cpus);
    }
    for part in text.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (parse(first)?, parse(last)?);
        if first > last {
            return Err(ParseCpuListError::Range(part.into()));
        }
        cpus.extend((first..=last).map(CpuId));
    }
    Ok(cpus)
}

/// The opposite of [`parse_cpu_list`].
pub fn format_cpu_list(cpus: &[CpuId]) -> String {
    let runs = cpus.chunk_by(|a, b| a.0 + 1 == b.0);
    let runs = runs.map(|run| match run {
        [cpu] => cpu.to_string(),
        _ => format!("{}-{}", run[0], run[run.len() - 1]),
    });
    runs.collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;

    fn list(text: &str) -> Vec<CpuId> {
        parse_cpu_list(text).unwrap()
    }

    #[test]
    fn lists() {
        assert_eq!(list("0-3,8,6-7\n"), [0, 1, 2, 3, 8, 6, 7].map(CpuId));
        assert_eq!(list("\n"), []);
        for text in ["0-3,8,6-7", "1500", ""] {
            assert_eq!(format_cpu_list(&list(text)), text);
        }
        for text in ["a", "3-1", "1,,2", "-1", "0-", "0-4294967295", "0-3:1/2"] {
            assert!(parse_cpu_list(text).is_err(), "{text}");
        }
    }

    #[test]
    fn sets_have_no_fixed_size() {
        let cpus = "0,63-64,1023-1024,5000";
        let set: CpuSet = list(cpus).into_iter().collect();
        assert_eq!(set.to_string(), cpus);
        assert_eq!(set.len(), 6);
        assert!(!set.contains(CpuId(1)) && !set.contains(CpuId(1 << 30)));
        assert!(CpuSet::default().is_empty());

        // A kernel built for 8192 CPUs.
        let kernel = |words: &mut [Word]| {
            if words.len() * BITS < 8192 {
                return Err(Error::from_raw_os_error(libc::EINVAL));
            }
            words[..set.words().len()].copy_from_slice(set.words());
            Ok(())
        };
        // Equal, although it has more words.
        assert_eq!(CpuSet::read_words(kernel).unwrap(), set);
        let refuse = |errno| move |_: &mut [_]| Err(Error::from_raw_os_error(errno));
        assert!(CpuSet::read_words(refuse(libc::EINVAL)).is_err());
        assert!(CpuSet::read_words(refuse(libc::EPERM)).is_err());
    }
}
