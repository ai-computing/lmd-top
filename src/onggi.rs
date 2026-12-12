//! Optional disk locality and reviewed reservations for one pinned model build.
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
    pub resource: String,
    pub units: u64,
    pub recommended_node: Option<String>,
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
            return "no_agent";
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
            resource: self.onggi_resource.clone(),
            units: self.onggi_units,
            recommended_node: self.recommended(now).map(str::to_owned),
            nodes: cache
                .nodes
                .keys()
                .map(|name| (name.clone(), self.onggi_state(name, now)))
                .collect(),
        })
    }
}

#[derive(Serialize)]
pub struct Candidate<'a> {
    pub node: &'a str,
    pub state: &'static str,
    pub free: Option<i64>,
    pub reason: &'static str,
}

impl Candidate<'_> {
    pub fn eligible(&self) -> bool {
        matches!(self.reason, "local" | "prefetch")
    }
}

impl Snapshot {
    pub fn candidate<'a>(&self, node: &'a crate::collect::NodeInfo, now: u64) -> Candidate<'a> {
        let fresh = |key: &str| {
            self.sources
                .get(key)
                .is_some_and(|s| s.state(now, self.stale_after_secs.max(10)) == Quality::Fresh)
        };
        let name = &node.name;
        let key = &self.onggi_resource;
        let state = self.onggi_state(name, now);
        let free = (|| {
            if !fresh("inventory") || key.is_empty() {
                return None;
            }
            let cap = *self.node_capacity.get(name)?.get(key)?;
            let used = *self.node_alloc.get(name)?.get(key)?;
            (cap >= 0 && used >= 0).then(|| (cap - used).max(0))
        })();
        let reason = if !fresh("nodes") {
            "node data stale"
        } else if !node.ready || node.cordoned || node.pressure {
            "node blocked"
        } else if self.onggi_units == 0 || key.is_empty() {
            "set resource/units"
        } else if free.is_none() {
            "capacity unknown"
        } else if (free.unwrap_or(0) as u64) < self.onggi_units {
            "insufficient"
        } else {
            match state {
                "cool" => "local",
                "not_reported" => "prefetch",
                _ => "cache unavailable",
            }
        };
        Candidate {
            node: name,
            state,
            free,
            reason,
        }
    }

    pub fn recommended(&self, now: u64) -> Option<&str> {
        use std::cmp::Reverse;
        self.nodes
            .iter()
            .map(|n| self.candidate(n, now))
            .filter(Candidate::eligible)
            .min_by_key(|c| (c.state != "cool", Reverse(c.free), c.node))
            .map(|c| c.node)
    }
}

// The CRD uses UTC whole-second timestamps. Keep the window fixed at review.
fn utc(ts: u64) -> String {
    let mut days = ts / 86400;
    let mut year = 1970u32;
    let feb = |y: u32| {
        if y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) {
            29
        } else {
            28
        }
    };
    while days >= 337 + feb(year) {
        days -= 337 + feb(year);
        year += 1;
    }
    let mut month = 1;
    for len in [31, feb(year), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if days < len {
            break;
        }
        days -= len;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        ts / 3600 % 24,
        ts / 60 % 60,
        ts % 60
    )
}

impl crate::app::App {
    /// Check the reviewed node, not the row at the current cursor position.
    pub fn prefetch_still_valid(&self, yaml: &str, now: u64) -> bool {
        let Ok(doc) = serde_yaml::from_str::<Value>(yaml) else {
            return false;
        };
        let spec = &doc["spec"];
        let Some((variant, build)) = self.snap.onggi_target().split_once('/') else {
            return false;
        };
        let Some(name) = spec["nodes"][0].as_str() else {
            return false;
        };
        let Some(node) = self.snap.nodes.iter().find(|n| n.name == name) else {
            return false;
        };
        spec["variantID"] == variant
            && spec["buildID"] == build
            && spec["deadline"]
                .as_str()
                .and_then(scan_time)
                .is_some_and(|d| d > now)
            && self.snap.candidate(node, now).reason == "prefetch"
    }

