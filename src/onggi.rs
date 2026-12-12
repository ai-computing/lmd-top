//! Optional, read-only disk locality for one pinned model build.
use crate::{
    collect::{now_secs, parse_k8s_ts, Snapshot},
    quality::{Quality, SourceStatus},
};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_SCAN_AGE: u64 = 900;

#[derive(Clone)]
pub struct Cache {
    target: String,
    nodes: BTreeMap<String, Observation>,
}

#[derive(Clone)]
struct Observation {
    ready: bool,
    scan: Option<u64>,
    state: &'static str,
}

#[derive(Serialize)]
pub struct Report {
    pub target: String,
    pub nodes: BTreeMap<String, &'static str>,
}

fn valid_target(target: &str) -> bool {
    fn hex(s: &str, len: usize) -> bool {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }
    target
        .strip_prefix("v-")
        .and_then(|s| s.split_once("/b-"))
        .is_some_and(|(v, b)| hex(v, 16) && hex(b, 12))
}

// Onggi uses Kubernetes metav1.Time (UTC, whole seconds). Reject invalid
// calendar components before the shared epoch conversion can normalize them.
fn scan_time(s: &str) -> Option<u64> {
    if s.len() != 20
        || !s.bytes().zip(b"0000-00-00T00:00:00Z").all(|(c, &pattern)| {
            if pattern == b'0' {
                c.is_ascii_digit()
            } else {
                c == pattern
            }
        })
    {
        return None;
    }
    let year: u32 = s[..4].parse().ok()?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match &s[5..7] {
        "02" if leap => 29,
        "02" => 28,
        "04" | "06" | "09" | "11" => 30,
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        _ => return None,
    };
    let day: u8 = s[8..10].parse().ok()?;
    if !(1..=days).contains(&day) || &s[11..13] > "23" || &s[14..16] > "59" || &s[17..19] > "59" {
        return None;
    }
    parse_k8s_ts(s)
}

