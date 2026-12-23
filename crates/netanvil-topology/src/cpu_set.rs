//! Sets and lists of CPUs.

use std::ops::{BitAnd, BitOr, Sub};

use crate::CpuId;

type Word = libc::c_ulong;
const BITS: usize = Word::BITS as usize;

/// No machine has a CPU with this number. Limits what a list like `0-4294967295`
/// can do.
pub(crate) const MAX_CPUS: usize = 1 << 20;

/// A set of CPUs of any size.
///
/// ```
/// use netanvil_topology::CpuSet;
///
/// let usable: CpuSet = "0-3,8".parse()?;
/// let core: CpuSet = "0,64".parse()?;
/// assert_eq!((&usable - &core).to_string(), "1-3,8");
/// // Somebody else can run on the other thread of this core.
/// assert!(!core.is_subset(&usable));
/// # Ok::<(), netanvil_topology::ParseCpuListError>(())
/// ```
#[derive(Clone, Default)]
pub struct CpuSet {
    /// In the format of the kernel. There can be zeros at the end.
    words: Vec<Word>,
}

impl CpuSet {
    pub const fn new() -> Self {
        Self { words: Vec::new() }
    }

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

    pub fn is_subset(&self, other: &Self) -> bool {
        self.zip(other).all(|(ours, theirs)| ours & !theirs == 0)
    }

    pub fn first(&self) -> Option<CpuId> {
        self.iter().next()
    }

    /// In ascending order.
    pub fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        self.words.iter().enumerate().flat_map(|(index, &word)| {
            let mut rest = word;
            std::iter::from_fn(move || {
                let bit = rest.trailing_zeros() as usize;
                rest &= rest.wrapping_sub(1);
                (bit < BITS).then_some(CpuId(index * BITS + bit))
            })
        })
    }

    /// The words of both, as many as the longer one has.
    fn zip<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = (Word, Word)> + 'a {
        let words = self.words.len().max(other.words.len());
        let word = |set: &Self, index| set.words.get(index).copied().unwrap_or(0);
        (0..words).map(move |index| (word(self, index), word(other, index)))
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

/// The CPUs that are in both sets.
impl BitAnd for &CpuSet {
    type Output = CpuSet;

    fn bitand(self, other: Self) -> CpuSet {
        let words = self.zip(other).map(|(a, b)| a & b).collect();
        CpuSet { words }
    }
}

/// The CPUs that are in at least one of the sets.
impl BitOr for &CpuSet {
    type Output = CpuSet;

    fn bitor(self, other: Self) -> CpuSet {
        let words = self.zip(other).map(|(a, b)| a | b).collect();
        CpuSet { words }
    }
}

/// The CPUs that are only in the first set.
impl Sub for &CpuSet {
    type Output = CpuSet;

    fn sub(self, other: Self) -> CpuSet {
        let words = self.zip(other).map(|(a, b)| a & !b).collect();
        CpuSet { words }
    }
}

impl Extend<CpuId> for CpuSet {
    fn extend<T: IntoIterator<Item = CpuId>>(&mut self, cpus: T) {
        *self = &*self | &cpus.into_iter().collect();
    }
}

impl FromIterator<CpuId> for CpuSet {
    fn from_iter<T: IntoIterator<Item = CpuId>>(cpus: T) -> Self {
        let mut words = Vec::new();
        for CpuId(cpu) in cpus {
            if cpu / BITS >= words.len() {
                words.resize(cpu / BITS + 1, 0);
            }
            words[cpu / BITS] |= 1 << (cpu % BITS);
        }
        Self { words }
    }
}

impl PartialEq for CpuSet {
    fn eq(&self, other: &Self) -> bool {
        self.zip(other).all(|(a, b)| a == b)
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

/// A list like `0-3,8`, in any order.
impl std::str::FromStr for CpuSet {
    type Err = ParseCpuListError;

    fn from_str(text: &str) -> Result<Self, ParseCpuListError> {
        Ok(parse_cpu_list(text)?.into_iter().collect())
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
/// order, unlike a [`CpuSet`].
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
        let set: CpuSet = cpus.parse().unwrap();
        assert_eq!(set.to_string(), cpus);
        assert_eq!(set.iter().collect::<Vec<_>>(), list(cpus));
        assert_eq!(set.len(), 6);
        assert!(!set.contains(CpuId(1)) && !set.contains(CpuId(1 << 30)));
        assert!(CpuSet::new().is_empty());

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

    #[test]
    fn sets_of_different_sizes_can_be_combined() {
        let set = |text: &str| text.parse::<CpuSet>().unwrap();
        let (small, large) = (set("0-3,8"), set("2-4,1500"));
        assert_eq!(&small & &large, set("2-3"));
        assert_eq!(&small | &large, set("0-4,8,1500"));
        assert_eq!(&small - &large, set("0-1,8"));
        assert_eq!(&large - &small, set("4,1500"));
        // Zeros at the end do not count.
        assert!((&large & &small).is_subset(&small));
        assert!(!large.is_subset(&small) && !small.is_subset(&large));
        assert!(CpuSet::new().is_subset(&CpuSet::new()));
    }
}
