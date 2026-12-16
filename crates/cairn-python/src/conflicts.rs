//! Turns uv's "No solution found" explanation into concrete manifest edits.
//!
//! uv reports the most common conflict, a direct pin that clashes with what a dependency needs, as
//!
//! ```text
//! Because requests==2.31.0 depends on idna>=2.5 and your project depends on idna==2.0, we can conclude ...
//! ```
//!
//! That sentence names the constraint the dependency needs (`idna>=2.5`) and the project's own
//! clashing entry (`idna==2.0`). The proposal is to replace the project's entry with the dependency's
//! constraint. Anything not in this shape yields no proposal, which is the honest answer: the user
//! then gets uv's explanation and decides.

use cairn_core::{Conflict, ManifestChange, Proposal, Requirement, Requirements};

use crate::normalize_name;

pub fn propose(c: &Conflict, req: &Requirements) -> Vec<Proposal> {
    let mut out: Vec<Proposal> = Vec::new();
    for (culprit, name, spec) in scan(&c.explanation) {
        let name = normalize_name(&name);
        // Only entries the user's manifest really has can be rewritten.
        let Some(direct) = req.direct.iter().find(|r| r.name == name) else {
            continue;
        };
        if direct.spec.replace(' ', "") == spec.replace(' ', "") {
            continue; // already what the dependency wants; the conflict is elsewhere
        }
        let reason = format!(
            "{culprit} needs `{}{spec}`, but your project asks for `{}{}`",
            name.as_str(),
            name.as_str(),
            direct.spec
        );
        let change = ManifestChange::Override(Requirement { name, spec });
        if !out.iter().any(|p| same_change(&p.change, &change)) {
            out.push(Proposal { change, reason });
        }
    }
    out
}

fn same_change(a: &ManifestChange, b: &ManifestChange) -> bool {
    match (a, b) {
        (ManifestChange::Override(x), ManifestChange::Override(y)) => x.name == y.name && x.spec == y.spec,
        _ => false,
    }
}

/// `(culprit, name, dependency's spec)` for every "Because A depends on B and your project depends on B…".
fn scan(text: &str) -> Vec<(String, String, String)> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = Vec::new();
    for (at, _) in text.match_indices("Because ") {
        let rest = &text[at + "Because ".len()..];
        let Some(end) = rest.find(" and your project depends on ") else {
            continue;
        };
        let head = &rest[..end];
        if head.contains("Because ") {
            continue; // a different sentence: do not pair its halves
        }
        let Some((culprit, dep)) = head.split_once(" depends on ") else {
            continue;
        };
        // Compound sentences ("a depends on b and c depends on d") are ambiguous: skip them.
        if dep.contains(' ') {
            continue;
        }
        let mine = rest[end + " and your project depends on ".len()..]
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches([',', '.']);
        let (dep_name, dep_spec) = split_name(dep);
        let (my_name, _) = split_name(mine);
        if dep_name.is_empty() || dep_spec.is_empty() || dep_spec.starts_with('[') {
            continue;
        }
        if normalize_name(dep_name) != normalize_name(my_name) {
            continue;
        }
        out.push((culprit.to_string(), dep_name.to_string(), dep_spec.to_string()));
    }
    out
}

fn split_name(s: &str) -> (&str, &str) {
    let i = s.find(['<', '>', '=', '!', '~', ';', '[', ' ']).unwrap_or(s.len());
    s.split_at(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_core::{EcosystemId, ManifestRef};
    use std::path::PathBuf;

    fn reqs(direct: &[(&str, &str)]) -> Requirements {
        Requirements {
            manifest: ManifestRef {
                eco: EcosystemId::new("python"),
                path: PathBuf::from("pyproject.toml"),
            },
            direct: direct
                .iter()
                .map(|(n, s)| Requirement {
                    name: normalize_name(n),
                    spec: s.to_string(),
                })
                .collect(),
        }
    }

    fn conflict(text: &str) -> Conflict {
        Conflict {
            involved: vec![],
            explanation: text.into(),
        }
    }

    const REAL: &str = "No solution found when resolving dependencies\n  cause: Because requests==2.31.0 depends on idna>=2.5 and your project depends on idna==2.0, we can conclude that your project and requests==2.31.0 are incompatible.\n         And because your project depends on requests==2.31.0, we can conclude that your project's requirements are unsatisfiable.";

    #[test]
    fn a_direct_pin_clashing_with_a_dependency_is_proposed_as_an_override() {
        let ps = propose(&conflict(REAL), &reqs(&[("idna", "==2.0"), ("requests", "==2.31.0")]));
        assert_eq!(ps.len(), 1);
        let ManifestChange::Override(r) = &ps[0].change else {
            panic!("{:?}", ps[0])
        };
        assert_eq!((r.name.as_str(), r.spec.as_str()), ("idna", ">=2.5"));
        assert!(ps[0].reason.contains("requests==2.31.0") && ps[0].reason.contains("idna==2.0"));
    }

    #[test]
    fn a_package_the_manifest_does_not_list_is_never_rewritten() {
        assert!(propose(&conflict(REAL), &reqs(&[("requests", "==2.31.0")])).is_empty());
    }

    #[test]
    fn nothing_is_proposed_for_text_in_another_shape() {
        let c = conflict("No solution found: Because a depends on b and c depends on d, we can conclude x.");
        assert!(propose(&c, &reqs(&[("b", "==1")])).is_empty());
        assert!(propose(&conflict(""), &reqs(&[])).is_empty());
    }

    #[test]
    fn names_are_compared_after_normalisation_and_duplicates_collapse() {
        let text = "Because foo==1 depends on Typing_Extensions>=4 and your project depends on typing-extensions==3, we can conclude. \
                    Because bar==1 depends on typing.extensions>=4 and your project depends on typing-extensions==3, we can conclude.";
        let ps = propose(&conflict(text), &reqs(&[("typing-extensions", "==3")]));
        assert_eq!(ps.len(), 1, "same edit from two culprits is offered once");
    }
}
