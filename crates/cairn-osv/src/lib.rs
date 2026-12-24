//! [`cairn_core::Advisories`] backed by <https://osv.dev>.
//!
//! One `POST /v1/querybatch` per 500 package versions. The request holds only `{ecosystem, name, version}`
//! for each package: no project names, no paths, nothing else about the machine. The transport is `curl`, which
//! keeps an HTTP/TLS stack out of cairn; it is a function field so tests never touch the network.

use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};

use cairn_core::{Advisories, AdvisoryError, StoreKey};
use serde_json::{json, Value};

const URL: &str = "https://api.osv.dev/v1/querybatch";
const BATCH: usize = 500;

type Post = Box<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

pub struct OsvAdvisories {
    post: Post,
}

impl Default for OsvAdvisories {
    fn default() -> Self {
        Self { post: Box::new(curl) }
    }
}

impl OsvAdvisories {
    /// For tests: send requests through `post` instead of `curl`.
    pub fn with_transport(post: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static) -> Self {
        Self { post: Box::new(post) }
    }
}

impl Advisories for OsvAdvisories {
    fn check(&self, packages: &[StoreKey]) -> Result<Vec<(StoreKey, Vec<String>)>, AdvisoryError> {
        // Variants of one version are one question.
        let mut seen = BTreeSet::new();
        let mut unique: Vec<&StoreKey> = Vec::new();
        for k in packages {
            if seen.insert((k.eco.as_str(), k.name.as_str(), k.version.as_str())) {
                unique.push(k);
            }
        }
        let mut out = Vec::new();
        for chunk in unique.chunks(BATCH) {
            let queries = chunk
                .iter()
                .map(|k| {
                    let eco = osv_ecosystem(k.eco.as_str()).ok_or_else(|| {
                        AdvisoryError(format!("no advisory data for the {} ecosystem", k.eco.as_str()))
                    })?;
                    Ok(json!({ "package": { "name": k.name.as_str(), "ecosystem": eco }, "version": k.version }))
                })
                .collect::<Result<Vec<_>, AdvisoryError>>()?;
            let body = json!({ "queries": queries }).to_string();
            let reply = (self.post)(&body).map_err(AdvisoryError)?;
            let ids = parse(&reply, chunk.len())?;
            out.extend(
                chunk
                    .iter()
                    .zip(ids)
                    .filter(|(_, ids)| !ids.is_empty())
                    .map(|(k, ids)| ((*k).clone(), ids)),
            );
        }
        Ok(out)
    }
}

fn osv_ecosystem(eco: &str) -> Option<&'static str> {
    (eco == "python").then_some("PyPI")
}

/// `results[i].vulns[].id`, one list per query, in query order.
fn parse(reply: &str, expected: usize) -> Result<Vec<Vec<String>>, AdvisoryError> {
    let v: Value = serde_json::from_str(reply).map_err(|e| AdvisoryError(format!("unreadable reply: {e}")))?;
    let results = v["results"]
        .as_array()
        .filter(|r| r.len() == expected)
        .ok_or_else(|| AdvisoryError(format!("expected {expected} results in the reply")))?;
    Ok(results
        .iter()
        .map(|r| {
            r["vulns"]
                .as_array()
                .map(|vs| vs.iter().filter_map(|x| x["id"].as_str().map(str::to_owned)).collect())
                .unwrap_or_default()
        })
        .collect())
}

fn curl(body: &str) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args(["-sS", "--fail-with-body", "-m", "60", "-X", "POST"])
        .args(["-H", "Content-Type: application/json", "--data-binary", "@-", URL])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run curl (`cairn audit` needs it): {e}"))?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(body.as_bytes())
        .map_err(|e| format!("could not send the request to curl: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "osv.dev request failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cairn_core::{EcosystemId, PackageName, Variant};
    use std::sync::{Arc, Mutex};

    fn key(name: &str, version: &str, variant: &str) -> StoreKey {
        StoreKey {
            eco: EcosystemId::new("python"),
            name: PackageName::from_normalized(name.into()),
            version: version.into(),
            variant: Variant(variant.into()),
        }
    }

    #[test]
    fn sends_only_ecosystem_name_and_version_and_reads_ids_back_in_order() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let osv = OsvAdvisories::with_transport(move |body| {
            log.lock().unwrap().push(body.to_string());
            Ok(r#"{"results":[{"vulns":[{"id":"GHSA-1"},{"id":"PYSEC-2"}]},{}]}"#.into())
        });
        let found = osv
            .check(&[
                key("urllib3", "1.26.18", "py3-none-any"),
                key("requests", "2.32.0", "py3-none-any"),
            ])
            .unwrap();
        assert_eq!(found.len(), 1, "a package with no vulns is left out");
        assert_eq!(found[0].0.name.as_str(), "urllib3");
        assert_eq!(found[0].1, vec!["GHSA-1", "PYSEC-2"]);

        let body: Value = serde_json::from_str(&sent.lock().unwrap()[0]).unwrap();
        assert_eq!(
            body,
            json!({"queries": [
                {"package": {"name": "urllib3", "ecosystem": "PyPI"}, "version": "1.26.18"},
                {"package": {"name": "requests", "ecosystem": "PyPI"}, "version": "2.32.0"},
            ]})
        );
    }

    #[test]
    fn variants_of_one_version_are_asked_once_and_big_lists_are_batched() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let osv = OsvAdvisories::with_transport(move |body| {
            let n = serde_json::from_str::<Value>(body).unwrap()["queries"]
                .as_array()
                .unwrap()
                .len();
            log.lock().unwrap().push(n);
            Ok(json!({ "results": vec![json!({}); n] }).to_string())
        });
        let mut keys = vec![key("numpy", "2.0", "cp313"), key("numpy", "2.0", "cp312")];
        keys.extend((0..600).map(|i| key(&format!("p{i}"), "1", "py3-none-any")));
        assert!(osv.check(&keys).unwrap().is_empty());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![500, 101],
            "601 distinct versions, two requests"
        );
    }

    #[test]
    fn failures_are_errors_never_an_empty_all_clear() {
        let down = OsvAdvisories::with_transport(|_| Err("offline".into()));
        assert_eq!(down.check(&[key("a", "1", "v")]).unwrap_err().0, "offline");
        let short = OsvAdvisories::with_transport(|_| Ok(r#"{"results":[]}"#.into()));
        assert!(
            short.check(&[key("a", "1", "v")]).is_err(),
            "a reply with the wrong length is not trusted"
        );
        let junk = OsvAdvisories::with_transport(|_| Ok("<html>".into()));
        assert!(junk.check(&[key("a", "1", "v")]).is_err());
        let other = StoreKey {
            eco: EcosystemId::new("cargo"),
            ..key("a", "1", "v")
        };
        let osv = OsvAdvisories::with_transport(|_| Ok("{}".into()));
        assert!(osv.check(&[other]).unwrap_err().0.contains("cargo"));
    }
}
