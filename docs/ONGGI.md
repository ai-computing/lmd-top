# Observe model locality with Onggi

To find a specific build on disk, set the variant and build IDs from your workload. The following IDs are illustrative. Use the same Kubernetes context as your serving cluster.

```sh
export LMD_ONGGI=v-0123456789abcdef/b-0123456789ab
lmd-top
# For a one-shot report
lmd-top --json | jq '{quality: .source_states.onggi, cache: .onggi}'
```

In **Infra → Nodes**, look under each node for the Onggi disk line. The configuration file also accepts `onggi: "v-0123456789abcdef/b-0123456789ab"`. An empty environment value disables it, including when the file sets a pin.

With a valid pin, each full refresh lists cluster-scoped `ongginodes.onggi.io` through the existing kubectl session. Grant only the additional verb `list` on this resource if authorized. The collector reads the v1alpha1 representation. No new permissions or calls are needed when disabled. This feature never changes placement or creates resources.

The optional JSON object contains `target` and a `nodes` map keyed by exact Kubernetes node name. Join it to `resource_inventory` by that name only after checking both source states. Requests and disk records are observed separately. A missing request count is unknown.

| Observation | Meaning |
|---|---|
| `cool` | Ready agent reported this exact build on disk, with scan time within 900 seconds |
| `preparing`, `evicting`, `failed` | Reported build state |
| `not_reported`, `ambiguous`, `unknown` | No exact record, multiple matches or unrecognized state |
| `agent_unavailable` | Deletion in progress or no unique Ready=True condition |
| `stale_scan`, `unknown_scan` | Old, missing, invalid or future scan time |

Collection quality takes precedence. On failed or invalid reads, the collector discards the previous cache map. Inspect `sources.onggi.error` for the reason. An empty list is a successful observation. Source freshness follows the full collection interval. A disk report cannot establish file integrity, device residency, scheduling eligibility or inference readiness.
