//! Which cores are faster than others.
//!
//! No single source on Linux tells. There are three kinds of evidence, each with
//! a trap, so a core is ranked by all that are there.

use std::cmp::Reverse;
use std::collections::BTreeMap;

/// What Linux says about the speed of the cores. Each list has one entry for
/// each core, and is only there if something is known about all of them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Evidence {
    /// `cpu_capacity`: the kernel's own ranking, up to 1024. On hybrid CPUs from
    /// Intel with hyperthreading, it is 1024 for all cores, so equal values prove
    /// nothing.
    pub capacity: Option<Vec<u32>>,
    /// In which of Intel's lists for hybrid CPUs the core is, fastest first. Some
    /// kernels list low-power cores as efficient ones, or not at all.
    pub list: Option<Vec<usize>>,
    /// `cpuinfo_max_freq`. Cores of the same kind differ as well: a few of them
    /// may be clocked higher than the rest.
    pub max_khz: Option<Vec<u32>>,
}

/// A capacity that is more than this many percent below the next higher one
/// belongs to another kind of core.
const CAPACITY_GAP: u32 = 10;

/// The same for the maximum frequency, the weakest evidence. It is needed for
/// AMD chips with compact cores and for the low-power cores of some from Intel,
/// about which nothing else tells. Going by published clock speeds, those are at
/// least 25% slower, while cores of the same kind differ by up to 8%. A server
/// must not appear to have several kinds just because some cores are favoured.
const FREQUENCY_GAP: u32 = 20;

/// The kind of each core, 0 for the fastest. `None` without any evidence.
pub(crate) fn rank(evidence: &Evidence) -> Option<Vec<usize>> {
    let Evidence {
        capacity,
        list,
        max_khz,
    } = evidence;
    // From the strongest evidence to the weakest.
    let columns = [
        capacity.as_ref().map(|all| classes(all, CAPACITY_GAP)),
        list.clone(),
        max_khz.as_ref().map(|all| classes(all, FREQUENCY_GAP)),
    ];
    let columns: Vec<_> = columns.into_iter().flatten().collect();
    let cores = columns.first()?.len();
    let key = |core| -> Vec<usize> { columns.iter().map(|column| column[core]).collect() };
    let mut kinds: BTreeMap<_, _> = (0..cores).map(|core| (key(core), 0)).collect();
    for (index, kind) in kinds.values_mut().enumerate() {
        *kind = index;
    }
    Some((0..cores).map(|core| kinds[&key(core)]).collect())
}

