# Observe model locality with Onggi

To find a specific build on disk, set the variant and build IDs from your workload. The following IDs are illustrative. Use the same Kubernetes context as your serving cluster.

```sh
export LMD_ONGGI=v-0123456789abcdef/b-0123456789ab
lmd-top
# For a one-shot report
lmd-top --json | jq '{quality: .source_states.onggi, cache: .onggi}'
```

In **Infra → Nodes**, look under each node for the Onggi disk line. The configuration file also accepts `onggi: "v-0123456789abcdef/b-0123456789ab"`. An empty environment value disables it, including when the file sets a pin.

With a valid pin, each full refresh lists cluster-scoped `ongginodes.onggi.io` through the existing kubectl session. Grant only the additional verb `list` on this resource if authorized. The collector reads the v1alpha1 representation. No new permissions or calls are needed when disabled. Reading the view and JSON never creates resources. Optional administrator actions are described below.

The optional JSON object contains `target` and a `nodes` map keyed by exact Kubernetes node name. Join it to `resource_inventory` by that name only after checking both source states. Requests and disk records are observed separately. A missing request count is unknown.

| Observation | Meaning |
|---|---|
| `cool` | Ready agent reported this exact build on disk, with scan time within 900 seconds |
| `preparing`, `evicting`, `failed` | Reported build state |
| `not_reported`, `ambiguous`, `unknown` | No exact record, multiple matches or unrecognized state |
| `agent_unavailable` | Deletion in progress or no unique Ready=True condition |
| `stale_scan`, `unknown_scan` | Old, missing, invalid or future scan time |

Collection quality takes precedence. On failed or invalid reads, the collector discards the previous cache map. Inspect `sources.onggi.error` for the reason. An empty list is a successful observation. Source freshness follows the full collection interval. A disk report cannot establish file integrity, device residency, scheduling eligibility or inference readiness.

## Placement hints and prefetch

Open **Infra → Onggi** (3, then cycle with ]). Set the same build pin as above plus an exact resource key and a positive request count. The defaults disable recommendations until a key is set and request one unit. YAML keys are `onggi_resource` and `onggi_units`.

```sh
export LMD_ONGGI_RESOURCE=nvidia.com/gpu
export LMD_ONGGI_UNITS=1
lmd-top --json | jq '.onggi | {target, resource, units, recommended_node}'
lmd-top --mode admin
```

The suggestion spans the cluster, independently of text filtering. It requires fresh node, inventory and cache data. A cordoned, unready or pressured node is excluded. Missing counts show as unknown. A missing agent (`no_agent`) cannot receive a request. Eligible nodes with a Cool disk copy rank first, then those with more unrequested units, then node name. A null recommendation means no candidate passed. Check taints, affinity, runtime compatibility, physical memory, actual device health and quota separately. This view does not bind pods or route traffic.

To request a copy, select a **prefetch** row and press uppercase **P**. Only an administrator with Kubernetes create permission on cluster-scoped onggiprefetches.onggi.io can submit. Review the exact node, variant/build, deadline (15 minutes from review) and hold end (one hour from review). Cancel to make no change. Confirmation checks the latest local snapshot again. The normal manifest workflow validates on the server before creating a new reservation. Other actors can still change the node after review. Each approval creates a separate object and can consume bandwidth and disk. Check existing reservations before retrying.

```sh
kubectl get onggiprefetches.onggi.io
```

A successful create means the request was accepted. Inspect controller status for completion. The hold expires at the specified end. Resource cleanup is separate.
