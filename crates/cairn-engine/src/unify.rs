//! `cairn unify`: which projects could move to a version another project already has, so the store keeps fewer
//! copies of the same package.
//!
//! For one package (at one variant) let `U` be the versions some project holds, `size(v)` the bytes of each, and
//! `A_i ⊆ U` the versions project `i` could use (its own plus every one the ecosystem says it accepts). Choose
//! `S ⊆ U` to minimise `Σ size(v), v ∈ S` subject to `S ∩ A_i ≠ ∅` for every project `i`: a minimum hitting set.
//! Ties go to fewer projects that have to move. It only reports; nothing is changed.
//!
//! Only versions already in the store are candidates, so no index is queried for the list of versions, and a
//! project is asked about each of them (`Ecosystem::accepts`, one resolver run each).

use std::collections::{BTreeMap, BTreeSet};

use cairn_core::{Accepts, EcosystemId, PackageName, ProjectRecord, StoreKey, Variant};

use crate::gc::{env_is_live, tree_size};
use crate::{Engine, EngineError, Event, Reporter};

/// One project that would have to change version.
#[derive(Clone, Debug)]
pub struct UnifyMove {
    pub project: ProjectRecord,
    pub from: StoreKey,
    pub to: StoreKey,
}

/// One package whose copies could be cut down.
#[derive(Clone, Debug)]
pub struct UnifyGroup {
    pub name: PackageName,
    pub keep: Vec<(StoreKey, u64)>,
    pub drop: Vec<(StoreKey, u64)>,
    pub moves: Vec<UnifyMove>,
    /// Bytes of the dropped versions, once every project has moved and `gc` has run.
    pub freed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct UnifyReport {
    /// Packages with a saving, biggest first.
    pub groups: Vec<UnifyGroup>,
    /// Packages held at more than one version, with or without a saving.
    pub duplicated: usize,
    /// Questions asked, and how many got no answer (treated as "no").
    pub asked: usize,
    pub unanswered: usize,
    pub first_unanswered: Option<String>,
}

struct Holder {
    project: ProjectRecord,
    key: StoreKey,
}

impl Engine {
    /// Reads every live project; `only` limits it to one package (any spelling the ecosystem accepts).
    pub fn unify(&self, only: Option<&str>, offline: bool, rep: &dyn Reporter) -> Result<UnifyReport, EngineError> {
        // The store lock is held only while reading who holds what and how big it is. The questions to the resolver
        // take about a second each, and `gc` waits for the exclusive lock the whole time this one is held.
        let shared = self.store.lock_shared()?;

        let mut groups: BTreeMap<(EcosystemId, PackageName, Variant), Vec<Holder>> = BTreeMap::new();
        for project in self.registry.projects()? {
            let Some(eco) = self.eco_of(&project.eco) else {
                continue;
            };
            if !env_is_live(self.receipts.as_ref(), &project) {
                continue; // gc does not count it as a holder either, so moving it frees nothing
            }
            let wanted = only.map(|n| eco.normalize_name(n));
            for key in self.held_by(&project)? {
                if wanted.as_ref().is_none_or(|w| *w == key.name) {
                    groups
                        .entry((key.eco.clone(), key.name.clone(), key.variant.clone()))
                        .or_default()
                        .push(Holder {
                            project: project.clone(),
                            key,
                        });
                }
            }
        }
        // A variant is part of the key on purpose: a project built for another interpreter cannot take this copy.
        groups.retain(|_, h| h.iter().map(|x| &x.key.version).collect::<BTreeSet<_>>().len() > 1);

        let mut report = UnifyReport {
            duplicated: groups.len(),
            ..UnifyReport::default()
        };
        let of: usize = groups
            .values()
            .map(|h| {
                let versions = h.iter().map(|x| &x.key.version).collect::<BTreeSet<_>>().len();
                h.len() * (versions - 1)
            })
            .sum();

        let prepared: Vec<_> = groups
            .into_iter()
            .map(|((eco_id, name, _), holders)| {
                let universe: Vec<StoreKey> = holders
                    .iter()
                    .map(|h| h.key.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let sizes: Vec<u64> = universe
                    .iter()
                    .map(|k| self.store.get(k).map_or(0, |a| tree_size(&a.root)))
                    .collect();
                (eco_id, name, holders, universe, sizes)
            })
            .collect();
        drop(shared);

        for (eco_id, name, holders, universe, sizes) in prepared {
            let Some(eco) = self.eco_of(&eco_id) else {
                continue;
            };

            let mut allowed = Vec::new();
            let mut current = Vec::new();
            for h in &holders {
                let cur = universe.iter().position(|k| *k == h.key).unwrap_or(0);
                let mut ok = vec![cur];
                for (i, candidate) in universe.iter().enumerate().filter(|(i, _)| *i != cur) {
                    report.asked += 1;
                    rep.event(Event::Checking {
                        project: &h.project.project_dir,
                        name: name.as_str(),
                        version: &candidate.version,
                        n: report.asked,
                        of,
                    });
                    match eco.accepts(&h.project.project_dir, &h.project.env.0, candidate, offline) {
                        Accepts::Yes => ok.push(i),
                        Accepts::No => {}
                        Accepts::Unknown(why) => {
                            report.unanswered += 1;
                            report.first_unanswered.get_or_insert(why);
                        }
                    }
                }
                ok.sort_unstable();
                allowed.push(ok);
                current.push(cur);
            }

            let kept = choose(&sizes, &allowed, &current);
            let freed: u64 = (0..universe.len())
                .filter(|i| !kept.contains(i))
                .map(|i| sizes[i])
                .sum();
            if freed == 0 {
                continue;
            }
            let moves = holders
                .iter()
                .zip(current.iter().zip(&allowed))
                .filter(|(_, (cur, _))| !kept.contains(cur))
                .filter_map(|(h, (_, ok))| {
                    let to = ok.iter().find(|i| kept.contains(i))?;
                    Some(UnifyMove {
                        project: h.project.clone(),
                        from: h.key.clone(),
                        to: universe[*to].clone(),
                    })
                })
                .collect();
            let pick = |keep: bool| -> Vec<(StoreKey, u64)> {
                (0..universe.len())
                    .filter(|i| kept.contains(i) == keep)
                    .map(|i| (universe[i].clone(), sizes[i]))
                    .collect()
            };
            report.groups.push(UnifyGroup {
                name,
                keep: pick(true),
                drop: pick(false),
                moves,
                freed,
            });
        }
        report
            .groups
            .sort_by(|a, b| b.freed.cmp(&a.freed).then(a.name.cmp(&b.name)));
        Ok(report)
    }
}

/// The versions to keep (indices into the candidate list): the cheapest set that gives every project one it
/// accepts, then the one that moves the fewest projects, then the lowest indices.
///
/// `allowed[i]` is what project `i` accepts (always including `current[i]`).
/// shortcut: exact search over every subset up to 16 candidates; beyond that, greedy cover (within a ln(n)
/// factor of the best), which only matters for a package held at 17 or more different versions.
fn choose(sizes: &[u64], allowed: &[Vec<usize>], current: &[usize]) -> BTreeSet<usize> {
    let n = sizes.len();
    if n > 16 {
        return greedy(sizes, allowed, current);
    }
    let masks: Vec<u32> = allowed.iter().map(|a| a.iter().fold(0, |m, i| m | 1 << i)).collect();
    let mut best: Option<((u64, usize, u32), u32)> = None;
    for set in 1u32..(1 << n) {
        if masks.iter().any(|m| m & set == 0) {
            continue;
        }
        let bytes: u64 = (0..n).filter(|i| set >> i & 1 == 1).map(|i| sizes[i]).sum();
        let moves = current.iter().filter(|c| set >> **c & 1 == 0).count();
        let score = (bytes, moves, set);
        if best.is_none_or(|(b, _)| score < b) {
            best = Some((score, set));
        }
    }
    let set = best.map_or_else(|| (1u32 << n) - 1, |(_, s)| s);
    (0..n).filter(|i| set >> i & 1 == 1).collect()
}

fn greedy(sizes: &[u64], allowed: &[Vec<usize>], current: &[usize]) -> BTreeSet<usize> {
    let mut kept = BTreeSet::new();
    let mut open: Vec<usize> = (0..allowed.len()).collect();
    while !open.is_empty() {
        // The candidate that serves the most open projects per byte; ties go to the lower index.
        let pick = (0..sizes.len())
            .filter(|c| open.iter().any(|&p| allowed[p].contains(c)))
            .max_by(|&a, &b| {
                let rate = |c: usize| {
                    let served = open.iter().filter(|&&p| allowed[p].contains(&c)).count() as u128;
                    (served * 1_000_000, (sizes[c] as u128).max(1))
                };
                let (ra, rb) = (rate(a), rate(b));
                (ra.0 * rb.1).cmp(&(rb.0 * ra.1)).then(b.cmp(&a))
            })
            .unwrap_or_else(|| current[open[0]]);
        kept.insert(pick);
        open.retain(|&p| !allowed[p].contains(&pick));
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[usize]) -> BTreeSet<usize> {
        v.iter().copied().collect()
    }

    #[test]
    fn keeps_the_one_version_everybody_accepts() {
        // three versions of 100, 100, 100 bytes; each project holds one and all accept version 1
        let allowed = vec![vec![0, 1], vec![1], vec![1, 2]];
        assert_eq!(choose(&[100, 100, 100], &allowed, &[0, 1, 2]), set(&[1]));
    }

    #[test]
    fn nothing_changes_when_nobody_accepts_another_version() {
        let allowed = vec![vec![0], vec![1]];
        assert_eq!(choose(&[10, 10], &allowed, &[0, 1]), set(&[0, 1]));
    }

    #[test]
    fn the_cheaper_cover_wins_even_when_it_moves_more_projects() {
        // version 0 is huge. Projects 0 and 1 hold it and could take version 1 or 2; project 2 holds version 1.
        let allowed = vec![vec![0, 1], vec![0, 1], vec![1]];
        assert_eq!(choose(&[1000, 10, 10], &allowed, &[0, 0, 1]), set(&[1]));
    }

    #[test]
    fn on_equal_bytes_the_cover_that_moves_fewer_projects_wins() {
        // keeping version 0 moves one project, keeping version 1 moves two; both cost 50
        let allowed = vec![vec![0], vec![0, 1], vec![0, 1]];
        assert_eq!(choose(&[50, 50], &allowed, &[0, 1, 1]), set(&[0]));
    }

    #[test]
    fn two_versions_are_needed_when_no_single_one_fits_everybody() {
        let allowed = vec![vec![0, 1], vec![1, 2], vec![2]];
        let kept = choose(&[10, 30, 10], &allowed, &[0, 1, 2]);
        assert_eq!(kept, set(&[0, 2]), "0 and 2 cost 20, less than keeping 1 and 2");
    }

    #[test]
    fn many_versions_fall_back_to_a_cover_that_still_serves_every_project() {
        let n = 20;
        let sizes = vec![10; n];
        // project i holds version i and also accepts version 0
        let allowed: Vec<Vec<usize>> = (0..n).map(|i| if i == 0 { vec![0] } else { vec![0, i] }).collect();
        let current: Vec<usize> = (0..n).collect();
        let kept = choose(&sizes, &allowed, &current);
        assert!(allowed.iter().all(|a| a.iter().any(|v| kept.contains(v))));
        assert_eq!(kept, set(&[0]), "one copy serves all twenty");
    }
}