fn parse(target: &str, list: &Value) -> Result<Cache, &'static str> {
    let invalid = "invalid or incomplete OnggiNode list";
    let (variant, build) = target.split_once('/').ok_or(invalid)?;
    if !matches!(list["kind"].as_str(), Some("List" | "OnggiNodeList"))
        || list["metadata"]["continue"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        return Err(invalid);
    }
    let mut nodes = BTreeMap::new();
    for obj in list["items"].as_array().ok_or(invalid)? {
        let name = obj["metadata"]["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(invalid)?;
        if obj["kind"] != "OnggiNode"
            || obj["apiVersion"] != "onggi.io/v1alpha1"
            || nodes.contains_key(name)
        {
            return Err(invalid);
        }
        let status = &obj["status"];
        let mut conditions = status["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["type"] == "Ready");
        let ready = obj["metadata"]["deletionTimestamp"].is_null()
            && conditions.next().is_some_and(|c| c["status"] == "True")
            && conditions.next().is_none();
        let scan = status["lastScanTime"].as_str().and_then(scan_time);
        let mut matches = status["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["variantID"] == variant && v["buildID"] == build);
        let state = match (matches.next(), matches.next()) {
            (None, _) => "not_reported",
            (Some(v), None) => match v["state"].as_str() {
                Some("Cool") => "cool",
                Some("Preparing") => "preparing",
                Some("Evicting") => "evicting",
                Some("Failed") => "failed",
                _ => "unknown",
            },
            _ => "ambiguous",
        };
        nodes.insert(name.to_owned(), Observation { ready, scan, state });
    }
    Ok(Cache {
        target: target.into(),
        nodes,
    })
}

pub async fn collect(target: &str) -> Option<(Option<Cache>, SourceStatus)> {
    if target.is_empty() {
        return None;
    }
    let result = if valid_target(target) {
        crate::kube::get_json(&["get", "ongginodes.onggi.io", "-o", "json"])
            .await
            .map_err(|_| "OnggiNode read failed, check CRD and list permission")
            .and_then(|v| parse(target, &v))
    } else {
        Err("expected LMD_ONGGI=v-<16 lowercase hex>/b-<12 lowercase hex>")
    };
    Some(match result {
        Ok(cache) => {
            let status = SourceStatus::observed(now_secs(), cache.nodes.len(), &[]);
            (Some(cache), status)
        }
        Err(reason) => (
            None,
            SourceStatus::observed(now_secs(), 0, &[reason.into()]),
        ),
    })
}

impl Snapshot {
    pub fn onggi_state(&self, name: &str, now: u64) -> &'static str {
        let Some(source) = self.sources.get("onggi") else {
            return "disabled";
        };
        match source.state(now, self.stale_after_secs.max(10)) {
            Quality::Fresh => (),
            other => return other.as_str(),
        }
        let Some(obs) = self.onggi.as_ref().and_then(|c| c.nodes.get(name)) else {
            return "not_reported";
        };
        if !obs.ready {
            return "agent_unavailable";
        }
        match obs.scan.and_then(|ts| now.checked_sub(ts)) {
            Some(age) if age <= MAX_SCAN_AGE => obs.state,
            Some(_) => "stale_scan",
            None => "unknown_scan",
        }
    }

    pub fn onggi_target(&self) -> &str {
        self.onggi.as_ref().map_or("", |c| c.target.as_str())
    }

    pub fn onggi_report(&self, now: u64) -> Option<Report> {
        let cache = self.onggi.as_ref()?;
        Some(Report {
            target: cache.target.clone(),
            nodes: cache
                .nodes
                .keys()
                .map(|name| (name.clone(), self.onggi_state(name, now)))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PIN: &str = "v-0123456789abcdef/b-0123456789ab";

    fn fixture() -> Value {
        json!({"kind":"List","items":[{
            "kind":"OnggiNode","apiVersion":"onggi.io/v1alpha1","metadata":{"name":"node-a"},
            "status":{"lastScanTime":"1970-01-01T00:01:40Z",
            "conditions":[{"type":"Ready","status":"True"}],
            "variants":[{"variantID":"v-0123456789abcdef","buildID":"b-0123456789ab","state":"Cool"}]}
        }]})
    }

    fn sample(doc: &Value, observed: u64) -> Snapshot {
        let mut s = Snapshot {
            onggi: Some(parse(PIN, doc).unwrap()),
            ..Default::default()
        };
        s.sources
            .insert("onggi".into(), SourceStatus::observed(observed, 1, &[]));
        s
    }

    #[test]
    fn malformed_scan_cannot_roll_into_another_day() {
        assert!(scan_time("2024-02-29T12:00:00Z").is_some());
        for input in [
            "2025-02-29T12:00:00Z",
            "2025-01-01T24:00:00Z",
            "2025-01-01T01:60:00Z",
            "invalid",
        ] {
            assert_eq!(scan_time(input), None);
        }
    }

    #[test]
    fn both_clocks_must_be_current() {
        let doc = fixture();
        let s = sample(&doc, 100);
        assert_eq!(s.onggi_state("node-a", 101), "cool");
        assert_eq!(s.onggi_state("node-b", 101), "not_reported");
        assert_eq!(s.onggi_state("node-a", 111), "stale");
        assert_eq!(sample(&doc, 99).onggi_state("node-a", 99), "unknown_scan");
        assert_eq!(sample(&doc, 1001).onggi_state("node-a", 1001), "stale_scan");
    }

    #[test]
    fn require_ready_and_unambiguous_exact_build() {
        let mut doc = fixture();
        for field in ["variantID", "buildID"] {
            let mut other = doc.clone();
            other["items"][0]["status"]["variants"][0][field] = json!("other");
            assert_eq!(
                sample(&other, 100).onggi_state("node-a", 100),
                "not_reported"
            );
        }
        let variants = doc["items"][0]["status"]["variants"]
            .as_array_mut()
            .unwrap();
        variants.push(variants[0].clone());
        assert_eq!(sample(&doc, 100).onggi_state("node-a", 100), "ambiguous");
        doc["items"][0]["status"]["conditions"] = json!([]);
        assert_eq!(
            sample(&doc, 100).onggi_state("node-a", 100),
            "agent_unavailable"
        );
        doc["metadata"] = json!({"continue":"more"});
        assert!(parse(PIN, &doc).is_err());
    }

    #[tokio::test]
    async fn disabled_and_invalid_pins_do_not_query_kubernetes() {
        assert!(collect("").await.is_none());
        let (cache, source) = collect("latest").await.unwrap();
        assert!(cache.is_none());
        assert!(source.error.unwrap().contains("LMD_ONGGI"));
    }
}