    pub fn review_prefetch(&mut self) {
        use crate::app::{Mode, Pending, View};
        if self.view != View::Onggi || !self.can(Mode::Admin) {
            self.notify_bad("Prefetch requires admin mode".into());
            return;
        }
        let Some(node) = self.sel_orig().and_then(|i| self.snap.nodes.get(i)) else {
            self.notify_bad("Select an Onggi node first".into());
            return;
        };
        let now = now_secs();
        let c = self.snap.candidate(node, now);
        if c.reason != "prefetch" {
            self.notify_bad(format!(
                "Cannot prefetch {}: {} ({})",
                c.node, c.reason, c.state
            ));
            return;
        }
        let Some((variant, build)) = self.snap.onggi_target().split_once('/') else {
            return;
        };
        let deadline = utc(now + 900);
        let end = utc(now + 3600);
        let manifest = serde_json::json!({
            "apiVersion":"onggi.io/v1alpha1", "kind":"OnggiPrefetch",
            "metadata":{"generateName":"lmd-prefetch-"},
            "spec":{"nodes":[c.node],"variantID":variant,"buildID":build,
                "deadline":deadline,"end":end}
        });
        let Ok(yaml) = serde_yaml::to_string(&manifest) else {
            self.notify_bad("Could not serialize reservation".into());
            return;
        };
        self.confirm = Some(Pending::Apply {
            title: format!(
                "Onggi prefetch {} → {} by {deadline} until {end}",
                self.snap.onggi_target(),
                c.node
            ),
            yaml,
            required: Mode::Admin,
            reviewed: None,
        });
        self.confirm_yes = false;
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
        assert_eq!(s.onggi_state("node-b", 101), "no_agent");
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

    fn placement(now: u64) -> Snapshot {
        let mut doc = fixture();
        doc["items"][0]["status"]["lastScanTime"] = json!(utc(now));
        let mut other = doc["items"][0].clone();
        other["metadata"]["name"] = json!("node-b");
        other["status"]["variants"] = json!([]);
        doc["items"].as_array_mut().unwrap().push(other);
        let mut s = sample(&doc, now);
        s.onggi_resource = "example.org/accelerator".into();
        s.onggi_units = 1;
        for key in ["inventory", "nodes"] {
            s.sources
                .insert(key.into(), SourceStatus::observed(now, 2, &[]));
        }
        for (name, units) in [("node-a", 1), ("node-b", 4)] {
            s.nodes.push(crate::collect::NodeInfo {
                name: name.into(),
                ready: true,
                ..Default::default()
            });
            s.node_capacity
                .insert(name.into(), [(s.onggi_resource.clone(), units)].into());
            s.node_alloc
                .insert(name.into(), [(s.onggi_resource.clone(), 0)].into());
        }
        s
    }

    #[test]
    fn recommendations_prefer_local_and_exclude_unhealthy_or_unknown() {
        let mut s = placement(100);
        assert_eq!(s.recommended(100), Some("node-a"));
        s.onggi_units = 2;
        assert_eq!(s.recommended(100), Some("node-b"));
        s.nodes[1].cordoned = true;
        assert_eq!(s.recommended(100), None);
        s.nodes[1].cordoned = false;
        s.nodes[1].pressure = true;
        assert_eq!(s.recommended(100), None);
        s.nodes[1].pressure = false;
        s.node_alloc.clear();
        assert_eq!(s.recommended(100), None);
        assert_eq!(placement(100).recommended(111), None);
    }

    #[test]
    fn prefetch_needs_admin_and_produces_only_a_review() {
        use crate::app::{App, Mode, Pending, View};
        let now = now_secs();
        let mut a = App::new();
        a.view = View::Onggi;
        a.snap = placement(now);
        a.selected = 1;
        a.mode = Mode::Observe;
        a.review_prefetch();
        assert!(a.confirm.is_none());
        a.mode = Mode::Admin;
        a.selected = 0;
        a.review_prefetch();
        assert!(a.confirm.is_none(), "already local");
        a.selected = 1;
        a.review_prefetch();
        assert!(!a.confirm_yes);
        let Some(Pending::Apply {
            ref yaml,
            required: Mode::Admin,
            reviewed: None,
            ..
        }) = a.confirm
        else {
            panic!("missing review")
        };
        assert!(a.prefetch_still_valid(yaml, now));
        a.snap.nodes[1].cordoned = true;
        assert!(!a.prefetch_still_valid(yaml, now));
        let plan = crate::manifest_plan::plan("default", yaml).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].0, "create");
        let doc: Value = serde_yaml::from_str(&plan[0].1).unwrap();
        assert_eq!(doc["kind"], "OnggiPrefetch");
        assert_eq!(doc["spec"]["nodes"], json!(["node-b"]));
        assert_eq!(doc["spec"]["buildID"], "b-0123456789ab");
        let deadline = scan_time(doc["spec"]["deadline"].as_str().unwrap()).unwrap();
        let end = scan_time(doc["spec"]["end"].as_str().unwrap()).unwrap();
        assert!(deadline >= now + 900);
        assert_eq!(end - deadline, 2700);
    }

    #[test]
    fn timestamps_cross_leap_day_and_year_boundary() {
        for ts in [
            "2024-02-29T23:59:59Z",
            "2025-01-01T00:00:00Z",
            "2100-03-01T01:00:03Z",
        ] {
            assert_eq!(utc(scan_time(ts).unwrap()), ts);
        }
    }

    #[tokio::test]
    async fn disabled_and_invalid_pins_do_not_query_kubernetes() {
        assert!(collect("").await.is_none());
        let (cache, source) = collect("latest").await.unwrap();
        assert!(cache.is_none());
        assert!(source.error.unwrap().contains("LMD_ONGGI"));
    }
}
