# SessionGraph /nodes persistence bug — audit (Amassada#24)

Findings derived from git history of Amassada and Occitan; no production access was used.

## 1. Timeline
- 2026-06-27 `3657e54` introduced `farga.rs` with `save_graph` (POST `{base}/nodes`) and `load_graph` (GET `{base}/nodes/{id}?kind=SessionGraph`). `/nodes` never existed on Farga.
- 2026-06-28 Occitan `de0a07a` added `FARGA_URL` to the amassada deployment manifest (`http://farga.occitan-system.svc.cluster.local`).
- 2026-06-29 `b3fbfbf` wired `with_farga(FARGA_URL)` into `amassada-server` `api.rs` (the only caller ever; `FARGA_URL` read in `main.rs`).
- 2026-07-04 `a85c9d4` repointed to Farga's KV store (`PUT/GET /kv/graphs/<session_id>`).
- 2026-07-04 `a02643d` retired `amassada-server`, removing the only caller.

**Exposure window: ~2026-06-29 → 2026-07-04 (about 5 days)**, bounded by the server wiring, not by 06-27 (the library code was unreachable until then).

## 2. Scope
- Only sessions started through `amassada-server` with `FARGA_URL` set (the deployed config) were affected. Library users that never call `with_farga`/`SessionEngine::load` (tests, other repos) never attempted persistence. No sibling repo in the workspace calls either today.
- Affected = every graph-mode session in that window (graph is built for every session; save ran once, at session end). Exact count is **not derivable from the repo**: needs Amassada pod logs / Loki for the warning lines `farga: POST .../nodes failed|returned 404`.
- Not literally silent: failures logged via `tracing::warn!` (non-fatal by design), but nothing surfaced to callers, events or metrics.

## 3. Downstream reasoning from an empty graph
- `SessionEngine::load` → `load_graph` returned `None` on 404 → fresh `SessionGraph::new`. Only *resumed* sessions are affected: they continued with an empty graph instead of prior state. Single-run sessions were unaffected (in-memory graph was complete).
- Per `a85c9d4`, Caissa's per-turn-recollapse logic (0502dcd) had nothing to recompute from during the window. Verifying Caissa behaviour is out of scope here.

## 4. Recovery
The graph was only ever held in memory and never written; no copy exists in Farga. Recovery would mean re-extracting from Matrix room history / session transcripts via `extract_delta`. Transcript persistence is not implemented in Amassada ("future" per CLAUDE.md), so this is feasible only where Matrix history survives, and costs Haiku calls per session. Recommendation: **not warranted** unless a specific resumed session is known to have degraded; the graph is derived, and live sessions now persist correctly.

## 5. Follow-ups (not done)
- Farga signal (source: `amassada-investigation`) summarising the above — needs Farga access / user decision; not written.
- Pull Loki counts for the window to fill in the affected-session number.
- Hardening: make persistence failures observable (metric or `SessionEvent` warning) instead of log-only; add a contract test against Farga's real router.
- README documents `FARGA_URL` with port 8090 while Farga serves 7500 — verify and fix.