/// Number the values from the highest down. A new class starts where one is more
/// than `gap` percent below the next higher one.
fn classes(values: &[u32], gap: u32) -> Vec<usize> {
    let mut sorted = values.to_vec();
    sorted.sort_unstable_by_key(|&value| Reverse(value));
    let mut classes = BTreeMap::new();
    let (mut class, mut higher) = (0, 0);
    for value in sorted {
        if u64::from(value) * 100 < higher * u64::from(100 - gap) {
            class += 1;
        }
        classes.insert(value, class);
        higher = u64::from(value);
    }
    values.iter().map(|value| classes[value]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// So many cores with the same value, and so on.
    fn runs<T: Copy>(runs: &[(usize, T)]) -> Option<Vec<T>> {
        let run = |&(cores, value): &(usize, T)| vec![value; cores];
        Some(runs.iter().flat_map(run).collect())
    }

    /// The first is recorded, the others use published clock speeds. Low-power
    /// cores that are in none of Intel's lists have number 3.
    #[test]
    fn kinds_of_known_processors() {
        let none = Evidence::default;
        let i7_1370p = runs(&[
            (2, 5_000),
            (1, 5_200),
            (1, 5_000),
            (1, 5_200),
            (1, 5_000),
            (8, 3_900),
        ]);
        let core_ultra_255h = runs(&[(6, 5_100), (8, 4_400), (2, 2_500)]);
        let machines: [(&str, Evidence, &[usize]); 12] = [
            (
                "Core i7-1370P",
                Evidence {
                    max_khz: i7_1370p.clone(),
                    ..none()
                },
                &[6, 8],
            ),
            (
                "the same with a newer kernel",
                Evidence {
                    capacity: runs(&[(14, 1024)]),
                    list: runs(&[(6, 0), (8, 1)]),
                    max_khz: i7_1370p,
                },
                &[6, 8],
            ),
            (
                "Core Ultra 7 155H, low-power cores listed as efficient ones",
                Evidence {
                    list: runs(&[(6, 0), (10, 1)]),
                    max_khz: runs(&[(6, 4_800), (8, 3_800), (2, 2_500)]),
                    ..none()
                },
                &[6, 8, 2],
            ),
            (
                "Core Ultra 7 255H",
                Evidence {
                    list: runs(&[(6, 0), (8, 1), (2, 2)]),
                    max_khz: core_ultra_255h.clone(),
                    ..none()
                },
                &[6, 8, 2],
            ),
            (
                "the same with a kernel that does not list the low-power cores",
                Evidence {
                    list: runs(&[(6, 0), (8, 1), (2, 3)]),
                    max_khz: core_ultra_255h,
                    ..none()
                },
                &[6, 8, 2],
            ),
            (
                "Core Ultra 7 258V, without hyperthreading",
                Evidence {
                    capacity: runs(&[(4, 1024), (4, 620)]),
                    list: runs(&[(4, 0), (4, 1)]),
                    max_khz: runs(&[(4, 4_800), (4, 3_700)]),
                },
                &[4, 4],
            ),
            (
                "Ryzen AI 9 HX 370",
                Evidence {
                    capacity: runs(&[(12, 1024)]),
                    max_khz: runs(&[(4, 5_157), (8, 3_300)]),
                    ..none()
                },
                &[4, 8],
            ),
            (
                "Ryzen 9 whose cores are all different",
                Evidence {
                    max_khz: Some(vec![5_881, 5_881, 5_737, 5_593, 5_449, 5_305, 5_161, 5_012]),
                    ..none()
                },
                &[8],
            ),
            (
                "Ryzen 9 with stacked cache on half of the cores",
                Evidence {
                    max_khz: runs(&[(8, 5_250), (8, 5_700)]),
                    ..none()
                },
                &[16],
            ),
            (
                "NVIDIA Grace",
                Evidence {
                    capacity: runs(&[(72, 1024)]),
                    max_khz: runs(&[(18, 3_474), (18, 3_447), (18, 3_429), (18, 3_402)]),
                    ..none()
                },
                &[72],
            ),
            (
                "ARM with three sizes",
                Evidence {
                    capacity: runs(&[(1, 1024), (3, 870), (4, 250)]),
                    ..none()
                },
                &[1, 3, 4],
            ),
            (
                "a virtual machine",
                Evidence {
                    capacity: runs(&[(4, 1024)]),
                    ..none()
                },
                &[4],
            ),
        ];
        for (name, evidence, expected) in machines {
            let kinds = rank(&evidence).unwrap();
            let count = |kind| kinds.iter().filter(|other| **other == kind).count();
            let kinds: Vec<_> = (0..=*kinds.iter().max().unwrap()).map(count).collect();
            assert_eq!(kinds, expected, "{name}");
        }
        assert_eq!(rank(&none()), None);
    }

    #[test]
    fn faster_cores_come_first_whatever_their_numbers() {
        let evidence = Evidence {
            capacity: Some(vec![250, 1024, 870, 870, 250]),
            ..Default::default()
        };
        assert_eq!(rank(&evidence).unwrap(), [2, 0, 1, 1, 2]);
        // Stronger evidence counts first.
        let evidence = Evidence {
            list: Some(vec![1, 0]),
            max_khz: Some(vec![5_000, 3_000]),
            ..Default::default()
        };
        assert_eq!(rank(&evidence).unwrap(), [1, 0]);
    }

    #[test]
    fn small_differences_do_not_make_another_kind() {
        let kinds = |evidence| rank(&evidence).unwrap();
        let of_capacity = |capacity| Evidence {
            capacity: Some(capacity),
            ..Default::default()
        };
        assert_eq!(kinds(of_capacity(vec![1000, 900])), [0, 0]);
        assert_eq!(kinds(of_capacity(vec![1000, 899])), [0, 1]);
        let of_frequency = |max_khz| Evidence {
            max_khz: Some(max_khz),
            ..Default::default()
        };
        assert_eq!(kinds(of_frequency(vec![5_000, 4_000])), [0, 0]);
        assert_eq!(kinds(of_frequency(vec![5_000, 3_999])), [0, 1]);
    }

    #[test]
    fn a_gap_is_measured_from_the_next_higher_value() {
        assert_eq!(classes(&[1000, 900, 810, 728], 10), [0, 0, 0, 1]);
        assert_eq!(classes(&[1000, 899], 10), [0, 1]);
        assert_eq!(classes(&[u32::MAX, 1, u32::MAX], 20), [0, 1, 0]);
        assert_eq!(classes(&[], 20), [0; 0]);
    }
}
